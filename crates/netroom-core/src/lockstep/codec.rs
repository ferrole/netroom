//! lockstep 线上编解码：kind 常量 + DATA 通道 payload 的编解码函数。
//!
//! 线格式契约（kind 从 40 起，应用自定义 kind 请避开 40..50）：
//! ```text
//! INPUT(40) guest→host:  [tick u64][input bytes]
//! FRAME(41) host→全体:   v1: [tick u64][n u8]（[idx u16][len u16][input]×n）
//!                        v2: [tick u64][n u8]（[idx u16][flags u8]（len u16+input)? ×n）
//! HASH(42) 双向:         [tick u64][hash u64]
//! DESYNC(43) host→全体:  [tick u64][idx u16]
//! DROP(44) host→全体:    （drop_peer 内联编码）
//! ACK(45) guest→host:    [contiguous u64]
//! SNAP(48) host→guest:   [from_tick u64][cnt u16][seq u16][chunk]
//! SNAP_ACK(49) guest→host: [from_tick u64]
//! ```
//! v2 = FRAME 的「与上一帧同值省略」增量格式（proto≥2）。

/// lockstep 专用帧 kind（应用自定义 kind 请避开 40..50）。
pub(super) mod kind {
    pub const INPUT: u8 = 40;
    pub const FRAME: u8 = 41;
    pub const HASH: u8 = 42;
    pub const DESYNC: u8 = 43;
    pub const DROP: u8 = 44;
    pub const ACK: u8 = 45;
    pub const SNAP: u8 = 48;
    pub const SNAP_ACK: u8 = 49;
}

/// FRAME v2 的「与上一帧同值」标志位。
const FLAG_SAME: u8 = 0x01;

// ---------- 线上编码 ----------

pub(super) fn encode_input(tick: u64, input: &[u8]) -> Vec<u8> {
    let mut b = vec![kind::INPUT];
    b.extend_from_slice(&tick.to_le_bytes());
    b.extend_from_slice(input);
    b
}

/// FRAME 编码。proto≥2 且给了上一帧输入集时用 v2 增量格式（同值省略
/// 字节）；否则 v1 全量格式。
pub(super) fn encode_frame(
    tick: u64,
    inputs: &[(u16, Vec<u8>)],
    prev: Option<&[(u16, Vec<u8>)]>,
    proto: u32,
) -> Vec<u8> {
    let mut b = vec![kind::FRAME];
    b.extend_from_slice(&tick.to_le_bytes());
    b.push(inputs.len() as u8);
    let v2 = proto >= 2;
    for (idx, input) in inputs {
        b.extend_from_slice(&idx.to_le_bytes());
        let same = v2
            && prev
                .and_then(|p| p.iter().find(|(pi, _)| pi == idx))
                .is_some_and(|(_, pb)| pb == input);
        if same {
            b.push(FLAG_SAME);
        } else {
            if v2 {
                b.push(0);
            }
            b.extend_from_slice(&(input.len() as u16).to_le_bytes());
            b.extend_from_slice(input);
        }
    }
    b
}

/// FRAME 解码（按自身协议版本），`prev` 为上一帧输入集（v2 基准）。
pub(super) fn decode_frame(
    payload: &[u8],
    proto: u32,
    prev: &[(u16, Vec<u8>)],
) -> Option<Vec<(u16, Vec<u8>)>> {
    if payload.len() < 10 {
        return None;
    }
    let _tick = u64::from_le_bytes(payload[1..9].try_into().ok()?);
    let n = payload[9] as usize;
    let v2 = proto >= 2;
    let mut off = 10;
    let mut inputs = Vec::with_capacity(n);
    for _ in 0..n {
        if off + 3 > payload.len() {
            return None;
        }
        let idx = u16::from_le_bytes(payload[off..off + 2].try_into().ok()?);
        off += 2;
        if v2 {
            let flags = payload[off];
            off += 1;
            if flags & FLAG_SAME != 0 {
                let same = prev.iter().find(|(pi, _)| *pi == idx)?.1.clone();
                inputs.push((idx, same));
                continue;
            }
        }
        if off + 2 > payload.len() {
            return None;
        }
        let len = u16::from_le_bytes(payload[off..off + 2].try_into().ok()?) as usize;
        off += 2;
        if off + len > payload.len() {
            return None;
        }
        inputs.push((idx, payload[off..off + len].to_vec()));
        off += len;
    }
    Some(inputs)
}

pub(super) fn encode_hash(tick: u64, hash: u64) -> Vec<u8> {
    let mut b = vec![kind::HASH];
    b.extend_from_slice(&tick.to_le_bytes());
    b.extend_from_slice(&hash.to_le_bytes());
    b
}

pub(super) fn encode_desync(tick: u64, idx: u16) -> Vec<u8> {
    let mut b = vec![kind::DESYNC];
    b.extend_from_slice(&tick.to_le_bytes());
    b.extend_from_slice(&idx.to_le_bytes());
    b
}

pub(super) fn encode_ack(contiguous: u64) -> Vec<u8> {
    let mut b = vec![kind::ACK];
    b.extend_from_slice(&contiguous.to_le_bytes());
    b
}

pub(super) fn encode_snap_at(from_tick: u64, seq: u16, cnt: u16, chunk: Vec<u8>) -> Vec<u8> {
    let mut b = vec![kind::SNAP];
    b.extend_from_slice(&from_tick.to_le_bytes());
    b.extend_from_slice(&cnt.to_le_bytes());
    b.extend_from_slice(&seq.to_le_bytes());
    b.extend_from_slice(&chunk);
    b
}

pub(super) fn encode_snap_ack(from_tick: u64) -> Vec<u8> {
    let mut b = vec![kind::SNAP_ACK];
    b.extend_from_slice(&from_tick.to_le_bytes());
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_shape() {
        let inputs = vec![(0u16, vec![1u8, 2]), (3u16, vec![9u8; 5])];
        let b = encode_frame(42, &inputs, None, 1);
        assert_eq!(b[0], kind::FRAME);
        assert_eq!(u64::from_le_bytes(b[1..9].try_into().unwrap()), 42);
        assert_eq!(b[9], 2);
        let out = decode_frame(&b, 1, &[]).unwrap();
        assert_eq!(out, inputs);
    }

    #[test]
    fn frame_v2_delta_roundtrip() {
        let prev = vec![(0u16, vec![1u8, 2]), (3u16, vec![9u8; 5])];
        // idx0 同值，idx3 变值。
        let cur = vec![(0u16, vec![1u8, 2]), (3u16, vec![7u8; 5])];
        let b = encode_frame(43, &cur, Some(&prev), 2);
        let out = decode_frame(&b, 2, &prev).unwrap();
        assert_eq!(out, cur);
        // 同值帧应显著小于全量帧。
        let same = vec![(0u16, vec![1u8, 2]), (3u16, vec![9u8; 5])];
        let b_same = encode_frame(44, &same, Some(&prev), 2);
        let b_full = encode_frame(44, &same, None, 1);
        assert!(b_same.len() < b_full.len());
        // 同值省略后解码回原值。
        assert_eq!(decode_frame(&b_same, 2, &prev).unwrap(), same);
    }

    #[test]
    fn frame_v1_on_v2_decoder_rejected_gracefully() {
        // v1 帧（无 flags 字节）喂给 v2 解码器：idx0 flags 位落在 len
        // 高字节——要么解码失败要么值不对，但绝不 panic。
        let inputs = vec![(0u16, vec![1u8, 2])];
        let b = encode_frame(1, &inputs, None, 1);
        let _ = decode_frame(&b, 2, &[]);
    }

    #[test]
    fn snap_encoding_roundtrip() {
        let b = encode_snap_at(777, 2, 5, vec![9u8; 11]);
        assert_eq!(b[0], kind::SNAP);
        assert_eq!(u64::from_le_bytes(b[1..9].try_into().unwrap()), 777);
        assert_eq!(u16::from_le_bytes(b[9..11].try_into().unwrap()), 5);
        assert_eq!(u16::from_le_bytes(b[11..13].try_into().unwrap()), 2);
        assert_eq!(&b[13..], &[9u8; 11]);
    }
}
