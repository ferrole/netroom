//! 大厅 UI：信令服务器配置（持久化）、创建房间 / 加入房间 / 本地双人。
//!
//! 交互约定（键盘优先，鼠标可选）：
//! - 主页 ↑/↓ 选择、Enter 确认；「服务器」行 Enter 进入编辑（再次
//!   Enter 保存并写配置文件，Esc 取消）
//! - 加入房间：直接键入房间码（自动大写、粘贴走 Ime::Commit），
//!   Enter 加入，Esc 返回
//! - 连接中/等待大厅：Esc 取消/退出并断开
//! - 对局中：Esc 回主页（礼貌停房，避免对端等 QUIC 超时）

use bevy::{
    input::{ButtonState, keyboard::KeyboardInput},
    picking::hover::Hovered,
    prelude::*,
    window::Ime,
};

use crate::{Game, ModeKind, NetCmd, WORLD_H, WORLD_W};

const DEFAULT_SERVER: &str = "http://127.0.0.1:38198";
/// UI 设计坐标系（960x640）与低分画布无关——文字保持原生清晰渲染
/// （像素化过文字太模糊），只有世界走低分纹理。
pub const UI_SCALE: f32 = 1.0;
const CODE_MAX: usize = 5;
/// 主页条目数：本地双人 / 创建房间 / 加入房间 / 服务器。
const HOME_ITEMS: usize = 4;

// ---------- 配置持久化 ----------

#[cfg(not(target_arch = "wasm32"))]
fn cfg_path() -> Option<std::path::PathBuf> {
    dirs::config_dir().map(|d| d.join("goldminer").join("config.toml"))
}

/// Web 上没有文件系统配置，返回 None（用默认服务器）。
#[cfg(target_arch = "wasm32")]
fn cfg_path() -> Option<std::path::PathBuf> {
    None
}

pub fn load_server_cfg() -> String {
    let Some(path) = cfg_path() else {
        return DEFAULT_SERVER.into();
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| toml::from_str::<toml::Table>(&s).ok())
        .and_then(|t| t.get("server").and_then(|v| v.as_str()).map(String::from))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_SERVER.into())
}

fn save_server_cfg(server: &str) {
    let Some(path) = cfg_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let body = format!("server = {server:?}\n");
    let _ = std::fs::write(path, body);
}

// ---------- 状态 ----------

#[derive(Clone, PartialEq, Debug)]
pub enum Screen {
    Home,
    JoinCode,
    /// 连接中（创建房间 / 加入房间）。
    Connecting,
    /// 房间已就绪，等对手 / 等开局。
    Lobby,
    Playing,
}

#[derive(Resource)]
pub struct Menu {
    /// CLI 快捷模式（跳过大厅直进对局；Esc 回主页后转普通流程）。
    pub quick: bool,
    pub screen: Screen,
    pub server: String,
    /// 服务器编辑缓冲（Some = 编辑中）。
    pub server_edit: Option<String>,
    pub code: String,
    pub selected: usize,
    pub error: Option<String>,
    /// 光标闪烁计时。
    pub blink: f32,
}

impl Menu {
    pub fn new(server: String) -> Self {
        Self {
            quick: false,
            screen: Screen::Home,
            server,
            server_edit: None,
            code: String::new(),
            selected: 0,
            error: None,
            blink: 0.0,
        }
    }
}

#[derive(Resource)]
pub struct MenuHandles {
    root: Entity,
    screens: [Entity; 4], // Home / JoinCode / Connecting / Lobby
    btns: [Entity; HOME_ITEMS],
    labels: [Entity; HOME_ITEMS],
    code_text: Entity,
    lobby_code: Entity,
    lobby_hint: Entity,
    connecting_text: Entity,
    error_text: Entity,
}

#[derive(Component)]
struct ScreenRoot;

#[derive(Component)]
pub struct Btn(usize);

/// 注册于 Startup（在 setup_text 之后，依赖 CJK 字体资源）。
pub fn setup_menu(mut commands: Commands, font: Res<crate::CjkFont>) {
    // 全宽水平居中：绝对定位 Text 不给宽度会被压成一列竖排；文字
    // 对齐用 TextLayout（Node 的 justify_content 对 leaf 文本无效）。
    let mk_text = |c: &mut Commands, value: &str, size: f32, color: Color| -> Entity {
        c.spawn((
            Text::new(value),
            TextLayout::justify(bevy::text::Justify::Center),
            TextFont {
                font: font.0.clone().into(),
                font_size: FontSize::Px(size * UI_SCALE),
                ..default()
            },
            TextColor(color),
            Node {
                position_type: PositionType::Absolute,
                width: Val::Percent(100.0),
                ..default()
            },
        ))
        .id()
    };
    let pos = |c: &mut Commands, e: Entity, top: f32, _left: f32| {
        c.entity(e).insert(Node {
            position_type: PositionType::Absolute,
            width: Val::Percent(100.0),
            top: Val::Px(top * UI_SCALE),
            justify_content: JustifyContent::Center,
            ..default()
        });
    };

    let mut screens = [Entity::PLACEHOLDER; 4];
    let mut handles = MenuHandles {
        root: Entity::PLACEHOLDER,
        screens,
        btns: [Entity::PLACEHOLDER; HOME_ITEMS],
        labels: [Entity::PLACEHOLDER; HOME_ITEMS],
        code_text: Entity::PLACEHOLDER,
        lobby_code: Entity::PLACEHOLDER,
        lobby_hint: Entity::PLACEHOLDER,
        connecting_text: Entity::PLACEHOLDER,
        error_text: Entity::PLACEHOLDER,
    };

    // 根遮罩（Playing 时整体隐藏）。
    handles.root = commands
        .spawn((
            Node {
                position_type: PositionType::Absolute,
                width: Val::Percent(100.0),
                height: Val::Percent(100.0),
                ..default()
            },
            BackgroundColor(Color::srgba(0.05, 0.08, 0.14, 0.96)),
            ZIndex(100),
        ))
        .id();
    // 页面根：撑满全屏、列布局（子项绝对定位于全屏坐标系）。
    let screen_node = || Node {
        position_type: PositionType::Absolute,
        width: Val::Percent(100.0),
        height: Val::Percent(100.0),
        ..default()
    };

    // ---- 主页 ----
    screens[0] = commands.spawn((ScreenRoot, screen_node())).id();
    let title = mk_text(
        &mut commands,
        "黄 金 矿 工",
        48.0,
        Color::srgb(1.0, 0.85, 0.35),
    );
    pos(&mut commands, title, 70.0, 330.0);
    let subtitle = mk_text(
        &mut commands,
        "netroom 双人锁步对战",
        24.0,
        Color::srgb(0.62, 0.70, 0.85),
    );
    pos(&mut commands, subtitle, 152.0, 388.0);
    for i in 0..HOME_ITEMS {
        let frame = commands
            .spawn((
                Btn(i),
                Hovered(false),
                Node {
                    position_type: PositionType::Absolute,
                    width: Val::Px(420.0 * UI_SCALE),
                    height: Val::Px(56.0 * UI_SCALE),
                    top: Val::Px((230.0 + 70.0 * i as f32) * UI_SCALE),
                    left: Val::Px(270.0 * UI_SCALE),
                    justify_content: JustifyContent::Center,
                    align_items: AlignItems::Center,
                    ..default()
                },
                BackgroundColor(Color::srgb(0.16, 0.20, 0.30)),
                BorderColor::all(Color::srgb(0.25, 0.32, 0.45)),
            ))
            .id();
        let label = mk_text(&mut commands, "", 26.0, Color::srgb(0.92, 0.94, 1.0));
        commands.entity(frame).add_child(label);
        handles.btns[i] = frame;
        handles.labels[i] = label;
    }
    handles.error_text = mk_text(&mut commands, "", 22.0, Color::srgb(1.0, 0.45, 0.40));
    pos(&mut commands, handles.error_text, 560.0, 280.0);
    for e in [title, subtitle, handles.error_text] {
        commands.entity(screens[0]).add_child(e);
    }
    for b in handles.btns {
        commands.entity(screens[0]).add_child(b);
    }

    // ---- 加入房间 ----
    screens[1] = commands.spawn((ScreenRoot, screen_node())).id();
    let join_title = mk_text(&mut commands, "加 入 房 间", 44.0, Color::WHITE);
    pos(&mut commands, join_title, 180.0, 380.0);
    handles.code_text = mk_text(&mut commands, "", 56.0, Color::srgb(1.0, 0.85, 0.35));
    pos(&mut commands, handles.code_text, 280.0, 410.0);
    let join_hint = mk_text(
        &mut commands,
        "键入房间码（Enter 加入 · Esc 返回）",
        24.0,
        Color::srgb(0.62, 0.70, 0.85),
    );
    pos(&mut commands, join_hint, 380.0, 330.0);
    for e in [join_title, handles.code_text, join_hint] {
        commands.entity(screens[1]).add_child(e);
    }

    // ---- 连接中 ----
    screens[2] = commands.spawn((ScreenRoot, screen_node())).id();
    handles.connecting_text = mk_text(&mut commands, "", 30.0, Color::WHITE);
    pos(&mut commands, handles.connecting_text, 280.0, 350.0);
    commands
        .entity(screens[2])
        .add_child(handles.connecting_text);

    // ---- 大厅（房间就绪） ----
    screens[3] = commands.spawn((ScreenRoot, screen_node())).id();
    handles.lobby_code = mk_text(&mut commands, "", 88.0, Color::srgb(1.0, 0.85, 0.35));
    pos(&mut commands, handles.lobby_code, 200.0, 370.0);
    handles.lobby_hint = mk_text(&mut commands, "", 24.0, Color::srgb(0.80, 0.85, 0.95));
    pos(&mut commands, handles.lobby_hint, 340.0, 290.0);
    commands
        .entity(screens[3])
        .add_child(handles.lobby_code)
        .add_child(handles.lobby_hint);

    for s in screens {
        commands.entity(handles.root).add_child(s);
    }
    handles.screens = screens;
    commands.insert_resource(handles);
}

// ---------- 输入 ----------

/// 按键 → 字符（服务器 URL / 房间码场景）。
fn ch_of(kc: KeyCode, shift: bool, upper: bool) -> Option<char> {
    let c = match kc {
        KeyCode::KeyA => 'a',
        KeyCode::KeyB => 'b',
        KeyCode::KeyC => 'c',
        KeyCode::KeyD => 'd',
        KeyCode::KeyE => 'e',
        KeyCode::KeyF => 'f',
        KeyCode::KeyG => 'g',
        KeyCode::KeyH => 'h',
        KeyCode::KeyI => 'i',
        KeyCode::KeyJ => 'j',
        KeyCode::KeyK => 'k',
        KeyCode::KeyL => 'l',
        KeyCode::KeyM => 'm',
        KeyCode::KeyN => 'n',
        KeyCode::KeyO => 'o',
        KeyCode::KeyP => 'p',
        KeyCode::KeyQ => 'q',
        KeyCode::KeyR => 'r',
        KeyCode::KeyS => 's',
        KeyCode::KeyT => 't',
        KeyCode::KeyU => 'u',
        KeyCode::KeyV => 'v',
        KeyCode::KeyW => 'w',
        KeyCode::KeyX => 'x',
        KeyCode::KeyY => 'y',
        KeyCode::KeyZ => 'z',
        KeyCode::Digit0 | KeyCode::Numpad0 => '0',
        KeyCode::Digit1 | KeyCode::Numpad1 => '1',
        KeyCode::Digit2 | KeyCode::Numpad2 => '2',
        KeyCode::Digit3 | KeyCode::Numpad3 => '3',
        KeyCode::Digit4 | KeyCode::Numpad4 => '4',
        KeyCode::Digit5 | KeyCode::Numpad5 => '5',
        KeyCode::Digit6 | KeyCode::Numpad6 => '6',
        KeyCode::Digit7 | KeyCode::Numpad7 => '7',
        KeyCode::Digit8 | KeyCode::Numpad8 => '8',
        KeyCode::Digit9 | KeyCode::Numpad9 => '9',
        KeyCode::Period => '.',
        KeyCode::Slash => '/',
        KeyCode::Minus => '-',
        KeyCode::Semicolon if shift => ':',
        _ => return None,
    };
    Some(if shift || upper {
        c.to_ascii_uppercase()
    } else {
        c
    })
}

/// 键盘主循环：导航 / 确认 / 文本输入 / Esc。
pub fn menu_input(
    mut menu: ResMut<Menu>,
    mut game: ResMut<Game>,
    mut commands: Commands,
    keys: Res<ButtonInput<KeyCode>>,
    mut kb: MessageReader<KeyboardInput>,
    mut ime: MessageReader<Ime>,
    time: Res<Time>,
) {
    menu.blink += time.delta_secs();

    // ---- 对局中：Esc 回主页 ----
    if menu.screen == Screen::Playing && keys.just_pressed(KeyCode::Escape) {
        leave_to_home(&mut menu, &mut game, &mut commands);
        return;
    }

    // ---- 通用：任何大厅页面 Esc ----
    if menu.screen != Screen::Playing && keys.just_pressed(KeyCode::Escape) {
        if menu.server_edit.take().is_some() {
            // 编辑中 Esc = 取消编辑，留在主页
        } else {
            match menu.screen {
                Screen::JoinCode => menu.screen = Screen::Home,
                Screen::Connecting | Screen::Lobby => {
                    leave_to_home(&mut menu, &mut game, &mut commands);
                }
                _ => {}
            }
        }
        return;
    }

    match &menu.screen {
        Screen::Playing => {}
        Screen::Connecting => {
            if keys.just_pressed(KeyCode::Enter) {
                // 无操作占位（防止 Enter 透传）
            }
        }
        Screen::Lobby => {}
        Screen::JoinCode => {
            // 文本输入（键盘映射 + IME 提交/粘贴）。
            let upper = true;
            for ev in kb.read() {
                if ev.state != ButtonState::Pressed {
                    continue;
                }
                if ev.key_code == KeyCode::Backspace {
                    menu.code.pop();
                    continue;
                }
                let shift = keys.pressed(KeyCode::ShiftLeft) || keys.pressed(KeyCode::ShiftRight);
                if let Some(c) = ch_of(ev.key_code, shift, upper) {
                    push_code(&mut menu.code, c);
                }
            }
            for ev in ime.read() {
                if let Ime::Commit { value, .. } = ev {
                    for c in value.chars() {
                        if c.is_ascii_alphanumeric() {
                            push_code(&mut menu.code, c.to_ascii_uppercase());
                        }
                    }
                }
            }
            if keys.just_pressed(KeyCode::Enter) && !menu.code.is_empty() {
                let code = std::mem::take(&mut menu.code);
                let server = menu.server.clone();
                println!("[menu] 加入房间 {code} @ {server}");
                game.start_mode(ModeKind::Join { code }, server, &mut commands);
                menu.screen = Screen::Connecting;
            }
        }
        Screen::Home => {
            // 服务器编辑态
            if let Some(buf) = &mut menu.server_edit {
                for ev in kb.read() {
                    if ev.state != ButtonState::Pressed {
                        continue;
                    }
                    if ev.key_code == KeyCode::Backspace {
                        buf.pop();
                        continue;
                    }
                    let shift =
                        keys.pressed(KeyCode::ShiftLeft) || keys.pressed(KeyCode::ShiftRight);
                    if let Some(c) = ch_of(ev.key_code, shift, false) {
                        buf.push(c);
                    }
                }
                for ev in ime.read() {
                    if let Ime::Commit { value, .. } = ev {
                        for c in value.chars() {
                            if c.is_ascii_alphanumeric() || " ./:-".contains(c) {
                                buf.push(c);
                            }
                        }
                    }
                }
                if keys.just_pressed(KeyCode::Enter) {
                    let buf = menu.server_edit.take().unwrap_or_default();
                    let trimmed = buf.trim().to_string();
                    if !trimmed.is_empty() {
                        menu.server = trimmed.clone();
                        save_server_cfg(&trimmed);
                        println!("[menu] 服务器已保存：{trimmed}");
                    }
                }
                return;
            }
            // 普通导航
            if keys.just_pressed(KeyCode::ArrowUp) {
                menu.selected = (menu.selected + HOME_ITEMS - 1) % HOME_ITEMS;
            }
            if keys.just_pressed(KeyCode::ArrowDown) {
                menu.selected = (menu.selected + 1) % HOME_ITEMS;
            }
            if keys.just_pressed(KeyCode::Enter) {
                let selected = menu.selected;
                activate(&mut menu, &mut game, &mut commands, selected);
            }
        }
    }
}

fn push_code(code: &mut String, c: char) {
    if code.len() < CODE_MAX {
        code.push(c.to_ascii_uppercase());
    }
}

/// 主页条目动作。
fn activate(menu: &mut Menu, game: &mut Game, commands: &mut Commands, idx: usize) {
    match idx {
        0 => {
            let server = menu.server.clone();
            println!("[menu] 本地双人");
            game.start_mode(ModeKind::Local, server, commands);
            menu.error = None;
            menu.screen = Screen::Playing;
        }
        1 => {
            let server = menu.server.clone();
            println!("[menu] 创建房间 @ {server}");
            game.start_mode(ModeKind::Host, server, commands);
            menu.error = None;
            menu.screen = Screen::Connecting;
        }
        2 => {
            menu.code.clear();
            menu.screen = Screen::JoinCode;
        }
        3 => {
            menu.server_edit = Some(menu.server.clone());
        }
        _ => {}
    }
    let _ = commands;
}

/// 断开连接并回主页（场景实体随之清空）。
pub fn leave_to_home(menu: &mut Menu, game: &mut Game, commands: &mut Commands) {
    game.cmd(NetCmd::Stop);
    // 先清场景实体（此时句柄数组还有效），再复位状态（清句柄）——
    // 顺序颠倒会让 despawn 读到空数组、旧滑轮/爪/绳全部泄漏成重影。
    game.despawn_scene(commands);
    game.reset();
    menu.screen = Screen::Home;
    menu.quick = false;
    menu.error = None;
    menu.server_edit = None;
}

// ---------- 鼠标 ----------

/// 手动命中测试：UI 渲染在图片纹理画布上（960x640），picking 后端
/// 只给窗口目标相机分发光标位置 → 图片目标的 UI 永远收不到
/// Hovered/Pressed——所以用「光标归一化位置 × ComputedNode::contains_point
/// (UiGlobalTransform, …)」复刻 picking 的判定。
pub fn menu_mouse(
    q_window: Query<&Window>,
    nodes: Query<(&ComputedNode, &UiGlobalTransform, &Btn)>,
    mouse: Res<ButtonInput<MouseButton>>,
    mut menu: ResMut<Menu>,
    mut game: ResMut<Game>,
    mut commands: Commands,
) {
    if menu.screen != Screen::Home || menu.server_edit.is_some() {
        return;
    }
    let Ok(window) = q_window.single() else {
        return;
    };
    let Some(cursor) = window.cursor_position() else {
        return;
    };
    // 窗口光标 → 归一化（y 向下），再映射到画布逻辑像素（画布精灵铺
    // 满全窗，两套坐标系一一对应）。
    let point = Vec2::new(
        cursor.x / window.width().max(1.0) * WORLD_W,
        cursor.y / window.height().max(1.0) * WORLD_H,
    );
    let mut hovered_row: Option<usize> = None;
    for (node, uigt, btn) in &nodes {
        if node.size == Vec2::ZERO {
            continue;
        }
        if node.contains_point(*uigt, point) {
            hovered_row = Some(btn.0);
        }
    }
    if let Some(row) = hovered_row {
        menu.selected = row;
    }
    // 点击只激活 hover 命中的行（点空白不误触；键盘选中行由 Enter 激活）。
    if mouse.just_pressed(MouseButton::Left)
        && let Some(row) = hovered_row
    {
        activate(&mut menu, &mut game, &mut commands, row);
    }
}

// ---------- 渲染同步 ----------

pub fn menu_sync(
    mut menu: ResMut<Menu>,
    game: Res<Game>,
    time: Res<Time>,
    handles: Option<Res<MenuHandles>>,
    mut vis: Query<&mut Visibility>,
    mut texts: Query<&mut Text>,
    mut bgs: Query<&mut BackgroundColor>,
) {
    menu.blink += time.delta_secs();
    let Some(h) = handles else { return };
    let cursor = if (menu.blink % 1.0) < 0.5 { "▌" } else { "" };

    // 遮罩：对局中隐藏。
    if let Ok(mut v) = vis.get_mut(h.root) {
        *v = if menu.screen == Screen::Playing {
            Visibility::Hidden
        } else {
            Visibility::Visible
        };
    }
    // 各页显隐
    let active = match menu.screen {
        Screen::Home => 0,
        Screen::JoinCode => 1,
        Screen::Connecting => 2,
        Screen::Lobby => 3,
        Screen::Playing => usize::MAX,
    };
    for (i, &e) in h.screens.iter().enumerate() {
        if let Ok(mut v) = vis.get_mut(e) {
            *v = if i == active {
                Visibility::Inherited
            } else {
                Visibility::Hidden
            };
        }
    }
    if active == usize::MAX {
        return;
    }

    // 主页条目文案 + 选中高亮
    let home_labels = [
        "本地双人".to_string(),
        "创建房间".to_string(),
        "加入房间".to_string(),
        match &menu.server_edit {
            Some(buf) => format!("服务器：{buf}{cursor}"),
            None => format!("服务器：{}", menu.server),
        },
    ];
    for i in 0..HOME_ITEMS {
        if let Ok(mut t) = texts.get_mut(h.labels[i]) {
            **t = home_labels[i].clone();
        }
        if let Ok(mut bg) = bgs.get_mut(h.btns[i]) {
            *bg = if menu.selected == i {
                BackgroundColor(Color::srgb(0.24, 0.34, 0.52))
            } else {
                BackgroundColor(Color::srgb(0.16, 0.20, 0.30))
            };
        }
    }
    if let Ok(mut t) = texts.get_mut(h.error_text) {
        **t = menu.error.clone().unwrap_or_default();
    }

    // 加入房间输入
    if let Ok(mut t) = texts.get_mut(h.code_text) {
        **t = format!("{}{cursor}", menu.code);
    }

    // 连接中
    if let Ok(mut t) = texts.get_mut(h.connecting_text) {
        **t = match menu.screen {
            Screen::Connecting => format!("连接 {} …（Esc 取消）", menu.server),
            _ => String::new(),
        };
    }

    // 大厅
    if let Ok(mut t) = texts.get_mut(h.lobby_code) {
        **t = game.code.clone();
    }
    if let Ok(mut t) = texts.get_mut(h.lobby_hint) {
        **t = if game.is_host {
            "把房间码告诉对手（对方选「加入房间」）· Esc 取消建房".into()
        } else {
            "已加入房间，等待开局…（Esc 退出）".into()
        };
    }
}
