//! 局域网/本机联机路径探针（生产同款路径：N0 preset iroh endpoint +
//! 本机信令服务器），用于排查「局域网联机延迟 100ms+」：
//!
//! 1. 进程内起信令服务器（随机端口）
//! 2. host/guest 各绑一个**生产同款 N0 preset** endpoint（n0 discovery +
//!    relay，与 `RoomHost::host_via_server` / `RoomGuest::join_via_server`
//!    的生产路径完全一致）
//! 3. 建房 → 加入 → lockstep 会话
//! 4. 每 2s 打印双端 iroh 连接路径（`*` = 选中路径，Direct/Relay + RTT）
//!    与 guest→host 的应用层 RTT（AppData ping/pong）
//!
//! 预期：若延迟来自公共 relay 中转，会看到 `*Relay relay:https://…`
//! 且 RTT 与浮窗显示的 100ms+ 同量级；直连正常时应为 `*Direct ip:…`
//! 且 RTT 亚毫秒级。
//!
//! 运行：`cargo run -p netroom-core --example localhost-path-probe`

use std::time::Duration;

use netroom_core::{
    LockstepConfig, LockstepEvent, LockstepSession, RoomGuest, RoomHost, SignalClient, frame::ALPN,
};
use netroom_server::{Config as ServerConfig, Rooms, build_app};

const APP_ID: &str = "path-probe";
const ROM_ID: &str = "probe";

fn lockstep_cfg() -> LockstepConfig {
    LockstepConfig {
        tick_hz: 60,
        input_delay: 2,
        max_input_bytes: 2,
        lag_tolerance: 30,
        hash_every: 0, // 探针不模拟，关掉 desync 检测
        // M5 新字段走默认值：纯 lockstep、无中途加入、无自适应。
        ..LockstepConfig::default()
    }
}

fn unix_micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

#[tokio::main]
async fn main() {
    // 进程内信令服务器。
    let rooms = Rooms::new(ServerConfig::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            build_app(rooms).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let url = format!("http://{addr}");
    eprintln!("[probe] 信令服务器: {url}");

    // host：生产同款 N0 preset（n0 discovery + relay）+ netroom ALPN。
    let host_ep = netroom_core_host_endpoint().await;
    let published = host_ep.addr();
    eprintln!("[probe] host 发布地址: {published:?}");

    let (host, code) = RoomHost::host_via_server_on(
        host_ep,
        &SignalClient::new(&url, None).unwrap(),
        APP_ID,
        ROM_ID,
        None,
        2,
        false,
        None,
        netroom_core::RoomCaps::default(),
        || {},
    )
    .await
    .unwrap();
    eprintln!("[probe] 房间码: {code}");

    // guest：生产同款 N0 preset。
    let guest_ep = netroom_core_guest_endpoint().await;
    let guest = RoomGuest::join_via_server_on(
        guest_ep,
        &SignalClient::new(&url, None).unwrap(),
        &code,
        APP_ID,
        ROM_ID,
        None,
        None,
    )
    .await
    .unwrap();
    eprintln!("[probe] guest 已加入（idx={}）", guest.idx());

    let mut session_host = LockstepSession::new_host(host, lockstep_cfg());
    let mut session_guest = LockstepSession::new_guest(guest, lockstep_cfg());

    // host 泵：回显 guest 的 AppData（ping → pong）。
    let host_task = tokio::spawn(async move {
        loop {
            match session_host.recv().await {
                None => return,
                Some(LockstepEvent::AppData { from, payload }) => {
                    let _ = session_host.send_app_data(from, payload).await;
                }
                Some(_) => {}
            }
        }
    });

    // guest：每 2s 打印连接路径 + 发一个 AppData ping 测应用层 RTT。
    // （guest 与 host 是同一条 QUIC 连接的两端，guest 视角的路径即整条
    // 连接的路径；host 视角在 host_task 里阻塞，不重复打印。）
    for round in 0..10u32 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let nonce = unix_micros();
        let mut ping = vec![3u8]; // PING_OP
        ping.extend_from_slice(&nonce.to_le_bytes());
        session_guest.send_app_data(0, ping).await.unwrap();
        // 等 pong（最多 1s）。
        let mut app_rtt = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(100), session_guest.recv()).await {
                Err(_) => {}
                Ok(None) => {
                    eprintln!("[probe] 会话已关闭");
                    return;
                }
                Ok(Some(LockstepEvent::AppData { payload, .. })) if payload.len() == 9 => {
                    let echo = u64::from_le_bytes(payload[1..9].try_into().unwrap());
                    app_rtt = Some((unix_micros().saturating_sub(echo)) as f64 / 1000.0);
                    break;
                }
                Ok(Some(_)) => {}
            }
        }
        match app_rtt {
            Some(rtt) => eprintln!(
                "[probe] round {round}: 路径 [{}] | 应用层 RTT {:.1}ms",
                session_guest.path_info().unwrap_or_default(),
                rtt
            ),
            None => eprintln!(
                "[probe] round {round}: 路径 [{}] | 应用层 RTT 超时",
                session_guest.path_info().unwrap_or_default()
            ),
        }
    }

    host_task.abort();
}

/// 生产同款 host endpoint（N0 preset + netroom ALPN），与
/// `netroom_core::host::bind_prod_endpoint` 一致（该函数 pub(crate)）。
async fn netroom_core_host_endpoint() -> iroh::Endpoint {
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::N0)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .expect("host endpoint bind");
    endpoint.online().await;
    endpoint
}

/// 生产同款 guest endpoint（N0 preset），与
/// `netroom_core::guest::bind_prod_endpoint` 一致。
async fn netroom_core_guest_endpoint() -> iroh::Endpoint {
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::N0)
        .bind()
        .await
        .expect("guest endpoint bind");
    endpoint.online().await;
    endpoint
}
