# netroom 联机语音管线：踩坑实录与解决方案

> 2026-11-21 ~ 11-22 联机语音专项开发实录（三期：基础链路 → RoomCaps/mute
> → 电竞房间面板）。现象、根因、修复、排障工具全记录。
>
> 结论先行：**实时音频回调里的 panic 直接 abort 进程；macOS 上 cpal 回调
> 闭包是按值复制调用的——跨回调状态放闭包捕获里永远不会累积**。这两条
> 是「真机一开麦就崩 / 有电平但 0 帧发出」的元凶，单元测试与链路 e2e
> 都抓不到，只有 `--voice-selftest`（真实采集自检）能抓到。

## 现象（真机测试时间线）

1. 两个实例建房联机，host 开麦后**进程直接崩溃**：
   `attempt to multiply with overflow` → `Rust panics must be rethrown,
   aborting`（cpal 回调线程 panic 无法恢复）。
2. 修掉溢出后：host 麦克风电平条正常跳动，**guest 零反馈**——trace 显示
   host 一个语音帧都没发出过。
3. 电平显示正常、chat 正常、lockstep 正常，唯独语音帧 0——「看起来一切
   正常」的假象持续了很久，因为每一段的局部验证都是绿的。

## 架构（一分钟版）

- 采集：`voice::start_capture`（cpal，20ms@16kHz mono 裸 PCM）→ mpsc 帧
  通道 → 语音发送线程（sonora AEC3+NS+AGC2 处理）→ `voice_out` outbox
  （上限 20 帧丢最旧）。
- session 归 emu/大厅线程独占：**发送不能独立线程直写**，outbox 由
  exchange/poll_paused/read_handshake_state/lobby 泵的节奏带出
  （60Hz 泵 > 50Hz 帧率，足够）。
- 传输：AppData kind=0x56 走 `send_app_datagram`（QUIC datagram 非可靠
  车道，host 自动中继 BROADCAST）；聊天 kind=0x57 走可靠流。
- 接收：对端帧 → `handle_voice_payload` → 混音队列（游戏音频回调或
  VoiceService 独立输出流，靠 `set_game_active` 互斥）+ AEC 远端参考。

## 坑 1（最隐蔽）：cpal 回调闭包按值复制，跨回调状态永不累积

**现象**：麦克风电平条正常（电平 = 单次回调 RMS，不依赖跨回调状态），
但 20ms 凑帧缓冲 `pending` 永远到不了 320 样本，`tx.send` 一次都不触发。

**根因**：macOS 上 cpal/CoreAudio 的数据回调路径对闭包**按值复制调用**
（ObjC block copy 语义）。捕获在 `move` 闭包里的可变状态（`pending`/
`phase`）是每个副本一份，**跨回调不共享**——每次回调都从 0 开始。
之前为防 panic 加的 `catch_unwind` 闭包又把状态「 hoist」到了闭包内层，
同样是每帧重置（第一层教训：`catch_unwind` 的闭包每次执行都是新作用域，
跨回调状态连「外层 move 闭包」都放不得）。

**修复**：跨回调状态放 `Arc<Mutex<(phase, pending)>>`，回调里
`lock().unwrap_or_else(|p| p.into_inner())`（防毒）。Mutex 只被回调
单线程触碰，无竞争。

**证据法**：head 探针打印 `pending.len()`/`phase`——每次回调都从 0/0
开始即坐实。探针输出：

```
#0:   pending=0  phase=0 → 尾 pending=170
#200: pending=0  phase=0 → 尾 pending=170   ← 2 秒后状态还是 0！
```

**规则**：cpal 回调里任何跨调用状态一律 Arc<*>（Mutex/Atomic），绝不
依赖闭包捕获的可变性；`catch_unwind` 闭包内更不行。

## 坑 2：`as u64` 负样本符号扩展 → 平方溢出 → 进程 abort

**现象**：麦克风一开就崩，`attempt to multiply with overflow`。

**根因**：RMS 平方和写成

```rust
sq += i32::from(mono) as u64 * i32::from(mono) as u64;
```

`mono` 为负时 `(-16383i32) as u64` = 18446744073709535233（符号扩展），
平方必溢出 u64。音频信号一半样本是负数 → 开麦即炸。且发生在 cpal
回调线程 → panic 直接 abort 进程（见坑 4）。

**修复**：i64 域平方：`let m = i64::from(mono); sq += (m * m) as u64;`
（i16² 最大 1.07e9，任意帧长都不会溢出 i64）。

**规则**：音频数学里禁止 `i32 as u64` 参与乘法；平方和一律 i64/f32 域。

## 坑 3：实时回调 panic = 进程死亡，必须 catch_unwind 兜底

cpal 数据回调跑在音频驱动线程，panic 无法被宿主恢复 →
`fatal runtime error: Rust panics must be rethrown, aborting`。
修复后回调体整体包 `catch_unwind(AssertUnwindSafe(...))`，panic 时
探针记录 + 电平归零 + 丢一帧，**进程永不因回调崩**。附带收益：后续
任何新代码在回调里引入溢出，只表现为丢帧 + trace 有
`mic callback PANIC` 探针，不再崩程序。

## 坑 4：`level_of` i32 累加溢出（单测抓到的）

电平表 `sum::<i32>()` 平方和：320 样本 × i16² 最大 ≈ 3.4e11 ≫ i32::MAX，
大音量 debug 构建直接 panic。修 = i64 累加。此类 bug 在 debug（溢出
检查）必炸、release 静默错值——音频 DSP 一律宽类型起步。

## 坑 5：语音开关的「单一数据源」

开关最初有四份拷贝：EmuState.net.voice_enabled（V 键写）、manager 的
poll 同步、采集线程旗标（连接时读一次）、房间卡 chip（新增）。症状：
无游戏时 V 键无落点；游戏内开关互相覆盖。

**修复**：`VoiceService.enabled`（与 `peer_muted`）为唯一权威——等待房
采集线程、游戏内泵（manager 的 `voice_pump_flag` 就是它的克隆，且
poll 方向改为 **flag → EmuState 镜像**）、V 键、房间卡 chip 全读写它。
移交语义：等待房已开麦的会话进游戏时 `begin_voice` 幂等返回（采集线程
原样沿用），V 键自然接管同一旗标。

## 坑 6：传输选型与 host 中继语义

- **datagram vs 可靠流**：语音走 datagram（丢帧只损失一瞬，不重传不
  排队头，sonora AEC 前提下双讲自然）。lib.rs 里「macOS datagram ~50% 丢」
  的记录针对 lockstep 高频帧 GSO 场景，语音负载（50 帧/s × 653B）实测
  loopback 全到达 p95<4ms——不同负载不同结论，别一概而论。
- **guest 发 BROADCAST 而不是 target=0**：`target=0` 语义是「发给
  host 本人」（host 消费不中继）；要 host 中继给其他 guest 必须发
  `BROADCAST`（host 自己留一份、排除发送者）。链路测试曾因发 0 导致
  「中继测试」guest 收到 0 帧的假失败。
- **远端参考边界**：AEC 的 render 只含对端语音，不含本机游戏声——
  对方能听到我们扬声器漏出的游戏环境音（这不是回声）。要消需要把
  游戏输出混进参考，未做。

## 坑 7：等待期 QUIC 空闲连接永不超时 → 存活 ping

host 进程被杀后 guest 永远挂在房间里：等待期 iroh 连接没有任何流量，
QUIC 空闲连接不会自然超时，guest 的 recv 永远等不到 Closed。

**修复**：应用层存活监测——双方每 3s 发 ping（AppData kind=0x11，可靠
流），任何对端事件刷新 `last_seen`；超过 12s 无事件 `lobby_keepalive()`
返回 false，大厅主循环按「对方/房主已失联」收场。游戏内已有 10s 静默
看门狗（exchange SILENCE_LIMIT），等待期是补上的洞。

## 排障工具链（真机语音问题按序跑）

1. `anyemu --voice-selftest <秒>`：独立验证「采集 → 帧通道」（不走联机
   不走 UI），统计帧数并写 `/tmp/voice_selftest.pcm`（16kHz mono i16，
   `play -c1 -r16000 -b16` 试听）。**帧数 0 = 采集问题**（设备/权限/
   状态累积坑）；有帧 → 采集健康，继续 2。
2. `cargo test -p anyemu voice_data_link`：链路 e2e（假采集源 → outbox
   → datagram → 对端混音队列，绕过麦克风）。**绿 = 传输健康**；红按段
   排障（outbox → send_app_datagram → AppData 路由 → 混音）。
3. `anyemu --net-lobby-player host/guest`（LobbyHandle 已挂
   VoiceService）+ `ANYEMU_NETROOM_TRACE=<file>`：双真进程端到端。trace
   探针：`mic callback`（回调在跑/数据长度）、`mic tx.send`（帧出采集）、
   `voice capture 帧 → AEC`（发送线程活着）、`voice dg sent`（datagram
   出站）、`voice dg recv`（对端收到）、`mic callback PANIC`（兜底触发）。
   判读：host 有 capture/sent 无对端 recv → 传输/中继；两端 recv 都有
   但无声 → 播放段（VoiceService 互斥开关、混音）。

## 测试资产

- `netroom-core/tests/voice_flow.rs`：SDK 级语音传输（可靠流/datagram
  到达率与延迟量化、三方 host 中继、语音满载时 lockstep 照常出帧）。
- `net_lockstep::tests::voice_data_link_outbox_to_playback`：anyemu 层
  链路 e2e（假采集源，绕过麦克风——**注意它验证不了采集段**）。
- `voice::tests::aec_preserves_frame_and_suppresses_echo`：sonora AEC
  行为（帧长保持、回声压低 >30%）。
- `--voice-selftest`：唯一覆盖真实采集回调的验证手段。
