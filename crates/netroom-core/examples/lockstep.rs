//! 两端锁步会话（`LockstepSession`）的最小示例：单进程跑完，断网也能运行。
//!
//! host 与 guest 各持一个会话。应用循环每一轮做两件事：
//!
//! 1. 提交这一帧的本地输入。`played` 是应用自己的帧计数，SDK 把它映射到
//!    第 `played + input_delay` 帧上线；
//! 2. 泵一次事件：`Tick { tick, inputs }` 表示「用这份全员输入模拟一帧」——
//!    两端收到的输入集合逐帧完全相同，这就是锁步。没等到帧（在等对方的输入）
//!    就超时继续下一轮。
//!
//! ```text
//! cargo run -p netroom-core --example lockstep
//! ```

use std::time::Duration;

use netroom_core::{
    LockstepConfig, LockstepEvent, LockstepSession, RoomGuest, RoomHost, local_endpoint,
};

/// 被锁步的模拟。这里只是一个累加器；真实游戏换成你的状态机——
/// 只要「同一份输入 → 同一个状态」。
#[derive(Debug, PartialEq)]
struct World {
    total: u64,
}

impl World {
    fn advance(&mut self, inputs: &[(u16, Vec<u8>)]) {
        for (_, input) in inputs {
            for byte in input {
                self.total += u64::from(*byte);
            }
        }
    }
}

/// 一端的应用循环：玩满 `ticks` 帧，返回最终状态。
async fn play(who: &str, session: &mut LockstepSession, ticks: u64) -> World {
    let mut world = World { total: 0 };
    let (mut played, mut got) = (0u64, 0u64);
    while got < ticks {
        session.submit_local_input(played, vec![1]);
        played += 1;
        match tokio::time::timeout(Duration::from_millis(500), session.recv()).await {
            Ok(Some(LockstepEvent::Tick { tick, inputs })) => {
                world.advance(&inputs);
                session.report_hash(tick, world.total);
                got += 1;
            }
            Ok(Some(other)) => eprintln!("[{who}] {other:?}"),
            Ok(None) => break, // 房间已关闭
            Err(_) => {}       // 这一轮没等到帧：继续提交、继续泵
        }
    }
    world
}

#[tokio::main]
async fn main() {
    let host = RoomHost::host_on(local_endpoint().await.unwrap(), None)
        .await
        .unwrap();
    let guest = RoomGuest::join_on(local_endpoint().await.unwrap(), host.addr(), None)
        .await
        .unwrap();

    let cfg = LockstepConfig {
        tick_hz: 60,
        input_delay: 2,
        max_input_bytes: 8,
        lag_tolerance: 30,
        hash_every: 60, // 每 60 帧核对一次状态哈希
        ..LockstepConfig::default()
    };
    let mut s_host = LockstepSession::new_host(host, cfg.clone());
    let mut s_guest = LockstepSession::new_guest(guest, cfg);

    let ticks = 120;
    let (host_world, guest_world) = tokio::join!(
        play("host", &mut s_host, ticks),
        play("guest", &mut s_guest, ticks),
    );
    s_host.shutdown().await;
    s_guest.shutdown().await;

    println!("host  {host_world:?}");
    println!("guest {guest_world:?}");
    assert_eq!(host_world, guest_world, "两端状态应当一致");
    println!("两端各玩 {ticks} 帧，状态一致");
}
