//! guest 侧：加入 host 的星型房间。

use iroh::{Endpoint, EndpointAddr, endpoint::Connection};
use tokio::sync::{Mutex, mpsc};

use crate::{
    Result,
    frame::{Frame, PeerInfo, Role},
};

/// guest 应用侧收到的事件。
#[derive(Debug, Clone)]
pub enum GuestEvent {
    /// 收到其他 peer 的 DATA 帧（`from` 由 host 改写为发送方 idx）。
    Data {
        from: u16,
        channel: u8,
        payload: Vec<u8>,
    },
    /// 新成员加入。
    PeerJoined(PeerInfo),
    /// 成员离开。
    PeerLeft { idx: u16, reason: Option<String> },
    /// 与 host 的连接断开。
    Closed,
}

/// guest 房间句柄。
pub struct RoomGuest {
    // 保活：endpoint 与连接存活期间房间才有效。
    _endpoint: Endpoint,
    _conn: Connection,
    send: Mutex<iroh::endpoint::SendStream>,
    my_idx: u16,
    peers: Vec<PeerInfo>,
    event_rx: mpsc::Receiver<GuestEvent>,
    /// 与 host 协商出的协议版本（≥2 走 datagram 帧路径）。
    proto: u32,
    /// 自身角色。
    observer: bool,
    /// 信令注册信息（`join_via_server*` 路径才有）：leave 时向服务器
    /// 注销自己的成员表项，不等心跳 TTL 清扫。
    pub(crate) signal: Option<(crate::signal::SignalClient, String)>,
    /// 房间媒体能力（`join_via_server*` 路径才有；直连/票据路径无信令
    /// = 缺省值，语音视为可用）。
    pub(crate) caps: crate::signal::RoomCaps,
}

/// 生产路径 endpoint：N0 preset（n0 discovery + relay），纯拨号侧无需注册 ALPN。
/// 身份用进程级 guest 密钥（见 [`crate::identity`]），node id 同进程稳定。
pub(crate) async fn bind_prod_endpoint() -> Result<Endpoint> {
    crate::identity::bind_guest_endpoint().await
}

impl RoomGuest {
    /// 生产路径：用 N0 preset 绑定 endpoint，经 discovery 解析 node id
    /// 并连接 host。
    pub async fn join(ticket: &str, meta: Option<String>) -> Result<Self> {
        let endpoint = crate::identity::bind_guest_endpoint().await?;
        let addr = parse_ticket(ticket)?;
        Self::join_on(endpoint, addr, meta).await
    }

    /// 用外部传入的 endpoint 连接 host（测试/局域网，地址直接给定）。
    /// `role` 缺省 player；observer 只收帧不参与输入聚合。
    pub async fn join_on_with_role(
        endpoint: Endpoint,
        addr: EndpointAddr,
        meta: Option<String>,
        role: Option<Role>,
    ) -> Result<Self> {
        let conn = endpoint
            .connect(addr, crate::ALPN)
            .await
            .map_err(|e| crate::Error::Iroh(e.to_string()))?;
        let (mut send, mut recv) = conn
            .open_bi()
            .await
            .map_err(|e| crate::Error::Closed(e.to_string()))?;

        // 握手：发 HELLO（带协议版本与角色），等 WELCOME。
        let hello = Frame::Hello {
            meta,
            proto: crate::PROTO,
            role,
        };
        hello.write_to(&mut send).await?;
        let welcome = Frame::read_from(&mut recv).await?;
        let (my_idx, peers, negotiated) = match welcome {
            Frame::Welcome { you, peers, proto } => (you, peers, proto),
            _ => return Err(crate::Error::Protocol("期待 WELCOME 帧".into())),
        };

        let (tx, event_rx) = mpsc::channel(256);

        // datagram 泵：非可靠 DATA 帧也进同一事件通道。
        let dg_conn = conn.clone();
        let dg_tx = tx.clone();
        tokio::spawn(async move {
            loop {
                let bytes = match dg_conn.read_datagram().await {
                    Ok(b) => b,
                    Err(_) => return,
                };
                let Ok(f) = Frame::decode(&bytes) else {
                    continue;
                };
                let ev = match f {
                    Frame::Data {
                        target,
                        channel,
                        payload,
                        ..
                    } => GuestEvent::Data {
                        from: target,
                        channel,
                        payload,
                    },
                    _ => continue,
                };
                if dg_tx.send(ev).await.is_err() {
                    return;
                }
            }
        });

        tokio::spawn(async move {
            loop {
                match Frame::read_from(&mut recv).await {
                    Ok(f) => {
                        let ev = match f {
                            Frame::Data {
                                target,
                                channel,
                                payload,
                                ..
                            } => GuestEvent::Data {
                                from: target,
                                channel,
                                payload,
                            },
                            Frame::PeerJoined(info) => GuestEvent::PeerJoined(info),
                            Frame::PeerLeft { idx, reason } => GuestEvent::PeerLeft { idx, reason },
                            Frame::Hello { .. } | Frame::Welcome { .. } => continue,
                        };
                        if tx.send(ev).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = tx.send(GuestEvent::Closed).await;
                        break;
                    }
                }
            }
        });

        Ok(Self {
            _endpoint: endpoint,
            _conn: conn,
            send: Mutex::new(send),
            my_idx,
            peers,
            event_rx,
            proto: negotiated,
            observer: role.is_some_and(|r| r.is_observer()),
            signal: None,
            caps: crate::signal::RoomCaps::default(),
        })
    }

    /// 用外部传入的 endpoint 连接 host（测试/局域网，地址直接给定）。
    pub async fn join_on(
        endpoint: Endpoint,
        addr: EndpointAddr,
        meta: Option<String>,
    ) -> Result<Self> {
        Self::join_on_with_role(endpoint, addr, meta, None).await
    }

    /// host 分配的自身 idx。
    pub fn idx(&self) -> u16 {
        self.my_idx
    }

    /// 与 host 协商出的协议版本（≥2：lockstep 走 datagram 帧路径）。
    pub fn proto(&self) -> u32 {
        self.proto
    }

    /// 自身是否为观察者。
    pub fn is_observer(&self) -> bool {
        self.observer
    }

    /// 房间媒体能力声明（`join_via_server*` 路径来自加入应答；直连/
    /// 票据路径为缺省值）。
    pub fn caps(&self) -> crate::signal::RoomCaps {
        self.caps
    }

    /// 与 host 的连接路径摘要（Direct/Relay + RTT），排障用。
    pub fn path_info(&self) -> String {
        crate::format_conn_paths(&self._conn)
    }

    /// 选中路径的 QUIC RTT（毫秒，网络层测量），浮窗延迟显示用。
    pub fn selected_path_rtt_ms(&self) -> Option<f64> {
        crate::selected_path_rtt_ms(&self._conn)
    }

    /// 成员表快照（由 [`RoomGuest::recv`] 随事件维护）。
    pub fn peers(&self) -> &[PeerInfo] {
        &self.peers
    }

    /// 向指定 peer（0 = host）发 DATA 帧。
    pub async fn send(&self, target: u16, channel: u8, payload: Vec<u8>) -> Result<()> {
        let kind = payload.first().copied().unwrap_or(0);
        let plen = payload.len();
        let mut send = self.send.lock().await;
        Frame::Data {
            target,
            channel,
            payload,
        }
        .write_to(&mut send)
        .await?;
        crate::trace::probe(&format!(
            "stream wrote: target={target} kind={kind:02x} len={plen}"
        ));
        Ok(())
    }

    /// 广播 DATA 帧（host 负责展开给其他 guest 与 host 自己）。
    pub async fn broadcast(&self, channel: u8, payload: Vec<u8>) -> Result<()> {
        self.send(crate::frame::BROADCAST, channel, payload).await
    }

    /// 非可靠定向 datagram（≤ [`crate::DATAGRAM_MAX`] 字节，可能丢/乱序）。
    /// 对端以同 channel 值的 Data 事件收到。
    pub fn send_datagram(&self, target: u16, channel: u8, payload: Vec<u8>) -> Result<()> {
        assert!(
            payload.len() <= crate::host::DATAGRAM_MAX,
            "datagram 超长：{} > {}",
            payload.len(),
            crate::host::DATAGRAM_MAX
        );
        let frame = Frame::Data {
            target,
            channel,
            payload,
        };
        self._conn
            .send_datagram(frame.encode().into())
            .map_err(|e| crate::Error::Closed(e.to_string()))
    }

    /// 非可靠广播 datagram。
    pub fn broadcast_datagram(&self, channel: u8, payload: Vec<u8>) -> Result<()> {
        self.send_datagram(crate::frame::BROADCAST, channel, payload)
    }

    /// 等待下一个事件；返回 `None` 表示事件通道已终止。
    pub async fn recv(&mut self) -> Option<GuestEvent> {
        let ev = self.event_rx.recv().await?;
        match &ev {
            GuestEvent::PeerJoined(info) => {
                if !self.peers.iter().any(|p| p.idx == info.idx) {
                    self.peers.push(info.clone());
                    self.peers.sort_by_key(|p| p.idx);
                }
            }
            GuestEvent::PeerLeft { idx, .. } => self.peers.retain(|p| p.idx != *idx),
            _ => {}
        }
        Some(ev)
    }

    /// 主动离开房间：结束发送流（host 读到 EOF 后广播 PEER_LEFT）并关闭
    /// 本地 endpoint。注意：iroh 的句柄被 drop 不会自动关连接，离开必须
    /// 显式调用本方法（与 WebSocket close 同理）。
    pub async fn leave(self) {
        // 经信令加入的成员先向服务器注销自己的表项（立即从成员表消失，
        // 不等心跳 TTL 清扫）。失败不阻塞——TTL 兜底。
        if let Some((signal, code)) = &self.signal {
            let _ = signal.leave(code, self.my_idx).await;
        }
        if let Ok(mut s) = self.send.try_lock() {
            let _ = s.finish();
        }
        self._endpoint.close().await;
    }
}

/// node id 字符串 → EndpointAddr（地址由 n0 discovery 解析）。
pub(crate) fn parse_ticket(ticket: &str) -> Result<EndpointAddr> {
    let id = ticket
        .trim()
        .parse::<iroh::EndpointId>()
        .map_err(|e| crate::Error::Protocol(format!("无效票据: {e}")))?;
    Ok(EndpointAddr::from_parts(id, Vec::new()))
}
