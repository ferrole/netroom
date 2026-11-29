# netroom-core Web（wasm32）支持设计方案

> 状态：设计稿（待评审）
> 关联：NETROOM_ARCHITECTURE.md（其中「明确不做 wasm」的决策由本文修订——iroh 1.5 起官方支持 wasm32）
> 已验证的先例：netroom-bevy-goldminer Web 版已跑通（本地双人）；本文覆盖其联机部分

## 1. 背景与目标

### 1.1 决策修订

NETROOM_ARCHITECTURE.md 曾记录「iroh 而非 WebRTC，纯原生（明确不做 wasm）」。该决策依据在
iroh 1.5 已失效：

- iroh 1.5 的 `build.rs` 在 `wasm32-unknown-unknown` 目标自动设置 `wasm_browser` cfg，
  依赖随之切换：QUIC（noq）、tokio、portmapper 仅非 wasm 编译；wasm 侧使用
  wasm-bindgen-futures、getrandom(`wasm_js`)、time(`wasm-bindgen`)。
- 传输：浏览器无 UDP，wasm 下走 **relay 的 WebSocket/WebTransport 通道**（中继模式，
  无直连打洞）。

因此「不做 wasm」可以升级为「不做 WebRTC（仍走 iroh 生态），新增 wasm relay 传输」。

### 1.2 目标

1. netroom-core 全部公开 API 在 `wasm32-unknown-unknown` 可编译、可运行（lockstep
   逐帧输入、建房/加入、心跳、观察者、重连快照语义不变）。
2. 桌面端（anyemu / netroom-server / netroom-ffi / examples）**行为与源代码零变化**。
3. 下游消费方（netroom-bevy-goldminer）撤除联机桩，浏览器双页（或浏览器↔桌面）联机。

### 1.3 非目标

- 不做 WebRTC / TURN（iroh relay 的 wss 通道已覆盖浏览器出网需求）。
- 不做移动端（Android/iOS）wasm 嵌入方案。
- 不在 netroom-core 内解决游戏层跨端确定性（模拟属于消费方，见 §6 指引）。

## 2. 现状审计

### 2.1 依赖矩阵

| 依赖 | 用途 | wasm32 可用性 | 动作 |
|---|---|---|---|
| iroh 1.5 | 传输 | ✅ `wasm_browser` cfg 自动（build.rs）；wasm 依赖 wasm-bindgen-futures | 零改动；需验证 `bind_prod_endpoint` 的 wasm 路径 |
| reqwest 0.12 | 信令 HTTP | ✅ 官方 wasm（浏览器 fetch 实现） | 零改动（SignalClient 原样） |
| zstd 0.13 | 重连快照压缩 | ✅ 有 `wasm` feature | 开启 `features += ["wasm"]` |
| tokio 1.x | spawn/time/sync | ❌ wasm32 不可编译（rt/net 模块） | **本文核心工作**（§3） |
| dirs（goldminer 侧） | 配置路径 | ❌ | 已 target-gate（goldminer 已处理） |

### 2.2 tokio 调用点清单（共 14 处）

| 文件 | 位置 | 调用 | 用途 | wasm 替代 |
|---|---|---|---|---|
| host.rs | 104 / 107 / 419 / 432 / 445 | `tokio::spawn` ×5+内层 | 房间事件泵、心跳、后台任务 | `rt::spawn`（wasm = `spawn_local`） |
| signal.rs | 294–299 | `tokio::spawn` + `time::interval` | 信令心跳循环（30s tick） | `rt::spawn` + `rt::interval` |
| guest.rs | 99 / 127 | `tokio::spawn` ×2 | guest 侧后台泵 | `rt::spawn` |
| guest.rs | 4 | `tokio::sync::{Mutex, mpsc}` | 内部同步原语 | `rt::Mutex`（wasm = `std::sync::Mutex`）+ `rt::mpsc`（wasm = `futures-channel`） |
| host.rs | 21 | `tokio::sync::mpsc` | 同上 | 同上 |
| lockstep/mod.rs | 627 | `tokio::time::timeout` | 逐帧泵等待事件（lockstep 心脏） | `rt::timeout`（wasm = `futures_timer::Delay`） |
| lockstep/mod.rs | 992 | `tokio::time::sleep` | shutdown 前 flush 等待 | `rt::sleep` |

### 2.3 公开 API 的 tokio 暴露

仅一处：`SignalClient::spawn_heartbeat(...) -> tokio::task::JoinHandle<()>`。
**全仓库无外部调用者持有该返回值**（anyemu 等都经由 `host_via_server`/`join_via_server`
间接使用，返回值被忽略）。→ 改为平台别名 `rt::JoinHandle`（原生 = tokio JoinHandle，
wasm = `()` 或轻量句柄），调用方源代码零改动。

### 2.4 消费方

| crate | 用法 | 受影响面 |
|---|---|---|
| anyemu | `block_on` 驱动 async API（52 处 tokio 引用，全部在 anyemu 侧） | 零改动（async fn runtime 无关） |
| netroom-server | 自带 tokio/axum（仅原生运行） | 依赖声明不动 |
| netroom-ffi | 独立线程 + `block_on` | 零改动 |
| netroom-bevy-example | tokio 通道（仅原生） | 零改动（保持原生 only） |
| netroom-bevy-goldminer | 已有 wasm 桩 | 撤桩（§5） |

## 3. 设计

### 3.1 原则

1. **公开 API 原生行为零变化**：抽象只存在于 `pub(crate)` 内部模块；原生实现
   一比一委托 tokio。
2. **cfg 分流优于运行时分派**：全部替换用 `#[cfg]` + 类型别名，无 trait object
   开销，无 Box 化。
3. **lockstep 泵语义不变**：`lockstep/mod.rs:627` 的 `timeout(wait, room_recv)`
   取消安全模式必须逐位保留（见 netroom 文档 input-pipeline-lockstep.md）。

### 3.2 新增内部模块 `rt.rs`

```rust
// crates/netroom-core/src/rt.rs（pub(crate)）
// 统一的异步运行时抽象：原生 = tokio；wasm = wasm-bindgen-futures + futures 组件。

// ---- 任务 ----
#[cfg(not(target_arch = "wasm32"))]
pub type JoinHandle = tokio::task::JoinHandle<()>;
#[cfg(target_arch = "wasm32")]
pub struct JoinHandle; // spawn_local 无可取消句柄，仅占位（语义见 3.3）

pub fn spawn<F>(fut: F) -> JoinHandle where F: Future<Output = ()> + 'static;

// ---- 时间 ----
pub async fn sleep(d: Duration);
pub async fn timeout<F: Future>(d: Duration, fut: F) -> Result<F::Output, Elapsed>;
pub fn interval(d: Duration) -> Interval; // 包装 tick 循环，MissedTickBehavior::Delay 语义保留

// ---- 同步原语 ----
pub type Mutex<T> = /* native: tokio::sync::Mutex<T>; wasm: std::sync::Mutex<T> */;
pub type MpscSender<T> = /* native: tokio::sync::mpsc::Sender<T>; wasm: futures::channel::mpsc::Sender<T> */;
pub type MpscReceiver<T> = /* 同上 */;
pub fn mpsc_channel<T>(cap: usize) -> (Sender<T>, Receiver<T>);
```

要点：

- **wasm 无 tokio runtime**：`spawn` → `wasm_bindgen_futures::spawn_local`；
  时间 → `futures-timer::Delay`（wasm 兼容，支持 `Delay::new`）；mpsc →
  `futures::channel::mpsc`。
- **interval 语义**：tokio 的 `MissedTickBehavior::Delay` 在 wasm 侧手动实现
  （`next = max(next + period, now)`），信令心跳依赖「不补帧、顺延」语义。
- **Mutex 差异**：tokio Mutex 是异步锁（`.lock().await`），std 是同步锁。审计
  guest.rs 的用法是否持有跨 `.await` 的锁守卫——若持有，wasm 侧需换
  `futures::lock::Mutex`（异步）而非 std（见 §8 风险 R3）。
- **JoinHandle 差异**：wasm 侧无 abort；全仓库仅 `spawn_heartbeat` 返回且无人
  abort——抽象只保留「存在性」，文档标注「wasm 侧不可 abort」。

### 3.3 已知语义差（原生 ≠ wasm，需评审确认）

| 项 | 原生（tokio） | wasm（spawn_local） | 风险 |
|---|---|---|---|
| 任务调度 | 多线程 work-stealing | 单线程协作式（仅 await 点让出） | 长计算会卡 UI；netroom-core 无长计算，可接受 |
| JoinHandle::abort | 支持 | 不支持 | 无调用者，不受影响 |
| timeout 取消 | future 被 drop 取消 | 同（futures 语义一致） | 无差异 |
| timer 精度 | ~1ms | 浏览器 ~4ms（后台页 ~1s 节流） | lockstep 泵在后台页会降速；见 §7 |

### 3.4 依赖分层（netroom-core/Cargo.toml）

```toml
[dependencies]
iroh.workspace = true          # wasm_browser 由 iroh build.rs 自动启用
reqwest.workspace = true       # wasm = fetch 实现
zstd.workspace = true
futures.workspace = true       # 新增（wasm 侧 channel/AsyncExt）
futures-timer = "3"            # 新增（wasm 侧时间）
toml.workspace = true

[target.'cfg(target_arch = "wasm32")'.dependencies]
zstd = { version = "0.13", features = ["wasm"] }   # feature 追加
getrandom = { version = "0.3", features = ["wasm_js"] }  # iroh 传递要求显式声明

[target.'cfg(not(target_arch = "wasm32"))'.dependencies]
tokio.workspace = true         # 全部 tokio 用法收敛到 rt.rs 后仅 rt.rs 可见
```

注意：workspace `tokio` 的 feature 集（rt-multi-thread/net 等）在 wasm 下不可见
——**前提是任何非 gated 路径不得引用 tokio**（§2.2 清单替换完即满足）。zstd 的
wasm feature 与基础 features 是 additive，原生构建不受影响。

### 3.5 Endpoint 绑定（host.rs / guest.rs）

- `bind_prod_endpoint()`（host）与 guest 侧的 endpoint 绑定拆分平台分支：
  - 原生：现状（UDP + 直连 + relay）。
  - wasm：`Endpoint::empty() → bind()`（iroh wasm 路径），无 `bind_addr`；传输仅
    relay-wss；`home_relay` 必须可达且为 wss。
- relay 地址来源：沿用现有配置（公共 relay 或自建）；**自建 relay 需开启 ws/wss
  监听**（iroh-relay 已支持，部署侧动作）。

### 3.6 信令与浏览器网络约束

| 项 | 动作 | 归属 |
|---|---|---|
| CORS | netroom-server（axum）加 CORS 中间件：`Access-Control-Allow-Origin` 按需收紧 | netroom-server |
| wss | 公共 relay 原生支持；自建 relay 需 TLS + ws 监听 | 部署 |
| 页面后台节流 | 浏览器后台页 timer 降至 ~1s 粒度 → lockstep 泵心跳/垫帧变慢，对端会视为迟滞 | 文档提示（游戏层「页面隐藏时暂停/离开房间」策略） |
| 双端同源 | 浏览器 ↔ 桌面跨端联机：桌面端 relay 正常；浏览器侧仅 relay | 支持矩阵见 §7 |

### 3.7 消费方适配（goldminer）

- 撤 `net_wasm.rs` 桩：`mod net` 直接按平台编译（net.rs 泵线程改 wasm 分支：
  `std::thread` → `spawn_local` 驱动 select 循环；tokio mpsc → futures-channel，
  经 `Game` 的类型别名已预留）。
- 事件循环：bevy 的 `Update` 系统轮询改为「`spawn_local` 泵任务投递 + 轮询
  channel」保持现有 poll 模式（不引入对 bevy executor 的深度耦合）。
- Web 版「暂不支持联机」提示移除。

## 4. 跨端确定性（消费方责任，非本文范围）

lockstep 要求双端模拟逐位一致。浏览器（wasm libm）与桌面（系统 libm）的
`sin/cos` 等超越函数可能存在 ULP 级差异 → 游戏层（goldminer sim 等）跨端联机前
必须把模拟内的超越函数替换为自带确定性实现（查表 / 固定多项式 / 定点数），
并用「wasm 与原生对同一输入序列产出相同状态哈希」的测试固化。

## 5. 分阶段实施与验收

| 阶段 | 内容 | 验收 |
|---|---|---|
| P0 | 新增 `rt.rs`（仅抽象 + 原生委托），**无行为变化** | native 全量构建 + 既有 e2e（upgrades / 传输 e2e / anyemu netplay e2e）全绿 |
| P1 | 14 处 tokio 调用点改走 `rt`；tokio 依赖 target-gate | native e2e 仍全绿；`cargo check --target wasm32-unknown-unknown -p netroom-core` 通过 |
| P2 | bind_prod_endpoint wasm 分支 + zstd wasm feature + 信令 CORS | wasm32 check（含 netroom-server 不回归）；本机 relay 手动互通冒烟 |
| P3 | goldminer 撤桩 + Web 双页联机 | 两浏览器页 join 同房：房间码互通、逐帧输入、desync 哈希每秒全过、断开提示正常 |

每阶段独立提交；P0/P1 是纯重构（原生行为不变），P2/P3 是功能增量。

## 6. 测试设计

- **P0/P1 回归**：`cargo test -p netroom-core`（含 lockstep 同步测试）+
  `cargo build -p anyemu -p netroom-server -p netroom-ffi -p netroom-bevy-example`。
- **P2 冒烟**：`wasm-bindgen-test`（wasm32 target）：两个 Endpoint 经本机 iroh-relay
  互发 N 条 datagram + 可靠流，断言全达。
- **P3 e2e**：`http.server` + 两页 Chrome（headless 可自动化）via 房间码 join，
  以 goldminer 的 desync 哈希上报为「跨端 lockstep 成立」的判据（模拟确定性由
  消费方保证，见 §4）。

## 7. 支持矩阵（目标态）

| 桌面↔桌面 | 桌面↔浏览器 | 浏览器↔浏览器 |
|---|---|---|
| ✅ 直连/relay（现状） | ✅ relay 中继 | ✅ relay 中继 |

## 8. 风险与开放问题

| # | 风险 | 缓解/待定 |
|---|---|---|
| R1 | iroh wasm 传输的成熟度（官方较新，relay-wss 断线重连行为未验证） | P2 冒烟先行；不稳定则 Web 联机延后，P0/P1 重构成果独立保留 |
| R2 | 浏览器后台节流（timer ~1s、rAF 停止）导致后台页 lockstep 停摆 | 游戏层页面可见性策略（隐藏=暂停/自动离房）；netroom-core 侧无需改动 |
| R3 | guest.rs 若存在跨 `.await` 持锁，std Mutex 不可用 | 实施时审计；必要时 wasm 侧换 `futures::lock::Mutex`（API 抽象吸收差异） |
| R4 | zstd `wasm` feature 的压缩/解压覆盖度 | P1 编译期验证；不行则快照在 wasm 侧降级为不压缩（协议已支持透传） |
| R5 | 信令 CORS 收紧策略（同源/白名单） | 部署侧配置项，默认仅同源 + 显式白名单 |
| R6 | 架构文档与本文不一致 | 实施时同步更新 NETROOM_ARCHITECTURE.md §决策表 |
