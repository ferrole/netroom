//! 确定性自测（synctest，ggrs SyncTestSession 语义）：本地双实例同输入
//! 对拍，每 `check_every` tick 比较状态 hash——把「联机确定性」变成可
//! 在 CI 里跑的纯本地检查，任何核心的确定性回归当场定位到 tick。
//!
//! 应用实现 [`SyncTestSim`]（advance/save/load/hash），SDK 驱动两个
//! 实例步进同一输入序列：
//! - 全程 hash 一致 → 确定性成立（事件 [`SyncTestEvent::Done`]）
//! - 某 tick hash 分叉 → [`SyncTestEvent::Desync`]（携带两侧 hash 与
//!   分叉 tick），随后从 `check_distance` 前的共同检查点回滚重放一次：
//!   重放后一致 = 非确定但可恢复（如时间源抖动）；仍分叉 = 真确定性
//!   破坏（事件 `Done` 收尾，应用比对快照定位）。

use std::collections::VecDeque;

/// 被测模拟的最小接口（应用包装自己的模拟器实现）。
pub trait SyncTestSim {
    /// 用 `inputs`（idx → 输入）模拟一个 tick。
    fn advance(&mut self, tick: u64, inputs: &[(u16, Vec<u8>)]);
    /// 全量状态快照。
    fn save(&self) -> Vec<u8>;
    /// 加载快照。
    fn load(&mut self, data: &[u8]);
    /// 状态 hash（64 位；建议取全量状态的强 hash 而非部分字段）。
    fn hash(&self) -> u64;
}

/// 自测配置。
#[derive(Debug, Clone)]
pub struct SyncTestConfig {
    /// 每个实例步进的总 tick 数。
    pub ticks: u64,
    /// 每 N tick 比较一次 hash（1 = 每 tick）。
    pub check_every: u64,
    /// 分叉后回滚重放的检查点距离（tick）。
    pub check_distance: u64,
    /// 每家每 tick 输入字节数。
    pub input_bytes: usize,
}

impl Default for SyncTestConfig {
    fn default() -> Self {
        Self {
            ticks: 600,
            check_every: 1,
            check_distance: 8,
            input_bytes: 2,
        }
    }
}

/// 自测结果事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncTestEvent {
    /// 步进进度（每 tick 产生一个）。
    Stepped { tick: u64 },
    /// 在 `tick` 检出 hash 分叉（`hash_a` / `hash_b` 为两侧状态）。
    Desync { tick: u64, hash_a: u64, hash_b: u64 },
    /// 分叉后的回滚重放结果：`true` = 重放后一致（非确定但可恢复），
    /// `false` = 真确定性破坏。
    ReplayResult(bool),
    /// 测试完成（`desyncs` 为全程检出的分叉次数）。
    Done { desyncs: usize },
}

/// 确定性自测会话。两个模拟实例 + 一个输入源，`run` 逐步推进并按配置
/// 检查。同步驱动，无网络参与。
pub struct SyncTestSession {
    cfg: SyncTestConfig,
}

impl Default for SyncTestSession {
    fn default() -> Self {
        Self::new(SyncTestConfig::default())
    }
}

impl SyncTestSession {
    pub fn new(cfg: SyncTestConfig) -> Self {
        Self { cfg }
    }

    /// 驱动双实例对拍。`input_of(tick)` 返回该 tick 的全员输入（两侧
    /// 喂同一份；输入本身是否确定无关紧要，关键是两侧一致）。
    pub fn run(
        &self,
        sim_a: &mut dyn SyncTestSim,
        sim_b: &mut dyn SyncTestSim,
        input_of: impl Fn(u64) -> Vec<(u16, Vec<u8>)>,
        on_event: &mut dyn FnMut(SyncTestEvent),
    ) {
        assert!(self.cfg.check_every >= 1, "check_every 必须 ≥ 1");
        // 共同检查点（save/load 用于分叉后回滚重放）。
        let mut checkpoints: VecDeque<(u64, Vec<u8>, Vec<u8>)> = VecDeque::new();
        let mut desyncs = 0usize;
        for tick in 0..self.cfg.ticks {
            let inputs = input_of(tick);
            sim_a.advance(tick, &inputs);
            sim_b.advance(tick, &inputs);
            on_event(SyncTestEvent::Stepped { tick });
            if tick.is_multiple_of(self.cfg.check_every) {
                let (ha, hb) = (sim_a.hash(), sim_b.hash());
                if ha != hb {
                    desyncs += 1;
                    on_event(SyncTestEvent::Desync {
                        tick,
                        hash_a: ha,
                        hash_b: hb,
                    });
                    // 回滚到 check_distance 前的检查点重放一次。
                    let back = self.cfg.check_distance;
                    let replay_from = tick.saturating_sub(back);
                    let cp = checkpoints
                        .iter()
                        .find(|(t, _, _)| *t == replay_from)
                        .cloned();
                    let recovered = if let Some((_, sa, sb)) = cp {
                        sim_a.load(&sa);
                        sim_b.load(&sb);
                        for t in replay_from..=tick {
                            let inputs = input_of(t);
                            sim_a.advance(t, &inputs);
                            sim_b.advance(t, &inputs);
                        }
                        sim_a.hash() == sim_b.hash()
                    } else {
                        false
                    };
                    on_event(SyncTestEvent::ReplayResult(recovered));
                }
            }
            if tick.is_multiple_of(self.cfg.check_distance) {
                checkpoints.push_back((tick, sim_a.save(), sim_b.save()));
                while checkpoints.len() > 4 {
                    checkpoints.pop_front();
                }
            }
        }
        on_event(SyncTestEvent::Done { desyncs });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 被测模拟：state = 所有输入字节异或累积。确定性。
    struct XorSim(u64);

    impl SyncTestSim for XorSim {
        fn advance(&mut self, _tick: u64, inputs: &[(u16, Vec<u8>)]) {
            for (_, b) in inputs {
                for x in b {
                    self.0 ^= u64::from(*x);
                }
            }
        }
        fn save(&self) -> Vec<u8> {
            self.0.to_le_bytes().to_vec()
        }
        fn load(&mut self, data: &[u8]) {
            self.0 = u64::from_le_bytes(data.try_into().unwrap());
        }
        fn hash(&self) -> u64 {
            self.0
        }
    }

    /// 非确定模拟：每 tick 混入随机熵（用 Instant 模拟时间源抖动）。
    struct JitterSim(u64, u64);

    impl SyncTestSim for JitterSim {
        fn advance(&mut self, tick: u64, inputs: &[(u16, Vec<u8>)]) {
            for (_, b) in inputs {
                for x in b {
                    self.0 ^= u64::from(*x);
                }
            }
            // 第二实例的熵序列不同 → 每 10 tick 必分叉。
            if tick.is_multiple_of(10) {
                self.0 ^= self.1;
                self.1 += 1;
            }
        }
        fn save(&self) -> Vec<u8> {
            self.0.to_le_bytes().to_vec()
        }
        fn load(&mut self, data: &[u8]) {
            self.0 = u64::from_le_bytes(data.try_into().unwrap());
            self.1 = 0;
        }
        fn hash(&self) -> u64 {
            self.0
        }
    }

    fn inputs(tick: u64) -> Vec<(u16, Vec<u8>)> {
        vec![(0u16, vec![(tick % 5) as u8, 0xAB]), (1u16, vec![0x07])]
    }

    #[test]
    fn deterministic_sim_passes() {
        let cfg = SyncTestConfig {
            ticks: 100,
            check_every: 5,
            ..Default::default()
        };
        let (mut a, mut b) = (XorSim(0), XorSim(0));
        let events = std::cell::RefCell::new(Vec::new());
        SyncTestSession::new(cfg).run(&mut a, &mut b, inputs, &mut |e| events.borrow_mut().push(e));
        let events = events.borrow();
        assert_eq!(events.last(), Some(&SyncTestEvent::Done { desyncs: 0 }));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, SyncTestEvent::Desync { .. }))
        );
    }

    #[test]
    fn nondeterministic_sim_reports_desync() {
        let cfg = SyncTestConfig {
            ticks: 60,
            check_every: 1,
            check_distance: 8,
            ..Default::default()
        };
        let (mut a, mut b) = (JitterSim(0, 0), JitterSim(0, 100));
        let events = std::cell::RefCell::new(Vec::new());
        SyncTestSession::new(cfg).run(&mut a, &mut b, inputs, &mut |e| events.borrow_mut().push(e));
        let events = events.borrow();
        let desync_ticks: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                SyncTestEvent::Desync { tick, .. } => Some(*tick),
                _ => None,
            })
            .collect();
        assert!(
            desync_ticks.contains(&10),
            "tick 10 处应检出分叉，实际 {desync_ticks:?}"
        );
        assert!(matches!(events.last(), Some(SyncTestEvent::Done { .. })));
    }
}
