//! 升级特性验收：观察者、中途加入（快照+zstd）、回滚预测模式。
//! 均走 local_endpoint（proto≥2，datagram 帧路径）。

use std::time::Duration;

use netroom_core::{
    LockstepConfig, LockstepEvent, LockstepSession, Role, RoomGuest, RoomHost, local_endpoint,
};

fn cfg(late_join: bool, predict: u32) -> LockstepConfig {
    LockstepConfig {
        tick_hz: 100,
        input_delay: 1,
        max_input_bytes: 8,
        lag_tolerance: 30,
        hash_every: 0,
        late_join,
        max_rollback_frames: predict,
        ..Default::default()
    }
}

/// 双端并发泵到 `target` tick：真锁步语义下 host 缺 guest 输入会 stall
/// （宽限 0.3s 即踢人）——顺序泵（先 host 后 guest）会让 guest 的首帧
/// 输入永远迟到、开局即被踢（upgrades::late_join 回归过一次）。
async fn pump_both(host: &mut LockstepSession, guest: &mut LockstepSession, target: u64) {
    let mut h_done = host.wire_tick() >= target;
    let mut g_done = guest.wire_tick() >= target;
    while !h_done || !g_done {
        tokio::select! {
            ev = host.recv(), if !h_done => {
                match ev {
                    Some(LockstepEvent::Tick { tick, .. }) => {
                        host.submit_local_input(tick, vec![0x41, (tick % 7) as u8]);
                    }
                    Some(_) => {}
                    None => panic!("host 停滞在 tick {}", host.wire_tick()),
                }
                h_done = host.wire_tick() >= target;
            }
            ev = guest.recv(), if !g_done => {
                match ev {
                    Some(LockstepEvent::Tick { tick, .. }) => {
                        guest.submit_local_input(tick, vec![0x42, (tick % 7) as u8]);
                    }
                    Some(_) => {}
                    None => panic!("guest 停滞在 tick {}", guest.wire_tick()),
                }
                g_done = guest.wire_tick() >= target;
            }
        }
    }
}

// ---------- 观察者 ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn observer_receives_frames_without_participating() {
    let host = RoomHost::host_on(local_endpoint().await.unwrap(), None)
        .await
        .unwrap();
    let addr = host.addr();
    let player = RoomGuest::join_on(local_endpoint().await.unwrap(), addr.clone(), None)
        .await
        .unwrap();
    let observer = RoomGuest::join_on_with_role(
        local_endpoint().await.unwrap(),
        addr,
        None,
        Some(Role::Observer),
    )
    .await
    .unwrap();
    assert!(observer.is_observer());

    let cfg = cfg(false, 0);
    let mut s_host = LockstepSession::new_host(host, cfg.clone());
    let mut s_player = LockstepSession::new_guest(player, cfg.clone());
    let mut s_obs = LockstepSession::new_guest(observer, cfg);

    s_host.submit_local_input(0, vec![1]);
    s_player.submit_local_input(0, vec![2]);

    // 观察者并发泵：只收帧。
    let obs_loop = tokio::spawn(async move {
        let mut frames: Vec<(u64, netroom_core::lockstep::FrameInputs)> = Vec::new();
        for _ in 0..200 {
            match tokio::time::timeout(Duration::from_secs(10), s_obs.recv()).await {
                Ok(Some(LockstepEvent::Tick { tick, inputs })) => {
                    frames.push((tick, inputs));
                    if frames.len() >= 10 {
                        break;
                    }
                }
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        frames
    });

    // host + player 玩 10 tick。
    let player_loop = tokio::spawn(async move {
        let mut played = 0u64;
        let mut frames = Vec::new();
        while played < 10 {
            match tokio::time::timeout(Duration::from_secs(10), s_player.recv()).await {
                Ok(Some(LockstepEvent::Tick { tick, inputs })) => {
                    played = tick;
                    frames.push((tick, inputs));
                    s_player.submit_local_input(tick, vec![2, (tick % 5) as u8]);
                }
                _ => panic!("player 停滞"),
            }
        }
        frames
    });
    let host_frames = {
        let mut frames = Vec::new();
        while frames.len() < 10 {
            match tokio::time::timeout(Duration::from_secs(10), s_host.recv()).await {
                Ok(Some(LockstepEvent::Tick { tick, inputs })) => {
                    frames.push((tick, inputs.clone()));
                    s_host.submit_local_input(tick, vec![1, (tick % 3) as u8]);
                }
                _ => panic!("host 停滞"),
            }
        }
        frames
    };
    let player_frames = player_loop.await.unwrap();
    let obs_frames = obs_loop.await.unwrap();

    // 观察者帧与 host 完全一致（帧是权威广播）。
    assert_eq!(obs_frames.len(), 10);
    for (i, (t, inputs)) in obs_frames.iter().enumerate() {
        let (ht, hinputs) = &host_frames[i];
        assert_eq!(t, ht);
        let norm = |v: &[(u16, Vec<u8>)]| {
            let mut v = v.to_vec();
            v.sort();
            v
        };
        assert_eq!(norm(inputs), norm(hinputs), "观察者 tick {t} 帧不一致");
    }
    // 观察者不发输入：帧里只有 host(0) 与 player(1)。
    for (_, inputs) in &host_frames {
        let mut idxs: Vec<u16> = inputs.iter().map(|(i, _)| *i).collect();
        idxs.sort();
        assert!(
            idxs.iter().all(|i| *i <= 1),
            "观察者不应出现在输入聚合里: {idxs:?}"
        );
    }
    let _ = player_frames;
    s_host.shutdown().await;
}

// ---------- 中途加入 ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_join_gets_snapshot_and_catches_up() {
    let host = RoomHost::host_on(local_endpoint().await.unwrap(), None)
        .await
        .unwrap();
    let addr = host.addr();
    let g1 = RoomGuest::join_on(local_endpoint().await.unwrap(), addr.clone(), None)
        .await
        .unwrap();

    let cfg = cfg(true, 0);
    let mut s_host = LockstepSession::new_host(host, cfg.clone());
    let mut s_g1 = LockstepSession::new_guest(g1, cfg.clone());

    s_host.submit_local_input(0, vec![1]);
    s_g1.submit_local_input(0, vec![2]);

    // 先玩 5 tick（双端并发泵：真锁步缺输入即 stall 踢人，顺序泵必死）。
    pump_both(&mut s_host, &mut s_g1, 5).await;

    // 新玩家中途加入。host 应用收到请求后下发快照。
    let join_loop = tokio::spawn(async move {
        let ep = local_endpoint().await.unwrap();
        let g2 = RoomGuest::join_on(ep, addr, Some("late".into()))
            .await
            .unwrap();
        let mut s_g2 = LockstepSession::new_guest(g2, cfg);
        let mut got_snapshot = None;
        let mut frames = Vec::new();
        let mut played_local = 0u64;
        while frames.len() < 10 {
            match tokio::time::timeout(Duration::from_secs(10), s_g2.recv()).await {
                Ok(Some(LockstepEvent::LateJoinSnapshot {
                    from_tick,
                    snapshot,
                })) => {
                    got_snapshot = Some((from_tick, snapshot.clone()));
                    // 应用加载快照（此处用标记字节模拟）。
                }
                Ok(Some(LockstepEvent::Tick { tick, inputs })) => {
                    frames.push((tick, inputs));
                    // 中途加入者的 played 计数从 0 起，SDK 按 wire_base 平移。
                    s_g2.submit_local_input(played_local, vec![3, (tick % 9) as u8]);
                    played_local += 1;
                }
                Ok(Some(_)) => {}
                _ => panic!(
                    "g2 停滞 frames={} got_snap={}",
                    frames.len(),
                    got_snapshot.is_some()
                ),
            }
        }
        (got_snapshot, frames)
    });

    // host 应用循环：处理加入请求 + 玩帧。
    let mut host_frames = Vec::new();
    let mut joined = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while host_frames.len() < 25 && std::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(10), s_host.recv()).await {
            Ok(Some(LockstepEvent::LateJoinRequested { idx })) => {
                joined = true;
                s_host.late_join_admit(idx, s_host.wire_tick() + 1, b"snapshot-state".to_vec());
            }
            Ok(Some(LockstepEvent::Tick { tick, inputs })) => {
                host_frames.push((tick, inputs));
                s_host.submit_local_input(tick, vec![1, (tick % 7) as u8]);
            }
            Ok(Some(_)) => {}
            _ => panic!("host 停滞"),
        }
    }
    assert!(joined, "host 应收到 LateJoinRequested");
    let (got_snapshot, g2_frames) = join_loop.await.unwrap();
    let (from_tick, snapshot) = got_snapshot.expect("g2 应收到快照");
    assert_eq!(snapshot, b"snapshot-state");
    assert!(from_tick >= 5, "快照起点应在已玩进度之后: {from_tick}");

    // g2 帧序从快照 tick 起连续。
    assert_eq!(g2_frames[0].0, from_tick);
    for w in g2_frames.windows(2) {
        assert_eq!(w[1].0, w[0].0 + 1, "g2 帧序不连续");
    }
    // g2 的输入最终进入聚合帧（转正后）。
    let late_frames = &g2_frames[4.min(g2_frames.len())..];
    assert!(
        late_frames
            .iter()
            .any(|(_, inputs)| inputs.iter().any(|(i, b)| *i != 0 && !b.is_empty())),
        "g2 转正后输入应进入聚合帧"
    );
    // host 帧里也能看到 g2 的输入。
    assert!(
        host_frames
            .iter()
            .any(|(_, inputs)| inputs.iter().any(|(i, _)| *i == 2)),
        "host 帧应包含 g2"
    );

    s_host.shutdown().await;
}

// ---------- 回滚预测 ----------

/// 玩具模拟：状态 = 全部已应用输入的异或累积（确定性、可快照）。
#[derive(Clone)]
struct ToySim {
    state: u64,
    tick: u64,
}

impl ToySim {
    fn new() -> Self {
        Self { state: 0, tick: 0 }
    }
    fn advance(&mut self, inputs: &[(u16, Vec<u8>)]) {
        for (_, b) in inputs {
            for x in b {
                self.state ^= u64::from(*x).wrapping_mul(0x9E3779B97F4A7C15);
            }
        }
        self.tick += 1;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn predict_mode_converges_without_desync() {
    let host = RoomHost::host_on(local_endpoint().await.unwrap(), None)
        .await
        .unwrap();
    let addr = host.addr();
    let g1 = RoomGuest::join_on(local_endpoint().await.unwrap(), addr, None)
        .await
        .unwrap();

    // guest 本地步进略快于 host 出帧（110 vs 100）：本地步进会跑进
    // 未确认区，迫使预测路径被真实演练，同时差距保持在回滚窗口内。
    let cfg = cfg(false, 4); // max_rollback_frames = 4
    let gcfg = LockstepConfig {
        tick_hz: 110,
        ..cfg.clone()
    };
    let mut s_host = LockstepSession::new_host(host, cfg.clone());
    let mut s_g1 = LockstepSession::new_guest(g1, gcfg);

    const TICKS: u64 = 30;
    let input_of = |t: u64| vec![(t.wrapping_mul(7) % 11) as u8, (t % 3) as u8];

    s_host.submit_local_input(0, input_of(1));
    s_g1.submit_local_input(0, input_of(1));

    // guest：本地步进 + 预测 + 回滚重放；Tick 事件 = 帧确认。
    let guest_loop = tokio::spawn(async move {
        let mut sim = ToySim::new();
        let mut checkpoints: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
        let mut rollbacks = 0usize;
        let mut played = 0u64;
        let mut confirmed: u64 = 0;
        let mut submitted = 1u64; // 下一个要提交的模拟 tick
        while confirmed + 1 < TICKS {
            match tokio::time::timeout(Duration::from_secs(10), s_g1.recv()).await {
                Ok(Some(LockstepEvent::Checkpoint { tick })) => {
                    checkpoints.insert(tick, sim.state);
                }
                Ok(Some(LockstepEvent::Step { inputs, .. })) => {
                    sim.advance(&inputs);
                    played += 1;
                }
                Ok(Some(LockstepEvent::Rollback { from, to, inputs })) => {
                    rollbacks += 1;
                    sim.state = *checkpoints
                        .get(&from)
                        .unwrap_or_else(|| panic!("缺快照 tick {from}"));
                    sim.tick = from;
                    for t in from..=to {
                        let ins = inputs
                            .get(&t)
                            .unwrap_or_else(|| panic!("回滚区间缺 tick {t} 输入"));
                        sim.advance(ins);
                        checkpoints.insert(t, sim.state);
                    }
                }
                Ok(Some(LockstepEvent::Tick { tick, .. })) => {
                    confirmed = confirmed.max(tick);
                }
                Ok(Some(_)) => {}
                _ => panic!("guest 停滞 played={played} confirmed={confirmed}"),
            }
            // Step 到哪个 tick 就为下一 tick 提交输入（delay=1 → 同标签）。
            while submitted <= played {
                s_g1.submit_local_input(submitted, input_of(submitted + 1));
                submitted += 1;
            }
        }
        // checkpoints[TICKS] = 完成 tick TICKS-1 最终（含全部修正）模拟后的状态。
        (checkpoints.get(&TICKS).copied(), rollbacks)
    });

    // host：帧即权威，逐帧推进。
    let mut host_sim = ToySim::new();
    let mut played = 0u64;
    let mut submitted = 1u64;
    while played < TICKS {
        match tokio::time::timeout(Duration::from_secs(10), s_host.recv()).await {
            Ok(Some(LockstepEvent::Tick { inputs, .. })) => {
                host_sim.advance(&inputs);
                played += 1;
            }
            Ok(Some(_)) => {}
            _ => panic!("host 停滞 played={played}"),
        }
        while submitted <= played {
            s_host.submit_local_input(submitted, input_of(submitted + 1));
            submitted += 1;
        }
    }
    let (guest_final, rollbacks) = guest_loop.await.unwrap();
    assert_eq!(host_sim.tick, TICKS);
    let guest_final = guest_final.expect("guest 应有 tick 30 检查点");
    assert_eq!(
        guest_final, host_sim.state,
        "预测模式收敛失败：guest={} host={} rollbacks={rollbacks}",
        guest_final, host_sim.state
    );
    // 输入逐 tick 变化且 guest 步进领先，迟到帧必然引发修正。
    assert!(rollbacks > 0, "预期发生回滚修正，实际 0 次");
    s_host.shutdown().await;
}
