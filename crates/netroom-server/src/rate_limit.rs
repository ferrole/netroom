//! 每 IP 请求速率限制（60s 固定窗口 120 次），作为 axum 中间件生效。

use axum::{
    extract::{ConnectInfo, State},
    http::{Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::room::Rooms;

pub async fn guard(
    State(rooms): State<Rooms>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    // IP 黑名单优先于限流：直接 403，不计入限流窗口。带有效凭据
    // （信令 token / 管理密码）的请求豁免——管理员不能把自己锁死在外面。
    if rooms.is_banned(peer.ip()) && !rooms.credential_valid(req.headers()) {
        rooms.count_rejected();
        return (StatusCode::FORBIDDEN, "IP 已被拉黑").into_response();
    }
    match rooms.rate_limit(peer.ip()) {
        Ok(()) => next.run(req).await,
        Err(msg) => {
            rooms.count_rejected();
            (StatusCode::TOO_MANY_REQUESTS, msg).into_response()
        }
    }
}
