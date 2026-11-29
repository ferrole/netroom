//! 错误类型。

/// netroom SDK 统一错误。
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// iroh/QUIC 层错误（连接建立、绑定等）。
    #[error("iroh: {0}")]
    Iroh(String),
    /// 线协议违规（未知帧类型、坏 JSON、首帧不是 HELLO 等）。
    #[error("协议错误: {0}")]
    Protocol(String),
    /// 连接已断开（读流出错或对端关闭）。
    #[error("连接已关闭: {0}")]
    Closed(String),
    /// 信令服务器拒绝（401 鉴权失败 / 404 房间不存在 / 409 版本不一致或满员等）。
    #[error("服务器拒绝 ({status}): {msg}")]
    Rejected { status: u16, msg: String },
}

pub type Result<T> = std::result::Result<T, Error>;
