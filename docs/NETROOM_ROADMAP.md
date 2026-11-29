# Netroom Roadmap：从 anyemu-server 到通用独立游戏联机服务

> 2026-11-13 立项。目标：把 anyemu-server（175 行 rendezvous + 双人 TCP 管道）
> 扩展为通用的独立游戏联机服务 **netroom**，提供 Rust SDK，
> Bevy 直接依赖、Godot 走 gdext、Unity 走 C# P/Invoke。
> anyemu 是第一个用户：自己的模拟器先验证 SDK 好用，再谈对外。

## 定位与差异化

现成方案（Nakama / Colyseus / Photon）的问题：部署重、按 CCU 收费、
非 Rust、或对 lockstep 类游戏过重。netroom 的差异化：

- **单 binary 自托管**，几 MB，即起即用
- **房间码即开即玩**，延续 anyemu 现有交互（无账号、无大厅必需）
- **lockstep 优先**：逐帧输入分发是一等抽象（anyemu 逐帧输入字节天然如此），
  对确定性独立游戏是最佳联机模型，也是现有产品最弱的一环
- **定位小规模：几十人小房间（典型 8–32）**，但代码不设硬性人数上限，
  容量由部署配置（`--max-players`）与机器承受力决定。不做百人大厅/大逃杀
  的专门优化——那需要 interest management 和分片，超出自托管单 binary
  的定位；规模超限是部署方的选择，不是协议的限制

## 核心决策（已定，不再反复）

1. **传输层：iroh 数据面 + HTTP 信令面**（2026-11-13 由 WS 优先改定）。
   - 信令面：纯 HTTP/JSON（建房/加入/心跳/离开）。任何引擎的内置
     HTTP 客户端都能完成建房与加入，**不需要 native lib**。
   - 数据面：iroh（= QUIC + TLS + NAT 穿透 + relay 兜底，全白送）。
     客户端两两之间或与 host 之间直接建立 QUIC 连接，服务器**不碰数据**。
     代价：Unity/Godot 只有数据面需要 native plugin（iroh 纯 Rust，
     经 netroom-ffi 的 C ABI 封装出插件）。
   - ALPN：`netroom/1`。
2. **拓扑：星型，host 中继。** 加入者连接 host 的 iroh endpoint，
   host 负责转发/广播与房间事件（有人加入/离开）。服务器只做
   房间表与 node 地址簿（rendezvous），数据零中转——server 带宽压力
   接近零，relay 兜底由 iroh 基础设施（n0 relay）承担。
3. **lockstep 聚合在 host 侧。** 服务器不参与数据面，所以 tick 聚合
   由 SDK 在 host 端实现（M2 的 `LockstepSession`）。
4. **SDK 分层：** `netroom-core`（纯 Rust crate，async API）→
   `netroom-ffi`（C ABI + cbindgen 头文件，含 tokio runtime 封装）→
   Godot gdext 包装 / Unity C# P/Invoke。
5. **房间通用化：** `rom_sha256` → `app_id + version + 房间元数据(任意 bytes)`。
   哈希校验语义变成「客户端版本一致性检查」。

## 线协议 v1

- **信令面（HTTP/JSON，M1 定稿）**：
  - `POST /v1/rooms`：`{app_id, version, meta?, max_players?, node_id}`
    → `{code}`（host 已在本地起好 iroh endpoint 后注册）
  - `POST /v1/rooms/{code}/join`：`{app_id, version, meta?, node_id}`
    → `{you: idx, host_node_id, peers:[{idx, meta}]}`；版本不一致拒绝
  - `POST /v1/rooms/{code}/heartbeat`、`POST /v1/rooms/{code}/leave`
  - peer 增减的实时通知走数据面控制帧（host 广播），不靠 HTTP 轮询
- **数据面（QUIC bi 流，二进制帧，M0 实现）**：
  ```
  [kind u8][target u16 BE][channel u8][len u16 BE][payload…]
  ```
  - kind：`HELLO`(1) / `WELCOME`(2) / `DATA`(3) / `PEER_JOINED`(4) /
    `PEER_LEFT`(5)；HELLO/WELCOME/PEER_* 的 payload 为 JSON，DATA 为不透明字节
  - `target`：目的 peer_idx，`0xFFFF` 广播；host 转发时把 target 改写为
    发送方 idx，接收方由此知道帧的来源
  - peer_idx：host 分配，0 = host 自己，guest 从 1 起（u16，不设协议上限）
  - channel：透传字节，SDK 预留 `RELIABLE=1`（QUIC bi 流，M0 唯一实现）

## 现状盘点（可复用资产）

- `net_iroh.rs` 的 iroh API 用法（`Endpoint::bind(presets::N0)`、accept/connect、
  bi/uni 流）→ 直接搬进 netroom-core
- 房间码生成（5 位去混淆字符集）→ 迁到 netroom-server（M1）
- 版本一致性校验（rom hash）→ 泛化为 app_id+version（M1）
- 32 房上限 + 最早过期 → 可配置限额 + TTL（M1）
- 丢弃重做：TCP 行文本协议、每连接一线程模型、仅 2 人假设、
  服务器数据转发（iroh 数据面下不再需要）

## 阶段规划

### M0 — netroom-core：数据面 + 帧协议（不含服务器）✅（2026-11-13 完成）

- 新建 `crates/netroom-core`（已加入 workspace）
- 帧协议 v1（数据面部分，见上）编解码 + 单元测试
- `RoomHost`：绑定 iroh endpoint、分配 idx、HELLO/WELCOME 握手、
  星型转发/广播、GuestJoined/Data/GuestLeft 事件、peer 表
- `RoomGuest`：连接 host（ticket 或直连地址）、join 握手、
  send/broadcast、Data/PeerJoined/PeerLeft 事件
- 提供两条绑定路径：`presets::N0`（生产，n0 discovery+relay）与
  外部传入本地 endpoint（测试/局域网，不依赖外网）
- 验收：帧编解码单测；同进程双 endpoint 集成测试——host + 2 guest
  完成握手、互发数据、广播路由正确、guest 掉线事件到达

### M1 — netroom-server 信令面（anyemu 迁移）

> 2026-11-13 完成（编译零警告，workspace 测试全过：anyemu 9、
> netroom-core 6、netroom-server 5，SDK 级端到端含信令+直连+互通）。
> 「两台真实机器经信令服务器互通」待手动冒烟。

- 新建 `crates/netroom-server`（tokio + axum 纯 HTTP），替代 anyemu-server：
  - 信令端点（见线协议 v1）、房间码（复用 5 位生成）、app_id 命名空间、
    version 校验、心跳/TTL、断开清理
  - 鉴权 v0：`--token <secret>` 可选全局 app token；限流：每 IP 请求速率
  - 数据零中转：服务器只剩房间表 + node 地址簿，带宽需求近零
- `netroom-core` 增加 `signal` 模块（reqwest HTTP 客户端），
  `Room::host_via_server(url)` / `join_via_server(url, code)` 串起
  「HTTP 注册 → iroh 直连」完整流程
- anyemu 联机「服务器模式」迁移到 netroom-core（逐帧输入 = DATA 帧，
  语义不变），删除 anyemu-server
- 验收：anyemu 三种联机模式（P2P/服务器/iroh）全回归；
  两台真实机器经信令服务器建房/加入并互通

### M2 — lockstep 一等抽象（host 侧）✅（2026-11-13 完成）

> SDK 侧与参考实现均落地——`LockstepSession`（host 聚合广播、input delay、
> lag 宽限 + 垫帧 + kick 剔除、desync hash 钩子、AppData 透传、
> send_app_data 握手通道），`RoomHost::kick` 落地。
> anyemu 服务器联机迁移到 lockstep 会话（net_lockstep.rs 替代字节流适配，
> ANEM 握手走 AppData 帧，逐帧输入走 tick 聚合）。
> 验收：三人帧一致性 / 掉队剔除 / desync 判定 / 32 人规模聚合（0.77s）
> 集成测试全过；anyemu 测试 9 项回归无恙。

- SDK 增加 `LockstepSession`（跑在 RoomHost/RoomGuest 之上）：
  - 按 tick 聚合全员输入：host 收集各家输入帧、定 tick 边界、广播聚合帧
    （每客户端每 tick 只收一个包；32 人 × 4B × 60tick ≈ 8KB/s 入站，
    人数再增带宽线性上涨，是定位小规模的原因之一）
  - tick 速率协商、输入延迟（input delay）参数、慢玩家追赶策略——
    **人越多掉队问题越突出**：任一玩家掉队全房等待，必须支持
    per-player 网络质量上报与自动掉队剔除（host 判定 + 广播）
  - desync 检测钩子：每 N tick 交换状态 hash（SDK 只负责传输，比较逻辑在游戏侧）
- anyemu NES 联机迁移到该模块（行为应与 M1 等价），作为参考实现
- 验收：anyemu 联机帧同步无回归；netroom-core 测试模拟 32 人
  不同延迟（含 1 家模拟掉队）下的 tick 收敛与剔除

### M3 — FFI 与引擎绑定

> 2026-11-13：主体落地——`netroom-ffi`（C ABI：轮询式事件 + 非阻塞句柄，
> tokio 封装在内部线程；端到端 FFI 测试经信令互通）、cbindgen 生成
> `bindings/netroom.h`、Unity C# 绑定（P/Invoke + MonoBehaviour 主线程
> 分发，drop-in）、Godot 4 GDExtension crate（godot-rust 0.5，
> NetroomClient 节点 + 信号）。引擎内 demo 场景与双机验收待各引擎工程侧。

> 2026-11-13：Bevy 侧提前有了验证载体——`crates/netroom-bevy-example`
> （headless MinimalPlugins，信令建房 → iroh 直连 → 30Hz 位置同步，
> 双端持续互通 10s 自动判定通过退出）。三进程冒烟已在本机通过。

- `crates/netroom-ffi`：C ABI（回调式事件通知，tokio runtime 内部封装，
  避免跨 FFI 的 async），cbindgen 出 `netroom.h`
- Godot：gdext 包装 crate（Godot 4.x），发布为 GDExtension；
  同时验证直接 P/Invoke C ABI 路线
- Unity：C# 包（P/Invoke + 回调 marshal + 主线程 dispatch 示例）
  - 信令面可用 UnityWebRequest 直接做（无 native lib），
    native plugin 只承载数据面
- 验收：Godot demo 场景（两台机器房间码互通）；Unity demo 同；
  各平台至少 macOS + Windows 构建脚本

### M4 — 打磨与运营件 ✅（2026-11-13 完成）

> 非可靠数据面（QUIC datagram，channel::UNRELIABLE，单包 ≤1200B，
> host 同构路由）、大厅查询（GET /v1/rooms?app_id=…，建房 listed 标记）、
> /metrics Prometheus 端点、优雅停机全部落地；0-RTT 重连未做（iroh 层面
> 未暴露对应配置，待上游）。
> 验收：datagram 三方互通 / 大厅隔离 / metrics 计数集成测试全过。
> 帧同步延迟对比待真机实测；后续可补 RoomHost::kick 之外更细的
> 房间管理 API（列出成员、按 app 统计等）。

- 数据面调优：QUIC 参数（0-RTT 重连、datagram 通道给非可靠数据，
  channel 语义落地 `UNRELIABLE=2`）
- 大厅查询（可选启用）：`GET /v1/rooms?app_id=…` 公开房列表
- 运营件：结构化日志、房间指标暴露（prometheus 文本端点即可）、
  优雅停机（先广播再关房）
- 验收：WS→无（已无 WS 后端）；anyemu 切 iroh 数据面后
  帧同步延迟对比记录在案

### M5 — 传输与同步升级 ✅（2026-11-19 完成）

> 借鉴 ggrs（请求-响应回滚、UDP 缺帧补发、运行时 input delay）与
> matchbox（channel 配置）的设计，lockstep 层升级。协议版本协商
> `min(两端)`：任一端旧库自动回退可靠流路径，双向兼容。

- **帧走 datagram**（proto≥2）：FRAME/INPUT 走 QUIC datagram，丢包只
  影响单帧不再队头阻塞可靠流；guest 按水位 ACK（水位一推进就发），
  host 从 64 帧历史窗口补发缺帧；guest 未确认输入 50ms 重发
- **帧压缩**（proto≥2）：FRAME v2 增量编码，增量基准取「该 guest 已
  确认水位处的帧」（ACK 保证已解码）——中途加入者/缺帧者自动全量，
  杜绝增量基准缺失导致的解码卡死
- **按 tick 精确输入缓存**：host 侧 GuestLag 从单 last_input 改为
  BTreeMap（修掉提前 1 tick 输入错位的旧问题）；垫帧取 ≤t 的最新值；
  存活判定按「输入前沿是否推进」（追帧爆发时慢≠掉队，同 tick 重发
  不算推进）
- **运行时可调 input_delay**：delay 改为纯本地属性（帧号与 delay 解耦），
  `set_input_delay` 增减无需全网同步；`adaptive_delay` 按 QUIC RTT
  自适应（目标 = ceil(rtt/2周期)+1，滞回防抖，夹在 [1, max_delay]）
- **观察者**：HELLO 声明 role=observer，只收帧不发输入，host 不等、
  不垫帧计数、不 kick
- **中途加入**（host `late_join`）：LateJoinRequested → 应用
  `late_join_admit(idx, from_tick, snapshot)` → zstd 压缩分片下发 →
  guest 加载后从快照 tick 追帧（wire_base 平移 played 计数），
  SNAP_ACK 转正；已开局且未开启配置的加入者直接踢（防 host 永等）
- **回滚预测模式**（`max_rollback_frames > 0`，input_delay 强制 ≥1）：
  guest 本地按 tick_hz 步进 + 最近确认值预测，迟到帧与预测不一致发
  `Checkpoint`/`Step`/`Rollback` 事件由应用回滚重放；确认超出修正窗口
  发 `CorrectionDropped`（应用应走快照重同步）；host 侧预测模式不等
  guest、不 lag kick
- **host 自适应降速**（`adaptive_pacing`）：每 120 tick 结算垫帧率，
  >25% 拉长周期（最高 2×），<5% 回收，`PacingChanged` 事件供 UI
- **确定性自测**：`sync_test::SyncTestSession`（ggrs SyncTestSession
  语义）——本地双实例同输入对拍，每 N tick 比 hash，分叉报告 +
  check_distance 回滚重放复检，CI 可跑
- 验收：upgrades.rs（观察者 / 中途加入追帧 / 预测模式收敛且回滚
  次数 >0）+ 存量 lockstep/flow/scale/star/m4/via_server 全绿

### M5.1 — anyemu 应用侧接入：中途加入/重连 + 观战 ✅（2026-11-20）

> M5 的三个应用侧新特性中，中途加入与观察者接入 anyemu；回滚预测
> 暂缓（tetanes 确定性待修、mame2003 对拍不可用，先用 SyncTestSession
> 筛核心）。

两机 lockstep 的语义约束：对局只有 2 个手柄位，故
- **中途加入 = 掉线重连/替补**：host 玩家位空缺（对端掉线不散伙，
  单机继续出帧等待）时，新玩家凭房间码加入 → host 抓当前状态快照
  admit → joiner 加载快照接管玩家位。玩家位有人时拒绝新玩家（仅
  观战可进）。
- **观战加入 = 快照 + 只收帧**：已开局房间勾选「以观战加入」→ SDK
  快照追帧 → 本地输入不下场、不上报 desync hash。

anyemu 侧要点：
- 建房席位 = 2 玩家 + 2 附加席（`net_spectate`/`net_late_join` 任一
  开启时，服务器按成员总数计席位）；系统设置「联机」新增中途加入/
  观战两开关（建房时读取）
- SDK 改动：`handle_join` 对已开局房间的观察者也发 `LateJoinRequested`
  （无快照的观战只能看加入点空状态）；`late_join_admit` 观察者不入
  输入聚合表；`join_via_server_with_role` 透传 role；暴露
  `is_observer`/`peer_is_observer`/`player_peers`/`kick_peer`
- 游戏内加入对话框二选一探测：发 ANEM hello 后同时等「ANEM 应答
  （等待房）」与「SDK 快照（已开局）」，20s 超时
- 测试：late_join_player_reconnects_after_drop / observer_joins_midgame
  _and_watches / late_join_rejected_when_player_slot_full

## 明确不做

- 账号系统、好友、持久化存储（需要时接 Nakama，不重复造）
- 服务端权威状态复制/interest management（服务器不碰数据面）
- 浏览器 WebAssembly SDK（iroh 有 wasm 支持但优先级低，等有人要）
- 自建 STUN/TURN（iroh 直连失败即走 n0 relay，不做更复杂的穿透策略）

## 风险

- **Unity native plugin**：数据面必须 native lib（iroh）；缓解——信令面
  纯 HTTP，插件只承载 QUIC 数据面，且 FFI 面保持极小（host/join/send/
  recv/poll/close 七八个函数）
- lockstep 对非确定性游戏无效：SDK 文档要明确「netroom 是管道，
  确定性是你的责任」，desync hash 钩子只是体检工具
- 单人维护：每阶段必须有 anyemu 实际使用做回归，不做没有用户的抽象
