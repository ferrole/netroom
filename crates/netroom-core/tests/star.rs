//! M0 验收：同进程多 endpoint 的星型拓扑集成测试。
//!
//! 覆盖：握手（HELLO/WELCOME + idx 分配）、PeerJoined/PeerLeft 广播、
//! 定向发送、guest 广播路由（到 host 与其他 guest）、掉线事件。

use netroom_core::{GuestEvent, HostEvent, PeerInfo, RoomGuest, RoomHost, channel, local_endpoint};

#[tokio::test]
async fn host_two_guests_star() {
    let host_ep = local_endpoint().await.unwrap();
    let mut host = RoomHost::host_on(host_ep, Some("host".into()))
        .await
        .unwrap();
    let host_addr = host.addr();

    // ---- 两个 guest 依次加入 ----
    let mut g1 = RoomGuest::join_on(
        local_endpoint().await.unwrap(),
        host_addr.clone(),
        Some("g1".into()),
    )
    .await
    .unwrap();
    assert_eq!(g1.idx(), 1);
    let mut g2 = RoomGuest::join_on(
        local_endpoint().await.unwrap(),
        host_addr,
        Some("g2".into()),
    )
    .await
    .unwrap();
    assert_eq!(g2.idx(), 2);

    // g1 加入时房里只有 host；g2 的 WELCOME 应包含 host 与 g1。
    assert_eq!(g1.peers().len(), 1);
    assert_eq!(g2.peers().len(), 2);
    assert_eq!(g2.peers()[0].idx, 0);
    assert_eq!(g2.peers()[1].idx, 1);

    // host 依次收到两条 GuestJoined；g1 收到 PeerJoined(2)。
    assert!(matches!(
        host.recv().await,
        Some(HostEvent::GuestJoined { idx: 1, meta, .. }) if meta.as_deref() == Some("g1")
    ));
    assert!(matches!(
        host.recv().await,
        Some(HostEvent::GuestJoined { idx: 2, .. })
    ));
    assert!(matches!(
        g1.recv().await,
        Some(GuestEvent::PeerJoined(PeerInfo { idx: 2, .. }))
    ));
    assert_eq!(g1.peers().len(), 2);

    // ---- g1 广播：host 与 g2 都收到，来源改写为 g1 的 idx=1 ----
    g1.broadcast(channel::RELIABLE, b"hi".to_vec())
        .await
        .unwrap();
    assert!(matches!(
        host.recv().await,
        Some(HostEvent::Data { from: 1, payload, .. }) if payload == b"hi"
    ));
    assert!(matches!(
        g2.recv().await,
        Some(GuestEvent::Data { from: 1, payload, .. }) if payload == b"hi"
    ));

    // ---- host 定向发给 g2，来源为 0 ----
    host.send(2, channel::RELIABLE, b"yo".to_vec())
        .await
        .unwrap();
    assert!(matches!(
        g2.recv().await,
        Some(GuestEvent::Data { from: 0, payload, .. }) if payload == b"yo"
    ));

    // ---- g2 → g1 定向（经 host 转发），host 不应收到 ----
    g2.send(1, channel::RELIABLE, b"p2p".to_vec())
        .await
        .unwrap();
    assert!(matches!(
        g1.recv().await,
        Some(GuestEvent::Data { from: 2, payload, .. }) if payload == b"p2p"
    ));

    // ---- g2 主动离开：host 收到 GuestLeft(2)，g1 收到 PeerLeft(2) ----
    g2.leave().await;
    assert!(matches!(
        host.recv().await,
        Some(HostEvent::GuestLeft { idx: 2 })
    ));
    assert!(matches!(
        g1.recv().await,
        Some(GuestEvent::PeerLeft { idx: 2, .. })
    ));
    assert_eq!(g1.peers().len(), 1);

    host.close().await;
}

#[tokio::test]
async fn guest_receives_closed_when_host_dies() {
    let host_ep = local_endpoint().await.unwrap();
    let host = RoomHost::host_on(host_ep, None).await.unwrap();
    let host_addr = host.addr();
    let mut guest = RoomGuest::join_on(local_endpoint().await.unwrap(), host_addr, None)
        .await
        .unwrap();
    assert_eq!(guest.idx(), 1);

    host.close().await;
    assert!(matches!(guest.recv().await, Some(GuestEvent::Closed)));
}
