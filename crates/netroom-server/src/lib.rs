//! netroom 信令服务器（库）：房间表 + node 地址簿 + axum 路由。
//!
//! 数据面不走本服务器——客户端之间经 iroh/QUIC 直连（NAT 穿透 +
//! relay 兜底由 iroh 基础设施承担），这里只做「建房/加入/心跳/离开」。
//!
//! API（JSON）：
//!   POST /v1/rooms                {app_id, version, meta?, max_players?, node_id}
//!                                 → {code}
//!   POST /v1/rooms/:code/join     {app_id, version, meta?, node_id}
//!                                 → {you, host_node_id, peers:[{idx, meta}]}
//!   POST /v1/rooms/:code/heartbeat {idx} → {peers:[{idx, meta, node_id}]}
//!   POST /v1/rooms/:code/leave    {idx} → {ok}
//!   GET  /v1/stats                → {rooms, users, rooms_by_app}
//!
//! 可选鉴权：`netroom-server --token <secret>`（或配置文件 token 字段），
//! 请求带 `Authorization: Bearer <secret>`。心跳过期（默认 90s）的成员被
//! 清除，host 过期则整个房间解散。
//!
//! 配置文件：默认读当前目录 `netroom-server.toml`（`--config` 可指定），
//! CLI 参数优先；示例见 config.example.toml。
//!
//! 管理后台：内嵌 React SPA（`web/`）挂在 `/admin`，JSON API 在
//! `/admin/api/*`，由独立的 `admin_password` 保护——未设置时 admin 只读
//! （overview 可看，kick/ban 一律 403）。IP 黑名单命中的信令请求直接 403，
//! 但带有效凭据（token / 管理密码）的请求豁免，管理员不会自锁。
//!
//! host 生命周期：建房 → 成员 join/heartbeat → 可选 `close`（对局开始后
//! 拒绝新 join）→ leave 解散。app 白名单（`allow_apps`）非空时列表外
//! 的 app 无法建房。

pub mod admin;
pub mod rate_limit;
pub mod room;

use axum::{
    Router,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, Request, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
};

pub use room::{
    CloseError, Config, CreateError, JoinError, JoinInfo, PeerEntry, Rooms, ServerStats,
};

pub const DEFAULT_PORT: u16 = 38198;

/// 本地时间 HH:MM:SS（测试日志时间线用；不追求时区严格性）。
pub fn stamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() + 8 * 3600; // 本机时区按 UTC+8 近似
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600 % 24,
        secs / 60 % 60,
        secs % 60
    )
}

/// HTTP 访问日志（心跳轮询除外——每房每秒一条太吵）。同时累计
/// requests_total 指标（含心跳）。
async fn access_log(
    State(rooms): State<Rooms>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    rooms.count_request();
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let skip = path.ends_with("/heartbeat");
    let resp = next.run(req).await;
    if !skip {
        println!(
            "[{}] {} {} {} <- {}",
            stamp(),
            method,
            path,
            resp.status().as_u16(),
            peer.ip()
        );
    }
    resp
}

/// 组装 axum 应用（main 与集成测试共用）。信令 API + 管理后台
/// （内嵌 SPA 挂 /admin，见 `admin::router`）共用限流与访问日志中间件。
pub fn build_app(rooms: Rooms) -> Router {
    let signal = Router::new()
        .route("/v1/rooms", post(create_room).get(list_rooms))
        .route("/v1/stats", get(server_stats))
        .route("/metrics", get(metrics))
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/rooms/{code}/join", post(join_room))
        .route("/v1/rooms/{code}/heartbeat", post(heartbeat))
        .route("/v1/rooms/{code}/leave", post(leave_room))
        .route("/v1/rooms/{code}/close", post(close_room))
        .route("/v1/rooms/{code}/caps", get(room_caps))
        .with_state(rooms.clone());
    // merge 后整体已是 Router<()>（admin::router 内部完成 state 绑定），
    // 中间件挂最外层，信令与管理后台共用限流 + 访问日志。
    signal
        .merge(admin::router(rooms.clone()))
        .layer(axum::middleware::from_fn_with_state(
            rooms.clone(),
            rate_limit::guard,
        ))
        .layer(axum::middleware::from_fn_with_state(
            rooms.clone(),
            access_log,
        ))
}

/// 鉴权：配置了 token 时校验 Bearer 头。失败计入 rejected 指标。
fn check_auth_or_reject(rooms: &Rooms, headers: &HeaderMap) -> Result<(), (StatusCode, String)> {
    check_auth(rooms, headers).inspect_err(|_e| {
        rooms.count_rejected();
    })
}

pub(crate) fn check_auth(rooms: &Rooms, headers: &HeaderMap) -> Result<(), (StatusCode, String)> {
    // 鉴权模式（配置了 token/预置令牌，或后台签发过令牌）才校验；
    // 否则完全开放。校验时全局 token 与分发令牌皆可。
    if !rooms.auth_enabled() {
        return Ok(());
    }
    if rooms.token_valid(headers) {
        Ok(())
    } else {
        Err((StatusCode::UNAUTHORIZED, "鉴权失败".into()))
    }
}

#[derive(serde::Deserialize)]
struct CreateRoomReq {
    app_id: String,
    version: String,
    #[serde(default)]
    meta: Option<String>,
    /// 0 = 不限（默认）。
    #[serde(default)]
    max_players: u32,
    /// 是否出现在大厅列表（默认 false）。
    #[serde(default)]
    listed: bool,
    /// 房间密码（可选；服务器只存哈希）。
    #[serde(default)]
    password: Option<String>,
    /// 媒体能力开关：语音（默认 true——与未携带此字段的旧客户端行为
    /// 一致，加入端默认可开麦）。
    #[serde(default = "default_true")]
    voice: bool,
    /// 媒体能力开关：摄像头（默认 false，传输尚未实现，纯声明）。
    #[serde(default)]
    camera: bool,
    node_id: String,
}

fn default_true() -> bool {
    true
}

async fn create_room(
    State(rooms): State<Rooms>,
    headers: HeaderMap,
    axum::Json(req): axum::Json<CreateRoomReq>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    check_auth_or_reject(&rooms, &headers)?;
    if req.app_id.is_empty() || req.node_id.is_empty() {
        rooms.count_rejected();
        return Err((StatusCode::BAD_REQUEST, "app_id/node_id 不能为空".into()));
    }
    let code = rooms
        .create(
            &req.app_id,
            &req.version,
            req.meta,
            req.max_players,
            &req.node_id,
            req.listed,
            req.password.as_deref(),
            req.voice,
            req.camera,
        )
        .map_err(|e| {
            rooms.count_rejected();
            match e {
                room::CreateError::Limit => {
                    (StatusCode::SERVICE_UNAVAILABLE, "房间数已达上限".into())
                }
                room::CreateError::NotAllowed => {
                    (StatusCode::FORBIDDEN, "app_id 不在白名单".into())
                }
            }
        })?;
    println!(
        "[{}] [{}] 房间创建（{}/{}）",
        stamp(),
        code,
        req.app_id,
        req.version
    );
    Ok(axum::Json(serde_json::json!({ "code": code })))
}

#[derive(serde::Deserialize)]
struct JoinRoomReq {
    app_id: String,
    version: String,
    #[serde(default)]
    meta: Option<String>,
    /// 房间密码（房间带锁时必填）。
    #[serde(default)]
    password: Option<String>,
    node_id: String,
}

async fn join_room(
    State(rooms): State<Rooms>,
    headers: HeaderMap,
    Path(code): Path<String>,
    axum::Json(req): axum::Json<JoinRoomReq>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, axum::Json<serde_json::Value>)> {
    check_auth_or_reject(&rooms, &headers)
        .map_err(|e| (e.0, axum::Json(serde_json::json!({ "err": e.1 }))))?;
    let info = rooms
        .join(
            &code,
            &req.app_id,
            &req.version,
            req.meta,
            &req.node_id,
            req.password.as_deref(),
        )
        .map_err(|e| {
            rooms.count_rejected();
            // 错误体以 JSON 返回（客户端按 err 字段解析；纯文本会被
            // 当成「未知错误」，排障等于瞎猜）。
            let (status, msg): (StatusCode, String) = match e {
                JoinError::NotFound => (StatusCode::NOT_FOUND, "房间不存在或已过期".into()),
                JoinError::Mismatch => (StatusCode::CONFLICT, "app/version 不一致".into()),
                JoinError::Full => (StatusCode::CONFLICT, "房间已满".into()),
                JoinError::Closed => (StatusCode::CONFLICT, "房间已关闭（对局进行中）".into()),
                JoinError::Duplicate => {
                    (StatusCode::CONFLICT, "房主已在房间中，无需重复加入".into())
                }
                JoinError::Password => (StatusCode::FORBIDDEN, "房间密码错误".into()),
            };
            (status, axum::Json(serde_json::json!({ "err": msg })))
        })?;
    println!(
        "[{}] [{}] {} 加入（idx {}）",
        stamp(),
        info.code,
        req.app_id,
        info.you
    );
    Ok(axum::Json(serde_json::json!({
        "you": info.you,
        "host_node_id": info.host_node_id,
        "peers": info.peers,
        "caps": {
            "voice": info.caps.voice,
            "camera": info.caps.camera,
        },
    })))
}

#[derive(serde::Deserialize)]
struct HeartbeatReq {
    idx: u16,
}

async fn heartbeat(
    State(rooms): State<Rooms>,
    headers: HeaderMap,
    Path(code): Path<String>,
    axum::Json(req): axum::Json<HeartbeatReq>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    check_auth(&rooms, &headers)?;
    let peers = rooms
        .heartbeat(&code, req.idx)
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;
    Ok(axum::Json(serde_json::json!({ "peers": peers })))
}

#[derive(serde::Deserialize)]
struct LeaveReq {
    idx: u16,
}

async fn leave_room(
    State(rooms): State<Rooms>,
    headers: HeaderMap,
    Path(code): Path<String>,
    axum::Json(req): axum::Json<LeaveReq>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    check_auth(&rooms, &headers)?;
    rooms
        .leave(&code, req.idx)
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;
    Ok(axum::Json(serde_json::json!({ "ok": true })))
}

#[derive(serde::Deserialize)]
struct CloseRoomReq {
    idx: u16,
}

/// host 闭房：对局开始后拒绝新 join（现有成员心跳/离开不受影响）。
/// 查询单个房间的媒体能力（已知房间码即可查，含未公开房间——加入端
/// 在大厅列表之外拿到同一份声明；老客户端不需要它，加入应答已携带）。
async fn room_caps(
    State(rooms): State<Rooms>,
    Path(code): Path<String>,
) -> Result<axum::Json<room::RoomCaps>, (StatusCode, String)> {
    let caps = rooms
        .room_caps(&code)
        .ok_or((StatusCode::NOT_FOUND, "房间不存在或已过期".to_string()))?;
    Ok(axum::Json(caps))
}

async fn close_room(
    State(rooms): State<Rooms>,
    headers: HeaderMap,
    Path(code): Path<String>,
    axum::Json(req): axum::Json<CloseRoomReq>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    check_auth(&rooms, &headers)?;
    rooms.close_room(&code, req.idx).map_err(|e| match e {
        room::CloseError::NotFound => (StatusCode::NOT_FOUND, "房间不存在".to_string()),
        room::CloseError::NotHost => (StatusCode::FORBIDDEN, "只有 host 能闭房".to_string()),
    })?;
    Ok(axum::Json(serde_json::json!({ "ok": true })))
}

/// 大厅：`GET /v1/rooms?app_id=demo` → 公开房间列表。
async fn list_rooms(
    State(rooms): State<Rooms>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    let Some(app_id) = q.get("app_id").cloned() else {
        return Err((StatusCode::BAD_REQUEST, "缺少 app_id".into()));
    };
    let list = rooms.list_rooms(&app_id);
    Ok(axum::Json(serde_json::json!({ "rooms": list })))
}

/// 服务器全景统计：全量房间/成员聚合数（含未公开房间）。只出聚合数字，
/// 不含房间码/meta，无需鉴权（与大厅 list_rooms 同级开放）。
async fn server_stats(State(rooms): State<Rooms>) -> axum::Json<room::ServerStats> {
    axum::Json(rooms.stats())
}

/// Prometheus 文本端点。
async fn metrics(State(rooms): State<Rooms>) -> impl IntoResponse {
    let (text, _, _) = rooms.metrics_text();
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], text)
}
