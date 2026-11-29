//! M1 验收（SDK 级）：完整流程「HTTP 信令注册 → iroh 直连 → 数据互通」。
//! 信令服务器 in-process 起（netroom-server dev 依赖），endpoint 用本地
//! Minimal preset，不依赖公网。

use std::net::SocketAddr;

use netroom_core::{
    GuestEvent, HostEvent, RoomGuest, RoomHost, SignalClient, channel, local_endpoint,
};
use netroom_server::{Config, build_app};

async fn spawn_signal_server() -> String {
    let rooms = netroom_server::Rooms::new(Config::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_app(rooms);
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn host_and_guest_via_signaling() {
    let base = spawn_signal_server().await;
    let signal = SignalClient::new(&base, None).unwrap();

    // host：本地 endpoint + 信令注册
    let (mut host, code) = RoomHost::host_via_server_on(
        local_endpoint().await.unwrap(),
        &signal,
        "demo",
        "1.0",
        Some("主机".into()),
        0,
        false,
        None,
        netroom_core::RoomCaps {
            voice: true,
            camera: false,
        },
        || {},
    )
    .await
    .unwrap();
    assert_eq!(code.len(), 5);

    // 错误版本加入应被拒绝（信令层）
    let bad = SignalClient::new(&base, None).unwrap();
    let err = bad
        .join_room(&code, "demo", "9.9", None, "FAKE", None)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        netroom_core::Error::Rejected { status: 409, .. }
    ));

    // guest：信令加入 + iroh 直连
    let mut g1 = RoomGuest::join_via_server_on(
        local_endpoint().await.unwrap(),
        &signal,
        &code,
        "demo",
        "1.0",
        Some("玩家二".into()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(g1.idx(), 1);
    // WELCOME 含 host 与自身，host 的 meta 正确
    assert_eq!(g1.peers()[0].idx, 0);
    assert_eq!(g1.peers()[0].meta.as_deref(), Some("主机"));

    // host 收到加入事件
    assert!(matches!(
        host.recv().await,
        Some(HostEvent::GuestJoined { idx: 1, meta, .. }) if meta.as_deref() == Some("玩家二")
    ));

    // guest 广播 → host 收到；host 定向回 → guest 收到
    g1.broadcast(channel::RELIABLE, b"hello".to_vec())
        .await
        .unwrap();
    assert!(matches!(
        host.recv().await,
        Some(HostEvent::Data { from: 1, payload, .. }) if payload == b"hello"
    ));
    host.send(1, channel::RELIABLE, b"welcome".to_vec())
        .await
        .unwrap();
    assert!(matches!(
        g1.recv().await,
        Some(GuestEvent::Data { from: 0, payload, .. }) if payload == b"welcome"
    ));

    // 信令层：guest 心跳存活；随后 guest 主动离开
    signal.heartbeat(&code, 1).await.unwrap();
    g1.leave().await;

    host.close().await;
}

/// 幽灵房回归：host `close()` 必须向服务器注销房间（立即从大厅消失），
/// guest `leave()` 同样从成员表消失——不能只断 iroh 连接、留房间等
/// TTL 清扫（那期间大厅仍可见且可加入一个 host 已不存在的空壳房）。
#[tokio::test]
async fn close_and_leave_deregister_on_server() {
    let base = spawn_signal_server().await;
    let signal = SignalClient::new(&base, None).unwrap();

    // 公开房间（listed=true），走信令注册路径（才有注销语义）。
    let (host, code) = RoomHost::host_via_server_on(
        local_endpoint().await.unwrap(),
        &signal,
        "demo",
        "1.0",
        None,
        0,
        true,
        None,
        netroom_core::RoomCaps {
            voice: false,
            camera: true,
        },
        || {},
    )
    .await
    .unwrap();
    let g1 = RoomGuest::join_via_server_on(
        local_endpoint().await.unwrap(),
        &signal,
        &code,
        "demo",
        "1.0",
        None,
        None,
    )
    .await
    .unwrap();

    // 媒体能力随加入应答下发（建房声明 voice=false/camera=true）。
    let caps = g1.caps();
    assert!(!caps.voice, "加入应答应下发房主的 voice=false");
    assert!(caps.camera, "加入应答应下发房主的 camera=true");
    // 大厅列表与单房查询同一份声明。
    let listed = signal.list_rooms("demo").await.unwrap();
    let lr = listed.iter().find(|r| r.code == code).expect("房间应在列");
    assert!(!lr.caps.voice && lr.caps.camera, "大厅条目应携带能力声明");
    let q = signal.room_caps(&code).await.unwrap();
    assert!(!q.voice && q.camera, "单房能力查询应与建房声明一致");

    // guest 离开 → 成员表只剩 host（不等心跳 TTL 清扫）。
    g1.leave().await;
    let rooms = signal.list_rooms("demo").await.unwrap();
    let r = rooms
        .iter()
        .find(|r| r.code == code)
        .expect("host 房间应在列");
    assert_eq!(r.players, 1, "guest leave 后成员表应只剩 host");

    // host 关闭 → 房间立即从大厅消失（不等心跳 TTL 清扫）。
    host.close().await;
    let rooms = signal.list_rooms("demo").await.unwrap();
    assert!(
        rooms.iter().all(|r| r.code != code),
        "host close 后房间应已注销（防幽灵房）"
    );
}
