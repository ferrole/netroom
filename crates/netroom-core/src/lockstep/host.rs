//! lockstep host 侧方法：新成员加入分流（开局前入表 / 中途加入追帧 /
//! 踢出）、ACK 缺帧补发、中途加入快照压缩分片下发、到点出帧与按协商
//! 版本投递（proto≥2 走 datagram，否则可靠流）。

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use super::{GuestLag, LockstepEvent, Side, channel, codec::encode_frame};

/// 单次 ACK 最多补发帧数。
const ACK_RESEND_BUDGET: usize = 16;
/// 快照分片大小（DATA 帧payload 上限 64KB 内留头）。
const SNAP_CHUNK: usize = 60_000;
/// host 每 guest 输入缓存的回看窗口（tick）。
const INPUT_WINDOW: u64 = 64;

impl super::LockstepSession {
    /// 新成员加入。已开局（host 侧）：观察者直接跳过；普通玩家按
    /// `late_join` 配置走快照同步或踢出（防止 host 永等其输入）。
    pub(super) fn handle_join(&mut self, idx: u16) -> Option<LockstepEvent> {
        if !matches!(self.side, Side::Host(_)) {
            return None;
        }
        let observer = {
            let Side::Host(room) = &self.side else {
                return None;
            };
            room.peer_is_observer(idx).unwrap_or(false)
        };
        let started = self.next_wire_tick > u64::from(self.cfg.input_delay);
        if observer {
            // 已开局房间加入的观察者也需要快照（否则只能看加入点的空
            // 状态）；late_join 关闭时拿不到快照，靠应用侧限制观战入口。
            if started && self.cfg.late_join {
                return Some(LockstepEvent::LateJoinRequested { idx });
            }
            return None; // 观察者不入输入聚合表
        }
        if !started {
            self.guests.insert(
                idx,
                GuestLag {
                    inputs: BTreeMap::new(),
                    last_tick: 0,
                    padded_streak: 0,
                    flagged: false,
                    catching_up: false,
                    snap_acked: false,
                    proto: {
                        let Side::Host(room) = &self.side else {
                            unreachable!()
                        };
                        room.peer_proto(idx).unwrap_or_else(|| {
                            // None = 握手未完成/已离开：保守按 v1（可靠流
                            // + 全量帧）降级。宁慢勿断，但必须可见。
                            tracing::warn!(idx, "peer_proto 未协商，按 v1 降级");
                            1
                        })
                    },
                },
            );
            return None;
        }
        if !self.cfg.late_join {
            crate::trace::probe(&format!(
                "peer {idx} joined started room, late_join off → kick"
            ));
            // 不支持中途加入：立刻踢，防 host 永等新家输入整房卡死。
            if let Side::Host(room) = &mut self.side {
                let _ = room.kick(idx, "房局已开始，不支持中途加入");
            }
            return Some(LockstepEvent::PeerDropped { idx });
        }
        let proto = {
            let Side::Host(room) = &self.side else {
                unreachable!()
            };
            room.peer_proto(idx).unwrap_or_else(|| {
                // late-join 路径：此刻读到 None 意味着 HELLO 还没握手完，
                // v2 guest 会被永久记成 v1（无增量压缩、走可靠流）——
                // 功能不受损但性能降级，必须留痕。
                tracing::warn!(idx, "late-join 时 peer_proto 未协商，该 guest 记为 v1");
                1
            })
        };
        self.guests.insert(
            idx,
            GuestLag {
                inputs: BTreeMap::new(),
                last_tick: 0,
                padded_streak: 0,
                flagged: false,
                catching_up: true,
                snap_acked: false,
                proto,
            },
        );
        crate::trace::probe(&format!(
            "peer {idx} 加入已开局房间 → LateJoinRequested（wire={}，catching_up=true 期间其输入全部丢弃）",
            self.next_wire_tick
        ));
        Some(LockstepEvent::LateJoinRequested { idx })
    }

    // ---------- host：ACK 补发 ----------

    /// guest 报告连续水位（= 已解码的最高帧 +1）后，把 `>= 水位` 的缺帧
    /// 从历史窗口补发（仅 proto≥2 guest，datagram 同步发送）。补发帧的
    /// 增量基准同样取该 guest 的水位帧。
    pub(super) fn resend_on_ack(&mut self, from: u16, acked: u64) {
        // guest 已被剔除 → 记为 v1（无缺帧可补），正常路径不会走到。
        let g_proto = self.guests.get(&from).map(|g| g.proto).unwrap_or_else(|| {
            tracing::debug!(from, "ACK 来自不在册 guest，按 v1 跳过重发");
            1
        });
        if g_proto < 2 {
            return; // v1 走可靠流，无缺帧
        }
        crate::trace::probe(&format!(
            "ACK from {from}: watermark={acked} wire={} → 补发 ≥{acked}",
            self.next_wire_tick
        ));
        self.guest_acked.insert(from, acked);
        // 水位落在正常在途窗口内（delay=2 → 在途 2-3 帧）＝没有缺帧，
        // 不补发。此前的「≥ 水位全量补发」每个 ACK 都把在途帧重发一遍
        // （~60 ACK/s × 最多 16 帧），dup 风暴挤占 datagram 队列，加剧
        // 双向丢包。真实缺帧时水位会停在缺口处，wire-acked 拉大即触发。
        if self.next_wire_tick.saturating_sub(acked) <= 3 {
            return;
        }
        let mut budget = ACK_RESEND_BUDGET;
        for (t, inputs) in &self.frame_history {
            if *t < acked || budget == 0 {
                continue;
            }
            // 补发按序连续：首帧（t == acked）全量，其后基准 = 上一帧
            // （本补发前缀保证 guest 会先解码它）。
            let prev = if *t > acked {
                self.frame_history
                    .iter()
                    .find(|(pt, _)| *pt == t.saturating_sub(1))
                    .map(|(_, i)| i.clone())
            } else {
                None
            };
            let enc = encode_frame(*t, inputs, prev.as_deref(), 2);
            if enc.len() <= crate::host::DATAGRAM_MAX
                && let Side::Host(room) = &mut self.side
            {
                let _ = room.send_datagram(from, channel::UNRELIABLE, enc);
            }
            budget -= 1;
        }
    }

    /// 中途加入（host 侧）：向 `idx` 下发从 `from_tick` 起生效的状态
    /// 快照（SDK 负责 zstd 压缩、分片与重发；`from_tick` 通常取当前
    /// [`crate::LockstepSession::wire_tick`] + 1）。收到 SNAP_ACK 前该玩家
    /// 只被垫帧、不计落后。
    pub fn late_join_admit(&mut self, idx: u16, from_tick: u64, snapshot: Vec<u8>) {
        if !matches!(self.side, Side::Host(_)) {
            return;
        }
        crate::trace::probe(&format!(
            "late_join_admit: idx={idx} from_tick={from_tick} bytes={} (wire={})",
            snapshot.len(),
            self.next_wire_tick
        ));
        let compressed = zstd::stream::encode_all(&snapshot[..], 3).unwrap_or(snapshot);
        let mut chunks = Vec::new();
        for c in compressed.chunks(SNAP_CHUNK) {
            chunks.push(c.to_vec());
        }
        if chunks.is_empty() {
            chunks.push(Vec::new());
        }
        // 观察者不入输入聚合表：无输入追踪、无垫帧，SNAP_ACK 无需转正；
        // idx 恰好撞上已掉玩家的旧位次时也不能把观察者当玩家等输入。
        if !self.peer_is_observer(idx).unwrap_or(false)
            && let Some(g) = self.guests.get_mut(&idx)
        {
            g.catching_up = true;
            // 重连接管玩家位：回收其他玩家席。掉线判定的遗留条目
            // （PeerDropped 事件常晚到）会卡住 emit 的 complete 检查——
            // 新旧两席同时等输入，stall 宽限把双方一起清场（2026-11-21
            // 重连实测：重复加入后「连上即断」）。玩家席唯一，旧席一律
            // 由新加入者接管；观察者加入不清玩家席。
            let stale: Vec<u16> = self.guests.keys().copied().filter(|i| *i != idx).collect();
            for i in stale {
                crate::trace::probe(&format!(
                    "late_join_admit: 回收旧玩家席 {i}（由 {idx} 接管）"
                ));
                let _ = self.drop_peer(i, true);
            }
        }
        self.snapshot_out = Some((idx, from_tick, chunks, 0));
    }

    // ---------- host：到点出帧 ----------

    /// host：到点出帧。缺输入的 guest 用其最近输入垫帧并计迟到；
    /// 预测模式不等待、不剔除（帧权威 + 客户端回滚修正）。
    pub(super) async fn emit_frame(&mut self) -> Option<LockstepEvent> {
        let t = self.next_wire_tick;
        let local = self.local_pending.remove(&t);
        let Some(local) = local else {
            // 本地应用还没提交输入：整房等它（真 lockstep 语义），
            // 稍后再试。
            self.next_frame_at = Instant::now() + Duration::from_millis(2);
            return None;
        };
        let predict = self.cfg.max_rollback_frames > 0;
        let mut inputs: Vec<(u16, Vec<u8>)> = vec![(0, local)];
        let mut drop_list: Vec<u16> = Vec::new();
        let mut lag_events: Vec<u16> = Vec::new();
        let mut padded = 0u64;
        for (idx, g) in self.guests.iter_mut() {
            if let Some(exact) = g.inputs.get(&t) {
                inputs.push((*idx, exact.clone()));
                if !predict {
                    g.padded_streak = 0;
                    g.flagged = false;
                }
            } else {
                // 迟到：垫最近输入（按 tick 精确缓存 ≤ t 的最新一份）。
                let pad = g
                    .inputs
                    .range(..t)
                    .next_back()
                    .map(|(_, b)| b.clone())
                    .unwrap_or_default();
                inputs.push((*idx, pad));
                padded += 1;
                if predict || g.catching_up {
                    continue; // 预测/追帧：不计落后、不 kick
                }
                g.padded_streak += 1;
                if g.padded_streak == 1 {
                    crate::trace::probe(&format!(
                        "guest {idx} 垫帧开始 @tick {t}（此前输入前沿 last_tick={}）",
                        g.last_tick
                    ));
                }
                if !g.flagged && g.padded_streak > 1 {
                    g.flagged = true;
                    lag_events.push(*idx);
                }
                if g.padded_streak > self.cfg.lag_tolerance {
                    drop_list.push(*idx);
                }
            }
        }
        inputs.sort_by_key(|(i, _)| *i);
        // 修剪过期输入缓存（窗口外旧 tick 不再参与垫帧）。
        let cutoff = t.saturating_sub(INPUT_WINDOW);
        for g in self.guests.values_mut() {
            g.inputs.retain(|k, _| *k >= cutoff);
        }
        self.push_history(t, inputs.clone());
        self.send_frame(t, &inputs).await;
        for idx in drop_list {
            self.drop_peer(idx, true);
        }
        for idx in lag_events {
            self.out.push_back(LockstepEvent::PeerLagging { idx });
        }
        self.track_pacing(t, padded);
        self.next_wire_tick += 1;
        self.next_frame_at += self.frame_period();
        // host 应用也玩这个 tick。
        self.prune_hashes(t);
        if predict {
            // Checkpoint 必须先于 Tick 送达（应用先存快照再模拟）。
            self.out.push_back(LockstepEvent::Tick { tick: t, inputs });
            return Some(LockstepEvent::Checkpoint { tick: t });
        }
        Some(LockstepEvent::Tick { tick: t, inputs })
    }

    /// 按各 guest 协商版本投递一帧：proto≥2 走 datagram（丢包只丢单帧，
    /// ACK 补发），超长帧或 proto1 走可靠流。
    async fn send_frame(&mut self, tick: u64, inputs: &[(u16, Vec<u8>)]) {
        let targets: Vec<(u16, u32)> = self
            .guests
            .iter()
            .map(|(i, g)| (*i, g.proto))
            .chain(if matches!(self.side, Side::Host(_)) {
                // 观察者也要收帧（不在 guests 表）。
                let Side::Host(room) = &self.side else {
                    unreachable!()
                };
                room.peers()
                    .into_iter()
                    .filter(|p| p.observer)
                    .map(|p| {
                        (
                            p.idx,
                            room.peer_proto(p.idx).unwrap_or_else(|| {
                                tracing::warn!(idx = p.idx, "peer_proto 未协商，按 v1 降级");
                                1
                            }),
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            })
            .collect();
        for (idx, proto) in targets {
            // 增量基准 = 该 guest 已确认水位处的帧（ACK 保证其已解码，
            // 接收端 prev 恰好等于这一帧的输入）。无水位（未 ACK 过）
            // 或水位越界时全量编码——中途加入者/缺帧者必须拿到全量帧。
            let prev = if proto >= 2 {
                match self.guest_acked.get(&idx).copied() {
                    Some(w) if w < tick => self
                        .frame_history
                        .iter()
                        .find(|(t, _)| *t == w)
                        .map(|(_, i)| i.clone()),
                    _ => None,
                }
            } else {
                None
            };
            let enc = encode_frame(tick, inputs, prev.as_deref(), proto);
            let fits = enc.len() <= crate::host::DATAGRAM_MAX;
            if let Side::Host(room) = &mut self.side {
                if proto >= 2 && fits {
                    let _ = room.send_datagram(idx, channel::UNRELIABLE, enc);
                } else {
                    let _ = room.send(idx, channel::RELIABLE, enc).await;
                }
            }
        }
    }
}
