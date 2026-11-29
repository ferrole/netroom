//! 轻量排障探针：`ANYEMU_NETROOM_TRACE=<路径>` 时把关键链路事件逐行
//! 追加到该文件。与 anyemu 的 ANYEMU_INPUT_TRACE 配套——输入 trace 只
//! 能看到「提交值 vs 应用值」，看不到 SDK 内部的快照/垫帧/补发，联机
//! 分叉定位需要两侧拼起来看。
//!
//! 为什么不用 tracing：宿主（anyemu）当前没有装 subscriber，tracing
//! 输出会静默丢失；文件直写最稳。性能无关紧要——探针全部在低频路径
//! （快照、加入、垫帧首帧、补发），不在逐帧热路径上。

use std::{io::Write, path::PathBuf, sync::OnceLock, time::Instant};

fn trace_path() -> Option<&'static PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        std::env::var_os("ANYEMU_NETROOM_TRACE")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    })
    .as_ref()
}

static START: OnceLock<Instant> = OnceLock::new();

/// 记一条探针事件（带会话内秒级时间戳）。任何失败静默——排障探针
/// 永远不能影响主链路。
pub fn probe(event: &str) {
    let Some(path) = trace_path() else { return };
    let start = START.get_or_init(Instant::now);
    let ts = start.elapsed().as_secs_f64();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "[{ts:10.3}] {event}");
    }
}
