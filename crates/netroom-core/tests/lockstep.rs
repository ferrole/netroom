//! M2 验收：lockstep 会话集成测试。
//!
//! 1. 三人（host + 2 guest）帧一致性：所有人收到完全相同的输入序列
//! 2. 掉队剔除：guest 停止提交输入 → 垫帧 → PeerLagging → PeerDropped
//! 3. desync：guest 上报错误 hash → host 判定 Desync

use std::time::Duration;

use netroom_core::{
    LockstepConfig, LockstepEvent, LockstepSession, RoomGuest, RoomHost, local_endpoint,
};

fn test_cfg() -> LockstepConfig {
    LockstepConfig {
        tick_hz: 200,
        input_delay: 1,
        max_input_bytes: 8,
        lag_tolerance: 5,
        hash_every: 0,
        ..Default::default()
    }
}

/// 应用循环：玩满 `ticks` 个 tick，记录每 tick 的输入集。
async fn run_side(
    who: &'static str,
    session: &mut LockstepSession,
    ticks: u64,
    input_of: impl Fn(u64) -> Vec<u8>,
    record: &mut Vec<(u64, netroom_core::lockstep::FrameInputs)>,
    report_bad_hash: bool,
) {
    let mut played = 0u64;
    let deadline = Duration::from_secs(30);
    while played < ticks {
        match tokio::time::timeout(deadline, session.recv()).await {
            Ok(Some(LockstepEvent::Tick { tick, inputs })) => {
                record.push((tick, inputs.clone()));
                played = tick;
                session.submit_local_input(tick, input_of(tick + 1));
                if report_bad_hash {
                    session.report_hash(tick, 0xDEAD_BEEF);
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("{who} 房间提前关闭"),
            Err(_) => panic!("{who} 30s 内未推进 tick（卡死）"),
        }
    }
}

#[tokio::test]
async fn three_players_identical_frames() {
    let host_ep = local_endpoint().await.unwrap();
    let host = RoomHost::host_on(host_ep, None).await.unwrap();
    let addr = host.addr();

    let g1 = RoomGuest::join_on(local_endpoint().await.unwrap(), addr.clone(), None)
        .await
        .unwrap();
    let g2 = RoomGuest::join_on(local_endpoint().await.unwrap(), addr, None)
        .await
        .unwrap();

    let cfg = test_cfg();
    let mut s_host = LockstepSession::new_host(host, cfg.clone());
    let mut s_g1 = LockstepSession::new_guest(g1, cfg.clone());
    let mut s_g2 = LockstepSession::new_guest(g2, cfg);

    let ticks = 30u64;
    let (mut r_host, mut r1, mut r2) = (Vec::new(), Vec::new(), Vec::new());
    let input = |t: u64| vec![(t % 7) as u8, 0xAB];
    let bad_hash_input = |t: u64| vec![((t * 3) % 7) as u8, 0xCD];

    // 本地输入先提交一份（tick 0 的输入供帧 1+delay 用）。
    s_host.submit_local_input(0, input(1));
    s_g1.submit_local_input(0, input(1));
    s_g2.submit_local_input(0, input(1));

    let (h, a, b) = tokio::join!(
        run_side("host", &mut s_host, ticks, input, &mut r_host, false),
        run_side("g1", &mut s_g1, ticks, bad_hash_input, &mut r1, false),
        run_side("g2", &mut s_g2, ticks, input, &mut r2, false),
    );
    let _ = (h, a, b);

    // 三端帧序列完全一致（tick 与输入集合逐帧相等）。
    assert_eq!(r_host.len(), ticks as usize);
    assert_eq!(r_host, r1, "guest1 与 host 帧不一致");
    assert_eq!(r_host, r2, "guest2 与 host 帧不一致");
    // 每帧输入都来自三家（idx 0,1,2）。
    for (_, inputs) in &r_host {
        let mut idxs: Vec<u16> = inputs.iter().map(|(i, _)| *i).collect();
        idxs.sort();
        assert_eq!(idxs, vec![0, 1, 2]);
    }
    for (t, inputs) in &r1 {
        let _ = t;
        let mut idxs: Vec<u16> = inputs.iter().map(|(i, _)| *i).collect();
        idxs.sort();
        assert_eq!(idxs, vec![0, 1, 2]);
    }

    s_host.shutdown().await;
    s_g1.shutdown().await;
    s_g2.shutdown().await;
}

/// 真 lockstep 语义（无预测）下的掉队者处理：host 缺 guest 输入时
/// 停钟等待（**绝不垫帧推进 wire**——垫帧会让 wire 甩开 guest 输入
/// 标签，一次突发追赶即永久偏移，实测按键粘滞级联），宽限超时直接
/// 踢掉掉队者，整房继续。
#[tokio::test]
async fn laggard_gets_padded_then_dropped() {
    let host_ep = local_endpoint().await.unwrap();
    let host = RoomHost::host_on(host_ep, None).await.unwrap();
    let addr = host.addr();
    let g1 = RoomGuest::join_on(local_endpoint().await.unwrap(), addr, None)
        .await
        .unwrap();

    let cfg = LockstepConfig {
        tick_hz: 100,
        input_delay: 1,
        max_input_bytes: 8,
        lag_tolerance: 5,
        hash_every: 0,
        ..Default::default()
    };
    let mut s_host = LockstepSession::new_host(host, cfg.clone());
    let mut s_g1 = LockstepSession::new_guest(g1, cfg);

    s_host.submit_local_input(0, vec![1]);
    s_g1.submit_local_input(0, vec![2]);

    // host 玩 12 个 tick；g1 只提交 3 个 tick 的输入后「掉队」。
    let mut host_events: Vec<LockstepEvent> = Vec::new();
    let mut played = 0;
    while played < 12 {
        match tokio::time::timeout(Duration::from_secs(10), s_host.recv()).await {
            Ok(Some(ev)) => {
                if let LockstepEvent::Tick { tick, .. } = &ev {
                    played = *tick;
                    s_host.submit_local_input(played, vec![1]);
                }
                host_events.push(ev);
            }
            Ok(None) => panic!("房间关闭"),
            Err(_) => panic!("host 卡死"),
        }
    }
    assert!(
        host_events
            .iter()
            .any(|e| matches!(e, LockstepEvent::PeerDropped { idx: 1 })),
        "停滞 guest 应被宽限踢（PeerDropped）"
    );
    // g1 侧也会收到 DROP（或因被 kick 收到 Closed）。
    let mut guest_saw_drop_or_close = false;
    for _ in 0..10 {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), s_g1.recv()).await {
            if matches!(
                ev,
                LockstepEvent::PeerDropped { idx: 1 } | LockstepEvent::Closed
            ) {
                guest_saw_drop_or_close = true;
                break;
            }
        } else {
            break;
        }
    }
    assert!(guest_saw_drop_or_close, "guest 应感知剔除或关闭");

    s_host.shutdown().await;
    s_g1.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn desync_detected_on_bad_hash() {
    // 双侧并发泵（顺序轮询会人为制造秒级停顿，host 追帧爆发会把尚未
    // 比对的 hash 表 prune 掉——真实应用两侧是并发泵的）。
    let host_ep = local_endpoint().await.unwrap();
    let host = RoomHost::host_on(host_ep, None).await.unwrap();
    let addr = host.addr();
    let g1 = RoomGuest::join_on(local_endpoint().await.unwrap(), addr, None)
        .await
        .unwrap();

    let cfg = LockstepConfig {
        tick_hz: 200,
        input_delay: 1,
        max_input_bytes: 8,
        lag_tolerance: 5,
        hash_every: 5,
        ..Default::default()
    };
    let mut s_host = LockstepSession::new_host(host, cfg.clone());
    let mut s_g1 = LockstepSession::new_guest(g1, cfg);

    s_host.submit_local_input(0, vec![7]);
    s_g1.submit_local_input(0, vec![7]);

    // guest 侧：玩 12 tick，每 5 tick 上报错误 hash。
    let guest_loop = tokio::spawn(async move {
        let mut pg = 0u64;
        while pg < 12 {
            match tokio::time::timeout(Duration::from_secs(10), s_g1.recv()).await {
                Ok(Some(LockstepEvent::Tick { tick, .. })) => {
                    pg = tick;
                    s_g1.submit_local_input(tick, vec![7]);
                    s_g1.report_hash(tick, 0xDEAD_BEEF_CAFE_F00D);
                }
                Ok(Some(LockstepEvent::Closed)) | Ok(None) => break,
                Ok(Some(_)) => {}
                Err(_) => break,
            }
        }
        pg
    });

    // host 侧：玩 12 tick，每 5 tick 上报正确 hash；期待 Desync 事件。
    let mut desync = false;
    let mut ph = 0u64;
    while ph < 12 && !desync {
        match tokio::time::timeout(Duration::from_secs(10), s_host.recv()).await {
            Ok(Some(LockstepEvent::Tick { tick, .. })) => {
                ph = tick;
                s_host.submit_local_input(tick, vec![7]);
                s_host.report_hash(tick, 0x1234_5678_9ABC_DEF0);
            }
            Ok(Some(LockstepEvent::Desync { idx, .. })) => {
                desync = true;
                assert_eq!(idx, 1);
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
    }
    let pg = guest_loop.await.unwrap_or(0);
    assert!(desync, "应检测到 desync（ph={ph} pg={pg}）");
    s_host.shutdown().await;
}
