//! Web 版联机桩：iroh/tokio 传输栈无法在 wasm 运行，保留与原生一致的
//! 公开 API（`Mode`/`NetCmd`/`NetEv`/通道类型），`spawn_net` 立即回
//! 「暂不支持联机」错误——游戏主体代码零改动，Web 版可玩本地双人。

use std::sync::{Mutex, mpsc};

#[derive(Debug)]
pub enum Mode {
    Host,
    Join(String),
}

#[derive(Debug)]
pub enum NetCmd {
    Submit { played: u64, input: u8 },
    Report { played: u64, hash: u64 },
    Stop,
}

#[derive(Debug)]
pub enum NetEv {
    Ready { code: String, my_idx: u16 },
    PeerJoined(u16),
    Tick { inputs: Vec<(u16, Vec<u8>)> },
    PeerLagging(u16),
    Desync { tick: u64, idx: u16 },
    PeerDropped(u16),
    Closed,
    Failed(String),
}

pub type CmdSender = mpsc::Sender<NetCmd>;
/// std Receiver 是 !Sync，Resource 要求 Sync → 用 Mutex 包一层
/// （wasm 单线程，锁无竞争）。
pub type EvReceiver = Mutex<mpsc::Receiver<NetEv>>;

pub fn spawn_net(_server: String, _mode: Mode) -> (CmdSender, EvReceiver) {
    // 无界通道：发送端随 Game 存活，错误事件立即投递。
    let (cmd_tx, _cmd_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    let _ = ev_tx.send(NetEv::Failed(
        "Web 版暂不支持联机，请在桌面端体验（本地双人可玩）".into(),
    ));
    (cmd_tx, Mutex::new(ev_rx))
}
