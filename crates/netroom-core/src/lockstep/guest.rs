//! lockstep guest 侧方法：FRAME 帧接收（乱序缓冲 + 连续解码 + 事件
//! 产出）、预测模式本地步进与回滚数据组装、中途加入快照接收重组。
//!
//! 输入 / ACK / hash 的实际发送留在 mod.rs 的 flush_pending_sends。

use std::{collections::BTreeMap, time::Duration};

use super::{LockstepEvent, Side, SnapRx, codec::decode_frame};

/// guest 预同步帧缓冲上限（再大追不动了，丢最旧靠 ACK 补）。
const PRESYNC_BUF_MAX: usize = 1024;

impl super::LockstepSession {
    // ---------- 帧接收（guest）：乱序缓冲 + 连续解码 + ACK ----------

    pub(super) fn handle_frame(&mut self, payload: Vec<u8>) -> Option<LockstepEvent> {
        if payload.len() < 10 {
            return None;
        }
        let tick = u64::from_le_bytes(payload[1..9].try_into().unwrap());
        let pre_sync = self.pre_sync.is_some();
        if tick < self.next_wire_tick {
            crate::trace::probe(&format!(
                "FRAME dup/drop: tick={tick} next_wire_tick={}",
                self.next_wire_tick
            ));
            return None; // 重复帧
        }
        if self.frame_buf.len() >= PRESYNC_BUF_MAX {
            // 溢出丢最旧（ACK 会补发缺的）。
            if let Some(oldest) = self.frame_buf.keys().next().copied() {
                self.frame_buf.remove(&oldest);
            }
        }
        self.frame_buf.insert(tick, payload);
        if pre_sync {
            return None; // 快照加载前不解码不追帧
        }
        self.drain_frames()
    }

    /// 从 frame_buf 按连续序解码产出事件（可能多帧），事件入 out 队列，
    /// 返回首个给 recv。
    fn drain_frames(&mut self) -> Option<LockstepEvent> {
        let mut first: Option<LockstepEvent> = None;
        let mut rolled_back_from: Option<u64> = None;
        while let Some(payload) = self.frame_buf.get(&self.next_wire_tick) {
            let Some(inputs) = decode_frame(payload, self.proto, &self.prev_frame_inputs) else {
                break;
            };
            self.frame_buf.remove(&self.next_wire_tick);
            let tick = self.next_wire_tick;
            self.prev_frame_inputs = inputs.clone();
            self.next_wire_tick = tick + 1;
            // 先抓「本端步进时用的（可能是预测的）输入」，confirm 会覆盖。
            let previously_used = self.used_inputs.get(&tick).cloned();
            self.confirm_inputs(tick, &inputs);
            // 清除 ≤ tick 的未确认输入重发项。
            let confirmed: Vec<u64> = self
                .pending_inputs
                .range(..=tick)
                .map(|(t, _)| *t)
                .collect();
            for t in confirmed {
                self.pending_inputs.remove(&t);
            }
            if self.cfg.max_rollback_frames > 0 && matches!(self.side, Side::Guest(_)) {
                // 预测模式：帧迟到时与本地已用输入比对，不一致触发回滚；
                // 已超出修正窗口（无本端已用记录）则只能报丢弃。
                if tick < self.local_tick {
                    match previously_used {
                        Some(used) if used != inputs => {
                            rolled_back_from =
                                Some(rolled_back_from.map_or(tick, |f: u64| f.min(tick)));
                        }
                        None => {
                            let ev = LockstepEvent::CorrectionDropped { tick };
                            if first.is_none() {
                                first = Some(ev);
                            } else {
                                self.out.push_back(ev);
                            }
                        }
                        _ => {}
                    }
                }
                self.latest_extend(&inputs);
            }
            let ev = LockstepEvent::Tick { tick, inputs };
            if first.is_none() {
                first = Some(ev);
            } else {
                self.out.push_back(ev);
            }
        }
        // 预测模式：把确认内容写回 used_inputs，构造回滚区间。
        if let Some(from) = rolled_back_from {
            let to = self.local_tick.saturating_sub(1);
            let mut map = BTreeMap::new();
            for (t, ins) in self.used_inputs.range(from..=to) {
                map.insert(*t, ins.clone());
            }
            let ev = LockstepEvent::Rollback {
                from,
                to,
                inputs: map,
            };
            if first.is_none() {
                first = Some(ev);
            } else {
                self.out.push_back(ev);
            }
        }
        self.note_ack();
        first
    }

    /// 预测模式：帧确认内容并入 used_inputs / latest_inputs。
    fn confirm_inputs(&mut self, tick: u64, inputs: &[(u16, Vec<u8>)]) {
        if self.cfg.max_rollback_frames == 0 {
            return;
        }
        let keep_from = tick.saturating_sub(u64::from(self.cfg.max_rollback_frames) + 8);
        self.used_inputs.insert(tick, inputs.to_vec());
        while let Some(oldest) = self.used_inputs.keys().next().copied() {
            if oldest < keep_from {
                self.used_inputs.pop_first();
            } else {
                break;
            }
        }
        // 确认帧刷新预测源（任何确认都更新「最近已知输入」）。
        for (idx, input) in inputs {
            self.latest_inputs.insert(*idx, input.clone());
        }
    }

    // ---------- 预测模式（guest）：本地步进 + 预测 ----------

    pub(super) fn step_predicted(&mut self) -> Option<LockstepEvent> {
        let t = self.local_tick;
        let period = Duration::from_micros(1_000_000 / self.cfg.tick_hz.max(1) as u64);
        self.next_step_at += period;
        // 严重掉队兜底：帧缓冲远超回滚窗口说明本端步进太慢，快进到
        // 最新缓冲帧（跳过的 tick 由应用按 Checkpoint 缺失自行处理）。
        let newest = self.frame_buf.keys().next_back().copied();
        if let Some(newest) = newest
            && newest > t + u64::from(self.cfg.max_rollback_frames) + 16
        {
            self.local_tick = newest;
            self.next_wire_tick = self.next_wire_tick.max(newest);
            return None;
        }
        // 组装本 tick 输入：帧确认值优先，缺失者预测。
        let mut inputs: Vec<(u16, Vec<u8>)> = Vec::new();
        let mut predicted: Vec<u16> = Vec::new();
        if let Some(confirmed) = self.used_inputs.get(&t) {
            inputs = confirmed.clone();
        } else {
            if let Some(own) = self.local_pending.get(&(t + u64::from(self.input_delay))) {
                inputs.push((self.my_idx, own.clone()));
            } else if let Some(own) = self.latest_inputs.get(&self.my_idx) {
                inputs.push((self.my_idx, own.clone()));
            } else {
                inputs.push((self.my_idx, Vec::new()));
            }
            predicted.push(self.my_idx);
            // 预测模式的 wire_base=0：其他玩家不在 local_pending，
            // 用最近确认值。
            for idx in self.remote_idxs() {
                if let Some(last) = self.latest_inputs.get(&idx) {
                    inputs.push((idx, last.clone()));
                } else {
                    inputs.push((idx, Vec::new()));
                }
                predicted.push(idx);
            }
            inputs.sort_by_key(|(i, _)| *i);
            predicted.sort_unstable();
        }
        self.used_inputs.insert(t, inputs.clone());
        let keep_from = t.saturating_sub(u64::from(self.cfg.max_rollback_frames) + 8);
        while self
            .used_inputs
            .keys()
            .next()
            .copied()
            .is_some_and(|k| k < keep_from)
        {
            self.used_inputs.pop_first();
        }
        self.local_tick += 1;
        // Checkpoint 必须先于 Step 送达（应用先存快照再模拟）。
        self.out.push_back(LockstepEvent::Step {
            tick: t,
            inputs,
            predicted,
        });
        Some(LockstepEvent::Checkpoint { tick: t })
    }

    /// 预测模式 guest 的远端玩家列表（不含自己）。
    fn remote_idxs(&self) -> Vec<u16> {
        match &self.side {
            Side::Host(_) => self.guests.keys().copied().collect(),
            Side::Guest(room) => room
                .peers()
                .iter()
                .filter(|p| p.idx != self.my_idx && !p.observer)
                .map(|p| p.idx)
                .collect(),
        }
    }

    // ---------- 中途加入快照 ----------

    pub(super) fn handle_snapshot(&mut self, from: u16, payload: Vec<u8>) -> Option<LockstepEvent> {
        if payload.len() < 13 || from != 0 {
            return None;
        }
        let from_tick = u64::from_le_bytes(payload[1..9].try_into().unwrap());
        let cnt = u16::from_le_bytes(payload[9..11].try_into().unwrap());
        let seq = u16::from_le_bytes(payload[11..13].try_into().unwrap());
        let chunk = payload[13..].to_vec();
        let rx = self.pre_sync.get_or_insert(SnapRx {
            from_tick,
            cnt,
            chunks: vec![None; cnt as usize],
            got: 0,
        });
        if rx.from_tick != from_tick || rx.cnt != cnt {
            return None; // 混入别的快照，丢弃
        }
        let seq = seq as usize;
        if seq >= rx.chunks.len() || rx.chunks[seq].is_some() {
            return None;
        }
        rx.chunks[seq] = Some(chunk);
        rx.got += 1;
        if rx.got < rx.chunks.len() {
            return None;
        }
        // 重组完成：解压 → 设置同步点 → 通知应用加载。
        let rx = self.pre_sync.take().unwrap();
        let compressed: Vec<u8> = rx
            .chunks
            .into_iter()
            .flatten()
            .collect::<Vec<Vec<u8>>>()
            .concat();
        let snapshot = zstd::stream::decode_all(&compressed[..]).ok()?;
        crate::trace::probe(&format!(
            "SNAP applied: from_tick={} cnt={cnt} bytes={} (wire_base 更新，此后输入标签平移 +{from_tick})",
            rx.from_tick,
            snapshot.len()
        ));
        self.wire_base = rx.from_tick;
        self.next_wire_tick = rx.from_tick;
        self.local_tick = rx.from_tick;
        self.frame_buf.retain(|t, _| *t >= rx.from_tick);
        // 快照加载前的本地输入标签基于旧基偏移，作废重对齐。
        self.local_pending.clear();
        // ACK 确认追帧起点，host 把该玩家转正（flush 时上线）。
        self.snap_ack_pending = Some(rx.from_tick);
        // 同步点已就位：立即追放缓冲帧（事件排在快照事件之后）。
        if let Some(d) = self.drain_frames() {
            self.out.push_back(d);
        }
        Some(LockstepEvent::LateJoinSnapshot {
            from_tick: rx.from_tick,
            snapshot,
        })
    }
}
