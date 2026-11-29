//! host 侧：星型拓扑的中继房间。
//!
//! host 绑定 iroh endpoint 等待 guest 连接，分配 peer_idx（host 固定 0，
//! guest 从 1 递增），完成 HELLO/WELCOME 握手，之后逐帧转发：
//! guest 的 DATA 帧按 `target` 路由（[`BROADCAST`] 展开给其他 guest
//! 并送达 host 自己），host 自己的 send/broadcast 经各 guest 的出站
//! 队列投递。guest 掉线（读流结束）由 reader 任务检测并广播 PEER_LEFT。

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
};

use iroh::{
    Endpoint, EndpointAddr,
    endpoint::{Connection, Incoming},
};
use tokio::sync::mpsc;

use crate::{
    Result,
    frame::{BROADCAST, Frame, PeerInfo},
};

/// host 应用侧收到的事件。
#[derive(Debug, Clone)]
pub enum HostEvent {
    /// 新 guest 完成握手并进入房间。
    GuestJoined { idx: u16, meta: Option<String> },
    /// 收到 guest 的 DATA 帧（直接发给 host 或广播）。
    Data {
        from: u16,
        channel: u8,
        payload: Vec<u8>,
    },
    /// guest 离开（主动断开或掉线）。
    GuestLeft { idx: u16 },
}

/// guest 的出站队列句柄（conn 供 kick 关闭连接；dg_tx 供 datagram 出站）。
struct PeerHandle {
    meta: Option<String>,
    tx: mpsc::Sender<Frame>,
    dg_tx: mpsc::Sender<Vec<u8>>,
    conn: Connection,
    /// 协商出的协议版本（≥2 支持 datagram 帧路径）。
    proto: u32,
    /// 观察者：只收帧不参与输入聚合。
    observer: bool,
}

/// datagram 单包上限：QUIC datagram 在常见 MTU 下安全值。
pub const DATAGRAM_MAX: usize = 1200;

/// host 共享状态：成员表与事件出口。
struct HostState {
    meta: Option<String>,
    peers: Mutex<HashMap<u16, PeerHandle>>,
    next_idx: AtomicU16,
    event_tx: mpsc::Sender<HostEvent>,
}

/// host 房间。
pub struct RoomHost {
    endpoint: Endpoint,
    state: Arc<HostState>,
    event_rx: mpsc::Receiver<HostEvent>,
    /// 信令注册信息（`host_via_server*` 路径才有）：close 时向服务器
    /// 注销房间，否则房间成为「幽灵房」——心跳任务还在续命，大厅里
    /// 一直可见且可加入，直到进程退出心跳停止才被 TTL 清扫。
    pub(crate) signal: Option<(crate::signal::SignalClient, String)>,
}

/// 生产路径 endpoint：N0 preset（n0 discovery + relay）+ netroom ALPN。
/// 身份用进程级 host 密钥（见 [`crate::identity`]），node id 同进程稳定。
pub(crate) async fn bind_prod_endpoint() -> Result<Endpoint> {
    crate::identity::bind_host_endpoint().await
}

impl RoomHost {
    /// 生产路径：用 N0 preset 绑定 endpoint（n0 discovery + relay），
    /// 等待上线后开始接受连接。`ticket()` 的 node id 可经信令服务
    /// 或任何带外渠道交给 guest。
    pub async fn host(meta: Option<String>) -> Result<Self> {
        let endpoint = crate::identity::bind_host_endpoint().await?;
        Self::host_on(endpoint, meta).await
    }

    /// 用外部传入的 endpoint 起房间（测试/局域网；endpoint 需注册
    /// netroom ALPN，见 [`crate::local_endpoint`]）。
    pub async fn host_on(endpoint: Endpoint, meta: Option<String>) -> Result<Self> {
        let (event_tx, event_rx) = mpsc::channel(256);
        let state = Arc::new(HostState {
            meta: meta.clone(),
            peers: Mutex::new(HashMap::new()),
            next_idx: AtomicU16::new(1),
            event_tx,
        });
        let ep = endpoint.clone();
        let state0 = Arc::clone(&state);
        tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let state = Arc::clone(&state0);
                tokio::spawn(async move {
                    // 单个 guest 连接失败不影响房间。
                    if let Err(e) = handle_guest(state, incoming).await {
                        eprintln!("[netroom-host] guest 处理出错: {e}");
                    }
                });
            }
        });
        Ok(Self {
            endpoint,
            state,
            event_rx,
            signal: None,
        })
    }

    /// 本机地址（含 node id 与直连地址），交给 guest 连接。
    pub fn addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// node id 字符串（生产路径交给信令服务器/对方）。
    pub fn ticket(&self) -> String {
        self.endpoint.addr().id.to_string()
    }

    /// host 自身的 peer_idx，恒为 0。
    pub fn idx(&self) -> u16 {
        0
    }

    /// 当前成员表（含 host 自己）。
    pub fn peers(&self) -> Vec<PeerInfo> {
        let peers = self.state.peers.lock().unwrap();
        let mut v = vec![PeerInfo {
            idx: 0,
            meta: self.state.meta.clone(),
            observer: false,
        }];
        let mut list: Vec<(u16, &PeerHandle)> = peers.iter().map(|(i, p)| (*i, p)).collect();
        list.sort_by_key(|(i, _)| *i);
        for (i, p) in list {
            v.push(PeerInfo {
                idx: i,
                meta: p.meta.clone(),
                observer: p.observer,
            });
        }
        v
    }

    /// 指定 guest 协商出的协议版本（不存在返回 None）。
    pub fn peer_proto(&self, target: u16) -> Option<u32> {
        let peers = self.state.peers.lock().unwrap();
        peers.get(&target).map(|p| p.proto)
    }

    /// 指定 guest 是否为观察者（不存在返回 None）。
    pub fn peer_is_observer(&self, target: u16) -> Option<bool> {
        let peers = self.state.peers.lock().unwrap();
        peers.get(&target).map(|p| p.observer)
    }

    /// 向指定 guest（idx ≥ 1）发 DATA 帧。
    pub async fn send(&self, target: u16, channel: u8, payload: Vec<u8>) -> Result<()> {
        let tx = {
            let peers = self.state.peers.lock().unwrap();
            peers.get(&target).map(|p| p.tx.clone())
        };
        match tx {
            Some(tx) => {
                // 队列关闭 = guest 已断开但尚未被清理：单播尽力而为，
                // 静默丢弃（掉线成员的残余帧不构成协议错误，更不该
                // 炸掉 host 会话——掉线转等待重连依赖对局继续）。
                let _ = tx
                    .send(Frame::Data {
                        target: 0, // 接收方看到的来源是 host
                        channel,
                        payload,
                    })
                    .await;
                Ok(())
            }
            // peer 已离开：单播目标不存在 = 丢弃，不报错。
            None => Ok(()),
        }
    }

    /// 指定 guest 的连接路径摘要（Direct/Relay + RTT），排障用。
    pub fn peer_path_info(&self, target: u16) -> Option<String> {
        let peers = self.state.peers.lock().unwrap();
        peers
            .get(&target)
            .map(|p| crate::format_conn_paths(&p.conn))
    }

    /// 指定 guest 选中路径的 QUIC RTT（毫秒，网络层测量）。
    pub fn peer_selected_path_rtt_ms(&self, target: u16) -> Option<f64> {
        let peers = self.state.peers.lock().unwrap();
        peers
            .get(&target)
            .and_then(|p| crate::selected_path_rtt_ms(&p.conn))
    }

    /// 踢出指定 guest：关闭其连接，其 reader 任务随之结束并触发常规
    /// 离开清理（成员表移除 + PEER_LEFT 广播 + GuestLeft 事件）。
    /// 用于 lockstep 掉队剔除等场景。
    pub fn kick(&self, target: u16, reason: &str) -> Result<()> {
        let conn = {
            let mut peers = self.state.peers.lock().unwrap();
            peers.remove(&target).map(|p| p.conn)
        };
        match conn {
            Some(conn) => {
                conn.close(2u32.into(), reason.as_bytes());
                Ok(())
            }
            None => Err(crate::Error::Protocol(format!("peer {target} 不存在"))),
        }
    }

    /// 向所有 guest 广播 DATA 帧（host 自己不会收到）。
    pub async fn broadcast(&self, channel: u8, payload: Vec<u8>) -> Result<()> {
        broadcast_to_peers(
            &self.state,
            None,
            Frame::Data {
                target: 0,
                channel,
                payload,
            },
        );
        Ok(())
    }

    /// 非可靠定向 datagram（QUIC datagram，可能丢失/乱序，单包 ≤ [`DATAGRAM_MAX`]）。
    /// 接收方以同一 `channel` 值收到 [`HostEvent`]/
    /// [`crate::GuestEvent::Data`]，据此区分可靠/非可靠。
    pub fn send_datagram(&self, target: u16, channel: u8, payload: Vec<u8>) -> Result<()> {
        assert!(
            payload.len() <= DATAGRAM_MAX,
            "datagram 超长：{} > {}",
            payload.len(),
            DATAGRAM_MAX
        );
        // 单播尽力而为：peer 已离开（dg_tx 不存在）或队列满 = 静默
        // 丢弃，同 [`Self::send`]——掉线/退出成员不应让 host 会话报错。
        let _ = send_datagram_to(
            &self.state,
            target,
            &Frame::Data {
                target: 0, // 接收方看到的来源是 host
                channel,
                payload,
            },
        );
        Ok(())
    }

    /// 非可靠广播 datagram。
    pub fn broadcast_datagram(&self, channel: u8, payload: Vec<u8>) {
        assert!(
            payload.len() <= DATAGRAM_MAX,
            "datagram 超长：{} > {}",
            payload.len(),
            DATAGRAM_MAX
        );
        broadcast_datagrams(
            &self.state,
            None,
            &Frame::Data {
                target: 0,
                channel,
                payload,
            },
        );
    }

    /// 等待下一个事件；返回 `None` 表示房间已关闭。
    pub async fn recv(&mut self) -> Option<HostEvent> {
        self.event_rx.recv().await
    }

    /// 关闭房间与 endpoint，踢掉全部 guest。
    pub async fn close(self) {
        // 经信令创建的房间先向服务器注销（leave idx 0 = 解散，立即从
        // 大厅消失）。注销失败（网络抖动/老服务器）不阻塞本地关闭——
        // 本地心跳停止后服务器 TTL 清扫兜底。
        if let Some((signal, code)) = &self.signal {
            let _ = signal.leave(code, 0).await;
        }
        self.endpoint.close().await;
    }
}

/// 广播一帧给所有 guest（可排除一个，如帧的来源）。
/// 出站队列满时丢弃该帧（慢消费者不阻塞房间；M0 策略，后续可换成踢出）。
fn broadcast_to_peers(state: &HostState, exclude: Option<u16>, f: Frame) {
    let peers = state.peers.lock().unwrap();
    for (i, p) in peers.iter() {
        if Some(*i) != exclude {
            let _ = p.tx.try_send(f.clone());
        }
    }
}

/// 广播一个 datagram 帧（可排除来源自己；队列满静默丢帧）。
fn broadcast_datagrams(state: &HostState, exclude: Option<u16>, f: &Frame) {
    let peers = state.peers.lock().unwrap();
    for (i, p) in peers.iter() {
        if Some(*i) != exclude {
            let _ = p.dg_tx.try_send(f.encode());
        }
    }
}

/// 定向 datagram 帧。
fn send_datagram_to(state: &HostState, target: u16, f: &Frame) -> bool {
    let dest = state
        .peers
        .lock()
        .unwrap()
        .get(&target)
        .map(|p| p.dg_tx.clone());
    match dest {
        Some(dg) => {
            let _ = dg.try_send(f.encode());
            true
        }
        None => false,
    }
}

async fn handle_guest(state: Arc<HostState>, incoming: Incoming) -> Result<()> {
    let conn = incoming
        .accept()
        .map_err(|e| crate::Error::Iroh(e.to_string()))?
        .await
        .map_err(|e| crate::Error::Iroh(e.to_string()))?;
    let (mut send, mut recv) = conn
        .accept_bi()
        .await
        .map_err(|e| crate::Error::Closed(e.to_string()))?;

    // 握手：首帧必须是 HELLO。
    let hello = Frame::read_from(&mut recv).await?;
    let (meta, guest_proto, role) = match hello {
        Frame::Hello { meta, proto, role } => (meta, proto, role),
        _ => return Err(crate::Error::Protocol("首帧必须是 HELLO".into())),
    };
    // 协商 = min(本库版本, 客户端声明, 环境开关)。旧客户端缺省 1 → 走旧可靠路径。
    let negotiated = guest_proto.clamp(1, crate::negotiated_proto_cap());
    let observer = role.is_some_and(|r| r.is_observer());
    let idx = state.next_idx.fetch_add(1, Ordering::Relaxed);

    // 成员表快照（含 host）用于 WELCOME。
    let welcome_peers = {
        let peers = state.peers.lock().unwrap();
        let mut v = vec![PeerInfo {
            idx: 0,
            meta: state.meta.clone(),
            observer: false,
        }];
        for (i, p) in peers.iter() {
            v.push(PeerInfo {
                idx: *i,
                meta: p.meta.clone(),
                observer: p.observer,
            });
        }
        v.sort_by_key(|p| p.idx);
        v
    };

    let (tx, rx) = mpsc::channel(256);
    let (dg_tx, dg_rx) = mpsc::channel::<Vec<u8>>(128);
    state.peers.lock().unwrap().insert(
        idx,
        PeerHandle {
            meta: meta.clone(),
            tx: tx.clone(),
            dg_tx: dg_tx.clone(),
            conn: conn.clone(),
            proto: negotiated,
            observer,
        },
    );

    Frame::Welcome {
        you: idx,
        peers: welcome_peers,
        proto: negotiated,
    }
    .write_to(&mut send)
    .await?;

    // 通知其他 guest 与 host 应用。
    broadcast_to_peers(
        &state,
        Some(idx),
        Frame::PeerJoined(PeerInfo {
            idx,
            meta: meta.clone(),
            observer,
        }),
    );
    let _ = state
        .event_tx
        .send(HostEvent::GuestJoined { idx, meta })
        .await;

    // 出站写任务：队列关闭时干净地结束流。
    tokio::spawn(async move {
        let mut send = send;
        let mut rx = rx;
        while let Some(f) = rx.recv().await {
            if f.write_to(&mut send).await.is_err() {
                return;
            }
        }
        let _ = send.finish();
    });

    // 出站 datagram 任务：满队列/发送失败静默丢弃（非可靠语义）。
    let dg_out_conn = conn.clone();
    tokio::spawn(async move {
        let mut dg_rx = dg_rx;
        while let Some(bytes) = dg_rx.recv().await {
            if dg_out_conn.send_datagram(bytes.into()).is_err() {
                // 缓冲满或协商不支持：丢帧即可，不断连。
                crate::trace::probe("host dg 出站失败（连接不支持 datagram 或缓冲满）");
            }
        }
    });

    // 入站 datagram 读循环：与流帧同构路由，但走非可靠路径。
    let dg_state = Arc::clone(&state);
    let dg_event_tx = state.event_tx.clone();
    tokio::spawn(async move {
        loop {
            let bytes = match conn.read_datagram().await {
                Ok(b) => b,
                Err(_) => return, // 连接结束（reader 主任务负责清理）
            };
            let Ok(frame) = Frame::decode(&bytes) else {
                continue;
            };
            if let Frame::Data {
                target,
                channel,
                payload,
            } = frame
            {
                let payload = payload.to_vec();
                match target {
                    BROADCAST => {
                        // 改写 target 为来源，原样非可靠转发。
                        let fwd = Frame::Data {
                            target: idx,
                            channel,
                            payload: payload.clone(),
                        };
                        broadcast_datagrams(&dg_state, Some(idx), &fwd);
                        let _ = dg_event_tx
                            .send(HostEvent::Data {
                                from: idx,
                                channel,
                                payload,
                            })
                            .await;
                    }
                    0 => {
                        let _ = dg_event_tx
                            .send(HostEvent::Data {
                                from: idx,
                                channel,
                                payload,
                            })
                            .await;
                    }
                    t => {
                        let fwd = Frame::Data {
                            target: idx,
                            channel,
                            payload,
                        };
                        send_datagram_to(&dg_state, t, &fwd);
                    }
                }
            }
        }
    });

    // 入站读循环：按 target 路由 DATA 帧。
    loop {
        match Frame::read_from(&mut recv).await {
            Ok(Frame::Data {
                target,
                channel,
                payload,
            }) => {
                let kind = payload.first().copied().unwrap_or(0);
                let plen = payload.len();
                match target {
                    BROADCAST => {
                        broadcast_to_peers(
                            &state,
                            Some(idx),
                            Frame::Data {
                                target: idx,
                                channel,
                                payload: payload.clone(),
                            },
                        );
                        let _ = state
                            .event_tx
                            .send(HostEvent::Data {
                                from: idx,
                                channel,
                                payload,
                            })
                            .await;
                    }
                    0 => {
                        crate::trace::probe(&format!(
                            "room in: from={idx} kind={kind:02x} len={plen}"
                        ));
                        let _ = state
                            .event_tx
                            .send(HostEvent::Data {
                                from: idx,
                                channel,
                                payload,
                            })
                            .await;
                    }
                    t => {
                        let dest = state.peers.lock().unwrap().get(&t).map(|p| p.tx.clone());
                        if let Some(tx) = dest {
                            let _ = tx
                                .send(Frame::Data {
                                    target: idx,
                                    channel,
                                    payload,
                                })
                                .await;
                        }
                    }
                }
            }
            Ok(_) => {}      // guest 不应发其他帧；忽略
            Err(_) => break, // 流结束 = 离开/掉线
        }
    }

    // 清理：移出成员表并广播离开。
    state.peers.lock().unwrap().remove(&idx);
    broadcast_to_peers(&state, Some(idx), Frame::PeerLeft { idx, reason: None });
    let _ = state.event_tx.send(HostEvent::GuestLeft { idx }).await;
    Ok(())
}
