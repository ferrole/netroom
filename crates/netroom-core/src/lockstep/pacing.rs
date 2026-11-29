//! lockstep 节奏与一致性辅助：出帧周期（含自适应降速倍率）、帧历史
//! 窗口、垫帧率统计、RTT 自适应本地延迟、ACK 水位记录、desync 检测
//! 与 hash 表修剪。

use std::time::{Duration, Instant};

use super::{ADAPT_INTERVAL, LockstepEvent, codec::encode_desync};

/// host 帧历史窗口（ACK 补发上限）。
const FRAME_HISTORY: u64 = 64;
/// host 降速统计窗口（tick 数）。
const PACE_WINDOW: u64 = 120;

impl super::LockstepSession {
    pub(super) fn frame_period(&self) -> Duration {
        let base = Duration::from_micros(1_000_000 / self.cfg.tick_hz.max(1) as u64);
        match &self.pace {
            Some(p) => base.mul_f64(p.multiplier),
            None => base,
        }
    }

    pub(super) fn push_history(&mut self, tick: u64, inputs: Vec<(u16, Vec<u8>)>) {
        self.frame_history.push_back((tick, inputs));
        while self
            .frame_history
            .front()
            .is_some_and(|(t, _)| *t + FRAME_HISTORY <= tick)
        {
            self.frame_history.pop_front();
        }
    }

    /// host：自适应降速统计（每 PACE_WINDOW tick 结算一次垫帧率）。
    pub(super) fn track_pacing(&mut self, tick: u64, padded: u64) {
        let Some(pace) = &mut self.pace else { return };
        pace.padded_in_window += padded;
        if tick - pace.window_start_tick < PACE_WINDOW {
            return;
        }
        pace.window_start_tick = tick;
        let ratio = pace.padded_in_window as f64 / PACE_WINDOW as f64;
        pace.padded_in_window = 0;
        let old = pace.multiplier;
        if ratio > 0.25 {
            pace.multiplier = (pace.multiplier * 1.1).min(2.0);
        } else if ratio < 0.05 && pace.multiplier > 1.0 {
            pace.multiplier = (pace.multiplier * 0.95).max(1.0);
        }
        if (pace.multiplier - old).abs() / old > 0.04 {
            let hz = (self.cfg.tick_hz as f64 / pace.multiplier).round() as u32;
            self.out
                .push_back(LockstepEvent::PacingChanged { effective_hz: hz });
        }
    }

    /// RTT 自适应本地延迟：目标 = ceil(rtt / (2×周期)) + 1，连续两次
    /// 采样一致才生效（滞回防抖），夹在 [1, max_delay]。
    pub(super) fn adapt_delay_if_due(&mut self) {
        let now = Instant::now();
        if !self.adapt.as_ref().is_some_and(|a| now >= a.next_at) {
            return;
        }
        if let Some(adapt) = &mut self.adapt {
            adapt.next_at = now + ADAPT_INTERVAL;
        }
        let period_ms = 1000.0 / self.cfg.tick_hz.max(1) as f64;
        let Some(rtt) = self.selected_path_rtt_ms() else {
            return;
        };
        let target =
            ((rtt / (2.0 * period_ms)).ceil() as u32 + 1).clamp(1, self.cfg.max_delay.max(1));
        let apply = {
            let Some(adapt) = &mut self.adapt else { return };
            if adapt.candidate == Some(target) {
                adapt.candidate_streak += 1;
            } else {
                adapt.candidate = Some(target);
                adapt.candidate_streak = 1;
            }
            adapt.candidate_streak >= 2 && target != self.input_delay
        };
        if apply {
            self.input_delay = target;
        }
    }

    /// 记录待发 ACK 水位：水位一推进就报（host 依赖新鲜水位做增量
    /// 编码基准与缺帧补发）。flush 时统一上线（drain 在同步上下文）。
    pub(super) fn note_ack(&mut self) {
        if self.pre_sync.is_some() {
            return; // 追帧同步前不报水位
        }
        if self.last_ack_tick != self.next_wire_tick {
            self.last_ack_tick = self.next_wire_tick;
            self.last_ack_at = Instant::now();
            self.pending_ack = Some(self.next_wire_tick);
        }
    }

    // ---------- desync ----------

    /// host：全员已上报则与自身 hash 比较。
    pub(super) fn check_desync(&mut self, tick: u64) {
        if self.cfg.hash_every == 0 {
            return;
        }
        let Some(table) = self.hashes.get(&tick) else {
            return;
        };
        let Some(host_hash) = table.get(&0).copied() else {
            return; // 等自己的 hash 到齐再比
        };
        let live: Vec<u16> = self.guests.keys().copied().collect();
        if !live.iter().all(|idx| table.contains_key(idx)) {
            return;
        }
        for (idx, hash) in table {
            if *idx != 0 && *hash != host_hash {
                self.out
                    .push_back(LockstepEvent::Desync { tick, idx: *idx });
                self.control_outbox.push(encode_desync(tick, *idx));
            }
        }
        self.hashes.remove(&tick);
    }

    pub(super) fn prune_hashes(&mut self, current: u64) {
        if self.cfg.hash_every == 0 {
            return;
        }
        self.hashes
            .retain(|tick, _| current.saturating_sub(*tick) < 4 * self.cfg.hash_every.max(1));
    }

    pub(super) fn latest_extend(&mut self, inputs: &[(u16, Vec<u8>)]) {
        for (idx, input) in inputs {
            self.latest_inputs.insert(*idx, input.clone());
        }
    }
}
