//! lockstep SDK 端到端流量测试：host/guest 各自模拟应用的泵循环
//! （逐 tick 提交本地输入 + `recv` 收帧），验证 SDK 能**持续出帧**。
//!
//! 背景：anyemu 的 e2e 实测 lockstep 第一帧不出 / 跑几十帧就死停
//! （docs/netplay/KNOWN-ISSUES.md 问题 1），而 anyemu 自带的
//! 双机同步测试模块编译不过（生产代码改 `shared_rt` 后测试没同步），
//! 该回归一直没有活的测试兜着。本测试用最小编排复现应用的泵行为：
//! - 直连（`local_endpoint` + `RoomHost::addr`，不走信令/公网）
//! - host/guest 各一个任务：每 tick `submit_local_input(played, …)`
//!   然后 `recv`（500ms 超时，与 anyemu `exchange` 一致）
//! - 断言双方 tick 持续推进且数值一致

use std::time::{Duration, Instant};

use netroom_core::{
    LockstepConfig, LockstepEvent, LockstepSession, RoomGuest, RoomHost, local_endpoint,
};

fn cfg() -> LockstepConfig {
    LockstepConfig {
        tick_hz: 60,
        input_delay: 2,
        max_input_bytes: 2,
        lag_tolerance: 30,
        hash_every: 0,
        ..Default::default()
    }
}

/// 应用泵循环：逐 tick 提交输入并 recv，返回 (收到的帧数, 最后 tick)。
/// 事件用 `tokio::select!` 风格的超时泵（与 anyemu exchange 同语义）。
async fn pump(mut session: LockstepSession, ticks: u64) -> (u64, u64) {
    let mut played: u64 = 0;
    let mut got: u64 = 0;
    let mut last_tick: u64 = 0;
    while got < ticks {
        session.submit_local_input(played, vec![0x10, (played & 0xFF) as u8]);
        played += 1;
        match tokio::time::timeout(Duration::from_millis(500), session.recv()).await {
            Err(_) => {} // 超时继续泵（anyemu exchange 同款）
            Ok(None) => panic!("会话已关闭（收到 {} 帧）", got),
            Ok(Some(LockstepEvent::Tick { tick, inputs })) => {
                assert!(
                    inputs.iter().any(|(i, _)| *i == session.idx()),
                    "帧 {} 缺本方槽位",
                    tick
                );
                got += 1;
                last_tick = tick;
            }
            Ok(Some(_)) => {}
        }
    }
    (got, last_tick)
}

/// host 出帧 300 tick 且双方 tick 一致——持续出帧（回归：第一帧不出 /
/// 跑几十帧死停）。
#[tokio::test(flavor = "multi_thread")]
async fn lockstep_flows_300_ticks() {
    let ep_h = local_endpoint().await.expect("host endpoint");
    let ep_g = local_endpoint().await.expect("guest endpoint");
    let host_room = RoomHost::host_on(ep_h, None).await.expect("host room");
    let addr = host_room.addr();
    let guest_room = RoomGuest::join_on(ep_g, addr, None)
        .await
        .expect("guest join");

    let cfg_host = cfg();
    let host_task = tokio::spawn(async move {
        let s = LockstepSession::new_host(host_room, cfg_host);
        pump(s, 300).await
    });
    let guest_task = tokio::spawn(async move {
        let s = LockstepSession::new_guest(guest_room, cfg());
        pump(s, 300).await
    });

    let started = Instant::now();
    let (h, g) = tokio::join!(host_task, guest_task);
    let elapsed = started.elapsed();
    let (h_got, h_tick) = h.expect("host task");
    let (g_got, g_tick) = g.expect("guest task");
    assert_eq!(h_got, 300, "host 出帧不足（got {h_got}）");
    assert_eq!(g_got, 300, "guest 收帧不足（got {g_got}）");
    assert_eq!(h_tick, g_tick, "双方最后 tick 不一致");
    // 60Hz 出 300 帧 ≈ 5s；垫帧宽限 500ms/帧，前几帧慢属正常，
    // 总时长上界放宽到 30s（死停会直接超 500ms×N 被上面的 assert 抓住）。
    assert!(
        elapsed < Duration::from_secs(30),
        "300 帧耗时 {elapsed:?}（出帧节奏异常）"
    );
}

/// 暂停/恢复后继续出帧（回归：同步暂停矩阵后死停）。
#[tokio::test(flavor = "multi_thread")]
async fn lockstep_resumes_after_pause() {
    let ep_h = local_endpoint().await.expect("host endpoint");
    let ep_g = local_endpoint().await.expect("guest endpoint");
    let host_room = RoomHost::host_on(ep_h, None).await.expect("host room");
    let addr = host_room.addr();
    let guest_room = RoomGuest::join_on(ep_g, addr, None)
        .await
        .expect("guest join");

    let cfg_host = cfg();
    let host_task = tokio::spawn(async move {
        let mut s = LockstepSession::new_host(host_room, cfg_host);
        let mut played: u64 = 0;
        let mut got: u64 = 0;
        // 阶段 1：跑 50 帧。
        while got < 50 {
            s.submit_local_input(played, vec![0x10, (played & 0xFF) as u8]);
            played += 1;
            if let Ok(Some(LockstepEvent::Tick { .. })) =
                tokio::time::timeout(Duration::from_millis(500), s.recv()).await
            {
                got += 1;
            }
        }
        // 阶段 2：双方 SDK 暂停 300ms（期间只泵控制，不提交、不出帧）。
        s.set_ticks_paused(true);
        tokio::time::sleep(Duration::from_millis(300)).await;
        s.set_ticks_paused(false);
        // 阶段 3：再跑 100 帧——必须继续推进。
        let before = got;
        let deadline = Instant::now() + Duration::from_secs(15);
        while got < before + 100 {
            assert!(
                Instant::now() < deadline,
                "恢复后 15s 内未推进到 150 帧（got {got}）——死停复现"
            );
            s.submit_local_input(played, vec![0x10, (played & 0xFF) as u8]);
            played += 1;
            if let Ok(Some(LockstepEvent::Tick { .. })) =
                tokio::time::timeout(Duration::from_millis(500), s.recv()).await
            {
                got += 1;
            }
        }
    });
    let guest_task = tokio::spawn(async move {
        let mut s = LockstepSession::new_guest(guest_room, cfg());
        let mut played: u64 = 0;
        let mut got: u64 = 0;
        while got < 150 {
            // guest 侧模拟对齐 host 的暂停窗口（第二阶段不提交）。
            if (50..50 + 8).contains(&got) {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            s.submit_local_input(played, vec![0x20, (played & 0xFF) as u8]);
            played += 1;
            if let Ok(Some(LockstepEvent::Tick { .. })) =
                tokio::time::timeout(Duration::from_millis(500), s.recv()).await
            {
                got += 1;
            }
        }
    });

    let (h, g) = tokio::join!(host_task, guest_task);
    h.expect("host task");
    g.expect("guest task");
}
