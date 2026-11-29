//! 数据面线协议 v1：二进制帧编解码。
//!
//! ```text
//! [kind u8][target u16 BE][channel u8][len u16 BE][payload…]
//! ```
//!
//! 控制/房间事件帧（HELLO/WELCOME/PEER_*）的 payload 为 JSON；
//! DATA 的 payload 为不透明字节，由游戏自定义。

use iroh::endpoint::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// iroh ALPN 标识。host 侧注册、guest 侧连接时声明。
pub const ALPN: &[u8] = b"netroom/1";

/// 广播目标：所有其他 peer（host 负责展开）。
pub const BROADCAST: u16 = u16::MAX;

/// channel 预留值。M0 只有 RELIABLE（QUIC 双向流，天然可靠有序）。
pub mod channel {
    /// 可靠有序通道（QUIC 双向流）。
    pub const RELIABLE: u8 = 1;
    /// 预留：非可靠通道（后续经 QUIC datagram 落地）。
    pub const UNRELIABLE: u8 = 2;
}

/// 帧类型字节。
mod kind {
    pub const HELLO: u8 = 1;
    pub const WELCOME: u8 = 2;
    pub const DATA: u8 = 3;
    pub const PEER_JOINED: u8 = 4;
    pub const PEER_LEFT: u8 = 5;
}

/// 房间成员角色。player 参与输入聚合；observer 只收帧不发输入
/// （观战）。HELLO 声明，host 记入成员表广播。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    #[serde(rename = "player")]
    Player,
    #[serde(rename = "observer")]
    Observer,
}

impl Role {
    pub fn is_observer(self) -> bool {
        self == Role::Observer
    }
}

/// 房间成员信息。`meta` 为游戏自定义的任意 JSON 字符串（玩家名等）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub idx: u16,
    #[serde(default)]
    pub meta: Option<String>,
    /// 观察者只收帧不参与输入聚合（缺省 false，兼容旧协议）。
    #[serde(default)]
    pub observer: bool,
}

/// 线协议帧。
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    /// guest → host，连接后首帧，携带玩家元数据与协议版本/角色。
    Hello {
        meta: Option<String>,
        proto: u32,
        role: Option<Role>,
    },
    /// host → guest，握手应答：分配的 idx、当前成员表与协商版本。
    Welcome {
        you: u16,
        peers: Vec<PeerInfo>,
        proto: u32,
    },
    /// 数据帧。`target` 为目的 idx（转发后由 host 改写为来源 idx）。
    Data {
        target: u16,
        channel: u8,
        payload: Vec<u8>,
    },
    /// host → 全体，新成员加入。
    PeerJoined(PeerInfo),
    /// host → 全体，成员离开（含掉线）。
    PeerLeft { idx: u16, reason: Option<String> },
}

impl Frame {
    /// 编码为完整线协议字节。
    pub fn encode(&self) -> Vec<u8> {
        let (kind, target, chan, payload) = match self {
            Frame::Hello { meta, proto, role } => (
                kind::HELLO,
                0,
                0,
                serde_json::to_vec(&HelloPayload {
                    meta: meta.clone(),
                    proto: Some(*proto),
                    role: *role,
                })
                .expect("json"),
            ),
            Frame::Welcome {
                you,
                peers,
                proto: negotiated,
            } => (
                kind::WELCOME,
                0,
                0,
                serde_json::to_vec(&WelcomePayload {
                    you: *you,
                    peers: peers.clone(),
                    proto: Some(*negotiated),
                })
                .expect("json"),
            ),
            Frame::Data {
                target,
                channel,
                payload,
            } => (kind::DATA, *target, *channel, payload.clone()),
            Frame::PeerJoined(info) => (
                kind::PEER_JOINED,
                0,
                0,
                serde_json::to_vec(info).expect("json"),
            ),
            Frame::PeerLeft { idx, reason } => (
                kind::PEER_LEFT,
                *idx,
                0,
                serde_json::to_vec(&PeerLeftPayload {
                    reason: reason.clone(),
                })
                .expect("json"),
            ),
        };
        let mut buf = Vec::with_capacity(6 + payload.len());
        buf.push(kind);
        buf.extend_from_slice(&target.to_be_bytes());
        buf.push(chan);
        buf.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        buf.extend_from_slice(&payload);
        buf
    }

    /// 从完整线协议字节解码（单测/离线用；流上用 [`Frame::read_from`]）。
    pub fn decode(buf: &[u8]) -> Result<Frame> {
        if buf.len() < 6 {
            return Err(Error::Protocol("帧头不完整".into()));
        }
        let kind = buf[0];
        let target = u16::from_be_bytes([buf[1], buf[2]]);
        let chan = buf[3];
        let len = u16::from_be_bytes([buf[4], buf[5]]) as usize;
        let payload = &buf[6..];
        if payload.len() != len {
            return Err(Error::Protocol("payload 长度与帧头不符".into()));
        }
        match kind {
            kind::HELLO => {
                let p: HelloPayload = json(payload)?;
                Ok(Frame::Hello {
                    meta: p.meta,
                    // 旧 v1 对端不携带 proto 字段：缺席 = v1，向后兼容
                    // 的正确语义（不是降级）。
                    proto: p.proto.unwrap_or(1),
                    role: p.role,
                })
            }
            kind::WELCOME => {
                let p: WelcomePayload = json(payload)?;
                Ok(Frame::Welcome {
                    you: p.you,
                    peers: p.peers,
                    proto: p.proto.unwrap_or(1),
                })
            }
            kind::DATA => Ok(Frame::Data {
                target,
                channel: chan,
                payload: payload.to_vec(),
            }),
            kind::PEER_JOINED => Ok(Frame::PeerJoined(json(payload)?)),
            kind::PEER_LEFT => {
                let p: PeerLeftPayload = json(payload)?;
                Ok(Frame::PeerLeft {
                    idx: target,
                    reason: p.reason,
                })
            }
            _ => Err(Error::Protocol(format!("未知帧类型 {kind}"))),
        }
    }

    /// 从 QUIC 读流读取一帧。
    pub async fn read_from(recv: &mut RecvStream) -> Result<Frame> {
        let mut head = [0u8; 6];
        read_exact(recv, &mut head).await?;
        let len = u16::from_be_bytes([head[4], head[5]]) as usize;
        let mut payload = vec![0u8; len];
        if len > 0 {
            read_exact(recv, &mut payload).await?;
        }
        let mut buf = head.to_vec();
        buf.extend_from_slice(&payload);
        Frame::decode(&buf)
    }

    /// 向 QUIC 写流写入一帧。
    pub async fn write_to(&self, send: &mut SendStream) -> Result<()> {
        let buf = self.encode();
        send.write_all(&buf)
            .await
            .map_err(|e| Error::Closed(format!("{e}")))
    }
}

fn json<T: serde::de::DeserializeOwned>(payload: &[u8]) -> Result<T> {
    serde_json::from_slice(payload).map_err(|e| Error::Protocol(format!("坏 JSON: {e}")))
}

async fn read_exact(recv: &mut RecvStream, buf: &mut [u8]) -> Result<()> {
    recv.read_exact(buf)
        .await
        .map_err(|e| Error::Closed(format!("{e}")))
}

#[derive(Serialize, Deserialize)]
struct HelloPayload {
    #[serde(default)]
    meta: Option<String>,
    /// 客户端协议版本。缺省 = 1（旧版客户端），协商结果 = min(双方)。
    /// ≥2：lockstep 帧/输入走 QUIC datagram + 缺帧补发 + 帧压缩。
    #[serde(default)]
    proto: Option<u32>,
    /// 加入角色（缺省 player）。
    #[serde(default)]
    role: Option<Role>,
}

#[derive(Serialize, Deserialize)]
struct WelcomePayload {
    you: u16,
    peers: Vec<PeerInfo>,
    /// 协商出的协议版本（min(host, guest)），缺省 = 1。
    #[serde(default)]
    proto: Option<u32>,
}

#[derive(Serialize, Deserialize)]
struct PeerLeftPayload {
    #[serde(default)]
    reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(f: Frame) {
        let b = f.encode();
        assert_eq!(Frame::decode(&b).unwrap(), f);
    }

    #[test]
    fn codec_roundtrip() {
        roundtrip(Frame::Hello {
            meta: Some("玩家一".into()),
            proto: 2,
            role: None,
        });
        roundtrip(Frame::Hello {
            meta: None,
            proto: 1,
            role: Some(Role::Observer),
        });
        roundtrip(Frame::Welcome {
            you: 3,
            proto: 2,
            peers: vec![
                PeerInfo {
                    idx: 0,
                    meta: None,
                    observer: false,
                },
                PeerInfo {
                    idx: 1,
                    meta: Some("p1".into()),
                    observer: true,
                },
            ],
        });
        roundtrip(Frame::Data {
            target: BROADCAST,
            channel: channel::RELIABLE,
            payload: vec![1, 2, 3, 255],
        });
        roundtrip(Frame::Data {
            target: 7,
            channel: 42,
            payload: Vec::new(),
        });
        roundtrip(Frame::PeerJoined(PeerInfo {
            idx: 5,
            meta: Some("新玩家".into()),
            observer: false,
        }));
        roundtrip(Frame::PeerLeft {
            idx: 5,
            reason: Some("掉线".into()),
        });
    }

    #[test]
    fn decode_rejects_bad_input() {
        assert!(Frame::decode(&[]).is_err());
        assert!(Frame::decode(&[1, 2]).is_err());
        // 长度不符
        assert!(Frame::decode(&[kind::DATA, 0, 0, 1, 0, 5, 1, 2]).is_err());
        // 未知类型
        assert!(Frame::decode(&[99, 0, 0, 0, 0, 0]).is_err());
        // 坏 JSON
        assert!(Frame::decode(&[kind::HELLO, 0, 0, 0, 0, 3, b'n', b'o', b'p']).is_err());
    }

    #[test]
    fn max_payload_len() {
        let f = Frame::Data {
            target: 1,
            channel: 1,
            payload: vec![0u8; u16::MAX as usize],
        };
        let b = f.encode();
        assert_eq!(Frame::decode(&b).unwrap(), f);
    }

    /// 旧版客户端（无 proto/observer 字段）的 HELLO 解析 = 协议 1、玩家。
    #[test]
    fn legacy_hello_defaults_to_proto1_player() {
        let legacy = r#"{"meta":"旧版"}"#.to_string().into_bytes();
        let mut buf = vec![kind::HELLO, 0, 0, 0];
        buf.extend_from_slice(&(legacy.len() as u16).to_be_bytes());
        buf.extend_from_slice(&legacy);
        match Frame::decode(&buf).unwrap() {
            Frame::Hello { proto, role, .. } => {
                assert_eq!(proto, 1);
                assert_eq!(role, None);
            }
            other => panic!("期待 Hello，得到 {other:?}"),
        }
    }
}
