//! 语音传输端到端测试：lockstep 会话跑起来的同时，按真实语音节奏
//! （20ms/帧，50 帧/秒，653 字节/帧）双向泵语音帧，验证：
//! - 可靠流路径（[`LockstepSession::send_app_data`]）：全量到达、有序
//! - datagram 路径（[`LockstepSession::send_app_datagram`]）：到达率、
//!   延迟（lib.rs 注释提到 macOS GSO 疑似 ~50% 丢，本测试是量化依据）
//! - host 中继：guest 广播 → host + 其他 guest，发送者不回收自己的帧
//! - 语音满载时 lockstep tick 照常推进（语音不影响游戏同步的回归兜底）
//!
//! 语音帧格式（测试自定义，AppData kind 避开 40..50 与 1..3）：
//! `[0x56][seq u32 LE][sent_us u64 LE][640 字节伪 PCM]`
//!
//! 目标语义：host 发 [`BROADCAST`] 广播给全体 guest；guest 同样发
//! [`BROADCAST`]（host 会中继给其他 guest 并自己留一份；发送者不回收）。

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use netroom_core::{
    BROADCAST, LockstepConfig, LockstepEvent, LockstepSession, RoomGuest, RoomHost, local_endpoint,
};

const VOICE_KIND: u8 = 0x56;
/// 20ms @16kHz mono i16。
const FRAME_SAMPLES: usize = 320;
const VOICE_HZ: f64 = 50.0;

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

/// 编码一帧语音：kind + seq + 发送时刻（unix 微秒）+ 伪 PCM。
fn encode_voice(seq: u32) -> Vec<u8> {
    let now_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(13 + FRAME_SAMPLES * 2);
    buf.push(VOICE_KIND);
    buf.extend_from_slice(&seq.to_le_bytes());
    buf.extend_from_slice(&now_us.to_le_bytes());
    // 伪 PCM：随 seq 缓慢变化的正弦样（任何非零内容都行，对端不解码）。
    for i in 0..FRAME_SAMPLES {
        let v = ((i as f32 + seq as f32 * 7.0) * 0.05).sin() * 8000.0;
        buf.extend_from_slice(&(v as i16).to_le_bytes());
    }
    buf
}

/// 一条到达记录：seq 与端到端延迟（毫秒）。
#[derive(Clone, Copy)]
struct Arrival {
    seq: u32,
    latency_ms: f64,
}

#[derive(Default)]
struct VoiceStats {
    arrivals: Vec<Arrival>,
    ticks: u64,
    /// 收到但不是语音帧的事件数（噪声检查）。
    foreign: usize,
}

impl VoiceStats {
    fn push(&mut self, payload: &[u8]) {
        if payload.len() == 13 + FRAME_SAMPLES * 2 && payload[0] == VOICE_KIND {
            let seq = u32::from_le_bytes(payload[1..5].try_into().unwrap());
            let sent_us = u64::from_le_bytes(payload[5..13].try_into().unwrap());
            let now_us = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_micros() as u64)
                .unwrap_or(0);
            self.arrivals.push(Arrival {
                seq,
                latency_ms: (now_us.saturating_sub(sent_us)) as f64 / 1000.0,
            });
        } else {
            self.foreign += 1;
        }
    }

    fn report(&self, label: &str, run: Duration) {
        let n = self.arrivals.len();
        let mut lats: Vec<f64> = self.arrivals.iter().map(|a| a.latency_ms).collect();
        lats.sort_by(|a, b| a.total_cmp(b));
        let (p50, p95, max) = match (lats.len() / 2, lats.len() * 95 / 100, lats.len()) {
            (_, _, 0) => (0.0, 0.0, 0.0),
            (m, p, n) => (lats[m], lats[p.min(n - 1)], lats[n - 1]),
        };
        println!(
            "{label}: 到达 {n} 帧 ({:.1}/s) · 延迟 p50={p50:.1}ms p95={p95:.1}ms max={max:.1}ms · tick {} ({:.0}/s) · 非语音事件 {}",
            n as f64 / run.as_secs_f64(),
            self.ticks,
            self.ticks as f64 / run.as_secs_f64(),
            self.foreign,
        );
    }
}

type Stats = Arc<Mutex<VoiceStats>>;

/// 应用泵循环：lockstep 逐 tick 提交输入 + recv；到点按 50Hz 发语音帧。
/// `reliable` 决定走可靠流还是 datagram。跑满 `run` 后返回统计。
async fn pump_voice(
    mut session: LockstepSession,
    reliable: bool,
    stats: Stats,
    run: Duration,
) -> VoiceStats {
    let mut played: u64 = 0;
    let mut next_voice = Instant::now();
    let mut seq: u32 = 0;
    let deadline = Instant::now() + run;
    while Instant::now() < deadline {
        if !session.is_observer() {
            session.submit_local_input(played, vec![0x10, (played & 0xFF) as u8]);
            played += 1;
        }
        if Instant::now() >= next_voice {
            let payload = encode_voice(seq);
            let r = if reliable {
                session.send_app_data(BROADCAST, payload).await
            } else {
                session.send_app_datagram(BROADCAST, payload)
            };
            if let Err(e) = r {
                panic!("语音帧 {seq} 发送失败: {e}");
            }
            seq += 1;
            next_voice += Duration::from_secs_f64(1.0 / VOICE_HZ);
        }
        match tokio::time::timeout(Duration::from_millis(100), session.recv()).await {
            Err(_) => {} // 超时继续泵
            Ok(None) => panic!("会话已关闭"),
            Ok(Some(LockstepEvent::AppData { payload, .. })) => {
                stats.lock().unwrap().push(&payload);
            }
            Ok(Some(LockstepEvent::Tick { .. })) => {
                stats.lock().unwrap().ticks += 1;
            }
            Ok(Some(_)) => {}
        }
    }
    std::mem::take(&mut *stats.lock().unwrap())
}

/// tick 推进兜底：语音满载（50 帧/s 双向）时 lockstep 仍应跑出
/// ≥80% 名义 tick 率（语音不拖累游戏同步）。
fn assert_ticks(label: &str, s: &VoiceStats, run: Duration) {
    let nominal = (run.as_secs_f64() * 60.0) as u64;
    assert!(
        s.ticks * 5 >= nominal * 4,
        "{label} 语音满载时 lockstep 停滞：{}/{} tick",
        s.ticks,
        nominal
    );
}

/// datagram 路径双向 50Hz × 3s：到达率与延迟量化（决定语音能否走
/// datagram 的依据）。loopback 到达率应显著高于 50%（macOS GSO 疑丢包
/// 基准线）；低于 70% 判失败——语音在该路径不可用。
#[tokio::test(flavor = "multi_thread")]
async fn voice_datagram_roundtrip_50hz() {
    let run = Duration::from_secs(3);
    let ep_h = local_endpoint().await.expect("host endpoint");
    let ep_g = local_endpoint().await.expect("guest endpoint");
    let host_room = RoomHost::host_on(ep_h, None).await.expect("host room");
    let addr = host_room.addr();
    let guest_room = RoomGuest::join_on(ep_g, addr, None)
        .await
        .expect("guest join");

    let host_stats: Stats = Arc::new(Mutex::new(VoiceStats::default()));
    let guest_stats: Stats = Arc::new(Mutex::new(VoiceStats::default()));
    let hs = Arc::clone(&host_stats);
    let gs = Arc::clone(&guest_stats);
    let host_task = tokio::spawn(async move {
        pump_voice(LockstepSession::new_host(host_room, cfg()), false, hs, run).await
    });
    let guest_task = tokio::spawn(async move {
        pump_voice(
            LockstepSession::new_guest(guest_room, cfg()),
            false,
            gs,
            run,
        )
        .await
    });
    let (host, guest) = (host_task.await.unwrap(), guest_task.await.unwrap());
    host.report("datagram host ", run);
    guest.report("datagram guest", run);

    let expected = (run.as_secs_f64() * VOICE_HZ) as usize;
    for (side, stats) in [("host", &host), ("guest", &guest)] {
        assert!(
            stats.arrivals.len() * 10 >= expected * 7,
            "datagram {side} 到达率过低：{}/{}（{:.1}%）——该路径不可承载语音",
            stats.arrivals.len(),
            expected,
            stats.arrivals.len() as f64 / expected as f64 * 100.0
        );
        // 不应多于对方发送量——证明 BROADCAST 不会把发送者的帧回灌给自己。
        assert!(
            stats.arrivals.len() <= expected,
            "{side} 收到多余语音帧（疑似自回收）：{}/{}",
            stats.arrivals.len(),
            expected
        );
        // 延迟：loopback p95 应远低于可容忍上限。
        let mut lats: Vec<f64> = stats.arrivals.iter().map(|a| a.latency_ms).collect();
        if lats.is_empty() {
            continue;
        }
        lats.sort_by(|a, b| a.total_cmp(b));
        let p95 = lats[lats.len() * 95 / 100];
        assert!(p95 < 200.0, "datagram {side} p95 延迟 {p95:.1}ms 过高");
        assert_eq!(stats.foreign, 0, "{side} 收到非语音 AppData（噪声）");
        assert_ticks(&format!("datagram {side}"), stats, run);
    }
}

/// 可靠流路径双向 50Hz × 3s：全量到达 + 保序 + 延迟合理（语音回退通道
/// 的可用性证明）。
#[tokio::test(flavor = "multi_thread")]
async fn voice_reliable_roundtrip_50hz() {
    let run = Duration::from_secs(3);
    let ep_h = local_endpoint().await.expect("host endpoint");
    let ep_g = local_endpoint().await.expect("guest endpoint");
    let host_room = RoomHost::host_on(ep_h, None).await.expect("host room");
    let addr = host_room.addr();
    let guest_room = RoomGuest::join_on(ep_g, addr, None)
        .await
        .expect("guest join");

    let host_stats: Stats = Arc::new(Mutex::new(VoiceStats::default()));
    let guest_stats: Stats = Arc::new(Mutex::new(VoiceStats::default()));
    let hs = Arc::clone(&host_stats);
    let gs = Arc::clone(&guest_stats);
    let host_task = tokio::spawn(async move {
        pump_voice(LockstepSession::new_host(host_room, cfg()), true, hs, run).await
    });
    let guest_task = tokio::spawn(async move {
        pump_voice(LockstepSession::new_guest(guest_room, cfg()), true, gs, run).await
    });
    let (host, guest) = (host_task.await.unwrap(), guest_task.await.unwrap());
    host.report("reliable host ", run);
    guest.report("reliable guest", run);

    let expected = (run.as_secs_f64() * VOICE_HZ) as usize;
    for (side, stats) in [("host", &host), ("guest", &guest)] {
        assert!(
            stats.arrivals.len() >= expected * 99 / 100,
            "reliable {side} 语音帧丢失：{}/{}",
            stats.arrivals.len(),
            expected
        );
        // 不应多于对方发送量——证明 BROADCAST 不会把发送者的帧回灌给自己。
        assert!(
            stats.arrivals.len() <= expected,
            "{side} 收到多余语音帧（疑似自回收）：{}/{}",
            stats.arrivals.len(),
            expected
        );
        // 保序：seq 严格递增（可靠有序流的语义承诺）。
        let seqs: Vec<u32> = stats.arrivals.iter().map(|a| a.seq).collect();
        let mut sorted = seqs.clone();
        sorted.sort();
        assert_eq!(seqs, sorted, "reliable {side} 语音帧乱序");
        assert_eq!(stats.foreign, 0, "{side} 收到非语音 AppData（噪声）");
        assert_ticks(&format!("reliable {side}"), stats, run);
    }
}

/// host 中继：三方互发语音 datagram（guest 帧经 host 中继展开），每方
/// 收到另两方的帧；发送者不回收自己的帧。三方各自独立任务泵（与生产
/// 的多线程泵同构，避免单任务顺序 recv 造成的积压假象）。
#[tokio::test(flavor = "multi_thread")]
async fn voice_relay_two_guests() {
    let run = Duration::from_secs(2);
    let ep_h = local_endpoint().await.expect("host endpoint");
    let ep_g1 = local_endpoint().await.expect("guest1 endpoint");
    let ep_g2 = local_endpoint().await.expect("guest2 endpoint");
    let host_room = RoomHost::host_on(ep_h, None).await.expect("host room");
    let addr = host_room.addr();
    let g1_room = RoomGuest::join_on(ep_g1, addr.clone(), None)
        .await
        .expect("guest1 join");
    // 等第一个成员落座再让 guest2 进（避免 WELCOME 成员表竞争）。
    let g2_room = RoomGuest::join_on(ep_g2, addr, None)
        .await
        .expect("guest2 join");

    let mk = || Arc::new(Mutex::new(VoiceStats::default()));
    let host_stats = mk();
    let g1_stats = mk();
    let g2_stats = mk();
    let host_task = tokio::spawn({
        let stats = Arc::clone(&host_stats);
        async move {
            pump_voice(
                LockstepSession::new_host(host_room, cfg()),
                false,
                stats,
                run,
            )
            .await
        }
    });
    // guest1 是发送者（datagram 广播，走 host 中继）。
    let g1_task = tokio::spawn({
        let stats = Arc::clone(&g1_stats);
        async move {
            pump_voice(
                LockstepSession::new_guest(g1_room, cfg()),
                false,
                stats,
                run,
            )
            .await
        }
    });
    let g2_task = tokio::spawn({
        let stats = Arc::clone(&g2_stats);
        async move {
            pump_voice(
                LockstepSession::new_guest(g2_room, cfg()),
                false,
                stats,
                run,
            )
            .await
        }
    });
    let (host, g1, g2) = (
        host_task.await.unwrap(),
        g1_task.await.unwrap(),
        g2_task.await.unwrap(),
    );
    host.report("relay host   ", run);
    g1.report("relay guest1 ", run);
    g2.report("relay guest2 ", run);

    // 三方互发（BROADCAST 排除发送者）：每方应收到且仅收到另两方的
    // 帧（2×expected；放 5% 余量容忍计时抖动）。
    let expected = (run.as_secs_f64() * VOICE_HZ) as usize;
    for (side, stats) in [("host", &host), ("guest1", &g1), ("guest2", &g2)] {
        let want = expected * 2;
        assert!(
            stats.arrivals.len() * 20 >= want * 19,
            "{side} 收到中继语音不足：{}/{}",
            stats.arrivals.len(),
            want
        );
        assert!(
            stats.arrivals.len() <= want,
            "{side} 收到多余语音帧（疑似自回收）：{}/{}",
            stats.arrivals.len(),
            want
        );
        assert_eq!(stats.foreign, 0, "{side} 收到非语音 AppData（噪声）");
        assert_ticks(&format!("relay {side}"), stats, run);
    }
}
