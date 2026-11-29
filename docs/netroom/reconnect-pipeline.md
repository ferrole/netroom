# netroom 重连链路：UI 接入、中途加入握手与三类断连根因

> 2026-11-21 掉线重连专项排查实录。协议层重连早已存在（lockstep 中途
> 加入快照续局），本篇记录把它接到 UI 的全过程、路上踩出的四个根因，
> 以及每个环节的排障工具。
>
> 结论先行：
> - **玩家中途加入 = 接管玩家位**（踢旧席、收新席），不存在「满员拒绝」；
> - **哈希检查点必须以 wire 网格触发**，本地帧计数与 wire 在重连后必然脱钩；
> - **catching_up 的转正检查必须先于丢弃**，否则中途加入者输入被永久垫帧；
> - **重连/中途加入类测试必须实时节奏**（`drive_sync_frames_paced`），
>   全速驱动会假通过。

## 重连握手链路（全景）

```
掉线方                         host（对局继续，等待重连）
  │ 1. 点「重新连接」（联机房间页卡片/表单，参数已预填）
  │ 2. 游戏未开 → 按 prefs 的 net_last_rom_id 自动载入同款 ROM
  │ 3. 发起加入（服务器房间码 / P2P 票据 / 直连）
  │ 4. 信令层 join（版本回退：真实 ROM 哈希 → waiting，见 409 节）
  │ 5. ANEM hello 探测（JOIN_PROBE_WINDOW 20s 二选一）：
  │      房间仍在等待房 → 正常应答，走既有 guest 握手
  │      房局已开局     → SDK 快照（LateJoinSnapshot）
  │                          ↓
  │                    host：LateJoinRequested → emu 抓快照 → admit
  │                    接管玩家位 + 回收全部旧玩家席
  │ 6. joiner 应用快照（wire 基点平移到 from_tick）→ SNAP_ACK
  │ 7. joiner 输入追到 wire 附近 → 转正 → 恢复双人
```

## 接入层（UI）要点

- **路由规则**：等待房 host 循环开局移交 emu 后已退出——掉线方走等待房
  流程只会永远卡死。`spawn_lobby_join*` 检测本机已进游戏即转游戏内加入
  （`send_net_join_server` / `Command::NetJoinP2pLockstep`）。
- **一键重连**：联机房间页顶部「上次对局 · 房间码 XXX [重新连接] [清除]」
  卡片。留存键（prefs）：`net_last_kind / net_last_join_code /
  net_last_ticket / net_last_rom_id / net_last_console`；加入动作与掉线
  善后（netplay_dropped）双路回写；等待房开局移交时也带一份（防正常
  退出 app 不走善后）。
- **host 端呈现**：`net_peer_lost` 旗标驱动联机浮窗「等待重连」横条
  （琥珀色常驻 + 房间码/票据一键复制）；掉线 toast 直接带凭证。

## 根因一：信令 409「未知错误」（版本不匹配）

等待房在信令侧以 version=`waiting` 注册；游戏内加入传真实 ROM 哈希 →
服务器 `JoinError::Mismatch` → 409。且服务器把错误当纯文本返回、客户端
只认 JSON → 用户看到「未知错误」。

修复：

- `join_via_server` 版本回退：409 且「不一致」时退回 `waiting` 重试一次
  （ROM 一致性由开局后 ANEM hello 的完整会话哈希校验，不靠信令版本位）。
- netroom-server 错误体改 JSON `{"err": …}`；netroom-core 客户端回退解析
  纯文本。

## 根因二：catching_up 转正死锁（输入全被垫帧）

lockstep `handle_data` 的 INPUT 分支里，`catching_up` 中途加入者的输入
**先被 early-return 丢弃，转正检查（`snap_acked && tick+32 >= wire`）排
在丢弃之后**——永远执行不到。实测 joiner 输入 300/300 全被垫帧 → 操作
无效 → stall 宽限（5s）把 joiner 踢掉。

修复：转正检查挪到丢弃之前（`lockstep/mod.rs` INPUT 分支重排）。

## 根因三：哈希检查点 tick 错位（假 desync / 「画面不同步」）

中途加入快照把本端 wire 基点重偏到 `from_tick`，而 emu 的 desync 上报由
**本地帧计数**（`sync.frames % hash_every`）触发、wire tick 打标签——
两个计数从此脱钩，双方检查点 tick 恒定错开（实测 guest 恒 +2 采样偏移，
集合零交集）。desync 检测要么永不命中、要么偶合时拿不同游戏时刻的状态
对比 → 假分叉 → resync 风暴 → 断连。

修复：emu 改为 **wire 网格触发**（`wire % hash_every == 0` 且未报过，
标签 = 该倍数；直连 wire 恒 0 回落本地帧计数）。`NetSync` 新增
`last_hash_wire` 防同 tick 重复上报。

## 根因四：重复加入双席位僵局（「连上即断」）

掉线判定事件常晚到：旧玩家席（idx2）还挂在 guests 表时，新加入（idx3）
被 admit → emit 的 complete 检查要求**所有**席位有输入 → 死席永远给不出
→ stall 宽限把 idx2+idx3 一起清场（日志实锤：两行「玩家已掉线」连发）。

修复（三层）：

1. anyemu `LateJoinRequested` 门：玩家加入一律**接管玩家位**——踢旧席
   （`kick_peer(self.peer, "玩家位已被新加入者接管")`）、收新席；观察者
   仍只收帧。原「对局已满 2 人拒绝」语义废除（`sys_settings` 文案同步）。
2. netroom-core `late_join_admit`：admit 时回收全部其他玩家席（SDK 侧
   兜底，杜绝双席位窗口期）；观察者加入不清玩家席。
3. 新测试 `late_join_reclaims_stale_seat_on_rejoin`：旧玩家在线时新玩家
   加入 → 旧席被踢、新席快照续局、对局不中断。

## 测试体系

| 测试 | 覆盖 |
|---|---|
| `realtime_reconnect_hash_checkpoints_align` | 实时节奏重连 + emu 同款哈希上报：转正、检查点对齐、无 resync、输入非垫帧率 |
| `late_join_player_reconnects_after_drop` | 服务器路径掉线重连（ paced 驱动） |
| `late_join_reconnects_over_p2p_ticket` | P2P 票据路径掉线重连 |
| `in_game_join_falls_back_to_waiting_version` | 409 版本回退 + waiting 版本完整续局 |
| `late_join_reclaims_stale_seat_on_rejoin` | 重复加入回收旧席（双席位僵局） |
| `late_join_rejected_when_player_slot_full` | **已删除**——满员拒绝语义被接管取代 |
| `realtime_transport_e2e_input_flow` | 传输层输入管线吞吐（本篇所有改动的门禁） |

教训：`drive_sync_frames`（全速）驱动下，host 会在 joiner 还在加入流程
时瞬间跑完对局 → 房间已散 → 假通过/假失败。重连类测试一律用
`drive_sync_frames_paced`（60Hz 预算版）。顺带修了 netroom-core
`upgrades::late_join` 的顺序泵帧缺陷（真锁步 stall 踢人下必死，改为
`pump_both` 双端并发泵）。

## 排障工具箱

| 工具 | 内容 |
|---|---|
| `~/Library/Application Support/anyemu/logs/anyemu.log` | 角色标注的应用日志：`重连 · 点击（kind …）` / `重连 · 自动载入…` / `重连 · 游戏已载入…` / `玩家位接管：旧席 X 被新加入者替换` / `已进游戏 · P2P 加入转游戏内中途加入` |
| `…/logs/netplay.log` | 双端 tick + 状态哈希（`tick N 状态哈希 …`）——双端同 tick 不同 hash = 真分叉；tick 集合错开 = 检查点未对齐 |
| `ANYEMU_NETROOM_TRACE=<file>` | SDK 探针：`submit/input sent/input recv/late_join_admit/SNAP applied/垫帧开始/stall kick/drop_peer`——垫帧、转正、踢人全链路 |
| `ANYEMU_HASH_DUMP=1` + `ANYEMU_HASH_DUMP_DIR=<dir>` | 每个检查点双端状态落盘，分叉可直接二进制 diff |
| prefs `net_last_*` | 重连凭证留存（一键重连数据源） |

诊断口诀：**先看 netplay.log 的 tick/hash 是否成对；再看 TRACE 里 joiner
的 input recv 有没有出现（没有 = 转正/发送问题）；再看 stall kick /
drop_peer 的先后**。
