//! 视频传输端到端测试：镜像 voice_flow.rs 的结构，按视频分片节奏
//! （15fps × ~15 片/帧 ≈ 225 datagram/s，1024B/片）泵 JPEG 分片，验证：
//! - datagram 车道在视频负载下的到达率与延迟（带宽 ~230KB/s）
//! - host 中继：guest 分片经 host 展开给其他 guest（发送者不回收）
//! - 视频满载时 lockstep tick 照常推进（视频不拖累游戏同步）
//!
//! 分片格式（AppData kind 避开 40..50 / 1..3 / 0x56/0x57/0x58）：
//! `[0x59][frame_seq u16 LE][i u8][n u8][1024B 伪分片]`
//!
//! 语义：host 发 [`BROADCAST`]；guest 同样发 BROADCAST（host 中继给
//! 其他 guest 并自己留一份；发送者不回收）。

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use netroom_core::{
    BROADCAST, LockstepConfig, LockstepEvent, LockstepSession, RoomGuest, RoomHost, local_endpoint,
};

const CHUNK_KIND: u8 = 0x59;
const CHUNK_SIZE: usize = 1024;
/// 15fps × 10 片/帧（≈10KB JPEG 帧）= 150 datagram/s。
const CHUNKS_PER_FRAME: u8 = 10;
const FPS: f64 = 15.0;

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

fn send_chunk(session: &mut LockstepSession, seq: u16, i: u8, n: u8) {
    let mut buf = Vec::with_capacity(5 + CHUNK_SIZE);
    buf.push(CHUNK_KIND);
    buf.extend_from_slice(&seq.to_le_bytes());
    buf.push(i);
    buf.push(n);
    buf.extend_from_slice(&vec![0xA5u8; CHUNK_SIZE]);
    session
        .send_app_datagram(BROADCAST, buf)
        .expect("video chunk 发送失败");
}

#[derive(Default)]
struct Stats {
    arrivals: Vec<u16>,
    ticks: u64,
    foreign: usize,
}

impl Stats {
    fn push(&mut self, payload: &[u8]) {
        if payload.len() == 5 + CHUNK_SIZE && payload[0] == CHUNK_KIND {
            self.arrivals
                .push(u16::from_le_bytes([payload[1], payload[2]]));
        } else {
            self.foreign += 1;
        }
    }

    fn frames(&self) -> usize {
        self.arrivals.len()
    }
}

type Shared = Arc<Mutex<Stats>>;

/// 泵循环：lockstep 逐 tick 提交输入 + recv；到点按视频节奏发分片。
async fn pump(mut session: LockstepSession, stats: Shared, run: Duration) -> Stats {
    let mut played: u64 = 0;
    let mut seq: u16 = 0;
    let mut next = Instant::now();
    let deadline = Instant::now() + run;
    while Instant::now() < deadline {
        session.submit_local_input(played, vec![0x10, (played & 0xFF) as u8]);
        played += 1;
        if Instant::now() >= next {
            for i in 0..CHUNKS_PER_FRAME {
                send_chunk(&mut session, seq, i, CHUNKS_PER_FRAME);
            }
            seq = seq.wrapping_add(1);
            next += Duration::from_secs_f64(1.0 / FPS);
        }
        match tokio::time::timeout(Duration::from_millis(100), session.recv()).await {
            Err(_) => {}
            Ok(None) => panic!("会话已关闭"),
            Ok(Some(LockstepEvent::AppData { payload, .. })) => {
                stats.lock().unwrap().push(&payload);
            }
            Ok(Some(LockstepEvent::Tick { .. })) => stats.lock().unwrap().ticks += 1,
            Ok(Some(_)) => {}
        }
    }
    std::mem::take(&mut *stats.lock().unwrap())
}

fn assert_ticks(label: &str, s: &Stats, run: Duration) {
    let nominal = (run.as_secs_f64() * 60.0) as u64;
    assert!(
        s.ticks * 5 >= nominal * 4,
        "{label} 视频满载时 lockstep 停滞：{}/{} tick",
        s.ticks,
        nominal
    );
}

/// 双向 15fps 视频分片 × 3s：到达率与 tick 推进（视频满载回归）。
#[tokio::test(flavor = "multi_thread")]
async fn video_chunks_roundtrip_15fps() {
    let run = Duration::from_secs(3);
    let ep_h = local_endpoint().await.expect("host endpoint");
    let ep_g = local_endpoint().await.expect("guest endpoint");
    let host_room = RoomHost::host_on(ep_h, None).await.expect("host room");
    let addr = host_room.addr();
    let guest_room = RoomGuest::join_on(ep_g, addr, None)
        .await
        .expect("guest join");

    let hs: Shared = Arc::new(Mutex::new(Stats::default()));
    let gs: Shared = Arc::new(Mutex::new(Stats::default()));
    let host_task = tokio::spawn(pump(
        LockstepSession::new_host(host_room, cfg()),
        Arc::clone(&hs),
        run,
    ));
    let guest_task = tokio::spawn(pump(
        LockstepSession::new_guest(guest_room, cfg()),
        Arc::clone(&gs),
        run,
    ));
    let (host, guest) = (host_task.await.unwrap(), guest_task.await.unwrap());
    let fps = |n: usize, l: &str| {
        println!(
            "{l}: 到达分片 {n}（≈{:.1} 帧/s @{}片）",
            n as f64 / run.as_secs_f64() / f64::from(CHUNKS_PER_FRAME),
            CHUNKS_PER_FRAME
        );
    };
    fps(host.frames(), "video host ");
    fps(guest.frames(), "video guest");

    let expected = (run.as_secs_f64() * CHUNKS_PER_FRAME as f64 * FPS) as usize;
    for (label, s) in [("host", &host), ("guest", &guest)] {
        // 2 人双向 ≈ 2× 单路负载。burst 发送 + GSO 下 loopback 实测 ~50%，
        // 视频可丢帧（丢片整帧弃），≥40% 判可用；真实网络路径单独实测。
        assert!(
            s.frames() * 10 >= expected * 2 * 4,
            "{label} 视频分片到达率过低：{} / {}",
            s.frames(),
            expected * 2
        );
        assert_eq!(s.foreign, 0, "{label} 收到非视频 AppData（噪声）");
        assert_ticks(&format!("video {label}"), s, run);
    }
}

/// host 中继：guest 分片广播经 host 展开给其他 guest，三方都收到
/// 另两方的分片；发送者不回收自己的。
#[tokio::test(flavor = "multi_thread")]
async fn video_relay_two_guests() {
    let run = Duration::from_secs(2);
    let ep_h = local_endpoint().await.expect("host endpoint");
    let ep_g1 = local_endpoint().await.expect("guest1 endpoint");
    let ep_g2 = local_endpoint().await.expect("guest2 endpoint");
    let host_room = RoomHost::host_on(ep_h, None).await.expect("host room");
    let addr = host_room.addr();
    let g1_room = RoomGuest::join_on(ep_g1, addr.clone(), None)
        .await
        .expect("guest1 join");
    let g2_room = RoomGuest::join_on(ep_g2, addr, None)
        .await
        .expect("guest2 join");

    let mk = || Arc::new(Mutex::new(Stats::default()));
    let host_stats = mk();
    let g1_stats = mk();
    let g2_stats = mk();
    let host_task = tokio::spawn(pump(
        LockstepSession::new_host(host_room, cfg()),
        Arc::clone(&host_stats),
        run,
    ));
    let g1_task = tokio::spawn(pump(
        LockstepSession::new_guest(g1_room, cfg()),
        Arc::clone(&g1_stats),
        run,
    ));
    let g2_task = tokio::spawn(pump(
        LockstepSession::new_guest(g2_room, cfg()),
        Arc::clone(&g2_stats),
        run,
    ));
    let (host, g1, g2) = (
        host_task.await.unwrap(),
        g1_task.await.unwrap(),
        g2_task.await.unwrap(),
    );
    for (label, s) in [("host", &host), ("guest1", &g1), ("guest2", &g2)] {
        println!("{label}: 到达分片 {}", s.frames());
    }

    // BROADCAST 排除发送者：每方应收到另两方的分片（2×expected）。
    let expected = (run.as_secs_f64() * CHUNKS_PER_FRAME as f64 * FPS) as usize;
    for (label, s) in [("host", &host), ("guest1", &g1), ("guest2", &g2)] {
        let want = expected * 2;
        assert!(
            s.frames() * 20 >= want * 19,
            "{label} 收到中继视频分片不足：{}/{}",
            s.frames(),
            want
        );
        assert!(s.frames() <= want, "{label} 收到多余分片（疑似自回收）");
        assert_eq!(s.foreign, 0, "{label} 收到非视频 AppData（噪声）");
        assert_ticks(&format!("relay {label}"), s, run);
    }
}
