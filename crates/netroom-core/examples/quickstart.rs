//! 最小示例：建房 → 加入 → 收发数据。单进程跑完，断网也能运行。
//!
//! 信令服务器在进程内起一个（`netroom-server` 是本 crate 的 dev 依赖），
//! host / guest 各用一个本地 endpoint（[`local_endpoint`]，Minimal preset，
//! 不做公网发现）——所以这里没演示的只有 iroh 的打洞与 relay。
//!
//! ```text
//! cargo run -p netroom-core --example quickstart
//! ```
//!
//! 加 `--production` 则两端都走生产入口（[`RoomHost::host_via_server`] /
//! [`RoomGuest::join_via_server`]，N0 preset：n0 discovery + relay），需要
//! 能访问 iroh 的公共基础设施：
//!
//! ```text
//! cargo run -p netroom-core --example quickstart -- --production
//! ```

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use netroom_core::{
    Error, GuestEvent, HostEvent, RoomCaps, RoomGuest, RoomHost, SignalClient, channel,
    local_endpoint,
};
use netroom_server::{Config, build_app};

const APP_ID: &str = "my-game";
const VERSION: &str = "1.0";
const TIMEOUT: Duration = Duration::from_secs(30);

/// 进程内起信令服务器（随机端口），返回它的地址。
async fn spawn_signal_server() -> String {
    let rooms = netroom_server::Rooms::new(Config::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            build_app(rooms).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{addr}")
}

/// 等下一个事件；超时或房间关闭返回 None（示例不至于挂死）。
async fn next<T>(event: impl Future<Output = Option<T>>) -> Option<T> {
    tokio::time::timeout(TIMEOUT, event).await.ok().flatten()
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let production = std::env::args().skip(1).any(|a| a == "--production");
    let server = spawn_signal_server().await;

    // host：建房，拿到 5 位房间码（经任何渠道告诉对方）。
    // 末尾的闭包在信令心跳失败（房间已过期）时被调用。
    let (mut host, code) = if production {
        RoomHost::host_via_server(
            &server,
            None,
            APP_ID,
            VERSION,
            None,
            0,
            false,
            None,
            RoomCaps::default(),
            || {},
        )
        .await?
    } else {
        let signal = SignalClient::new(&server, None)?;
        RoomHost::host_via_server_on(
            local_endpoint().await?,
            &signal,
            APP_ID,
            VERSION,
            None,
            0,
            false,
            None,
            RoomCaps::default(),
            || {},
        )
        .await?
    };
    println!("[host] 房间码：{code}");

    // guest：凭房间码加入，直连 host（iroh / QUIC）。
    let mut guest = if production {
        RoomGuest::join_via_server(&server, None, &code, APP_ID, VERSION, None, None).await?
    } else {
        let signal = SignalClient::new(&server, None)?;
        RoomGuest::join_via_server_on(
            local_endpoint().await?,
            &signal,
            &code,
            APP_ID,
            VERSION,
            None,
            None,
        )
        .await?
    };
    let guest_idx = guest.idx();
    println!("[guest] 已加入，我的 idx = {guest_idx}");

    match next(host.recv()).await {
        Some(HostEvent::GuestJoined { idx, .. }) => println!("[host] {idx} 号成员加入"),
        other => eprintln!("[host] 没等到加入事件：{other:?}"),
    }

    // 可靠通道（QUIC 双向流，有序）：guest 广播，host 定向回复。
    guest
        .broadcast(channel::RELIABLE, b"hello".to_vec())
        .await?;
    match next(host.recv()).await {
        Some(HostEvent::Data { from, payload, .. }) => println!(
            "[host] 收到 {from} 号的数据：{}",
            String::from_utf8_lossy(&payload)
        ),
        other => eprintln!("[host] 没等到数据：{other:?}"),
    }
    host.send(guest_idx, channel::RELIABLE, b"welcome".to_vec())
        .await?;
    match next(guest.recv()).await {
        Some(GuestEvent::Data { from, payload, .. }) => println!(
            "[guest] 收到 {from} 号的数据：{}",
            String::from_utf8_lossy(&payload)
        ),
        other => eprintln!("[guest] 没等到数据：{other:?}"),
    }

    // 非可靠通道（QUIC datagram，单包 ≤ 1200 字节，可能丢 / 乱序）：
    // 适合语音帧这类宁可丢也不肯等的小包。对端以同一个 channel 值收到。
    host.broadcast_datagram(channel::UNRELIABLE, b"ping".to_vec());
    match next(guest.recv()).await {
        Some(GuestEvent::Data {
            channel, payload, ..
        }) => println!(
            "[guest] 收到 channel {channel} 的数据：{}",
            String::from_utf8_lossy(&payload)
        ),
        other => eprintln!("[guest] 没等到 datagram：{other:?}"),
    }

    // 结束：guest 必须显式离开——iroh 的句柄被 drop 不会自动断连。
    guest.leave().await;
    if let Some(HostEvent::GuestLeft { idx }) = next(host.recv()).await {
        println!("[host] {idx} 号成员离开");
    }
    // host 关房：断开所有连接，并向信令服务器注销房间（不等心跳 TTL 清扫）。
    host.close().await;
    println!("完成");
    Ok(())
}
