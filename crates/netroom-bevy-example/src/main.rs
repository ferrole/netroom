//! netroom 多人小游戏示例：金币争夺战（Bevy）。
//!
//! 玩法：WASD / 方向键移动自己的方块，碰到金币得分；一局 10 枚金币，
//! 抢完自动开下一局。支持任意人数（host + N 个 guest）。
//!
//! 联机模型（演示 netroom 星型拓扑的三种数据路径）：
//! - 位置同步：各自 20Hz **广播** POS（host 中继给其他 guest）
//! - 抢金币：guest **定向**发 CLAIM 给 host（target=0）
//! - 判定：host 权威，先到先得，**广播** AWARD / RESET
//!
//! 运行：
//! ```text
//! cargo run -p netroom-server -- 38198
//! cargo run -p netroom-bevy-example -- host
//! cargo run -p netroom-bevy-example -- join <房间码>   # 每个玩家一个
//! ```

use bevy::{prelude::*, window::WindowResolution};
use tokio::sync::mpsc;

use netroom_core::{GuestEvent, HostEvent, RoomGuest, RoomHost, channel};

const APP_ID: &str = "coin-rush";
const VERSION: &str = "0.1";
const COIN_COUNT: usize = 10;
const WORLD: f32 = 420.0; // 半边长
const SPEED: f32 = 320.0;
const PLAYER_R: f32 = 16.0;
const COIN_R: f32 = 12.0;
const PICKUP_DIST: f32 = PLAYER_R + COIN_R;

const PALETTE: [Color; 8] = [
    Color::srgb(0.30, 0.60, 1.00),
    Color::srgb(1.00, 0.35, 0.35),
    Color::srgb(0.35, 0.90, 0.45),
    Color::srgb(1.00, 0.80, 0.30),
    Color::srgb(0.80, 0.45, 1.00),
    Color::srgb(0.35, 0.90, 0.90),
    Color::srgb(1.00, 0.60, 0.20),
    Color::srgb(0.95, 0.95, 0.95),
];

fn player_color(idx: u16) -> Color {
    PALETTE[idx as usize % PALETTE.len()]
}

// ---------- 线协议（DATA 帧承载，1 字节 kind + payload） ----------

#[derive(Debug, Clone, Copy, PartialEq)]
enum MsgKind {
    Pos = 1,   // 广播：[f32 x][f32 y]
    Claim = 2, // guest → host：[u16 coin]
    Award = 3, // host → 全体：[u16 coin][u16 player]
    Reset = 5, // host → 全体：[u32 seed]
}

fn msg_pos(p: Vec2) -> Vec<u8> {
    let mut b = vec![MsgKind::Pos as u8];
    b.extend_from_slice(&p.x.to_le_bytes());
    b.extend_from_slice(&p.y.to_le_bytes());
    b
}

fn msg_claim(coin: u16) -> Vec<u8> {
    let mut b = vec![MsgKind::Claim as u8];
    b.extend_from_slice(&coin.to_le_bytes());
    b
}

fn msg_award(coin: u16, player: u16) -> Vec<u8> {
    let mut b = vec![MsgKind::Award as u8];
    b.extend_from_slice(&coin.to_le_bytes());
    b.extend_from_slice(&player.to_le_bytes());
    b
}

fn msg_reset(seed: u32) -> Vec<u8> {
    let mut b = vec![MsgKind::Reset as u8];
    b.extend_from_slice(&seed.to_le_bytes());
    b
}

// ---------- 网络线程（同前一版示例：runtime + 双向通道） ----------

#[derive(Debug)]
enum Mode {
    Host,
    Join(String),
}

#[derive(Debug)]
enum NetCmd {
    Broadcast(Vec<u8>),
    SendTo { target: u16, payload: Vec<u8> },
}

#[derive(Debug)]
enum NetEv {
    Ready { code: String, my_idx: u16 },
    PeerJoined(u16),
    Data { from: u16, payload: Vec<u8> },
    Closed,
    Failed(String),
}

fn spawn_net(server: String, mode: Mode) -> (mpsc::Sender<NetCmd>, mpsc::Receiver<NetEv>) {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<NetCmd>(256);
    let (ev_tx, ev_rx) = mpsc::channel::<NetEv>(256);
    std::thread::Builder::new()
        .name("netroom-net".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ev_tx.blocking_send(NetEv::Failed(format!("tokio: {e}")));
                    return;
                }
            };
            rt.block_on(async move {
                let run = async {
                    match mode {
                        Mode::Host => {
                            let (mut host, code) = RoomHost::host_via_server(
                                &server,
                                None,
                                APP_ID,
                                VERSION,
                                None,
                                0,
                                false,
                                None,
                                netroom_core::RoomCaps::default(),
                                || {},
                            )
                            .await?;
                            let _ = ev_tx.send(NetEv::Ready { code, my_idx: 0 }).await;
                            loop {
                                tokio::select! {
                                    cmd = cmd_rx.recv() => match cmd {
                                        Some(NetCmd::Broadcast(b)) => {
                                            host.broadcast(channel::RELIABLE, b).await?;
                                        }
                                        Some(NetCmd::SendTo { target, payload }) => {
                                            host.send(target, channel::RELIABLE, payload).await?;
                                        }
                                        None => {
                                            host.close().await;
                                            break;
                                        }
                                    },
                                    ev = host.recv() => match ev {
                                        Some(HostEvent::GuestJoined { idx, .. }) => {
                                            let _ = ev_tx.send(NetEv::PeerJoined(idx)).await;
                                        }
                                        Some(HostEvent::Data { from, payload, .. }) => {
                                            let _ = ev_tx.send(NetEv::Data { from, payload }).await;
                                        }
                                        Some(HostEvent::GuestLeft { .. }) => {}
                                        None => break,
                                    },
                                }
                            }
                        }
                        Mode::Join(code) => {
                            let mut guest = RoomGuest::join_via_server(
                                &server, None, &code, APP_ID, VERSION, None, None,
                            )
                            .await?;
                            let my_idx = guest.idx();
                            let _ = ev_tx.send(NetEv::Ready { code, my_idx }).await;
                            loop {
                                tokio::select! {
                                    cmd = cmd_rx.recv() => match cmd {
                                        Some(NetCmd::Broadcast(b)) => {
                                            guest.broadcast(channel::RELIABLE, b).await?;
                                        }
                                        Some(NetCmd::SendTo { target, payload }) => {
                                            guest.send(target, channel::RELIABLE, payload).await?;
                                        }
                                        None => {
                                            guest.leave().await;
                                            break;
                                        }
                                    },
                                    ev = guest.recv() => match ev {
                                        Some(GuestEvent::PeerJoined(info)) => {
                                            let _ = ev_tx.send(NetEv::PeerJoined(info.idx)).await;
                                        }
                                        Some(GuestEvent::Data { from, payload, .. }) => {
                                            let _ = ev_tx.send(NetEv::Data { from, payload }).await;
                                        }
                                        Some(GuestEvent::PeerLeft { .. }) => {}
                                        Some(GuestEvent::Closed) | None => {
                                            let _ = ev_tx.send(NetEv::Closed).await;
                                            break;
                                        }
                                    },
                                }
                            }
                        }
                    }
                    Ok::<(), netroom_core::Error>(())
                };
                if let Err(e) = run.await {
                    let _ = ev_tx.send(NetEv::Failed(format!("{e}"))).await;
                }
            });
        })
        .expect("spawn net thread");
    (cmd_tx, ev_rx)
}

// ---------- Bevy 世界 ----------

/// 一名玩家的表现层状态（含本端）。
struct PlayerView {
    /// 权威位置（远端来自 POS 帧；本端来自输入）。
    target: Vec2,
    /// 渲染位置（向 target 插值）。
    shown: Vec2,
    entity: Option<Entity>,
}

#[derive(PartialEq)]
enum Phase {
    /// 房间已建/已加入；host 等 guest，guest 等 RESET 帧开局。
    Lobby,
    Playing,
    /// 一局结束，host 2s 后开新局。
    RoundEnd,
}

#[derive(Resource)]
struct Game {
    cmd_tx: mpsc::Sender<NetCmd>,
    ev_rx: mpsc::Receiver<NetEv>,
    is_host: bool,
    my_idx: Option<u16>,
    /// 自动驾驶：朝最近未抢金币移动（演示观战 / 自动化验证用）。
    bot: bool,
    connected: bool,
    failed: Option<String>,
    players: std::collections::BTreeMap<u16, PlayerView>,
    coins: Vec<(Vec2, bool)>, // 位置 + 是否已被抢
    coin_entities: Vec<Option<Entity>>,
    scores: std::collections::BTreeMap<u16, u32>,
    seed: u32,
    /// bot 随机源（纳秒熵）。
    rng: u64,
    bot_rethink_in: f32,
    bot_coin: Option<usize>,
    phase: Phase,
    round_end_in: f32,
    banner: Option<(String, f32)>, // 文本 + 剩余秒数
}

fn rand01(state: &mut u64) -> f32 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    ((*state >> 33) % 10_000) as f32 / 10_000.0
}

fn lcg(state: &mut u64) -> u32 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    ((*state) >> 33) as u32
}

fn gen_coins(seed: u32) -> Vec<(Vec2, bool)> {
    let mut s = (seed as u64).wrapping_add(0x9E37_79B9);
    (0..COIN_COUNT)
        .map(|_| {
            let x = (lcg(&mut s) % (2 * WORLD as u32)) as f32 - WORLD;
            let y = (lcg(&mut s) % (2 * WORLD as u32)) as f32 - WORLD;
            (Vec2::new(x, y), false)
        })
        .collect()
}

fn spawn_pos(idx: u16) -> Vec2 {
    let a = idx as f32 * std::f32::consts::TAU / 8.0;
    Vec2::new(a.cos() * 350.0, a.sin() * 350.0)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = match args.next().as_deref() {
        Some("host") => Mode::Host,
        Some("join") => Mode::Join(args.next().expect("用法: join <房间码>").to_uppercase()),
        _ => {
            eprintln!("用法: netroom-bevy-example host | join <房间码> [信令地址]");
            std::process::exit(2);
        }
    };
    let server = args
        .next()
        .unwrap_or_else(|| "http://127.0.0.1:38198".into());
    let is_host = matches!(mode, Mode::Host);
    let bot = args.next().as_deref() == Some("bot");

    println!("[coin-rush] 信令服务器 {server}");
    let (cmd_tx, ev_rx) = spawn_net(server, mode);

    App::new()
        .add_plugins(DefaultPlugins.set(WindowPlugin {
            primary_window: Some(Window {
                title: "netroom coin rush".into(),
                resolution: WindowResolution::new(900, 700),
                ..default()
            }),
            ..default()
        }))
        .insert_resource(ClearColor(Color::srgb(0.08, 0.09, 0.12)))
        .insert_resource(Game {
            cmd_tx,
            ev_rx,
            is_host,
            my_idx: None,
            bot,
            connected: false,
            failed: None,
            players: Default::default(),
            coins: Vec::new(),
            coin_entities: Vec::new(),
            scores: Default::default(),
            seed: 1,
            rng: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64 ^ (d.as_secs() << 20))
                .unwrap_or(42),
            bot_rethink_in: 0.0,
            bot_coin: None,
            phase: Phase::Lobby,
            round_end_in: 0.0,
            banner: None,
        })
        .add_systems(Startup, (setup_camera, setup_text))
        .add_systems(
            Update,
            (
                poll_net,
                move_local,
                send_pos,
                local_pickup,
                host_round_flow,
                apply_view,
                update_hud,
                fade_banner,
            ),
        )
        .run();
}

fn setup_camera(mut commands: Commands) {
    commands.spawn(Camera2d);
}

#[derive(Component)]
struct ScoreText;
#[derive(Component)]
struct BannerText;

fn setup_text(mut commands: Commands) {
    commands.spawn((
        ScoreText,
        Text::new("connecting..."),
        TextFont {
            font_size: FontSize::Px(26.0),
            ..default()
        },
        TextColor(Color::WHITE),
        Node {
            position_type: PositionType::Absolute,
            top: Val::Px(10.0),
            left: Val::Px(10.0),
            ..default()
        },
    ));
    commands.spawn((
        BannerText,
        Text::new(""),
        TextFont {
            font_size: FontSize::Px(40.0),
            ..default()
        },
        TextColor(Color::srgb(1.0, 0.9, 0.4)),
        Node {
            position_type: PositionType::Absolute,
            top: Val::Px(40.0),
            left: Val::Px(300.0),
            ..default()
        },
    ));
}

/// host 在 guest 加入时定向发 RESET 让对方拿到当前金币布局。
fn ensure_player(game: &mut Game, idx: u16) {
    let view = game.players.entry(idx).or_insert(PlayerView {
        target: spawn_pos(idx),
        shown: spawn_pos(idx),
        entity: None,
    });
    game.scores.entry(idx).or_insert(0);
    let _ = view;
}

/// 开新局前清掉本局金币实体（只丢句柄会导致旧金币留在屏幕上）。
fn despawn_coins(game: &mut Game, commands: &mut Commands) {
    for e in game.coin_entities.iter_mut() {
        if let Some(e) = e.take() {
            commands.entity(e).despawn();
        }
    }
    game.coin_entities.clear();
}

fn poll_net(mut game: ResMut<Game>, mut commands: Commands) {
    while let Ok(ev) = game.ev_rx.try_recv() {
        match ev {
            NetEv::Ready { code, my_idx } => {
                println!("[net] 房间就绪：{code}（我是玩家 {my_idx}）");
                game.connected = true;
                game.my_idx = Some(my_idx);
                ensure_player(&mut game, my_idx);
                if game.is_host {
                    // host 本地先开一局。
                    game.seed = 1234;
                    game.coins = gen_coins(game.seed);
                    game.phase = Phase::Playing;
                    println!("[net] 房间码 {code}——发给对方加入");
                }
            }
            NetEv::PeerJoined(idx) => {
                println!("[net] 玩家 {idx} 加入");
                ensure_player(&mut game, idx);
                if game.is_host {
                    let _ = game.cmd_tx.try_send(NetCmd::SendTo {
                        target: idx,
                        payload: msg_reset(game.seed),
                    });
                }
            }
            NetEv::Data { from, payload } => handle_data(&mut game, from, &payload, &mut commands),
            NetEv::Closed => game.failed = Some("连接已关闭".into()),
            NetEv::Failed(e) => game.failed = Some(e),
        }
    }
}

fn handle_data(game: &mut Game, from: u16, payload: &[u8], commands: &mut Commands) {
    if payload.is_empty() {
        return;
    }
    match payload[0] {
        k if k == MsgKind::Pos as u8 && payload.len() == 9 => {
            let p = Vec2::new(
                f32::from_le_bytes(payload[1..5].try_into().unwrap()),
                f32::from_le_bytes(payload[5..9].try_into().unwrap()),
            );
            ensure_player(game, from);
            if let Some(v) = game.players.get_mut(&from) {
                v.target = p;
            }
        }
        k if k == MsgKind::Claim as u8 && payload.len() == 3 => {
            // 只有 host 处理 CLAIM：先到先得。
            if game.is_host && game.phase == Phase::Playing {
                let coin = u16::from_le_bytes(payload[1..3].try_into().unwrap()) as usize;
                award(game, coin, from, commands);
            }
        }
        k if k == MsgKind::Award as u8 && payload.len() == 5 => {
            let coin = u16::from_le_bytes(payload[1..3].try_into().unwrap()) as usize;
            let player = u16::from_le_bytes(payload[3..5].try_into().unwrap());
            apply_award(game, coin, player, commands);
        }
        k if k == MsgKind::Reset as u8 && payload.len() == 5 => {
            let seed = u32::from_le_bytes(payload[1..5].try_into().unwrap());
            if !game.is_host {
                game.seed = seed;
                despawn_coins(game, commands);
                game.coins = gen_coins(seed);
                game.phase = Phase::Playing;
                game.banner = None;
            }
        }
        _ => {}
    }
}

/// host 权威判定：金币未被抢则广播 AWARD 并本地生效。
fn award(game: &mut Game, coin: usize, player: u16, commands: &mut Commands) {
    if coin >= game.coins.len() || game.coins[coin].1 {
        return;
    }
    let _ = game
        .cmd_tx
        .try_send(NetCmd::Broadcast(msg_award(coin as u16, player)));
    apply_award(game, coin, player, commands);
}

fn apply_award(game: &mut Game, coin: usize, player: u16, commands: &mut Commands) {
    if coin >= game.coins.len() || game.coins[coin].1 {
        return;
    }
    game.coins[coin].1 = true;
    *game.scores.entry(player).or_insert(0) += 1;
    if let Some(e) = game.coin_entities.get(coin).copied().flatten() {
        commands.entity(e).despawn();
    }
    println!("[game] 玩家 {player} 抢到金币 #{coin}");
    if game.coins.iter().all(|(_, claimed)| *claimed) {
        let winner = game
            .scores
            .iter()
            .max_by_key(|(_, s)| **s)
            .map(|(i, _)| *i)
            .unwrap_or(player);
        game.phase = Phase::RoundEnd;
        game.round_end_in = 2.0;
        game.banner = Some((format!("Round over - P{winner} wins!"), 2.0));
    }
}

fn move_local(mut game: ResMut<Game>, keys: Res<ButtonInput<KeyCode>>, time: Res<Time>) {
    let Some(my) = game.my_idx else { return };
    if game.phase != Phase::Playing {
        return;
    }
    let mut dir = Vec2::ZERO;
    if game.bot {
        // 自动驾驶：定期在最近 3 枚金币里随机换目标，方向带正弦摆动。
        let t = time.elapsed().as_secs_f32();
        game.bot_rethink_in -= time.delta_secs();
        if game.bot_rethink_in <= 0.0 {
            game.bot_rethink_in = 0.8 + rand01(&mut game.rng) * 1.2;
            let my_pos = game.players.get(&my).map(|v| v.target).unwrap_or_default();
            let mut ranked: Vec<(usize, f32)> = game
                .coins
                .iter()
                .enumerate()
                .filter(|(_, (_, claimed))| !*claimed)
                .map(|(i, (p, _))| (i, my_pos.distance_squared(*p)))
                .collect::<Vec<(usize, f32)>>();
            ranked.sort_by(|a, b| a.1.total_cmp(&b.1));
            let pick = ((rand01(&mut game.rng) * 3.0) as usize).min(ranked.len().saturating_sub(1));
            game.bot_coin = ranked.get(pick).map(|(i, _)| *i);
        }
        if let Some(ci) = game.bot_coin {
            if game.coins.get(ci).map(|(_, c)| *c).unwrap_or(true) {
                game.bot_coin = None; // 目标被抢，下轮重选
            } else if let (Some(view), Some((pos, _))) = (game.players.get(&my), game.coins.get(ci))
            {
                let d = *pos - view.target;
                let wobble = (t * 3.0 + my as f32).sin() * 0.35;
                let (sin, cos) = wobble.sin_cos();
                dir = Vec2::new(d.x * cos - d.y * sin, d.x * sin + d.y * cos);
            }
        }
    }
    for (kc, d) in [
        (KeyCode::KeyW, Vec2::Y),
        (KeyCode::KeyS, Vec2::NEG_Y),
        (KeyCode::KeyA, Vec2::NEG_X),
        (KeyCode::KeyD, Vec2::X),
        (KeyCode::ArrowUp, Vec2::Y),
        (KeyCode::ArrowDown, Vec2::NEG_Y),
        (KeyCode::ArrowLeft, Vec2::NEG_X),
        (KeyCode::ArrowRight, Vec2::X),
    ] {
        if keys.pressed(kc) {
            dir += d;
        }
    }
    if dir != Vec2::ZERO {
        let view = game.players.entry(my).or_insert_with(|| PlayerView {
            target: spawn_pos(my),
            shown: spawn_pos(my),
            entity: None,
        });
        view.target = (view.target + dir.normalize() * SPEED * time.delta_secs())
            .clamp(Vec2::splat(-WORLD), Vec2::splat(WORLD));
    }
}

/// 本端碰金币：guest 发 CLAIM 给 host（定向），host 直接判定。
fn local_pickup(mut game: ResMut<Game>, mut commands: Commands) {
    let Some(my) = game.my_idx else { return };
    if game.phase != Phase::Playing || !game.connected {
        return;
    }
    let Some(my_view) = game.players.get(&my) else {
        return;
    };
    let my_pos = my_view.target;
    if let Some(coin) = game
        .coins
        .iter()
        .position(|(p, claimed)| !*claimed && my_pos.distance(*p) < PICKUP_DIST)
    {
        if game.is_host {
            award(&mut game, coin, my, &mut commands);
        } else {
            let _ = game.cmd_tx.try_send(NetCmd::SendTo {
                target: 0,
                payload: msg_claim(coin as u16),
            });
        }
    }
}

/// host：一局结束后 2s 广播 RESET 开新局。
fn host_round_flow(mut game: ResMut<Game>, time: Res<Time>) {
    if game.is_host && game.phase == Phase::RoundEnd {
        game.round_end_in -= time.delta_secs();
        if game.round_end_in <= 0.0 {
            game.seed = game.seed.wrapping_add(777) | 1;
            let _ = game
                .cmd_tx
                .try_send(NetCmd::Broadcast(msg_reset(game.seed)));
            game.coins = gen_coins(game.seed);
            game.coin_entities.clear();
            game.phase = Phase::Playing;
            game.banner = None;
        }
    }
}

/// 20Hz 广播本端位置。
fn send_pos(game: ResMut<Game>, time: Res<Time>, mut acc: Local<f32>) {
    let Some(my) = game.my_idx else { return };
    if !game.connected || game.phase != Phase::Playing {
        return;
    }
    *acc += time.delta_secs();
    if *acc >= 1.0 / 20.0 {
        *acc = 0.0;
        let pos = game.players.get(&my).map(|v| v.target).unwrap_or_default();
        let _ = game.cmd_tx.try_send(NetCmd::Broadcast(msg_pos(pos)));
    }
}

/// 渲染插值：确保实体存在并贴向权威位置。
fn apply_view(mut game: ResMut<Game>, mut commands: Commands, time: Res<Time>) {
    let dt = time.delta_secs();
    for (idx, view) in game.players.iter_mut() {
        view.shown = view.shown.lerp(view.target, (10.0 * dt).min(1.0));
        if view.entity.is_none() {
            let e = commands
                .spawn((
                    Sprite {
                        color: player_color(*idx),
                        custom_size: Some(Vec2::splat(PLAYER_R * 2.0)),
                        ..default()
                    },
                    Transform::from_translation(view.shown.extend(0.0)),
                ))
                .id();
            view.entity = Some(e);
        } else if let Some(e) = view.entity {
            commands
                .entity(e)
                .insert(Transform::from_translation(view.shown.extend(0.0)));
        }
    }
    // 金币实体按需生成（guest 在 RESET 后首次渲染时生成）。
    if game.coin_entities.len() != game.coins.len() {
        game.coin_entities = vec![None; game.coins.len()];
    }
    let to_spawn: Vec<(usize, Vec2)> = game
        .coins
        .iter()
        .enumerate()
        .filter(|(i, (_, claimed))| !*claimed && game.coin_entities[*i].is_none())
        .map(|(i, (pos, _))| (i, *pos))
        .collect();
    for (i, pos) in to_spawn {
        let e = commands
            .spawn((
                Sprite {
                    color: Color::srgb(1.0, 0.85, 0.2),
                    custom_size: Some(Vec2::splat(COIN_R * 2.0)),
                    ..default()
                },
                Transform::from_translation(pos.extend(0.0)),
            ))
            .id();
        game.coin_entities[i] = Some(e);
    }
}

fn update_hud(game: Res<Game>, mut scores: Query<&'static mut Text, With<ScoreText>>) {
    let Ok(mut text) = scores.single_mut() else {
        return;
    };
    if let Some(err) = &game.failed {
        **text = format!("连接失败：{err}");
        return;
    }
    if !game.connected {
        **text = "connecting...".into();
        return;
    }
    let my = game
        .my_idx
        .map(|i| format!("you = P{i}"))
        .unwrap_or_default();
    let table: String = game
        .scores
        .iter()
        .map(|(i, s)| format!("P{i}: {s}  "))
        .collect();
    let phase = match game.phase {
        Phase::Playing => format!(
            "coins left {}",
            game.coins.iter().filter(|(_, c)| !*c).count()
        ),
        Phase::RoundEnd => "round over...".into(),
        Phase::Lobby => "waiting for players...".into(),
    };
    **text = format!("{my}\n{table}\n{phase}");
}

fn fade_banner(
    mut game: ResMut<Game>,
    time: Res<Time>,
    mut banner: Query<&'static mut Text, With<BannerText>>,
) {
    if let Some((_msg, left)) = &mut game.banner {
        *left -= time.delta_secs();
        if *left <= 0.0 {
            game.banner = None;
        }
    }
    if let Ok(mut text) = banner.single_mut() {
        **text = game
            .banner
            .as_ref()
            .map(|(m, _)| m.clone())
            .unwrap_or_default();
    }
}
