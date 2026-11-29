//! M2 规模验收：32 人（host + 31 guest）lockstep 聚合。
//!
//! 抽查若干 guest 与 host 的帧一致性（输入集合逐帧相等），
//! 验证 fan-out 与聚合在规模下正确。

use std::time::Duration;

use netroom_core::{
    LockstepConfig, LockstepEvent, LockstepSession, RoomGuest, RoomHost, local_endpoint,
};

const GUESTS: usize = 31;
const TICKS: u64 = 40;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_31_guests_consistent_frames() {
    let host_ep = local_endpoint().await.unwrap();
    let host = RoomHost::host_on(host_ep, None).await.unwrap();
    let addr = host.addr();

    let cfg = LockstepConfig {
        tick_hz: 100,
        input_delay: 1,
        max_input_bytes: 8,
        lag_tolerance: 20,
        hash_every: 0,
        ..Default::default()
    };

    let mut guest_sessions: Vec<LockstepSession> = Vec::new();
    for _ in 0..GUESTS {
        let g = RoomGuest::join_on(local_endpoint().await.unwrap(), addr.clone(), None)
            .await
            .unwrap();
        guest_sessions.push(LockstepSession::new_guest(g, cfg.clone()));
    }
    let mut host_session = LockstepSession::new_host(host, cfg);

    // 各端初始输入。
    host_session.submit_local_input(0, vec![0]);
    for (i, s) in guest_sessions.iter_mut().enumerate() {
        s.submit_local_input(0, vec![(i % 255) as u8]);
    }

    let input_of = |idx: u16, t: u64| vec![(idx as u8).wrapping_add(t as u8), 0xAA];

    // host 循环 + guest 循环并发（guest 逐个 spawn task）。
    let mut handles = Vec::new();
    for (i, mut s) in guest_sessions.into_iter().enumerate() {
        handles.push(tokio::spawn(async move {
            let mut played = 0u64;
            let mut frames: Vec<(u64, netroom_core::lockstep::FrameInputs)> = Vec::new();
            while played < TICKS {
                match tokio::time::timeout(Duration::from_secs(30), s.recv()).await {
                    Ok(Some(LockstepEvent::Tick { tick, inputs })) => {
                        played = tick;
                        frames.push((tick, inputs.clone()));
                        s.submit_local_input(tick, input_of(i as u16 + 1, tick + 1));
                    }
                    Ok(Some(_)) => {}
                    _ => panic!("guest {i} 停滞"),
                }
            }
            frames
        }));
    }
    let mut played = 0u64;
    let mut host_frames: Vec<(u64, netroom_core::lockstep::FrameInputs)> = Vec::new();
    while played < TICKS {
        match tokio::time::timeout(Duration::from_secs(30), host_session.recv()).await {
            Ok(Some(LockstepEvent::Tick { tick, inputs })) => {
                played = tick;
                host_frames.push((tick, inputs.clone()));
                host_session.submit_local_input(tick, input_of(0, tick + 1));
            }
            Ok(Some(_)) => {}
            _ => panic!("host 停滞"),
        }
    }

    // 抽查 5 个 guest：与 host 的帧序列逐帧一致；其余 abort 掉。
    const SAMPLE: [usize; 5] = [0, 7, 15, 23, 30];
    let mut sampled = 0;
    for (i, h) in handles.into_iter().enumerate() {
        if !SAMPLE.contains(&i) {
            h.abort();
            continue;
        }
        let frames = h.await.unwrap();
        assert_eq!(frames.len(), TICKS as usize, "guest {i} 帧数不符");
        for (t, inputs) in &frames {
            let (_, h_inputs) = host_frames
                .iter()
                .find(|(ht, _)| ht == t)
                .unwrap_or_else(|| panic!("host 缺 tick {t}"));
            let norm = |v: &[(u16, Vec<u8>)]| -> Vec<(u16, Vec<u8>)> {
                let mut v = v.to_vec();
                v.sort();
                v
            };
            assert_eq!(
                norm(inputs),
                norm(h_inputs),
                "guest {i} tick {t} 输入集不一致"
            );
        }
        sampled += 1;
    }
    assert_eq!(sampled, SAMPLE.len());

    host_session.shutdown().await;
}
