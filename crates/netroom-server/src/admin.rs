//! 管理后台：React SPA（`web/`）编译期内嵌 + JSON API。
//!
//! SPA 经 anycms-spa 的 `spa!` 宏（rust-embed）内嵌，挂 `/admin`（带客户端
//! 路由 fallback）；JSON API 在 `/admin/api/*`，显式路由优先于 SPA wildcard。
//! 与信令 API 共用同一把 Bearer token：未配置 token 时完全开放（自托管够用）。
//!
//! - `GET    /admin/api/overview`     → {config, metrics, rooms}
//! - `DELETE /admin/api/rooms/{code}` → 强制解散房间

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Redirect,
    routing::{delete, get, post},
};
use serde_json::json;

use crate::Rooms;

use anycms_spa::spa;

spa!(AdminSpa, "web/dist", "/admin", ["index.html"]);

/// 管理鉴权：配置了 admin_password 时校验 Bearer；未配置 = 只读模式，
/// 读接口放行、写接口一律 403（避免公网裸奔的可写管理面）。
fn check_admin(
    rooms: &Rooms,
    headers: &HeaderMap,
    write: bool,
) -> Result<(), (StatusCode, String)> {
    let Some(pass) = rooms.config().admin_password.as_deref() else {
        if write {
            return Err((
                StatusCode::FORBIDDEN,
                "管理密码未配置，admin 为只读模式（配置 admin_password 启用写操作）".into(),
            ));
        }
        return Ok(());
    };
    match headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        Some(t) if t == pass => Ok(()),
        _ => Err((StatusCode::UNAUTHORIZED, "需要管理密码".into())),
    }
}

/// 组装管理后台路由（JSON API + 内嵌 SPA）。state 已绑定（Router<()>），
/// 由 `build_app` 与信令路由 merge —— SPA 的挂载点已由宏锚定在 `/admin`。
pub fn router(rooms: Rooms) -> Router {
    Router::new()
        // `/admin`（无尾斜杠）→ `/admin/`：SPA 挂在带斜杠路径上，不重定向
        // 的话手敲地址会 404。
        .route("/admin", get(|| async { Redirect::permanent("/admin/") }))
        .route("/admin/api/overview", get(overview))
        .route("/admin/api/rooms/{code}", delete(kick_room))
        .route("/admin/api/bans", post(ban_ip))
        .route("/admin/api/bans/{ip}", delete(unban_ip))
        .route("/admin/api/tokens", get(tokens_list).post(issue_token))
        .route("/admin/api/tokens/{token}", delete(revoke_token))
        .with_state(rooms)
        .merge(AdminSpa::spa_router())
}

/// 全量快照：配置 + 指标 + 全部房间（含未公开）。
async fn overview(
    State(rooms): State<Rooms>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    check_admin(&rooms, &headers, false)?;
    let cfg = rooms.config();
    Ok(Json(json!({
        "config": {
            "port": cfg.port,
            "room_limit": cfg.room_limit,
            "ttl_secs": cfg.ttl.as_secs(),
            "has_token": cfg.token.is_some(),
            "has_admin_password": cfg.admin_password.is_some(),
            "allow_apps": cfg.allow_apps,
            "bans_file": cfg.bans_file.as_ref().map(|p| p.display().to_string()),
        },
        "metrics": rooms.metrics_snapshot(),
        "rooms": rooms.admin_rooms(),
        "bans": rooms.banned_ips(),
        "tokens": rooms
            .tokens_list()
            .into_iter()
            .map(|(token, label)| json!({ "token": token, "label": label }))
            .collect::<Vec<_>>(),
    })))
}

/// 强制解散房间。
async fn kick_room(
    State(rooms): State<Rooms>,
    headers: HeaderMap,
    Path(code): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    check_admin(&rooms, &headers, true)?;
    if rooms.kick_room(&code) {
        Ok(Json(json!({ "ok": true })))
    } else {
        Err((StatusCode::NOT_FOUND, "房间不存在".into()))
    }
}

#[derive(serde::Deserialize)]
struct BanReq {
    ip: String,
}

/// 拉黑 IP（立即生效；带有效 token/管理密码的请求不受黑名单影响）。
async fn ban_ip(
    State(rooms): State<Rooms>,
    headers: HeaderMap,
    axum::Json(req): axum::Json<BanReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    check_admin(&rooms, &headers, true)?;
    let ip: std::net::IpAddr = req
        .ip
        .parse()
        .map_err(|_| (StatusCode::BAD_REQUEST, "IP 格式不合法".into()))?;
    rooms.ban_ip(ip);
    Ok(Json(json!({ "ok": true, "bans": rooms.banned_ips() })))
}

/// 解除拉黑。
async fn unban_ip(
    State(rooms): State<Rooms>,
    headers: HeaderMap,
    Path(ip): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    check_admin(&rooms, &headers, true)?;
    let ip: std::net::IpAddr = ip
        .parse()
        .map_err(|_| (StatusCode::BAD_REQUEST, "IP 格式不合法".into()))?;
    rooms.unban_ip(&ip);
    Ok(Json(json!({ "ok": true, "bans": rooms.banned_ips() })))
}

#[derive(serde::Deserialize)]
struct IssueTokenReq {
    /// 可选备注（发给谁/哪个群体），管理界面展示用。
    #[serde(default)]
    label: String,
}

/// 签发客户端令牌：服务器生成随机串，返回给管理员分发给玩家。
/// 客户端在联机时以此作为 Bearer 过信令鉴权。
async fn issue_token(
    State(rooms): State<Rooms>,
    headers: HeaderMap,
    body: Option<Json<IssueTokenReq>>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    check_admin(&rooms, &headers, true)?;
    let label = body.map(|Json(r)| r.label).unwrap_or_default();
    let token = rooms.issue_token(label);
    Ok(Json(json!({ "ok": true, "token": token })))
}

/// 吊销客户端令牌。
async fn revoke_token(
    State(rooms): State<Rooms>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    check_admin(&rooms, &headers, true)?;
    if rooms.revoke_token(&token) {
        Ok(Json(json!({ "ok": true })))
    } else {
        Err((StatusCode::NOT_FOUND, "令牌不存在".into()))
    }
}

/// 令牌列表（含完整令牌值——管理员要复制分发）。
async fn tokens_list(
    State(rooms): State<Rooms>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    check_admin(&rooms, &headers, false)?;
    Ok(Json(json!({
        "tokens": rooms
            .tokens_list()
            .into_iter()
            .map(|(token, label)| json!({ "token": token, "label": label }))
            .collect::<Vec<_>>(),
    })))
}
