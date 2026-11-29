# Netroom 架构文档

> 2026-11-19。netroom 联机 SDK 的技术架构与设计决策（含 M5 传输与同步
> 升级后的现状）。路线图与阶段历史见 [NETROOM_ROADMAP.md](NETROOM_ROADMAP.md)。
> netroom 最初长在模拟器前端 anyemu 里（2026 年 11 月拆成独立项目），
> anyemu 侧的使用说明与内核白名单在 anyemu 仓库的 docs/netplay/ 下。

## 一、总体形态

netroom 是一套 **「HTTP 信令面 + iroh/QUIC 数据面」的自托管联机 SDK**，
三层一体：

```text
┌─ netroom-server   信令面：axum 纯 HTTP（建房/加入/心跳/大厅/metrics）
│                    只做房间表 + node 地址簿，数据零中转
├─ netroom-core     数据面 + 会话层（纯 Rust crate，async API）
│   ├─ RoomHost / RoomGuest   星型房间（连接、转发、成员事件）
│   ├─ LockstepSession        host 聚合的逐 tick 输入分发（一等抽象）
│   ├─ SyncTestSession        确定性自测（本地双实例对拍，CI 可跑）
│   └─ SignalClient           HTTP 信令客户端 + 心跳
└─ 宿主绑定
    ├─ netroom-ffi          C ABI（cbindgen），轮询式，给 Unity/Godot
    ├─ netroom-godot        GDExtension 包装
    └─ netroom-bevy-example Bevy 直连示例
```

关键代码位置（`crates/netroom-core/src/`）：
[frame.rs](../crates/netroom-core/src/frame.rs)（线协议）、
[host.rs](../crates/netroom-core/src/host.rs)（星型中继）、
[guest.rs](../crates/netroom-core/src/guest.rs)、
[lockstep/mod.rs](../crates/netroom-core/src/lockstep/mod.rs)（同步内核）、
[sync_test.rs](../crates/netroom-core/src/sync_test.rs)、
[signal.rs](../crates/netroom-core/src/signal.rs)。

## 二、设计决策（为什么是现在这样）

| 决策 | 理由 |
|---|---|
| lockstep 优先，不做默认回滚 | 模拟器核心快照大（PS1/3DS 几十 MB），重模拟代价高；确定性由核心白名单保证。回滚是 opt-in 的预测模式（见 §五.6），只适合小状态核心 |
| 星型拓扑，host 中继 | lockstep 聚合点天然在 host；消灭了 P2P mesh 的多端点断线传播问题（ggrs 最复杂路径）；host 权威消息模式免费获得 |
| iroh 而非 WebRTC | 纯原生（明确不做 wasm）、免部署 TURN（relay 兜底内置）、QUIC datagram 直接对应非可靠通道；代价是信令断开后无法加入新 peer（重连待 iroh 上游） |
| 信令极简 HTTP | 任何引擎内置 HTTP 客户端即可建房/加入；Unity 只需 native lib 承载数据面 |
| 传输硬绑 iroh，不做 trait | 抽象了也没第二实现；iroh 自带穿透 + relay，硬绑是正确决定 |
| 「netroom 是管道，确定性是你的责任」 | SDK 提供 hash 上报 + 重同步原语，不猜应用的模拟语义 |

## 三、数据面：房间层（RoomHost / RoomGuest）

- **拓扑**：host 绑定 iroh endpoint（生产 `presets::N0`，测试/局域网
  `local_endpoint()` = Minimal），guest 经 discovery/直连地址拨号。
- **握手**：HELLO（meta + proto 版本 + 角色）→ WELCOME（分配 idx、
  成员表、协商版本）。host = idx 0，guest 从 1 递增。
- **双通道**：RELIABLE=1（QUIC 双向流，可靠有序）、UNRELIABLE=2
  （QUIC datagram，单包 ≤1200B，可能丢/乱序）。
- **线协议 v1 帧**（一条双向流）：`[kind u8][target u16 BE][channel u8]
  [len u16 BE][payload]`。guest 的 DATA 按 target 路由（BROADCAST 展开
  给其他 guest + 送达 host），host 改写来源 idx。
- **控制面**：host 的出站队列（mpsc per guest）满时丢帧不阻塞房间；
  kick = 关连接 → reader EOF → 成员表移除 + PEER_LEFT 广播。

## 四、信令面（netroom-server）

- `POST /v1/rooms`（建房，返回 5 位房间码）、`POST /v1/rooms/:code/join`
  （返回 `{you, host_node_id, peers}`；host_node_id 是完整 EndpointAddr
  JSON，含直连地址 + relay URL，退回裸 node id 走 n0 discovery）、
  heartbeat（30s 间隔，TTL 90s，host 过期 = 解散）、leave、
  `GET /v1/rooms?app_id=`（大厅，`listed` 标记隔离）、`/metrics`。
- 可选 Bearer 鉴权、每 IP 限流、优雅停机。默认端口 38198。
- 客户端高层流程：`RoomHost::host_via_server(...)` /
  `RoomGuest::join_via_server(...)`。

## 五、会话层：LockstepSession（同步内核）

### 1. 基本模型

host 把全员输入聚合成**权威帧**广播（每客户端每 tick 一个包，人数
增长带宽线性可控）；本地输入在模拟 tick `t` 提交，上线为 wire tick
`t + input_delay`；掉队 guest 用最近输入**垫帧**，连续垫帧标记
`PeerLagging`，超过 `lag_tolerance` kick 并广播 DROP；应用每
`hash_every` tick 上报 64 位状态 hash，host 比对不一致广播 DESYNC
（应用侧走快照重同步：`set_ticks_paused` 停帧 → 快照经 AppData 分片
传输 → 恢复）。

### 2. 协议版本协商（M5）

HELLO/WELCOME 携带 `proto` 字段（serde default 缺省 = 1，旧库双向
兼容），协商结果 = `min(两端)`。`PROTO = 2` 启用：帧 datagram 路径、
ACK 补发、帧压缩、观察者、运行时 input delay。任一端旧库自动回退
可靠流路径，无硬版本门禁。

### 3. lockstep 线上帧（kind 40..50 保留，应用自定义 kind 避开）

```text
INPUT(40) guest→host:  [tick u64][input bytes]
FRAME(41) host→全体:   v1: [tick u64][n u8]（[idx u16][len u16][input]×n）
                       v2: 增量编码，见 §5.5
HASH(42)  →host:       [tick u64][hash u64]
DESYNC(43) host→全体:  [tick u64][idx u16]
DROP(44)  host→全体:   [idx u16]
ACK(45)   guest→host:  [next_wire_tick u64]（连续水位，一推进就发）
SNAP(48)  host→guest:  [from_tick u64][cnt u16][seq u16][zstd 分片]
SNAP_ACK(49) g→h:      [from_tick u64]
```

### 4. 传输路径（M5 核心：消灭队头阻塞）

- **proto≥2**：FRAME 走 QUIC datagram（单包 >1200B 自动回退可靠流）；
  guest 按**水位 ACK**（`next_wire_tick` 一推进就发，9 字节），
  host 从 64 帧历史窗口补发缺帧（单 ACK 预算 16 帧）；guest 未确认
  输入 50ms 重发。丢包只影响单帧，不再队头阻塞整条流。
- **proto=1**：FRAME/INPUT 全走可靠流（旧行为）。
- guest 侧乱序/缺帧进 `frame_buf`（BTreeMap），连续后按序解码。

### 5. 帧压缩（FRAME v2）

- 每输入 `[idx u16][flags u8]`：bit0 = 与基准帧同值（省略字节），
  否则 `[len u16][bytes]`。
- **增量基准 = 该 guest 已确认水位处的帧**（ACK 保证其已解码，接收端
  的 `prev_frame_inputs` 恰好等于这一帧）——中途加入者 / 缺帧者自动
  全量编码，杜绝「增量基准缺失 → 解码失败 → 帧滞留缓冲」的卡死。
  补发序列内基准随前缀推进（首帧全量，其后基准 = 上一帧）。
- 帧超过 `DATAGRAM_MAX` 时对 proto2 guest 也回退可靠流。

### 6. 输入缓存与存活判定

- host 对每个 guest 维护**按 tick 精确**的输入表（BTreeMap，窗口 64
  tick）：出帧时精确匹配该 tick，缺失垫「≤t 的最新一份」；提前到达的
  未来 tick 输入（本地 delay 缓冲）不会错位——修掉了旧版
  `last_input` 单槽导致提前 1 tick 输入错位的问题。
- **存活 = 输入前沿推进**：`tick > last_tick` 才重置垫帧计数。host
  追帧爆发时慢 ≠ 掉队（不会误踢）；同 tick 重发（ACK 补发路径）不算
  推进；前沿完全停止才会被 `lag_tolerance` 剔除。

### 7. 运行时可调 input_delay + 自适应

- **delay 是纯本地属性**：帧号与 delay 解耦，`submit(played) →
  wire = played + wire_base + 本地 delay`。增减无需全网同步——
  增大时期间的 wire tick 由 host 垫帧（ggrs gap-fill 同效）；减小时
  个别输入落进已出帧 tick 被忽略一拍，帧权威保证双端一致。
- `adaptive_delay`：每 500ms 采样 QUIC 路径 RTT，目标
  `ceil(rtt / (2×周期)) + 1`，连续两次一致才生效（滞回），夹在
  `[1, max_delay]`。局域网 ≈2 帧，公网自动放大。

### 8. 观察者与中途加入

- **观察者**：HELLO 带 `role=observer`，只收帧不发输入；host 不等、
  不垫帧计数、不 kick。
- **中途加入**（host `late_join=true`）：已开局房间的新玩家 →
  host 应用收到 `LateJoinRequested` → `late_join_admit(idx, from_tick,
  snapshot)` → SDK zstd 压缩 + 60KB 分片下发（SNAP）→ guest 加载后
  `wire_base = from_tick` 平移 played 计数、追放缓冲帧 → SNAP_ACK
  转正（此前的输入 host 不收，垫帧不计落后）。未开配置的加入者直接
  踢（防 host 永等其输入整房卡死）。

### 9. 回滚预测模式（opt-in，`max_rollback_frames > 0`）

guest 本地按 tick_hz 步进（不等帧到达），未确认输入用最近已知值预测；
每 tick 发 `Checkpoint`（存快照）+ `Step`（带输入与 predicted 列表）。
确认帧晚到且与预测不一致 → `Rollback { from, to, inputs }` 事件由
应用加载快照重放。确认超出修正窗口发 `CorrectionDropped`（应用应走
快照重同步）。host 侧预测模式不等 guest、不 lag kick——帧即权威，
客户端修正自己。适合小状态核心（NES/PICO-8），input_delay 强制 ≥1。

### 10. host 自适应降速（`adaptive_pacing`）

每 120 tick 结算垫帧率：>25% 拉长周期（每次 ×1.1，上限 2 倍），
<5% 回收（×0.95），变化 ≥5% 发 `PacingChanged` 供 UI 显示。

## 六、确定性自测（SyncTestSession）

ggrs SyncTestSession 语义：本地双实例喂同一输入序列，每 `check_every`
tick 比对 hash；分叉报告 `Desync{tick, 两侧 hash}`，随后从
`check_distance` 前的检查点回滚重放一次区分「非确定但可恢复」与
「真确定性破坏」。应用实现 `SyncTestSim`（advance/save/load/hash）
四个方法即可接入 CI。

## 七、anyemu 侧消费方式

- **线程模型**：大厅/会话各持一条 helper 线程（`LobbyHandle::spawn_host/
  spawn_guest`），经 Mutex 信箱与 UI 交换状态；emu 线程每帧
  `exchange_buttons(local)` → lockstep 返回聚合帧双槽位（帧即权威，
  垫帧值也按帧应用，否则从垫帧 tick 起永久分叉）。
- **大厅**：两段式「先建房后开局」——等待期经信令建房（iroh 直连），
  host 广播 ROM 指纹 + 标题（可整文件分片传输），guest「准备」后
  开局；开局走 ANEM 握手（ROM SHA-256 指纹 + savestate 同步）。
  局域网模式 = 内嵌信令服务器 + mDNS 发现。
- **联机参数**：tick_hz=60、input_delay=2、max_input_bytes=2（u16
  手柄位）、lag_tolerance=30（半秒抖动）、resync 控制帧带 60 帧提前量、
  连续 resync 失败 >3 次散伙。
- **系统设置「联机」栏目**（prefs）：联机延迟（自动=adaptive_delay，
  默认）/ 弱网容忍（=adaptive_pacing，默认关）/ desync 检测间隔
  （=hash_every，缺省回落环境变量）。每次建房/加入时读取，进行中
  对局不受影响。回滚预测**有意不设开关**——tetanes 确定性修复并通过
  白名单验证前不暴露。
- **诊断**：RTT 双路测量（QUIC 网络层 + 应用层 PING EWMA）、
  `path_info()`（Direct/Relay）、`debug_state()`（死停定位）、
  `--net-e2e-lobby` 全流程冒烟。

## 八、测试矩阵

| 层 | 测试 | 覆盖 |
|---|---|---|
| 线协议 | frame.rs 单测 | 编解码 roundtrip、旧版缺省、坏输入拒绝、v2 增量 |
| lockstep | tests/lockstep.rs | 三人帧一致、垫帧→剔除、desync 检测（并发泵） |
| 流量 | tests/lockstep_flow.rs | 300 tick 持续出帧、暂停/恢复后继续（回归死停） |
| 规模 | tests/lockstep_scale.rs | 32 人聚合一致性 |
| 房间 | tests/star.rs、m4.rs | 星型转发、datagram、大厅隔离 |
| 信令 | tests/via_server.rs | HTTP 信令端到端 |
| M5 | tests/upgrades.rs | 观察者、中途加入追帧、预测模式收敛且回滚 >0 |
| 自测 | sync_test.rs 单测 | 确定性通过 / 非确定检出 |
| anyemu | net_lockstep/ 测试 + `--net-e2e-lobby` | 真实核心双机同步、全流程冒烟 |

## 九、已知边界与后续

- **重连不做**：0-RTT 重连等 iroh 上游暴露配置（roadmap M4 遗留）；
  掉线即散伙，应用层重开房间。
- **快照重同步的传输走 AppData**（应用自管分片），中途加入的快照才走
  SDK 的 SNAP 通道；两者尚未统一。
- **预测模式与观察者/中途加入互斥**（后者仅经典模式）；late join 追帧
  窗口受 `PRESYNC_BUF_MAX`（1024 帧）限制。
- 回滚预测在 anyemu 的启用待 tetanes 确定性修复（netplay/KNOWN-ISSUES
  待修②）+ 核心白名单准入。
