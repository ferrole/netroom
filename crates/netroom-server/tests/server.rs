//! 信令服务器集成测试：真 HTTP（in-process axum）+ reqwest 客户端。

use std::net::SocketAddr;

use netroom_server::{Config, Rooms, build_app};
use serde_json::{Value, json};

async fn spawn_server(cfg: Config) -> (SocketAddr, Rooms) {
    let rooms = Rooms::new(cfg);
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let bound = listener.local_addr().unwrap();
    let app = build_app(rooms.clone());
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (bound, rooms)
}

async fn post(base: SocketAddr, path: &str, body: Value) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{base}{path}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn room_lifecycle() {
    let (base, _) = spawn_server(Config::default()).await;

    // 建房
    let (status, resp) = post(
        base,
        "/v1/rooms",
        json!({"app_id": "demo", "version": "1.0", "node_id": "NODE-A"}),
    )
    .await;
    assert_eq!(status, 200);
    let code = resp["code"].as_str().unwrap().to_string();
    assert_eq!(code.len(), 5);

    // 加入：wrong version → 409
    let (status, _) = post(
        base,
        &format!("/v1/rooms/{code}/join"),
        json!({"app_id": "demo", "version": "2.0", "node_id": "NODE-B"}),
    )
    .await;
    assert_eq!(status, 409);

    // 加入：未知房间 → 404
    let (status, _) = post(
        base,
        "/v1/rooms/ZZZZZ/join",
        json!({"app_id": "demo", "version": "1.0", "node_id": "NODE-B"}),
    )
    .await;
    assert_eq!(status, 404);

    // 正常加入：idx 分配、成员表、host 地址
    let (status, resp) = post(
        base,
        &format!("/v1/rooms/{code}/join"),
        json!({"app_id": "demo", "version": "1.0", "meta": "玩家二", "node_id": "NODE-B"}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(resp["you"], 1);
    assert_eq!(resp["host_node_id"], "NODE-A");
    assert_eq!(resp["peers"].as_array().unwrap().len(), 2);
    assert_eq!(resp["peers"][1]["meta"], "玩家二");

    // 再加入一人：idx 递增
    let (status, resp) = post(
        base,
        &format!("/v1/rooms/{code}/join"),
        json!({"app_id": "demo", "version": "1.0", "node_id": "NODE-C"}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(resp["you"], 2);

    // 心跳：返回完整成员表
    let (status, resp) = post(
        base,
        &format!("/v1/rooms/{code}/heartbeat"),
        json!({"idx": 1}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(resp["peers"].as_array().unwrap().len(), 3);

    // 离开：idx 2 移除
    let (status, _) = post(base, &format!("/v1/rooms/{code}/leave"), json!({"idx": 2})).await;
    assert_eq!(status, 200);
    let (_, resp) = post(
        base,
        &format!("/v1/rooms/{code}/heartbeat"),
        json!({"idx": 1}),
    )
    .await;
    assert_eq!(resp["peers"].as_array().unwrap().len(), 2);

    // host 离开（idx 0）= 解散
    let (status, _) = post(base, &format!("/v1/rooms/{code}/leave"), json!({"idx": 0})).await;
    assert_eq!(status, 200);
    let (status, _) = post(
        base,
        &format!("/v1/rooms/{code}/heartbeat"),
        json!({"idx": 1}),
    )
    .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn max_players_enforced() {
    let (base, _) = spawn_server(Config::default()).await;
    let (_, resp) = post(
        base,
        "/v1/rooms",
        json!({"app_id": "a", "version": "1", "max_players": 2, "node_id": "H"}),
    )
    .await;
    let code = resp["code"].as_str().unwrap();
    let (status, _) = post(
        base,
        &format!("/v1/rooms/{code}/join"),
        json!({"app_id": "a", "version": "1", "node_id": "G1"}),
    )
    .await;
    assert_eq!(status, 200);
    // 第三个被拒：房间满
    let (status, _) = post(
        base,
        &format!("/v1/rooms/{code}/join"),
        json!({"app_id": "a", "version": "1", "node_id": "G2"}),
    )
    .await;
    assert_eq!(status, 409);
}

#[tokio::test]
async fn ttl_sweeps_dead_room() {
    let (base, rooms) = spawn_server(Config {
        ttl: std::time::Duration::from_millis(100),
        ..Config::default()
    })
    .await;
    let (_, resp) = post(
        base,
        "/v1/rooms",
        json!({"app_id": "a", "version": "1", "node_id": "H"}),
    )
    .await;
    let code = resp["code"].as_str().unwrap().to_string();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    rooms.sweep(); // 生产环境由后台任务每 10s 调用
    // host 心跳过期 → 房间解散
    let (status, _) = post(
        base,
        &format!("/v1/rooms/{code}/heartbeat"),
        json!({"idx": 0}),
    )
    .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn bearer_token_auth() {
    let (base, _) = spawn_server(Config {
        token: Some("sekrit".into()),
        ..Config::default()
    })
    .await;
    // 无 token → 401
    let (status, _) = post(
        base,
        "/v1/rooms",
        json!({"app_id": "a", "version": "1", "node_id": "H"}),
    )
    .await;
    assert_eq!(status, 401);
    // 正确 token → 200
    let resp = reqwest::Client::new()
        .post(format!("http://{base}/v1/rooms"))
        .header("Authorization", "Bearer sekrit")
        .json(&json!({"app_id": "a", "version": "1", "node_id": "H"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
}

#[tokio::test]
async fn room_limit_evicts_oldest() {
    let (base, _) = spawn_server(Config {
        room_limit: 2,
        ..Config::default()
    })
    .await;
    let mut codes = Vec::new();
    for i in 0..3 {
        let (_, resp) = post(
            base,
            "/v1/rooms",
            json!({"app_id": "a", "version": "1", "node_id": format!("H{i}")}),
        )
        .await;
        codes.push(resp["code"].as_str().unwrap().to_string());
    }
    // 最早的房间被驱逐
    let (_, resp) = post(
        base,
        &format!("/v1/rooms/{}/heartbeat", codes[0]),
        json!({"idx": 0}),
    )
    .await;
    assert_eq!(resp, Value::Null); // 404 无 JSON body
    let (status, _) = post(
        base,
        &format!("/v1/rooms/{}/heartbeat", codes[2]),
        json!({"idx": 0}),
    )
    .await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn stats_endpoint() {
    let (base, _) = spawn_server(Config::default()).await;
    // app a：1 房 2 人（含 1 个未公开房间，stats 也应计入）
    let (_, resp) = post(
        base,
        "/v1/rooms",
        json!({"app_id": "a", "version": "1", "node_id": "H1"}),
    )
    .await;
    let code_a = resp["code"].as_str().unwrap().to_string();
    let _ = post(
        base,
        &format!("/v1/rooms/{code_a}/join"),
        json!({"app_id": "a", "version": "1", "node_id": "G1"}),
    )
    .await;
    let (_, resp) = post(
        base,
        "/v1/rooms",
        json!({"app_id": "a", "version": "1", "node_id": "H2", "listed": false}),
    )
    .await;
    let code_a2 = resp["code"].as_str().unwrap().to_string();
    // app b：1 房 1 人
    let _ = post(
        base,
        "/v1/rooms",
        json!({"app_id": "b", "version": "1", "node_id": "H3"}),
    )
    .await;

    let resp = reqwest::get(format!("http://{base}/v1/stats"))
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let stats: Value = resp.json().await.unwrap();
    assert_eq!(stats["rooms"], 3);
    assert_eq!(stats["users"], 4);
    assert_eq!(stats["rooms_by_app"]["a"], 2);
    assert_eq!(stats["rooms_by_app"]["b"], 1);

    // 解散一房后数字回落
    let _ = post(
        base,
        &format!("/v1/rooms/{code_a2}/leave"),
        json!({"idx": 0}),
    )
    .await;
    let stats: Value = reqwest::get(format!("http://{base}/v1/stats"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stats["rooms"], 2);
    assert_eq!(stats["users"], 3);
}

#[tokio::test]
async fn metrics_endpoint() {
    let (base, rooms) = spawn_server(Config::default()).await;
    let (_, resp) = post(
        base,
        "/v1/rooms",
        json!({"app_id": "a", "version": "1", "node_id": "H"}),
    )
    .await;
    let code = resp["code"].as_str().unwrap().to_string();
    let _ = post(
        base,
        &format!("/v1/rooms/{code}/join"),
        json!({"app_id": "a", "version": "1", "node_id": "G1"}),
    )
    .await;
    // 拒绝一次（版本不符）。
    let _ = post(
        base,
        &format!("/v1/rooms/{code}/join"),
        json!({"app_id": "a", "version": "2", "node_id": "G2"}),
    )
    .await;

    let text = rooms.metrics_text().0;
    assert!(text.contains("netroom_rooms_current 1"));
    assert!(text.contains("netroom_players_current 2"));
    assert!(text.contains("netroom_joins_total 1"));
    assert!(text.contains("netroom_rejected_total 1"));
}
