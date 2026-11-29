//! 客户端身份：进程内角色级稳定密钥。
//!
//! 背景：`Endpoint::builder(..).bind()` 每次都生成全新 [`SecretKey`]，
//! node id 随连接漂移——同一用户反复点击「加入」在服务器眼里是陌生人，
//! 信令房间成员数虚涨（旧条目要等 TTL 清扫）。
//!
//! 方案：**同一进程内同一角色共用一把密钥**（host/guest 各一把，
//! [`OnceLock`] 进程生命周期）。效果：
//! - 同进程反复建房/加入 → node id 稳定，服务器 join 可按 node 去重
//!   （幂等重回，不占新席位）；
//! - 多实例并发 / 重启进程 → 各自新密钥，互不干扰（刻意**不落盘**：
//!   两开实例共享密钥会在同房间互相顶号，双开对拍是常态场景）。

use std::sync::OnceLock;

use iroh::{SecretKey, endpoint::Endpoint};

/// 取某角色的进程级密钥（首次调用时生成，之后固定）。
fn role_key(role: &'static str) -> SecretKey {
    static HOST: OnceLock<SecretKey> = OnceLock::new();
    static GUEST: OnceLock<SecretKey> = OnceLock::new();
    let cell = match role {
        "host" => &HOST,
        _ => &GUEST,
    };
    cell.get_or_init(SecretKey::generate).clone()
}

/// 进程级稳定身份的 N0 preset endpoint（host 侧：注册 ALPN）。
pub(crate) async fn bind_host_endpoint() -> Result<Endpoint, crate::Error> {
    let endpoint = Endpoint::builder(iroh::endpoint::presets::N0)
        .secret_key(role_key("host"))
        .alpns(vec![crate::ALPN.to_vec()])
        .bind()
        .await
        .map_err(|e| crate::Error::Iroh(e.to_string()))?;
    endpoint.online().await;
    Ok(endpoint)
}

/// 进程级稳定身份的 N0 preset endpoint（guest 侧：纯拨号，无需 ALPN）。
pub(crate) async fn bind_guest_endpoint() -> Result<Endpoint, crate::Error> {
    let endpoint = Endpoint::builder(iroh::endpoint::presets::N0)
        .secret_key(role_key("guest"))
        .bind()
        .await
        .map_err(|e| crate::Error::Iroh(e.to_string()))?;
    endpoint.online().await;
    Ok(endpoint)
}
