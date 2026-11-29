# netroom lockstep 输入管线：真锁步修复与传输层 e2e

> 2026-11-21 FBNeo 联机排查实录。现象、根因、修复、验证工具全记录。
> 结论先行：**host 出帧时钟绝不能甩开 guest 输入标签；传输层改动必须过
> `realtime_transport_e2e_input_flow`**。

## 现象

FBNeo 双人联机（等待房间握手成功后）：

- guest 投币要按十几秒才生效，之后按键"粘滞"（松开无效、连发、操作失灵）
- host 侧提示「对方已掉线 · 对局继续」（padded_streak 涨满被踢）
- 部分会话出现「握手完成 100ms 后对方掉线」（独立 bug，见下）
- FC/NES 会话往往正常——节奏错配不触发，不是内核差异

## 根因

host 出帧时钟（`next_frame_at += period`）与 guest 输入标签
（`wire = played + input_delay`）**之间没有任何耦合**：

1. host 的 recv 循环只要晚进一轮（调度抖动、渲染卡顿、任意阻塞），就会以
   1ms 间隔**突发追赶出帧**（`next_frame_at` 落后 now 时连发多帧）；
2. 突发期间 host 的 wire tick 前进了 N，guest 的 played 只前进 1——
   guest 之后所有输入标签**永久**落后 N；
3. 带旧标签的输入到达时对应 tick 已过 → host 永久垫「最近已知输入」→
   **按键粘滞/操作失灵**；
4. `padded_streak` 无限增长 → 踢人 → 「对方已掉线」级联。

历史怪象全部是这一机制的积累表现：输入消费停滞、半速消费（突发成对帧 +
消费跳过 flush）、+795 帧偏移、tick 1239 截断。与 wire_base、GSO、
datagram 均无关（v1/v2 都复现）。

此前的宽限垫帧（`complete || over`，over = 超过 lag_tolerance 宽限即允许
无 guest 输入出帧）就是根因所在——它允许 wire 时钟无界甩开 guest 标签。

### 历史时间线

| 日期 | 提交 | 说明 |
|---|---|---|
| 11-13 | `af4f164` | 原始 TCP 对称锁步：host 发输入后阻塞等对端，标签不可能漂移——**正常** |
| 11-13 | `80ab2e0` | **M2 ggrs/matchbox 重构：引入权威 wire 时钟 + 宽限垫帧，bug 诞生** |
| 11-19 | `87e011e` | M5 datagram 路径 + dup 补发风暴，触发更频繁 |
| 11-21 | `8276fd1` | 真锁步修复 + 实时 e2e（本文档） |

## 修复（`8276fd1`）

### 1. 真锁步：缺输入就等，绝不垫帧推进 wire

`netroom-core/src/lockstep/mod.rs` recv() 的 host 出帧条件去掉 `over`：
非预测模式下 `complete`（全员输入就绪，catching_up 豁免）才出帧，否则停钟
等待。活 guest 慢则整房一起慢（锁步语义），偏移恒为 delay，可恢复。

死 guest 兜底：宽限内持续无输入 → 宽限踢（`drop_peer(kick=true)`）。计时用
独立的 `emit_stall_since`——**不能用 `next_frame_at`**（else 分支每轮都会
把它推到 now+1ms，宽限判断永不成立 → 整房死锁，第一版实现踩过）。

`set_ticks_paused(true)` 时清 `emit_stall_since`（同步暂停不算停滞）。

### 2. ACK 补发只在真缺帧时触发

此前每个 ACK 都把「≥ 水位」的帧全量重发（在途 2-3 帧也重发，~60 ACK/s ×
16 帧预算），dup 风暴挤占队列。现在水位落后 ≤3（正常在途窗口）不补发，
水位停住拉开差距（真丢帧）才补。

### 3. recv 先 flush 再出队

`out` 队列有积压事件时 recv 会提前返回并跳过 flush——guest 输入停发。
flush 挪到 recv() 第一行（无事可发时近乎零开销）。

### 4. joiner 转正时机

中途加入的 `catching_up` 不再在 SNAP_ACK 到达时立刻翻 false——joiner 还要
追帧，期间提交的输入全是旧 tick，真锁步下会被宽限踢误杀。SNAP_ACK 只记
`snap_acked`，**输入前沿追到 wire 附近（32 tick 内）才转正**。

### 5. 等待房间握手通道幂等创建（anyemu）

「握手完成 100ms 后对方掉线」的根因：guest UI 门控 `guest_tx.is_none()`
在 helper 取走 tx 后重新通过，**重建第二个通道把 emu 线程还没取走的旧 rx
挤掉**——握手完成后 send 失败 → 刚建立的 Netplay 被 Drop → 关房。间歇性
（emu 抢先取走则成功）。修法：`lobby_guest_rx.is_some()` 时不重建；
`reset_lobby` 清残留。

## 验证：传输层实时 e2e

`anyemu/src/net_lockstep/tests.rs` 测试 `realtime_transport_e2e_input_flow`：

- 服务器建房 + guest 加入 + ANEM 握手，**60Hz 真实节拍**跑 300 帧
  （16.666ms/帧，`sleep` 补齐预算），输入携带帧号
  （host `0x1000|frame`、guest `0x2000|frame`）
- host 侧断言：guest 帧号缺失 ≤2%、滞后 ≤8 帧（修复前：滞后 57 帧且增长）

**为什么需要它**：既有 e2e（`server_mode_e2e_roundtrip` 等）全速泵帧、
没有真实节奏，测不出节奏相关的缺陷——这次的 bug 全速路径完全复现不出来。
**任何传输层/出帧逻辑改动必须过这个测试**，6 秒出结果，不用开游戏。

## 排障工具箱

### 日志角色标识

同机多实例写同一个日志文件，每行带前缀区分：`[host]` / `[guest]`（会话
建立时设置，掉线后保留）；启动行含 pid。见 `logging.rs`。

### netroom 探针（`ANYEMU_NETROOM_TRACE=<文件>`）

低频事件逐行落盘，与 `ANYEMU_INPUT_TRACE` 配套：

- guest：`submit`（每帧提交）、`input sent`（发起发送）、
  `FRAME dup/drop`（重复帧）、`SNAP applied`（快照基点更新）
- host：`room in`（房间层收到）、`input recv`（lockstep 层收到）、
  `垫帧开始`（缺输入垫帧，含前沿差距）、`ACK`（补发）、
  `stall kick`（宽限踢）、`drop_peer` / `LateJoinRequested`

链路四段对比即可定位丢在环上：**submit → sent → room in → input recv**。

### 协议降级开关（`ANYEMU_NETROOM_PROTO=1`）

强制协商封顶 v1（帧/输入全走 QUIC 可靠流）。区分「datagram 路径问题」与
「协议/逻辑问题」；本次排查证明两种协议都会触发根因。

## 经验教训

1. **权威帧时钟必须与所有输入标签强耦合**：要么标签改为相对量，要么出帧
   门控在输入上（本次选择后者）。任何「允许时钟先走」的宽限路径都会积累
   永久偏移。
2. **全速泵帧的测试测不出节奏缺陷**：真实缺陷只在 60Hz 真实节拍 + 突发
   抖动下出现。传输层改动加实时节拍测试。
3. **同步上下文驱动 async 会话时**，超时分支里的状态推进（如
   `next_frame_at = now + 1ms`）可能让基于该状态的判断永假——宽限/看门狗
   用独立时间戳。
4. **间歇性 bug 先查资源生命周期竞态**（本次的握手通道重建），再查协议；
   日志里一行 `Netplay Drop · role=` 定位了整个问题。
