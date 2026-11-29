//! netroom 联机线程：[`LockstepSession`] 泵。
//!
//! 会话住在专用 tokio 线程（Session 非 Send 友好、不阻塞 bevy 主线程），
//! 与渲染侧经双向 mpsc 通信：
//! - `NetEv::Tick` 上行：聚合帧（全员输入）→ bevy 按帧驱动确定性模拟；
//! - `NetCmd::Submit` 下行：应用模拟完 `played_tick` 后提交下一份本地
//!   输入（SDK 映射到 `played + input_delay` 上线）；
//! - `NetCmd::Report` 下行：desync 状态哈希上报。
//!
//! 关键次序：**host 在 guest 加入聚合表之前绝不提交首个输入**——
//! 零 guest 时提交会让 host 立即出首帧（`started` 置位），此后加入的
//! 玩家不再进输入聚合表，永远等不到他的输入。而 `handle_join` 开局前
//! 入表返回 `None`（app 层拿不到事件），所以这里在泵循环里对比
//! [`LockstepSession::player_peers`] 发现新玩家后向上发 `PeerJoined`，
//! host 收到才开始 bootstrap。

use std::time::Duration;

use tokio::sync::mpsc;

use netroom_core::{LockstepConfig, LockstepEvent, LockstepSession, RoomGuest, RoomHost};

const APP_ID: &str = "gold-miner";
const VERSION: &str = "0.1";

/// 黄金矿工的 lockstep 参数：30Hz 足够（输入只有发射键，节奏游戏）；
/// lag_tolerance 30 = 断流 1 秒才踢；hash_every 30 = 每秒一次 desync
/// 检查点。
pub fn lockstep_cfg() -> LockstepConfig {
    LockstepConfig {
        tick_hz: crate::sim::TICK_HZ,
        input_delay: 2,
        max_input_bytes: 8,
        lag_tolerance: 30,
        hash_every: crate::sim::HASH_EVERY,
        ..Default::default()
    }
}

#[derive(Debug)]
pub enum Mode {
    Host,
    Join(String),
}

#[derive(Debug)]
pub enum NetCmd {
    /// 应用模拟完 `played` 后提交下一份本地输入（bit0 = 发射）。
    Submit {
        played: u64,
        input: u8,
    },
    /// 状态哈希上报（desync 检测）。
    Report {
        played: u64,
        hash: u64,
    },
    Stop,
}

#[derive(Debug)]
pub enum NetEv {
    /// 房间就绪（host = 建房完成，guest = 加入成功）。
    Ready {
        code: String,
        my_idx: u16,
    },
    /// 输入聚合表新成员（host 才会收到；guest 加入聚合表即开局信号）。
    PeerJoined(u16),
    /// 聚合帧：全员输入，双端收到完全一致的内容。
    Tick {
        inputs: Vec<(u16, Vec<u8>)>,
    },
    /// 对端输入迟滞（垫帧中，仅供 UI 提示）。
    PeerLagging(u16),
    /// 状态哈希比对不一致。
    Desync {
        tick: u64,
        idx: u16,
    },
    PeerDropped(u16),
    Closed,
    Failed(String),
}

/// 拉起联机线程，返回（命令口，事件口）。
pub type CmdSender = mpsc::Sender<NetCmd>;
pub type EvReceiver = mpsc::Receiver<NetEv>;

pub fn spawn_net(server: String, mode: Mode) -> (CmdSender, EvReceiver) {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<NetCmd>(256);
    let (ev_tx, ev_rx) = mpsc::channel::<NetEv>(256);
    std::thread::Builder::new()
        .name("goldminer-net".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ev_tx.blocking_send(NetEv::Failed(format!("tokio: {e}")));
                    return;
                }
            };
            rt.block_on(async move {
                let run = async {
                    // 输入聚合表快照（探测新成员用）。
                    let mut known_peers = std::collections::BTreeSet::<u16>::new();
                    let mut session = match mode {
                        Mode::Host => {
                            // max_players = 2：双人游戏。语义按「含 host」
                            // 理解正好留 1 个 guest 席；若实现按纯 guest 席
                            // 计数则第三人可多占一席，不影响双人玩法（输入
                            // 聚合只认 idx 0/1）。实测传 1 会把首名 guest
                            // 顶掉（409 房间已满），故不用 1。
                            let (host, code) = RoomHost::host_via_server(
                                &server,
                                None,
                                APP_ID,
                                VERSION,
                                None,
                                2,
                                false,
                                None,
                                netroom_core::RoomCaps::default(),
                                || {},
                            )
                            .await?;
                            let session = LockstepSession::new_host(host, lockstep_cfg());
                            let _ = ev_tx.send(NetEv::Ready { code, my_idx: 0 }).await;
                            session
                        }
                        Mode::Join(code) => {
                            let guest = RoomGuest::join_via_server(
                                &server, None, &code, APP_ID, VERSION, None, None,
                            )
                            .await?;
                            let my_idx = guest.idx();
                            let session = LockstepSession::new_guest(guest, lockstep_cfg());
                            let _ = ev_tx.send(NetEv::Ready { code, my_idx }).await;
                            session
                        }
                    };
                    loop {
                        let mut stopped = false;
                        // recv 无事件时内部自旋、永不返回，外层必须加超时
                        // 才能轮到 player_peers 探测（见下）。recv 取消安全
                        // （flush/出队副作用均原子完成，anyemu 同款模式）。
                        let ev = tokio::select! {
                            cmd = cmd_rx.recv() => match cmd {
                                Some(NetCmd::Submit { played, input }) => {
                                    session.submit_local_input(played, vec![input]);
                                    None
                                }
                                Some(NetCmd::Report { played, hash }) => {
                                    session.report_hash(played, hash);
                                    None
                                }
                                Some(NetCmd::Stop) | None => {
                                    stopped = true;
                                    None
                                }
                            },
                            ev = tokio::time::timeout(Duration::from_millis(100), session.recv()) => {
                                match ev {
                                    Ok(Some(LockstepEvent::Tick { inputs, .. })) => {
                                        Some(NetEv::Tick { inputs })
                                    }
                                    Ok(Some(LockstepEvent::PeerLagging { idx })) => {
                                        Some(NetEv::PeerLagging(idx))
                                    }
                                    Ok(Some(LockstepEvent::Desync { tick, idx })) => {
                                        Some(NetEv::Desync { tick, idx })
                                    }
                                    Ok(Some(LockstepEvent::PeerDropped { idx })) => {
                                        Some(NetEv::PeerDropped(idx))
                                    }
                                    Ok(Some(LockstepEvent::Closed)) | Ok(None) => {
                                        let _ = ev_tx.send(NetEv::Closed).await;
                                        return Ok::<(), netroom_core::Error>(());
                                    }
                                    // 其余事件（预测/中途加入快照类）本游戏用不到。
                                    Ok(Some(_)) => None,
                                    // 100ms 无事件：落到下面的聚合表探测。
                                    Err(_elapsed) => None,
                                }
                            }
                        };
                        if let Some(ev) = ev {
                            let _ = ev_tx.send(ev).await;
                        }
                        // 泵完一轮探测聚合表：开局前 handle_join 入表返回
                        // None（app 无事件），只能靠 player_peers 发现新玩家。
                        for idx in session.player_peers() {
                            if known_peers.insert(idx) {
                                let _ = ev_tx.send(NetEv::PeerJoined(idx)).await;
                            }
                        }
                        if stopped {
                            session.shutdown().await;
                            return Ok::<(), netroom_core::Error>(());
                        }
                    }
                };
                if let Err(e) = run.await {
                    let _ = ev_tx.send(NetEv::Failed(format!("{e}"))).await;
                }
            });
        })
        .expect("spawn goldminer-net thread");
    (cmd_tx, ev_rx)
}
