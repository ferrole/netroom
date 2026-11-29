//! M4 验收：非可靠 datagram 通道 + 大厅查询。

use std::time::Duration;

use netroom_core::{
    GuestEvent, HostEvent, RoomGuest, RoomHost, RoomSummary, SignalClient, channel, local_endpoint,
};

#[tokio::test]
async fn unreliable_datagram_reaches_host_and_other_guest() {
    let host_ep = local_endpoint().await.unwrap();
    let mut host = RoomHost::host_on(host_ep, None).await.unwrap();
    let addr = host.addr();
    let g1 = RoomGuest::join_on(local_endpoint().await.unwrap(), addr.clone(), None)
        .await
        .unwrap();
    let mut g2 = RoomGuest::join_on(local_endpoint().await.unwrap(), addr, None)
        .await
        .unwrap();

    // 排空两条 GuestJoined。
    assert!(matches!(
        host.recv().await,
        Some(HostEvent::GuestJoined { idx: 1, .. })
    ));
    assert!(matches!(
        host.recv().await,
        Some(HostEvent::GuestJoined { idx: 2, .. })
    ));

    // guest1 广播 datagram：host 与 guest2 都应收到（本地不丢包）。
    g1.broadcast_datagram(channel::UNRELIABLE, b"fast".to_vec())
        .unwrap();

    let deadline = Duration::from_secs(5);
    let h = tokio::time::timeout(deadline, host.recv()).await;
    assert!(matches!(
        h,
        Ok(Some(HostEvent::Data { from: 1, payload, channel, .. }))
            if payload == b"fast" && channel == channel::UNRELIABLE
    ));
    let g = tokio::time::timeout(deadline, g2.recv()).await;
    assert!(matches!(
        g,
        Ok(Some(GuestEvent::Data { from: 1, payload, .. })) if payload == b"fast"
    ));

    // host 定向 datagram 给 guest2。
    host.send_datagram(2, channel::UNRELIABLE, b"yo".to_vec())
        .unwrap();
    let g = tokio::time::timeout(deadline, g2.recv()).await;
    assert!(matches!(
        g,
        Ok(Some(GuestEvent::Data { from: 0, payload, .. })) if payload == b"yo"
    ));

    host.close().await;
    g1.leave().await;
    g2.leave().await;
}

#[tokio::test]
async fn lobby_listing_respects_listed_flag() {
    let (base, _rooms) = {
        let rooms = netroom_server::Rooms::new(netroom_server::Config::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = netroom_server::build_app(rooms.clone());
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        (format!("http://{addr}"), rooms)
    };
    let signal = SignalClient::new(&base, None).unwrap();

    // 建一个公开房。
    let (host, code) = RoomHost::host_via_server_on(
        local_endpoint().await.unwrap(),
        &signal,
        "lobby-demo",
        "1.0",
        Some("公开房主".into()),
        0,
        true,
        None,
        netroom_core::RoomCaps::default(),
        || {},
    )
    .await
    .unwrap();

    // 大厅里可见。
    let list: Vec<RoomSummary> = signal.list_rooms("lobby-demo").await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].code, code);
    assert_eq!(list[0].meta.as_deref(), Some("公开房主"));
    assert_eq!(list[0].players, 1);

    // 其他 app_id 不可见。
    assert!(signal.list_rooms("other").await.unwrap().is_empty());

    // guest 加入后 players 更新。
    let g = RoomGuest::join_via_server_on(
        local_endpoint().await.unwrap(),
        &signal,
        &code,
        "lobby-demo",
        "1.0",
        None,
        None,
    )
    .await
    .unwrap();
    let list = signal.list_rooms("lobby-demo").await.unwrap();
    assert_eq!(list[0].players, 2);

    host.close().await;
    g.leave().await;
}
