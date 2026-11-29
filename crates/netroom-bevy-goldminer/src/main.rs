//! netroom 双人黄金矿工（Bevy + [`netroom_core::LockstepSession`] 真锁步）。
//!
//! 玩法：钩爪在矿口自动摆动，按键发射——延长、夹取、回收；矿越重收得
//! 越慢，TNT 会炸掉周围矿石，移动矿袋会左右乱窜。75 秒一局，有价值的
//! 矿石抢完提前收局；局间自动换图续战，累计分高者领先。
//!
//! 联机模型：netroom 真锁步——每 tick 每人 1 字节输入（bit0 = 发射），
//! host 聚合全员输入广播 FRAME，双端按同一帧流做完全确定性模拟
//! （[`sim`]：摆角/绳长/矿位全部 tick 驱动），每 30 tick 上报 FNV 状态
//! 哈希做 desync 检测。渲染层只做表现，不参与判定。
//!
//! 运行：
//! ```text
//! cargo run -p netroom-server -- 38198
//! cargo run -p netroom-bevy-goldminer -- host
//! cargo run -p netroom-bevy-goldminer -- join <房间码>
//! cargo run -p netroom-bevy-goldminer -- local          # 同屏双人热座
//! # 任一模式末尾追加 bot = 本端自动驾驶（联机验证用）
//! ```

mod art;
mod menu;
// 联机栈（iroh/tokio）仅原生；web 用桩模块保持 API 一致。
#[cfg(not(target_arch = "wasm32"))]
mod net;
#[cfg(target_arch = "wasm32")]
#[path = "net_wasm.rs"]
mod net;
mod sim;

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    run();
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen(main)]
fn main() {
    run();
}

use std::collections::VecDeque;

use art::Art;
use bevy::{
    asset::RenderAssetUsages,
    camera::RenderTarget,
    camera::visibility::RenderLayers,
    image::ImageSampler,
    prelude::*,
    render::render_resource::{Extent3d, TextureDimension, TextureFormat, TextureUsages},
    window::WindowResolution,
};
use menu::{Menu, Screen};
use net::{Mode, NetCmd, NetEv, spawn_net};
use sim::{
    DT, HASH_EVERY, ItemKind, PIVOT_X, PIVOT_Y, Phase, ROUND_TICKS, Sim, SimEv, TICK_HZ, V2,
    WORLD_H, WORLD_W, bot_wants_fire,
};

fn run() {
    // ---- 参数解析（bot 可出现在任意位置）；无参数 = 进大厅 ----
    #[cfg(not(target_arch = "wasm32"))]
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(target_arch = "wasm32")]
    let mut args: Vec<String> = Vec::new();
    let bot = args
        .iter()
        .position(|a| a == "bot")
        .map(|i| args.remove(i))
        .is_some();
    let mut it = args.into_iter();
    let quick = it.next().map(|m| match m.as_str() {
        "local" => Ok(ModeKind::Local),
        "host" => Ok(ModeKind::Host),
        "join" => Ok(ModeKind::Join {
            code: it.next().expect("用法: join <房间码>").to_uppercase(),
        }),
        other => Err(other.to_string()),
    });
    let server = it.next().unwrap_or_else(menu::load_server_cfg);

    App::new()
        .add_plugins(
            DefaultPlugins.set(WindowPlugin {
                primary_window: Some(Window {
                    title: "netroom 双人黄金矿工".into(),
                    // 物理 2x + 强制 scale 2 → 逻辑 960x640（Retina 下窗口不会缩成一半）。
                    resolution: WindowResolution::new(
                        (WORLD_W * 2.0) as u32,
                        (WORLD_H * 2.0) as u32,
                    )
                    .with_scale_factor_override(2.0),
                    #[cfg(target_arch = "wasm32")]
                    canvas: Some("#game-canvas".to_string()),
                    #[cfg(target_arch = "wasm32")]
                    fit_canvas_to_parent: true,
                    ..default()
                }),
                ..default()
            }),
        )
        .insert_resource(ClearColor(Color::srgb(0.13, 0.19, 0.30)))
        .insert_resource(Game {
            local: false,
            bot,
            cmd: None,
            ev_rx: None,
            is_host: false,
            code: String::new(),
            my_idx: 0,
            bootstrapped: false,
            pending: VecDeque::new(),
            local_fire: false,
            p2_fire: false,
            sim: Sim::new(),
            played: 0,
            acc: 0.0,
            failed: None,
            banner: None,
            scene_round: 0,
            item_ents: Vec::new(),
            rope_ents: [None, None],
            claw_ents: [None, None],
            carried_ents: [None, None],
            pulley_ents: [None, None],
        })
        .insert_resource(Menu::new(server.clone()))
        .insert_resource(QuickStart {
            mode: quick,
            server,
        })
        .add_systems(
            Startup,
            (
                setup_pixel_view,
                setup_camera,
                setup_art,
                setup_scene,
                setup_text,
                menu::setup_menu,
                quick_start,
            )
                .chain(),
        )
        .add_systems(
            Update,
            (
                poll_net,
                menu::menu_input,
                menu::menu_mouse,
                menu::menu_sync,
                read_fire,
                advance,
                fit_camera,
                sync_scene,
                update_hud,
                fade_banner,
                on_app_exit,
            )
                .chain(),
        )
        .run();
}

/// CLI 快捷启动参数（Some = 跳过大厅直进对局）。
#[derive(Resource)]
struct QuickStart {
    mode: Option<Result<ModeKind, String>>,
    server: String,
}

fn quick_start(
    mut commands: Commands,
    mut game: ResMut<Game>,
    mut menu: ResMut<Menu>,
    qs: Res<QuickStart>,
) {
    let Some(mode) = &qs.mode else {
        return; // 无参数：大厅入口
    };
    let Ok(kind) = mode else {
        eprintln!(
            "未知模式：{}（可用：local | host | join <房间码>）",
            mode.as_ref().unwrap_err()
        );
        #[cfg(not(target_arch = "wasm32"))]
        std::process::exit(2);
        #[cfg(target_arch = "wasm32")]
        return;
    };
    println!("[goldminer] 快捷模式 {kind:?} @ {}", qs.server);
    game.start_mode(kind.clone(), qs.server.clone(), &mut commands);
    menu.quick = true;
    menu.screen = match kind {
        ModeKind::Local => Screen::Playing,
        // host/join：先「连接中」覆盖页，Ready 后直接进对局画面（HUD 显示等待）
        _ => Screen::Connecting,
    };
}

#[derive(Clone, PartialEq, Debug)]
enum ModeKind {
    Local,
    Host,
    Join { code: String },
}

/// 玩家配色（蓝/红双主角制）。
const PLAYER_COLORS: [Color; 2] = [Color::srgb(0.30, 0.60, 1.00), Color::srgb(1.00, 0.40, 0.35)];

#[derive(Resource)]
struct Game {
    local: bool,
    bot: bool,
    cmd: Option<net::CmdSender>,
    ev_rx: Option<net::EvReceiver>,
    is_host: bool,
    code: String,
    my_idx: usize,
    /// 已提交首个输入（bootstrap 只做一次，且必须晚于对手入聚合表）。
    bootstrapped: bool,
    /// 待模拟的聚合帧队列。
    pending: VecDeque<Vec<(u16, Vec<u8>)>>,
    /// 本帧按键：我的发射键（热座 P1）。
    local_fire: bool,
    /// 热座 P2 发射。
    p2_fire: bool,
    sim: Sim,
    /// 全局已模拟 tick（desync 哈希对齐键，跨局累计）。
    played: u64,
    /// 热座模式的墙钟节拍累加器。
    acc: f32,
    failed: Option<String>,
    banner: Option<(String, f32)>,
    /// 场景实体（round 变化时整批重建）。
    scene_round: u32,
    item_ents: Vec<Option<Entity>>,
    rope_ents: [Option<Entity>; 2],
    claw_ents: [Option<Entity>; 2],
    carried_ents: [Option<Entity>; 2],
    pulley_ents: [Option<Entity>; 2],
}

impl Game {
    fn cmd(&self, c: NetCmd) {
        if let Some(cmd) = &self.cmd {
            // tokio 有界通道用 try_send；std 无界通道用 send（满即拒不可能）。
            #[cfg(not(target_arch = "wasm32"))]
            let _ = cmd.try_send(c);
            #[cfg(target_arch = "wasm32")]
            let _ = cmd.send(c);
        }
    }

    /// 销毁上一局的场景实体（矿石/绳/爪/在途/滑轮）。
    /// 必须在 reset() 之前调用——reset 会把句柄数组清成 None。
    fn despawn_scene(&self, commands: &mut Commands) {
        for e in self
            .item_ents
            .iter()
            .chain(self.rope_ents.iter())
            .chain(self.claw_ents.iter())
            .chain(self.carried_ents.iter())
            .chain(self.pulley_ents.iter())
            .flatten()
        {
            commands.entity(*e).despawn();
        }
    }

    /// 整批取走待处理的网络事件（Receiver 借用与字段变更分离）。
    #[cfg(not(target_arch = "wasm32"))]
    fn drain_events(&mut self) -> Vec<NetEv> {
        let mut events = Vec::new();
        if let Some(rx) = self.ev_rx.as_mut() {
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
        }
        events
    }

    #[cfg(target_arch = "wasm32")]
    fn drain_events(&mut self) -> Vec<NetEv> {
        let mut events = Vec::new();
        if let Some(rx) = self.ev_rx.as_ref() {
            while let Ok(ev) = rx.lock().expect("ev_rx 中毒").try_recv() {
                events.push(ev);
            }
        }
        events
    }

    /// 启动一种模式（先礼貌断开旧连接并复位状态）。
    fn start_mode(&mut self, kind: ModeKind, server: String, commands: &mut Commands) {
        // 大厅页期间 sync_scene 可能已生成过场景实体（遮罩下不可见但
        // 真实存在），不清掉的话新对局会和旧实体并存 = 双钩子。
        self.despawn_scene(commands);
        self.reset();
        match kind {
            ModeKind::Local => {
                self.local = true;
            }
            ModeKind::Host => {
                println!("[goldminer] 信令服务器 {server}（建房）");
                let (c, r) = spawn_net(server, Mode::Host);
                self.cmd = Some(c);
                self.ev_rx = Some(r);
                self.is_host = true;
            }
            ModeKind::Join { code } => {
                println!("[goldminer] 信令服务器 {server}（加入 {code}）");
                let (c, r) = spawn_net(server, Mode::Join(code));
                self.cmd = Some(c);
                self.ev_rx = Some(r);
                self.is_host = false;
            }
        }
    }

    /// 复位对局状态（场景实体由调用方用 Commands 清理）。
    fn reset(&mut self) {
        self.cmd(NetCmd::Stop);
        self.cmd = None;
        self.ev_rx = None;
        self.local = false;
        self.is_host = false;
        self.code.clear();
        self.my_idx = 0;
        self.bootstrapped = false;
        self.pending.clear();
        self.local_fire = false;
        self.p2_fire = false;
        self.sim = Sim::new();
        self.played = 0;
        self.acc = 0.0;
        self.failed = None;
        self.banner = None;
        self.scene_round = 0;
        self.item_ents.clear();
        self.rope_ents = [None, None];
        self.claw_ents = [None, None];
        self.carried_ents = [None, None];
        self.pulley_ents = [None, None];
    }
}

// ---------- 初始化 ----------

/// 低分辨率画布（像素化）：世界渲染进 480x320 纹理，窗口相机最近邻
/// 放大展示——HUD/菜单等 UI 直绘窗口，保持清晰。
const PIXEL_W: u32 = 480;
const PIXEL_H: u32 = 320;

#[derive(Resource)]
struct PixelView {
    /// 世界画布（480x320，强像素）。
    world: Handle<Image>,
    /// UI 画布（960x640：文字按原生尺寸光栅化，最近邻 2x 放大——
    /// 像素感保留但边缘锐利；渲染进 480x320 的文字太糊）。
    ui: Handle<Image>,
}

/// 各画布建纹理（相机要渲染进去，必须带 RENDER_ATTACHMENT）。
fn pixel_canvas(w: u32, h: u32, images: &mut Assets<Image>) -> Handle<Image> {
    let mut image = Image::new(
        Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        vec![0; (w * h * 4) as usize],
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::RENDER_WORLD,
    );
    image.sampler = ImageSampler::nearest();
    image.texture_descriptor.usage =
        TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_SRC;
    images.add(image)
}

/// 世界相机 → 480x320；UI 相机 → 960x640（IsDefaultUiCamera）。
/// 两者各挂空渲染层（各画各的），窗口相机负责合成展示。
fn setup_pixel_view(mut commands: Commands, mut images: ResMut<Assets<Image>>) {
    let world = pixel_canvas(PIXEL_W, PIXEL_H, &mut images);
    let ui = pixel_canvas(WORLD_W as u32, WORLD_H as u32, &mut images);
    commands.insert_resource(PixelView {
        world: world.clone(),
        ui: ui.clone(),
    });

    // 世界相机（层 0：只画世界精灵）。
    commands
        .spawn((
            Camera2d,
            Camera {
                order: 0,
                ..default()
            },
            RenderTarget::Image(world.into()),
            Msaa::Off,
            RenderLayers::layer(0),
            Transform::from_xyz(WORLD_W / 2.0, WORLD_H / 2.0, 0.0),
        ))
        .insert(Projection::Orthographic(OrthographicProjection {
            scale: WORLD_W / PIXEL_W as f32,
            ..OrthographicProjection::default_2d()
        }));

    // UI 相机（层 2：无精灵，只画 UI；1:1 坐标系 960x640）。
    // 清屏色必须全透明——默认 ClearColor 是不透明深蓝，会把下面的
    // 世界画布整张盖住。
    commands.spawn((
        Camera2d,
        Camera {
            order: 0,
            clear_color: ClearColorConfig::Custom(Color::NONE),
            ..default()
        },
        IsDefaultUiCamera,
        RenderTarget::Image(ui.into()),
        Msaa::Off,
        RenderLayers::layer(2),
        Transform::from_xyz(WORLD_W / 2.0, WORLD_H / 2.0, 0.0),
    ));
}

#[derive(Component)]
struct ShowCam;

fn setup_camera(mut commands: Commands, pixel: Res<PixelView>) {
    // 窗口展示相机（层 1）：合成世界画布 + UI 画布。
    commands.spawn((
        Camera2d,
        Camera {
            order: 1,
            ..default()
        },
        ShowCam,
        RenderLayers::layer(1),
        Transform::from_xyz(WORLD_W / 2.0, WORLD_H / 2.0, 0.0),
    ));
    // 两张画布的全屏展示精灵（只在层 1，避免被世界相机递归绘制）。
    for (handle, z) in [(pixel.world.clone(), -10.0), (pixel.ui.clone(), -9.0)] {
        commands.spawn((
            Sprite {
                image: handle,
                custom_size: Some(Vec2::new(WORLD_W, WORLD_H)),
                ..default()
            },
            Transform::from_xyz(WORLD_W / 2.0, WORLD_H / 2.0, z),
            RenderLayers::layer(1),
        ));
    }
}

fn setup_art(mut commands: Commands, mut images: ResMut<Assets<Image>>) {
    commands.insert_resource(art::load_art(&mut images));
}

/// 相机 cover 适配：无论窗口多大/怎么拉伸，世界 960x640 始终铺满全窗
/// （取宽高缩放较大者，超出部分居中裁掉）。
fn fit_camera(q_window: Query<&Window>, mut q_cam: Query<&mut Projection, With<ShowCam>>) {
    let Ok(window) = q_window.single() else {
        return;
    };
    let Ok(mut proj) = q_cam.single_mut() else {
        return;
    };
    let w = window.width().max(1.0);
    let h = window.height().max(1.0);
    let scale = (WORLD_W / w).max(WORLD_H / h);
    if let Projection::Orthographic(ortho) = &mut *proj {
        ortho.scale = scale;
    }
}

fn setup_scene(mut commands: Commands, art: Res<Art>) {
    // 全画幅矿场背景（SVG 光栅化：天空/山脊/草皮/矿口木架/矿层）。
    commands.spawn((
        Sprite {
            image: art.background.clone(),
            custom_size: Some(Vec2::new(WORLD_W, WORLD_H)),
            ..default()
        },
        Transform::from_xyz(WORLD_W / 2.0, WORLD_H / 2.0, -4.0),
    ));
    // 滑轮移到 sync_scene 按摆角旋转（轮辐朝向 = 当前摆动指向）。
}

#[derive(Component)]
struct HudText;
#[derive(Component)]
struct BannerText;
#[derive(Component)]
struct HintText;

/// 内嵌 fusion-pixel 12px 中文像素字体（OFL 协议，字体与许可见
/// `assets/fonts/`）：全平台一致的中文字形 + 与像素化画面浑然一体的观感；
/// 字号取 12 的倍数以保证像素锐利。zstd 压缩内嵌（wasm gzip 总体积显著下降）。
/// 路径相对 crate 根（`include_bytes_zstd!` 的约定，不是源文件所在目录）。
static PIXEL_FONT: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    include_bytes_zstd::include_bytes_zstd!(
        "assets/fonts/fusion-pixel-12px-proportional-zh_hans.ttf",
        19
    )
});

/// 加载好的像素字体句柄（setup_text 产出，setup_menu 消费）。
#[derive(Resource, Clone)]
struct CjkFont(Handle<Font>);

fn setup_text(mut commands: Commands, mut fonts: ResMut<Assets<Font>>) {
    let cjk_font = fonts.add(Font::from_bytes(PIXEL_FONT.clone()));
    commands.insert_resource(CjkFont(cjk_font.clone()));
    commands.spawn((
        HudText,
        Text::new(""),
        TextFont {
            font: cjk_font.clone().into(),
            font_size: FontSize::Px(24.0),
            ..default()
        },
        TextColor(Color::WHITE),
        Node {
            position_type: PositionType::Absolute,
            top: Val::Px(8.0),
            left: Val::Px(10.0),
            ..default()
        },
    ));
    commands.spawn((
        BannerText,
        Text::new(""),
        TextFont {
            font: cjk_font.clone().into(),
            font_size: FontSize::Px(36.0),
            ..default()
        },
        TextColor(Color::srgb(1.0, 0.9, 0.4)),
        Node {
            position_type: PositionType::Absolute,
            top: Val::Px(60.0),
            left: Val::Px(240.0),
            ..default()
        },
    ));
    commands.spawn((
        HintText,
        Text::new(""),
        TextFont {
            font: cjk_font.into(),
            font_size: FontSize::Px(24.0),
            ..default()
        },
        TextColor(Color::srgb(0.75, 0.78, 0.85)),
        Node {
            position_type: PositionType::Absolute,
            bottom: Val::Px(6.0),
            left: Val::Px(10.0),
            ..default()
        },
    ));
}

// ---------- 网络事件 ----------

fn poll_net(mut game: ResMut<Game>, mut menu: ResMut<Menu>) {
    if game.ev_rx.is_none() {
        return;
    }
    for ev in game.drain_events() {
        match ev {
            NetEv::Ready { code, my_idx } => {
                println!("[net] 房间就绪：{code}（我是 P{my_idx}）");
                game.code = code;
                game.my_idx = usize::from(my_idx);
                if !game.is_host {
                    // guest 加入即提交首输入（host 出帧前会等聚合表成员）。
                    bootstrap(&mut game);
                }
                // 大厅流程：显示房间码页；CLI 快捷模式直进对局画面。
                menu.screen = if menu.quick {
                    Screen::Playing
                } else {
                    Screen::Lobby
                };
            }
            NetEv::PeerJoined(idx) => {
                println!("[net] 玩家 P{idx} 加入");
                if game.is_host {
                    bootstrap(&mut game);
                }
            }
            NetEv::Tick { inputs } => {
                // 首帧到达 = 双端对局开始，收起大厅覆盖页。
                menu.screen = Screen::Playing;
                game.pending.push_back(inputs);
            }
            NetEv::PeerLagging(idx) => println!("[net] P{idx} 输入迟滞（垫帧中）"),
            NetEv::Desync { tick, idx } => {
                println!("[net] ⚠ desync：tick {tick} 的 P{idx} 状态哈希不一致");
                game.banner = Some(("检测到状态不同步!".into(), 3.0));
            }
            NetEv::PeerDropped(idx) => {
                game.failed = Some(format!("P{idx} 已掉线，对局终止"));
            }
            NetEv::Closed => game.failed = Some("连接已关闭".into()),
            NetEv::Failed(e) => {
                println!("[net] 失败：{e}");
                // 大厅流程：回主页并展示错误；CLI 模式留在对局画面由 HUD 提示。
                if !menu.quick {
                    menu.screen = Screen::Home;
                    menu.error = Some(e.clone());
                }
                game.failed = Some(e);
            }
        }
    }
}

/// 提交首个输入启动帧流。host 只能在对手进入聚合表后调用
/// （见 net.rs 模块注释），guest 在 Ready 即可。
fn bootstrap(game: &mut Game) {
    if game.bootstrapped {
        return;
    }
    game.bootstrapped = true;
    game.cmd(NetCmd::Submit {
        played: 0,
        input: u8::from(game.local_fire),
    });
}

// ---------- 输入 ----------

fn read_fire(mut game: ResMut<Game>, keys: Res<ButtonInput<KeyCode>>) {
    game.local_fire = keys.pressed(KeyCode::Space) || keys.pressed(KeyCode::Enter);
    game.p2_fire = keys.pressed(KeyCode::Enter);
}

// ---------- 模拟推进 ----------

fn advance(mut game: ResMut<Game>, time: Res<Time>) {
    let mut evs: Vec<SimEv> = Vec::new();
    if game.local {
        // 热座：墙钟 30Hz 固定步长，与联机 tick 速率一致。
        game.acc += time.delta_secs();
        let mut steps = 0;
        while game.acc >= DT && steps < 8 {
            game.acc -= DT;
            steps += 1;
            if game.sim.phase == Phase::Waiting {
                evs.extend(game.sim.start_round());
            }
            let i0 = if game.bot {
                u8::from(bot_wants_fire(&game.sim, 0))
            } else {
                u8::from(game.local_fire)
            };
            let i1 = u8::from(game.p2_fire);
            game.sim.step([i0, i1], &mut evs);
        }
        // 切后台追帧爆冲保护。
        if game.acc > 0.5 {
            game.acc = 0.0;
        }
    } else if game.failed.is_none() {
        // 联机：只按聚合帧推进（帧即权威，帧号与本端 played 计数解耦
        // ——input delay 只影响输入上线时刻，不影响帧内容）。
        let mut steps = 0;
        while steps < 8
            && let Some(frame) = game.pending.pop_front()
        {
            steps += 1;
            if game.sim.phase == Phase::Waiting {
                evs.extend(game.sim.start_round());
            }
            let mut inputs = [0u8; 2];
            for (idx, bytes) in &frame {
                let slot = usize::from(*idx);
                if slot < 2 {
                    inputs[slot] = bytes.first().copied().unwrap_or(0);
                }
            }
            let my = game.my_idx;
            if game.bot {
                inputs[my] = u8::from(bot_wants_fire(&game.sim, my));
            }
            game.sim.step(inputs, &mut evs);
            if game.played.is_multiple_of(HASH_EVERY) {
                let (played, hash) = (game.played, game.sim.hash());
                game.cmd(NetCmd::Report { played, hash });
            }
            game.played += 1;
            // 帧应用完毕提交下一份本地输入（played 计数与 anyemu 的
            // exchange 同构：先提交再自增）。
            let mine = if game.bot {
                u8::from(bot_wants_fire(&game.sim, my))
            } else {
                u8::from(game.local_fire)
            };
            let played = game.played;
            game.cmd(NetCmd::Submit {
                played,
                input: mine,
            });
        }
    }
    drain_evs(&mut game, &evs);
}

fn drain_evs(game: &mut Game, evs: &[SimEv]) {
    for ev in evs {
        match ev {
            SimEv::RoundStart(r) => {
                println!("[game] 第 {r} 局开始");
                game.banner = Some((format!("第 {r} 局!"), 1.5));
            }
            SimEv::Haul {
                player,
                kind,
                value,
            } => {
                println!("[game] P{player} 夹回 {kind:?} +{value}");
            }
            SimEv::Boom { player } => {
                println!("[game] P{player} 夹到 TNT，轰！");
                game.banner = Some(("轰!!".into(), 1.0));
            }
            SimEv::RoundOver { winner, scores } => {
                let msg = match winner {
                    Some(w) => format!("本局结束 · P{w} 领先 ({}/{})", scores[0], scores[1]),
                    None => format!("本局结束 · 平局 ({}/{})", scores[0], scores[1]),
                };
                println!("[game] {msg}");
                game.banner = Some((msg, 2.5));
            }
        }
    }
}

// ---------- 渲染同步 ----------

fn sync_scene(
    mut game: ResMut<Game>,
    mut commands: Commands,
    time: Res<Time>,
    art_handle: Res<Art>,
    menu: Res<Menu>,
) {
    // 大厅/等待页不生成场景实体（遮罩后面藏着一套冻结实体，开局后
    // 会和新实体并存成重影）。
    if menu.screen != Screen::Playing {
        return;
    }
    // 局号变化 → 上一局的矿石实体整批清掉。
    if game.scene_round != game.sim.round {
        game.scene_round = game.sim.round;
        for e in game.item_ents.drain(..).flatten() {
            commands.entity(e).despawn();
        }
        game.item_ents = Vec::new();
    }

    // 分裂借用：模拟态只读，实体句柄可变。
    let Game {
        sim,
        item_ents,
        rope_ents,
        claw_ents,
        carried_ents,
        pulley_ents,
        ..
    } = &mut *game;
    let art = art_handle.into_inner();

    // 矿石：按需生成（SVG 纹理）/ 更新移动袋 / 回收入账时移除。
    if item_ents.len() != sim.items.len() {
        item_ents.resize(sim.items.len(), None);
    }
    for (i, it) in sim.items.iter().enumerate() {
        if it.taken {
            if let Some(e) = item_ents[i].take() {
                commands.entity(e).despawn();
            }
            continue;
        }
        let is_mover = it.kind == ItemKind::Mover;
        match item_ents[i] {
            None => {
                let sprite = Sprite {
                    image: art.item(it.kind),
                    custom_size: Some(Vec2::splat(it.kind.radius() * 2.0)),
                    ..default()
                };
                let e = commands
                    .spawn((sprite, Transform::from_xyz(it.pos.x, it.pos.y, 0.2)))
                    .id();
                item_ents[i] = Some(e);
            }
            Some(e) if is_mover => {
                commands
                    .entity(e)
                    .insert(Transform::from_xyz(it.pos.x, it.pos.y, 0.2));
            }
            Some(_) => {}
        }
    }

    // 双爪：滑轮 + 绳 + 爪体 + 在途矿石。
    for i in 0..2 {
        let claw = &sim.claws[i];
        let pivot = V2::new(PIVOT_X[i], PIVOT_Y);
        let a = claw.angle();
        // 渲染偏移：摆动待发时绳只显示一小段「预备绳」，爪体挂在绳端
        // 随摆左右扫动——否则 len=0 时爪整个藏在滑轮后，看不出当前
        // 指向；发射后绳长按模拟值渲染（> IDLE_ROPE 时无差别）。
        const IDLE_ROPE: f32 = 26.0;
        let rope_len = claw.len.max(IDLE_ROPE);
        let dir = V2::new(a.sin(), -a.cos());
        let tip = V2::new(pivot.x + dir.x * rope_len, pivot.y + dir.y * rope_len);
        let carrying_kind = claw.carrying.map(|idx| sim.items[idx].kind);

        // 滑轮：轮辐随摆角旋转（读出当前收放位置）。
        let pulley_sprite = Sprite {
            image: art.pulley[i].clone(),
            custom_size: Some(Vec2::splat(30.0)),
            color: PLAYER_COLORS[i],
            ..default()
        };
        let pulley_transform =
            Transform::from_xyz(pivot.x, pivot.y, -0.5).with_rotation(Quat::from_rotation_z(a));
        match pulley_ents[i] {
            None => {
                let e = commands.spawn((pulley_sprite, pulley_transform)).id();
                pulley_ents[i] = Some(e);
            }
            Some(e) => {
                commands.entity(e).insert((pulley_sprite, pulley_transform));
            }
        }

        // 绳（细长矩形贴两点中点，旋转对齐）。
        let mid_x = (pivot.x + tip.x) / 2.0;
        let mid_y = (pivot.y + tip.y) / 2.0;
        let rot = f32::atan2(tip.y - pivot.y, tip.x - pivot.x);
        let sprite = Sprite {
            color: Color::srgb(0.85, 0.82, 0.75),
            custom_size: Some(Vec2::new(rope_len, 3.0)),
            ..default()
        };
        let transform =
            Transform::from_xyz(mid_x, mid_y, 0.6).with_rotation(Quat::from_rotation_z(rot));
        match rope_ents[i] {
            None => {
                let e = commands.spawn((sprite, transform)).id();
                rope_ents[i] = Some(e);
            }
            Some(e) => {
                commands.entity(e).insert((sprite, transform));
            }
        }

        // 爪体（SVG 抓钩，指向 +y 与摆角对齐；乘玩家色）。
        let claw_sprite = Sprite {
            image: art.claw[i].clone(),
            custom_size: Some(Vec2::splat(24.0)),
            color: PLAYER_COLORS[i],
            ..default()
        };
        let claw_transform =
            Transform::from_xyz(tip.x, tip.y, 0.8).with_rotation(Quat::from_rotation_z(a));
        match claw_ents[i] {
            None => {
                let e = commands.spawn((claw_sprite, claw_transform)).id();
                claw_ents[i] = Some(e);
            }
            Some(e) => {
                commands.entity(e).insert((claw_sprite, claw_transform));
            }
        }

        // 在途矿石（跟着爪尖回收）。
        match carrying_kind {
            Some(kind) => {
                let px = tip.x + dir.x * 12.0;
                let py = tip.y + dir.y * 12.0;
                let size = (kind.radius() - 3.0).max(6.0) * 2.0;
                let sprite = Sprite {
                    image: art.item(kind),
                    custom_size: Some(Vec2::splat(size)),
                    ..default()
                };
                let transform = Transform::from_xyz(px, py, 0.7);
                match carried_ents[i] {
                    None => {
                        let e = commands.spawn((sprite, transform)).id();
                        carried_ents[i] = Some(e);
                    }
                    Some(e) => {
                        commands.entity(e).insert((sprite, transform));
                    }
                }
            }
            None => {
                if let Some(e) = carried_ents[i].take() {
                    commands.entity(e).despawn();
                }
            }
        }
    }

    // 横幅倒计时。
    if let Some((_, left)) = &mut game.banner {
        *left -= time.delta_secs();
        if *left <= 0.0 {
            game.banner = None;
        }
    }
}

// ---------- HUD ----------

fn update_hud(
    game: Res<Game>,
    menu: Res<Menu>,
    mut hud: Query<&'static mut Text, With<HudText>>,
    mut hint: Query<&'static mut Text, (With<HintText>, Without<HudText>)>,
) {
    // 大厅覆盖页下 HUD 不参与表达（防「连接中」等文案误导）。
    if menu.screen != Screen::Playing {
        if let Ok(mut text) = hud.single_mut() {
            **text = String::new();
        }
        if let Ok(mut hint) = hint.single_mut() {
            **hint = String::new();
        }
        return;
    }
    let Ok(mut text) = hud.single_mut() else {
        return;
    };
    let Ok(mut hint) = hint.single_mut() else {
        return;
    };

    // 底部操作提示。
    **hint = if game.local {
        "热座：P1=空格  P2=回车".into()
    } else {
        "联机：空格 / 回车 = 发射".into()
    };

    if let Some(err) = &game.failed {
        **text = format!("连接失败：{err}");
        return;
    }
    if !game.local && game.code.is_empty() {
        **text = "连接中...".into();
        return;
    }
    let head = if game.local {
        "本地双人".to_string()
    } else {
        format!(
            "房间 {} · 你是 P{}{}",
            game.code,
            game.my_idx,
            if game.is_host { "（房主）" } else { "" }
        )
    };
    let s = &game.sim;
    let scores = format!("P0 {}:{} P1", s.scores[0], s.scores[1]);
    let status = if !game.local && !game.bootstrapped {
        if game.is_host {
            "等待对手加入...".to_string()
        } else {
            "已加入，等待房主开局...".to_string()
        }
    } else {
        match s.phase {
            Phase::Waiting => "等待开局...".into(),
            Phase::Playing => {
                let left = ROUND_TICKS.saturating_sub(s.round_tick) / u64::from(TICK_HZ);
                format!("第 {} 局 · 剩余 {left}s", s.round)
            }
            Phase::RoundEnd { winner } => match winner {
                Some(w) => format!("本局 P{w} 胜！"),
                None => "本局平局".into(),
            },
        }
    };
    **text = format!("{head}\n{scores}\n{status}");
}

fn fade_banner(game: Res<Game>, mut q: Query<&'static mut Text, With<BannerText>>) {
    let Ok(mut text) = q.single_mut() else {
        return;
    };
    **text = game
        .banner
        .as_ref()
        .map(|(m, _)| m.clone())
        .unwrap_or_default();
}

/// 窗口关闭时礼貌停房（否则对端要等 QUIC 空闲超时才看到掉线）。
fn on_app_exit(mut er: MessageReader<AppExit>, game: ResMut<Game>) {
    if er.read().next().is_some() {
        game.cmd(NetCmd::Stop);
    }
}
