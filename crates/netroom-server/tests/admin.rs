//! 管理后台 / 黑名单 / 闭房 / app 白名单 集成测试。

use std::net::SocketAddr;

use netroom_server::{Config, Rooms, build_app};
use serde_json::{Value, json};

async fn spawn_server(cfg: Config) -> SocketAddr {
    let rooms = Rooms::new(cfg);
    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let bound = listener.local_addr().unwrap();
    let app = build_app(rooms);
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    bound
}

/// 带可选 Bearer 的请求。method: GET/POST/DELETE，body 仅 POST 用。
async fn req(
    base: SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (u16, Value) {
    let mut r = reqwest::Client::new()
        .request(
            reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
            format!("http://{base}{path}"),
        )
        .header("x-forwarded-for", "irrelevant");
    if let Some(t) = bearer {
        r = r.header("Authorization", format!("Bearer {t}"));
    }
    if let Some(b) = body {
        r = r.json(&b);
    }
    let resp = r.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

async fn create_room(base: SocketAddr, app: &str) -> String {
    let (status, resp) = req(
        base,
        "POST",
        "/v1/rooms",
        None,
        Some(json!({"app_id": app, "version": "1.0", "node_id": "HOST"})),
    )
    .await;
    assert_eq!(status, 200, "建房失败: {resp}");
    resp["code"].as_str().unwrap().to_string()
}

/// 未设置管理密码：读接口开放，写接口一律 403。
#[tokio::test]
async fn admin_readonly_without_password() {
    let base = spawn_server(Config::default()).await;
    let code = create_room(base, "demo").await;

    let (status, _) = req(base, "GET", "/admin/api/overview", None, None).await;
    assert_eq!(status, 200);

    let (status, resp) = req(
        base,
        "DELETE",
        &format!("/admin/api/rooms/{code}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, 403);
    assert!(resp["ok"].is_null());

    let (status, _) = req(
        base,
        "POST",
        "/admin/api/bans",
        None,
        Some(json!({"ip": "10.0.0.1"})),
    )
    .await;
    assert_eq!(status, 403);

    // 房间还在（没被解掉）。
    let (status, resp) = req(base, "GET", "/admin/api/overview", None, None).await;
    assert_eq!(status, 200);
    assert_eq!(resp["rooms"].as_array().unwrap().len(), 1);
}

/// 管理密码：overview 401 门禁 + 写操作放行。
#[tokio::test]
async fn admin_password_gate_and_mutations() {
    let base = spawn_server(Config {
        admin_password: Some("pw123".into()),
        ..Config::default()
    })
    .await;
    let code = create_room(base, "demo").await;

    // 无密码 / 错密码 → 401。
    let (status, _) = req(base, "GET", "/admin/api/overview", None, None).await;
    assert_eq!(status, 401);
    let (status, _) = req(base, "GET", "/admin/api/overview", Some("wrong"), None).await;
    assert_eq!(status, 401);

    // 对密码 → 200。
    let (status, resp) = req(base, "GET", "/admin/api/overview", Some("pw123"), None).await;
    assert_eq!(status, 200);
    assert_eq!(resp["config"]["has_admin_password"], json!(true));

    // 写操作：解散 + 拉黑/解除。
    let (status, _) = req(
        base,
        "DELETE",
        &format!("/admin/api/rooms/{code}"),
        Some("pw123"),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let (status, resp) = req(base, "GET", "/admin/api/overview", Some("pw123"), None).await;
    assert_eq!(status, 200);
    assert_eq!(resp["rooms"].as_array().unwrap().len(), 0);

    let (status, _) = req(
        base,
        "POST",
        "/admin/api/bans",
        Some("pw123"),
        Some(json!({"ip": "10.0.0.9"})),
    )
    .await;
    assert_eq!(status, 200);
    let (_, resp) = req(base, "GET", "/admin/api/overview", Some("pw123"), None).await;
    assert_eq!(resp["bans"], json!(["10.0.0.9"]));
    let (status, _) = req(
        base,
        "DELETE",
        "/admin/api/bans/10.0.0.9",
        Some("pw123"),
        None,
    )
    .await;
    assert_eq!(status, 200);
}

/// 黑名单拦截 + 凭据豁免：带有效 token 的请求不被拉黑挡住。
#[tokio::test]
async fn ban_blocks_anonymous_but_exempts_token() {
    // token + 管理密码都配上：用管理面拉黑回环地址（请求都从 127.0.0.1 来）。
    let base = spawn_server(Config {
        token: Some("tok".into()),
        admin_password: Some("pw".into()),
        ..Config::default()
    })
    .await;
    let (status, _) = req(
        base,
        "POST",
        "/admin/api/bans",
        Some("pw"),
        Some(json!({"ip": "127.0.0.1"})),
    )
    .await;
    assert_eq!(status, 200);

    // 匿名信令请求 → 403 拉黑。
    let (status, _) = req(base, "GET", "/v1/rooms?app_id=demo", None, None).await;
    assert_eq!(status, 403);

    // 带 token → 豁免，正常业务响应（缺 app_id 是 400 而不是 403）。
    let (status, _) = req(base, "GET", "/v1/rooms", Some("tok"), None).await;
    assert_eq!(status, 400);
}

/// host 闭房：对局开始后拒绝新 join。
#[tokio::test]
async fn close_room_blocks_new_joins() {
    let base = spawn_server(Config::default()).await;
    let code = create_room(base, "demo").await;

    let (status, resp) = req(
        base,
        "POST",
        &format!("/v1/rooms/{code}/join"),
        None,
        Some(json!({"app_id": "demo", "version": "1.0", "node_id": "G1"})),
    )
    .await;
    assert_eq!(status, 200);
    let guest_idx = resp["you"].as_u64().unwrap();

    // 非 host 闭房 → 403。
    let (status, _) = req(
        base,
        "POST",
        &format!("/v1/rooms/{code}/close"),
        None,
        Some(json!({"idx": guest_idx})),
    )
    .await;
    assert_eq!(status, 403);

    // host（idx 0）闭房 → 200，之后 join → 409。
    let (status, _) = req(
        base,
        "POST",
        &format!("/v1/rooms/{code}/close"),
        None,
        Some(json!({"idx": 0})),
    )
    .await;
    assert_eq!(status, 200);
    let (status, _) = req(
        base,
        "POST",
        &format!("/v1/rooms/{code}/join"),
        None,
        Some(json!({"app_id": "demo", "version": "1.0", "node_id": "G2"})),
    )
    .await;
    assert_eq!(status, 409);

    // 已有成员心跳/离开不受闭房影响。
    let (status, _) = req(
        base,
        "POST",
        &format!("/v1/rooms/{code}/heartbeat"),
        None,
        Some(json!({"idx": guest_idx})),
    )
    .await;
    assert_eq!(status, 200);
}

/// app 白名单：列表外的 app 建房 403。
#[tokio::test]
async fn allow_apps_whitelist() {
    let base = spawn_server(Config {
        allow_apps: vec!["ok-app".into()],
        ..Config::default()
    })
    .await;

    let (status, resp) = req(
        base,
        "POST",
        "/v1/rooms",
        None,
        Some(json!({"app_id": "evil", "version": "1.0", "node_id": "X"})),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(resp, Value::Null); // 错误体是纯文本，JSON 解析为 Null

    let (status, _) = req(
        base,
        "POST",
        "/v1/rooms",
        None,
        Some(json!({"app_id": "ok-app", "version": "1.0", "node_id": "X"})),
    )
    .await;
    assert_eq!(status, 200);
}

/// /healthz 与 requests_total 自增（死指标修复的回归测试）。
#[tokio::test]
async fn healthz_and_requests_counter() {
    let base = spawn_server(Config::default()).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("http://{base}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "ok");

    // 打几个请求后 /metrics 里 requests_total 应 > 0。
    let _ = client
        .get(format!("http://{base}/healthz"))
        .send()
        .await
        .unwrap();
    let metrics = client
        .get(format!("http://{base}/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let value: u64 = metrics
        .lines()
        .find_map(|l| l.strip_prefix("netroom_requests_total "))
        .expect("requests_total 指标缺失")
        .trim()
        .parse()
        .unwrap();
    assert!(value >= 2, "requests_total 未自增: {value}");
}

/// 客户端令牌分发：签发 → 分发令牌过信令鉴权 → 吊销 → 立即失效。
#[tokio::test]
async fn distributable_tokens_issue_revoke() {
    let base = spawn_server(Config {
        admin_password: Some("pw".into()),
        tokens_file: None, // 测试内不落盘
        ..Config::default()
    })
    .await;

    // 签发（带备注）。
    let (status, resp) = req(
        base,
        "POST",
        "/admin/api/tokens",
        Some("pw"),
        Some(json!({"label": "小明"})),
    )
    .await;
    assert_eq!(status, 200);
    let issued = resp["token"].as_str().unwrap().to_string();
    assert_eq!(issued.len(), 32);

    // 分发令牌可过信令鉴权（建房 200），匿名被拒。
    let (status, _) = req(
        base,
        "POST",
        "/v1/rooms",
        Some(&issued),
        Some(json!({"app_id": "demo", "version": "1.0", "node_id": "X"})),
    )
    .await;
    assert_eq!(status, 200);
    let (status, _) = req(
        base,
        "POST",
        "/v1/rooms",
        None,
        Some(json!({"app_id": "demo", "version": "1.0", "node_id": "X"})),
    )
    .await;
    assert_eq!(status, 401);

    // 令牌列表含备注。
    let (_, resp) = req(base, "GET", "/admin/api/tokens", Some("pw"), None).await;
    let list = resp["tokens"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["label"], json!("小明"));

    // 吊销 → 立即失效。
    let (status, _) = req(
        base,
        "DELETE",
        &format!("/admin/api/tokens/{issued}"),
        Some("pw"),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let (status, _) = req(
        base,
        "POST",
        "/v1/rooms",
        Some(&issued),
        Some(json!({"app_id": "demo", "version": "1.0", "node_id": "X"})),
    )
    .await;
    assert_eq!(status, 401);
}

/// 配置预置令牌（Config.tokens）同样可过信令鉴权。
#[tokio::test]
async fn seeded_config_tokens_authenticate() {
    let base = spawn_server(Config {
        tokens: vec!["preset-tok".into()],
        ..Config::default()
    })
    .await;
    let (status, _) = req(
        base,
        "POST",
        "/v1/rooms",
        Some("preset-tok"),
        Some(json!({"app_id": "demo", "version": "1.0", "node_id": "X"})),
    )
    .await;
    assert_eq!(status, 200);
    // 匿名被拒（有令牌配置 = 服务器进入鉴权模式）。
    let (status, _) = req(
        base,
        "POST",
        "/v1/rooms",
        None,
        Some(json!({"app_id": "demo", "version": "1.0", "node_id": "X"})),
    )
    .await;
    assert_eq!(status, 401);
}
