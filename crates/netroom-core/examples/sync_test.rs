//! 确定性自测（`SyncTestSession`）：把「联机时会不会分叉」变成 CI 里能跑的
//! 纯本地检查。两个模拟实例喂同一份输入逐 tick 对拍状态哈希，分叉当场
//! 定位到 tick——不用起服务器，也不用两台机器。
//!
//! ```text
//! cargo run -p netroom-core --example sync_test
//! ```

use netroom_core::{SyncTestConfig, SyncTestEvent, SyncTestSession, SyncTestSim};

/// 被测模拟：实现 `SyncTestSim` 的四个方法。
struct Counter {
    total: u64,
}

impl SyncTestSim for Counter {
    /// 用这一 tick 的全员输入推进一步。
    fn advance(&mut self, _tick: u64, inputs: &[(u16, Vec<u8>)]) {
        for (_, input) in inputs {
            for byte in input {
                self.total = self.total.wrapping_add(u64::from(*byte));
            }
        }
    }

    /// 全量状态快照（分叉后回滚重放用）。
    fn save(&self) -> Vec<u8> {
        self.total.to_le_bytes().to_vec()
    }

    fn load(&mut self, data: &[u8]) {
        self.total = u64::from_le_bytes(data.try_into().unwrap());
    }

    /// 状态哈希。真实游戏取全量状态的强哈希，别只挑几个字段。
    fn hash(&self) -> u64 {
        self.total
    }
}

fn main() {
    let (mut a, mut b) = (Counter { total: 0 }, Counter { total: 0 });
    let events = std::cell::RefCell::new(Vec::new());
    SyncTestSession::new(SyncTestConfig {
        ticks: 300,
        check_every: 1, // 每个 tick 都比对哈希
        ..SyncTestConfig::default()
    })
    .run(
        &mut a,
        &mut b,
        // 这一 tick 的全员输入（两个实例喂同一份）。
        |tick| vec![(0, vec![1]), (1, vec![(tick % 5) as u8, 2])],
        // 结果经回调送出：每 tick 一条 Stepped，分叉时 Desync，最后一条 Done。
        &mut |event| events.borrow_mut().push(event),
    );
    let events = events.into_inner();
    assert_eq!(
        events.last(),
        Some(&SyncTestEvent::Done { desyncs: 0 }),
        "确定性模拟不应分叉"
    );
    println!("两个实例各跑 300 tick，状态哈希全程一致");
}
