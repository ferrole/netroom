# netroom-core

**netroom-core** is the Rust client SDK of [netroom](https://github.com/ferrole/netroom). Players create or join a room with a short room code (plain HTTP signaling), then talk peer-to-peer over iroh/QUIC in a star topology. On top of the room it provides a lockstep session (per-tick input aggregation, desync detection, late join, optional rollback prediction) and a determinism self-test that runs in CI.

```toml
[dependencies]
netroom-core = "0.1"
tokio = { version = "1", features = ["full"] }
```

The full documentation below is in Chinese.

---

## 简介

netroom 是一套自托管的联机 SDK：「HTTP 信令面 + iroh/QUIC 数据面」。
`netroom-core` 是其中的客户端部分，纯 Rust、async API：

- **房间码即开即玩**：host 建房拿到 5 位房间码，guest 凭码加入；不需要账号。
- **数据不走服务器**：信令服务器只做房间表和地址交换，游戏数据在玩家之间
  直连（NAT 穿透失败时由 iroh 的 relay 兜底）。
- **lockstep 优先**：逐 tick 的输入分发是一等抽象——模拟器、格斗、RTS 这类
  「确定性模拟 + 少量输入」的游戏接上就能联机。
- **netroom 是管道，确定性是你的责任**：SDK 提供哈希上报与重同步原语，
  不猜应用的模拟语义。

信令服务器是 [`netroom-server`](https://crates.io/crates/netroom-server)，自托管，
也可以当库嵌进你自己的服务。给 Unity / Godot 等引擎用的是
[`netroom-ffi`](https://crates.io/crates/netroom-ffi)（C ABI）。

## 四个层次

| 类型 | 作用 |
|---|---|
| `RoomHost` / `RoomGuest` | 星型房间（host 中继）。可靠流 `send` / `broadcast`，非可靠 datagram `send_datagram` / `broadcast_datagram`，成员事件 |
| `LockstepSession` | 锁步会话：host 按 tick 聚合全员输入、广播权威帧；掉队剔除、哈希 desync 检测、中途加入（快照分片）、观战者、运行时输入延迟、可选的回滚预测 |
| `SyncTestSession` | 确定性自测：本地双实例喂同一份输入对拍，不需要网络 |
| `SignalClient` | HTTP 信令客户端：建房 / 加入 / 心跳 / 大厅列表 / 健康检查 |

## 快速开始：建房与加入

host 一侧：

```rust
use netroom_core::{HostEvent, RoomCaps, RoomHost};

async fn host_room() -> Result<(), netroom_core::Error> {
    let (mut host, code) = RoomHost::host_via_server(
        "https://signal.example.com", // 信令服务器地址
        None,                         // 信令令牌：服务器开了鉴权才填 Some("…".into())
        "my-game",                    // app_id：同一种游戏用同一个
        "1.0",                        // 版本：两端必须一致，否则加入被拒
        Some("小明".into()),          // 房间元数据（大厅列表里显示），可 None
        0,                            // 人数上限，0 = 不限
        false,                        // 是否出现在大厅列表
        None,                         // 房间密码
        RoomCaps::default(),          // 房间媒体能力声明（语音 / 摄像头开关）
        || {},                        // 心跳失败（房间已过期）时的回调
    )
    .await?;

    println!("房间码：{code}"); // 经任何渠道告诉对方

    while let Some(event) = host.recv().await {
        match event {
            HostEvent::GuestJoined { idx, meta } => {}
            HostEvent::Data { from, channel, payload } => {}
            HostEvent::GuestLeft { idx } => {}
        }
    }
    host.close().await; // 关房：断开全部连接，并向信令服务器注销房间
    Ok(())
}
```

guest 一侧：

```rust
use netroom_core::{GuestEvent, RoomGuest};

async fn join_room() -> Result<(), netroom_core::Error> {
    let code = "ABCDE"; // 房主给的房间码
    let mut guest = RoomGuest::join_via_server(
        "https://signal.example.com",
        None,
        code,
        "my-game",
        "1.0",
        Some("小红".into()),
        None, // 房间密码（房间带锁时必填）
    )
    .await?;
    println!("我是 {} 号", guest.idx()); // host 是 0 号，guest 从 1 递增

    loop {
        match guest.recv().await {
            Some(GuestEvent::Data { from, channel, payload }) => {}
            Some(GuestEvent::PeerJoined(peer)) => {}
            Some(GuestEvent::PeerLeft { idx, reason }) => {}
            Some(GuestEvent::Closed) | None => break, // 与 host 断开
        }
    }
    guest.leave().await; // 离开必须显式调用：句柄被 drop 不会自动断连
    Ok(())
}
```

`host_via_server` / `join_via_server` 用的是生产路径的 endpoint（iroh 的 N0
preset：n0 discovery + relay）。局域网或测试场景可以自己建本地 endpoint、把
`SignalClient` 传进去，完全不碰公网：

```rust
use netroom_core::{RoomCaps, RoomHost, SignalClient, local_endpoint};

async fn host_on_lan() -> Result<(netroom_core::RoomHost, String), netroom_core::Error> {
    let signal = SignalClient::new("http://192.168.1.10:38198", None)?;
    let (host, code) = RoomHost::host_via_server_on(
        local_endpoint().await?,
        &signal,
        "my-game",
        "1.0",
        None,
        0,
        false,
        None,
        RoomCaps::default(),
        || {},
    )
    .await?;
    Ok((host, code))
}
```

连信令都不要也行：`RoomHost::host_on(endpoint, meta)` 起房，把 `host.addr()`
当作票据交给对方，`RoomGuest::join_on(endpoint, addr, meta)` 直连。

仓库里的 `examples/quickstart.rs` 把上面的流程在单进程里跑了一遍（host、
guest、信令服务器都在同一个进程，断网也能运行）：

```sh
cargo run -p netroom-core --example quickstart            # 本地 endpoint
cargo run -p netroom-core --example quickstart -- --production  # 生产路径
```

## 收发数据

| 方法 | 通道 | 保证 | 上限 |
|---|---|---|---|
| `send` / `broadcast` | `channel::RELIABLE` | 可靠、有序（QUIC 双向流） | 单帧 65535 字节 |
| `send_datagram` / `broadcast_datagram` | `channel::UNRELIABLE` | 不保证，可能丢、可能乱序（QUIC datagram） | 单包 `DATAGRAM_MAX`（1200）字节，超长会 panic |

对端都在 `Data` 事件里收到，靠 `channel` 字段区分。guest 的 `target` 填 0 是
host，`BROADCAST` 是全体（host 负责展开给其他 guest）；host 发出的帧会把
`from` 改写成发送方的 idx。

## 锁步会话

拿到房间之后，两端各建一个 `LockstepSession`（host 用 `new_host`，guest 用
`new_guest`，配置要一样）。应用循环每一轮做两件事：提交这一帧的本地输入，
然后泵一次事件。

```rust
use std::time::Duration;

use netroom_core::{LockstepConfig, LockstepEvent, LockstepSession, RoomHost};

/// `World` 是你的模拟：`advance` 用一份全员输入推进一步，`hash` 取全量
/// 状态的强哈希，`local_input` 取此刻的本地手柄输入。
async fn run_lockstep(host: RoomHost, mut world: World) {
    let cfg = LockstepConfig {
        tick_hz: 60,
        input_delay: 2, // 本地输入延后 2 帧上线
        max_input_bytes: 8,
        lag_tolerance: 30, // guest 连续迟到 30 帧后被剔除
        hash_every: 60, // 每 60 帧核对一次状态哈希，0 = 关闭
        ..LockstepConfig::default()
    };
    // guest 侧是 LockstepSession::new_guest(guest, cfg)
    let mut session = LockstepSession::new_host(host, cfg);

    // `played` 是应用自己的帧计数，与帧号解耦：每一轮都要提交，一轮不能漏。
    let mut played = 0u64;
    loop {
        session.submit_local_input(played, world.local_input());
        played += 1;
        // 泵一次事件：聚合帧到了就模拟，没到（在等对方的输入）就超时继续
        match tokio::time::timeout(Duration::from_millis(500), session.recv()).await {
            Ok(Some(LockstepEvent::Tick { tick, inputs })) => {
                world.advance(&inputs); // 两端拿到的 inputs 逐帧完全相同
                session.report_hash(tick, world.hash()); // desync 检测
            }
            Ok(Some(_)) => {}
            Ok(None) => break, // 房间已关闭
            Err(_) => {}
        }
    }
}
```

注意提交是**按应用自己的帧计数**、每轮一次，不是「收到一帧才提交」——
`input_delay` 大于 1 时后者会漏帧，host 等不到输入就不出帧。

`Tick` 之外的事件：

| 事件 | 含义 |
|---|---|
| `PeerLagging` / `PeerDropped` | 某个 guest 的输入开始迟到 / 迟到太久被剔除（其后的帧不再含它的输入） |
| `Desync` | 某玩家在这个 tick 的状态哈希与 host 不一致——应用走快照重同步（`set_ticks_paused` 停帧，对齐后恢复） |
| `AppData` | 应用自定义数据帧（`send_app_data` 可靠 / `send_app_datagram` 非可靠，适合语音帧） |
| `LateJoinRequested` / `LateJoinSnapshot` | 中途加入：host 侧准备快照后调 `late_join_admit`；guest 侧加载快照、从 `from_tick` 继续追帧（需要 `late_join: true`） |
| `Checkpoint` / `Step` / `Rollback` / `CorrectionDropped` | 回滚预测模式（`max_rollback_frames > 0`）：guest 本地先步进，帧到了再修正 |
| `PacingChanged` | host 自适应降速后的实际 tick 速率（`adaptive_pacing`，给 UI 显示） |
| `Closed` | 房间已关闭 |

完整可运行的两端锁步在 `examples/lockstep.rs`：

```sh
cargo run -p netroom-core --example lockstep
```

协议与各项取舍（帧格式、datagram 补发、增量压缩、输入缓存、自适应延迟）
见仓库里的 [docs/NETROOM_ARCHITECTURE.md](https://github.com/ferrole/netroom/blob/master/docs/NETROOM_ARCHITECTURE.md)；
一个接了真锁步的完整游戏是 `crates/netroom-bevy-goldminer`。

## 确定性自测

锁步联机要求「同样的输入 → 同样的状态」。`SyncTestSession` 在本地起两个模拟
实例，喂同一份输入逐 tick 比对状态哈希，分叉当场定位到 tick——放进 CI，
不用起服务器也不用两台机器。模拟实现 `SyncTestSim` 的四个方法即可：

```rust
use netroom_core::{SyncTestConfig, SyncTestEvent, SyncTestSession, SyncTestSim};

struct Counter {
    total: u64,
}

impl SyncTestSim for Counter {
    fn advance(&mut self, _tick: u64, inputs: &[(u16, Vec<u8>)]) {
        for (_, input) in inputs {
            for byte in input {
                self.total = self.total.wrapping_add(u64::from(*byte));
            }
        }
    }
    fn save(&self) -> Vec<u8> {
        self.total.to_le_bytes().to_vec() // 全量状态快照
    }
    fn load(&mut self, data: &[u8]) {
        self.total = u64::from_le_bytes(data.try_into().unwrap());
    }
    fn hash(&self) -> u64 {
        self.total // 真实游戏取全量状态的强哈希
    }
}

fn check_determinism() {
    let (mut a, mut b) = (Counter { total: 0 }, Counter { total: 0 });
    let events = std::cell::RefCell::new(Vec::new());
    SyncTestSession::new(SyncTestConfig {
        ticks: 300,
        check_every: 1, // 每个 tick 都比对
        ..SyncTestConfig::default()
    })
    .run(&mut a, &mut b, |_tick| vec![(0, vec![1]), (1, vec![2])], &mut |e| {
        events.borrow_mut().push(e)
    });
    assert_eq!(
        events.borrow().last(),
        Some(&SyncTestEvent::Done { desyncs: 0 })
    );
}
```

分叉时会收到 `Desync { tick, hash_a, hash_b }`，随后 SDK 回滚到检查点重放一次，
用 `ReplayResult` 区分「非确定但可恢复」与「真确定性破坏」。可运行版本在
`examples/sync_test.rs`。

## 排障

- `path_info()`：连接路径摘要，`Direct` 是直连、`Relay` 是经中继；
  `selected_path_rtt_ms()` 是 QUIC 层测得的 RTT。
- `LockstepSession::debug_state()`：出帧条件快照，死停时用它定位。
- 环境变量 `ANYEMU_NETROOM_TRACE=<文件路径>`：把关键链路事件逐行追加到该文件
  （开关沿用它最初所在的宿主 anyemu 的命名）。
- 环境变量 `ANYEMU_NETROOM_PROTO=1`：把协议版本封顶为 1，帧和输入全部走可靠流，
  用来区分「datagram 丢包」与「逻辑问题」。

## 最低 Rust 版本

`rust-version = "1.98"`。

## 许可

MIT OR Apache-2.0，任选其一：[LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE)。
