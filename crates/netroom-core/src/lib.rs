//! netroom-core：netroom 通用联机 SDK（Rust 客户端）。
//!
//! 架构（见 docs/NETROOM_ROADMAP.md）：HTTP 信令面 + iroh/QUIC 数据面。
//! 本 crate 当前实现 M0 数据面：星型拓扑，host 中继。
//!
//! - [`RoomHost`]：绑定 iroh endpoint 等待加入，分配 peer_idx（host = 0），
//!   负责 HELLO/WELCOME 握手、转发/广播 DATA 帧、广播房间事件
//! - [`RoomGuest`]：连接 host，交换 HELLO/WELCOME，收发 DATA 帧与房间事件
//!
//! 线协议（一条 QUIC 双向流，二进制帧）：
//!
//! ```text
//! [kind u8][target u16 BE][channel u8][len u16 BE][payload…]
//! ```
//!
//! `target` 为目的 peer_idx，[`BROADCAST`] 表示广播；host 转发时把 target
//! 改写为发送方 idx，接收方由此得知帧的来源。kind 语义见 [`frame`]。

pub mod error;
pub mod frame;
mod guest;
mod host;
mod identity;
pub mod lockstep;
pub mod signal;
pub mod sync_test;
pub mod trace;

/// 客户端库协议版本，握手协商 = min(两端版本)：
/// - 1：lockstep 帧/输入走 QUIC 可靠流（旧行为）
/// - 2：lockstep 帧走 QUIC datagram + 缺帧补发 + 帧压缩；输入走
///   datagram + 未确认重发；支持观察者、运行时输入延迟调节
pub const PROTO: u32 = 2;

/// 本机 datagram 路径强制作证（排障开关）：`ANYEMU_NETROOM_PROTO=1`
/// 时对端协商结果封顶为 v1——帧/输入全部走 QUIC 可靠流。用于区分
/// 「datagram 丢包」与「协议/逻辑」问题（2026-11-21 macOS 实测 v2
/// datagram 双向 ~50% 丢，怀疑 GSO 批量发送丢包，待此开关验证）。
pub fn negotiated_proto_cap() -> u32 {
    std::env::var("ANYEMU_NETROOM_PROTO")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v| *v >= 1)
        .unwrap_or(PROTO)
}

pub use error::{Error, Result};
pub use frame::{ALPN, BROADCAST, Frame, PeerInfo, Role, channel};
pub use guest::{GuestEvent, RoomGuest};
pub use host::{DATAGRAM_MAX, HostEvent, RoomHost};
pub use lockstep::{LockstepConfig, LockstepEvent, LockstepSession};
pub use signal::{JoinReply, RoomCaps, RoomSummary, ServerStats, SignalClient};
pub use sync_test::{SyncTestConfig, SyncTestEvent, SyncTestSession, SyncTestSim};

use iroh::{Endpoint, endpoint::Connection};

/// 连接路径摘要（每条路径的类型/对端地址/RTT，`*` = 当前选中路径）。
/// 排障用：确认流量走 iroh 直连还是公共 relay 中转。
pub(crate) fn format_conn_paths(conn: &Connection) -> String {
    let mut parts = Vec::new();
    for p in &conn.paths() {
        let kind = if p.is_ip() {
            "Direct"
        } else if p.is_relay() {
            "Relay"
        } else {
            "Custom"
        };
        parts.push(format!(
            "{}{} {} {:.0}ms",
            if p.is_selected() { "*" } else { "" },
            kind,
            p.remote_addr(),
            p.rtt().as_secs_f64() * 1000.0,
        ));
    }
    if parts.is_empty() {
        "（无路径）".to_string()
    } else {
        parts.join(" | ")
    }
}

/// 当前选中路径的 QUIC RTT（毫秒）。由 QUIC ACK 在网络层直接测量，
/// 不受应用帧泵节奏影响——浮窗延迟显示用这个，而不是应用层 PING/PONG
/// （后者要等对端模拟线程泵到才有回应，会把帧耗时算进 RTT）。
pub(crate) fn selected_path_rtt_ms(conn: &Connection) -> Option<f64> {
    for p in &conn.paths() {
        if p.is_selected() {
            let rtt = p.rtt().as_secs_f64() * 1000.0;
            return if rtt > 0.0 { Some(rtt) } else { None };
        }
    }
    None
}

/// 用 [`presets::Minimal`](iroh::endpoint::presets::Minimal) 绑定一个本地
/// endpoint（不做公网 discovery/relay），并注册 netroom ALPN。
///
/// 适用于测试与局域网直连；生产路径用 [`RoomHost::host`]（N0 preset）。
pub async fn local_endpoint() -> Result<Endpoint> {
    let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .map_err(|e| Error::Iroh(e.to_string()))?;
    Ok(endpoint)
}
