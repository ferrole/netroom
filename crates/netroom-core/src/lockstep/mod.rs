//! lockstep 一等抽象：host 聚合的逐 tick 输入分发。
//!
//! 模型（见 docs/NETROOM_ROADMAP.md M2）：
//! - 每个玩家每 tick 产生一份定长输入；guest 经 host 定向转发 INPUT，
//!   host 把**全员输入聚合为一帧**广播（每客户端每 tick 只收一个包，
//!   人数增长带宽线性可控）
//! - input delay：本地输入在模拟 tick `t` 提交，上线为 wire tick
//!   `t + input_delay`——给网络留缓冲。delay 是**纯本地属性**：帧号与
//!   delay 解耦，`set_input_delay` 运行时增减都不需要广播同步（ggrs
//!   同款思路；减少时个别输入可能晚到，host 按帧权威垫帧，不会分叉）
//! - 掉队处理：host 等 guest 输入超过容忍 tick 数就用其最近输入垫帧并
//!   标记 PeerLagging；连续迟到超过 `lag_tolerance` 直接 kick 并广播 DROP
//! - desync 检测钩子：应用每 `hash_every` tick 上报状态 hash，
//!   host 与自己的比较，不一致广播 DESYNC（SDK 只传输，比较语义在应用侧）
//! - 传输（协议 ≥2，握手协商 min 两端版本）：FRAME/INPUT 走 QUIC
//!   datagram，丢包只影响单帧而不是队头阻塞整条流；guest 缺帧回 ACK，
//!   host 从窗口重发缺失帧；FRAME 按上一帧做「同值省略」压缩
//!
//! 观察者：HELLO 声明 role=observer 的加入者只收帧不发输入，host 不等
//! 它、不垫帧计数、不 kick。中途加入（`late_join`，host 侧开启）：已
//! 开局房间的新玩家由 host 应用提供 zstd 压缩快照，guest 加载后从快照
//! tick 起追帧。回滚预测（`max_rollback_frames > 0`）：客户端本地按
//! tick_hz 步进，未确认输入用最近已知值预测，迟到的帧与预测不一致时
//! 发 `Rollback` 事件让应用回滚重放（ggrs 语义）。
//!
//! 线上帧（DATA 通道 payload，kind 从 40 起，应用自定义 kind 请避开 40..50）：
//! ```text
//! INPUT(40) guest→host:  [tick u64][input bytes]
//! FRAME(41) host→全体:   v1: [tick u64][n u8]（[idx u16][len u16][input]×n）
//!                        v2: [tick u64][n u8]（[idx u16][flags u8]（len u16+input)? ×n）
//!                            flags bit0 = 与上一帧同值（省略字节）
//! HASH(42)  →host:       [tick u64][hash u64]（模拟 tick，无 delay 偏移）
//! DESYNC(43) host→全体:  [tick u64][idx u16]
//! DROP(44)  host→全体:   [idx u16]
//! ACK(45)   guest→host:  [contiguous u64]（已连续收到的最高帧号）
//! SNAP(48)  host→guest:  [from_tick u64][cnt u16][seq u16][zstd chunk]
//! SNAP_ACK(49) guest→host: [from_tick u64]
//! ```

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    time::{Duration, Instant},
};

use crate::{
    GuestEvent, HostEvent, Result, RoomGuest, RoomHost,
    frame::{BROADCAST, channel},
};

mod codec;
mod guest;
mod host;
mod pacing;

use codec::{encode_ack, encode_hash, encode_input, encode_snap_ack, encode_snap_at, kind};

pub type FrameInputs = Vec<(u16, Vec<u8>)>;

/// guest 未确认输入重发间隔。
const INPUT_RESEND: Duration = Duration::from_millis(50);
/// 每次 flush 最多发送的快照分片数。
const SNAP_CHUNKS_PER_FLUSH: usize = 4;
/// RTT 自适应采样间隔。
const ADAPT_INTERVAL: Duration = Duration::from_millis(500);

/// lockstep 配置。
#[derive(Debug, Clone)]
pub struct LockstepConfig {
    /// tick 速率（host 按此 pacing 出帧）。
    pub tick_hz: u32,
    /// 帧延迟：本地输入延后这么多 tick 上线（≥1；预测模式下强制 ≥1）。
    /// 运行时可用 [`LockstepSession::set_input_delay`] 增减。
    pub input_delay: u32,
    /// 每家每 tick 输入字节数上限（超长输入按协议错误丢弃）。
    pub max_input_bytes: usize,
    /// guest 输入连续迟到这么多 tick 后剔除。
    pub lag_tolerance: u32,
    /// 每 N 个模拟 tick 上报一次状态 hash（0 = 关闭 desync 检测）。
    pub hash_every: u64,
    /// 允许中途加入（host 侧；已开局房间的新玩家走快照同步）。
    pub late_join: bool,
    /// 回滚预测窗口上限（>0 开启预测模式；0 = 纯 lockstep）。
    pub max_rollback_frames: u32,
    /// 按网络 RTT 自适应增减本地 input_delay（每端独立，无需同步）。
    pub adaptive_delay: bool,
    /// 自适应延迟上限（tick 数），下限恒为 1。
    pub max_delay: u32,
    /// host 垫帧率过高时自动拉长 tick 周期（最高 2 倍），恢复时缩回。
    pub adaptive_pacing: bool,
}

impl Default for LockstepConfig {
    fn default() -> Self {
        Self {
            tick_hz: 60,
            input_delay: 2,
            max_input_bytes: 64,
            lag_tolerance: 5,
            hash_every: 0,
            late_join: false,
            max_rollback_frames: 0,
            adaptive_delay: false,
            max_delay: 12,
            adaptive_pacing: false,
        }
    }
}

/// 应用侧收到的事件。
#[derive(Debug, Clone)]
pub enum LockstepEvent {
    /// 模拟推进到某 tick：全员输入（含本地，idx 对应 peer_idx）。
    /// 输入集合对房内所有人完全一致。
    Tick {
        tick: u64,
        inputs: Vec<(u16, Vec<u8>)>,
    },
    /// guest 输入开始迟到（host 垫帧继续）。
    PeerLagging { idx: u16 },
    /// guest 被剔除（host kick；其后帧不再包含其输入）。
    PeerDropped { idx: u16 },
    /// 该玩家在 `tick` 的状态 hash 与 host 不一致。
    Desync { tick: u64, idx: u16 },
    /// 非 lockstep 帧（应用自定义 kind）透传。
    AppData { from: u16, payload: Vec<u8> },
    /// 房间连接已关闭。
    Closed,
    /// 中途加入（host 侧）：新玩家 `idx` 等待快照。应用准备好状态后调
    /// [`LockstepSession::late_join_admit`]，SDK 负责压缩、分片与 ACK。
    LateJoinRequested { idx: u16 },
    /// 中途加入（guest 侧）：加载 zstd 解压后的快照，从 `from_tick`
    /// 起继续（随后的 Tick 事件从该 tick 连续发出，含追帧缓冲）。
    LateJoinSnapshot { from_tick: u64, snapshot: Vec<u8> },
    /// 预测模式：本地步进前保存快照提示（应用应把当前状态存到 `tick`）。
    Checkpoint { tick: u64 },
    /// 预测模式：本地步进一个模拟 tick。`predicted` 列出输入未经帧确认
    /// （预测值）的玩家 idx。应用用 `inputs` 模拟 `tick` 并提交下一输入。
    Step {
        tick: u64,
        inputs: Vec<(u16, Vec<u8>)>,
        predicted: Vec<u16>,
    },
    /// 预测模式：回滚指令。应用加载 `from` 的快照，按 `inputs` 中
    /// `from..=to` 各 tick 的输入重放到 `to`（缺 tick 的事件随后会以
    /// Step 补齐节奏），然后恢复正常步进。
    Rollback {
        from: u64,
        to: u64,
        inputs: BTreeMap<u64, Vec<(u16, Vec<u8>)>>,
    },
    /// 预测模式：帧 `tick` 的确认晚于修正窗口（本端步进远超帧到达），
    /// 其与预测的差异无法回滚修正——若确实有差异将永久分叉，应用应
    /// 走快照重同步。
    CorrectionDropped { tick: u64 },
    /// host 自适应降速后的实际 tick 速率（仅供 UI 显示）。
    PacingChanged { effective_hz: u32 },
}

/// 房间任一侧。
enum Side {
    Host(RoomHost),
    Guest(RoomGuest),
}

/// host 对一个 guest 的输入/落后追踪。
struct GuestLag {
    /// 按 tick 精确收到的输入（含提前到达的未来 tick，供本地 delay 缓冲）。
    inputs: BTreeMap<u64, Vec<u8>>,
    /// 最近一次收到的输入 tick（排障用）。
    last_tick: u64,
    /// 连续被垫帧的 tick 数。
    padded_streak: u32,
    flagged: bool,
    /// 中途加入追帧中：垫帧不计 streak、不 kick、不参与出帧完备判定。
    /// SNAP_ACK 只标记快照已加载（snap_acked），转正在输入前沿追到
    /// wire 附近时——转正太早的话 joiner 的追帧期输入全是旧 tick，
    /// 真锁步下会被宽限踢误杀。
    catching_up: bool,
    /// 快照已加载确认（SNAP_ACK 到达）；追帧完成（前沿贴近 wire）后
    /// 与 catching_up 一起转正。
    snap_acked: bool,
    /// 协商协议版本（≥2 走 datagram 帧路径）。
    proto: u32,
}

/// guest 未确认输入（datagram 可能丢，超时重发；帧确认后清除）。
struct PendingInput {
    input: Vec<u8>,
    sent_at: Instant,
}

/// guest 快照接收重组状态。
struct SnapRx {
    from_tick: u64,
    cnt: u16,
    chunks: Vec<Option<Vec<u8>>>,
    got: usize,
}

/// RTT 自适应延迟状态。
struct Adapt {
    next_at: Instant,
    /// 上一采样算出的目标延迟（连续 2 次一致才生效，滞回防抖）。
    candidate: Option<u32>,
    candidate_streak: u32,
}

/// host 自适应降速状态。
struct Pace {
    window_start_tick: u64,
    padded_in_window: u64,
    /// 当前周期倍率（1.0 = 原速，上限 2.0）。
    multiplier: f64,
}

/// lockstep 会话。
pub struct LockstepSession {
    side: Side,
    cfg: LockstepConfig,
    my_idx: u16,
    /// 自身协议版本（guest = 握手协商；host 按 guest 各自的协商值发）。
    proto: u32,
    /// 自身是否观察者（不发输入）。
    observer: bool,
    /// 本地输入延迟（可运行时增减，纯本地属性）。
    input_delay: u32,
    /// 本地 played 计数到 wire tick 的基偏移（中途加入 = 快照 tick）。
    wire_base: u64,
    /// 线上 tick（host = 下一个要出的帧号；guest = 下一个要玩的帧号）。
    next_wire_tick: u64,
    /// 应用提交的本地输入：wire tick → 输入。
    local_pending: BTreeMap<u64, Vec<u8>>,
    /// host：guest 输入追踪。
    guests: HashMap<u16, GuestLag>,
    /// host：hash 上报表（模拟 tick → idx → hash）。
    hashes: HashMap<u64, HashMap<u16, u64>>,
    /// host：下一次出帧时刻。
    next_frame_at: Instant,
    /// host：最近帧历史（tick → 输入集），供 ACK 补发。
    frame_history: VecDeque<(u64, FrameInputs)>,
    /// host：各 guest 已确认收到的最高连续帧号。
    guest_acked: HashMap<u16, u64>,
    /// host：待发的中途加入快照（目标、起始 tick、分片、下一分片号）。
    snapshot_out: Option<(u16, u64, Vec<Vec<u8>>, usize)>,
    /// guest：未确认输入（超时重发）。
    pending_inputs: BTreeMap<u64, PendingInput>,
    /// guest：收到的乱序/缺序帧（tick → 原始 payload），连续后按序解码。
    frame_buf: BTreeMap<u64, Vec<u8>>,
    /// guest：上一解码帧的输入集（FRAME v2 增量解码基准）。
    prev_frame_inputs: Vec<(u16, Vec<u8>)>,
    /// guest：上次 ACK 发出的水位与时刻。
    last_ack_tick: u64,
    last_ack_at: Instant,
    /// guest：待发 ACK 水位（flush 时上线；drain 在同步上下文）。
    pending_ack: Option<u64>,
    /// guest：待发 SNAP_ACK（同步上下文产生，flush 上线）。
    snap_ack_pending: Option<u64>,
    /// guest：中途加入预同步状态（快照重组 + 提前缓冲的帧）。
    pre_sync: Option<SnapRx>,
    /// 预测模式：本地步进 tick（host 也用于对齐语义；host 侧步进由出帧
    /// 驱动，不单独计时）。
    local_tick: u64,
    /// 预测模式：guest 下一次本地步进时刻。
    next_step_at: Instant,
    /// 预测模式：已应用输入（tick → 输入集），滚动窗口。
    used_inputs: BTreeMap<u64, Vec<(u16, Vec<u8>)>>,
    /// 预测模式：每个玩家最近一次被帧确认的输入（预测源）。
    latest_inputs: HashMap<u16, Vec<u8>>,
    out: VecDeque<LockstepEvent>,
    /// guest：待发 host 的 hash 上报。
    hash_outbox: Vec<(u64, u64)>,
    /// host：待广播的控制帧（DESYNC）。
    control_outbox: Vec<Vec<u8>>,
    /// host 出帧暂停（应用层 resync 期间用：停帧让 host 发快照、guest
    /// 加载，双方 wire tick 都不推进，恢复后从暂停点继续）。
    ticks_paused: bool,
    /// host 出帧因缺 guest 输入而停滞的起点（真锁步等待；超过宽限即踢
    /// 停滞 guest，防止死 guest 冻结整房）。complete 恢复或暂停时清零。
    emit_stall_since: Option<Instant>,
    /// RTT 自适应延迟状态（adaptive_delay 开启才 Some）。
    adapt: Option<Adapt>,
    /// host 自适应降速状态（adaptive_pacing 开启才 Some）。
    pace: Option<Pace>,
    closed: bool,
}

impl LockstepSession {
    pub fn new_host(room: RoomHost, cfg: LockstepConfig) -> Self {
        let mut guests = HashMap::new();
        for p in room.peers() {
            if p.idx != 0 && !p.observer {
                guests.insert(
                    p.idx,
                    GuestLag {
                        inputs: BTreeMap::new(),
                        last_tick: 0,
                        padded_streak: 0,
                        flagged: false,
                        catching_up: false,
                        snap_acked: false,
                        proto: room.peer_proto(p.idx).unwrap_or_else(|| {
                            tracing::warn!(idx = p.idx, "建房时 peer_proto 未协商，按 v1 降级");
                            1
                        }),
                    },
                );
            }
        }
        Self::build(Side::Host(room), 0, cfg, guests)
    }

    pub fn new_guest(room: RoomGuest, cfg: LockstepConfig) -> Self {
        let my_idx = room.idx();
        Self::build(Side::Guest(room), my_idx, cfg, HashMap::new())
    }

    /// 自身是否观察者（只收帧不发输入）。
    pub fn is_observer(&self) -> bool {
        self.observer
    }

    /// host：某成员是否观察者（含已开局后加入者）。非 host 侧返回 None。
    pub fn peer_is_observer(&self, idx: u16) -> Option<bool> {
        let Side::Host(room) = &self.side else {
            return None;
        };
        room.peer_is_observer(idx)
    }

    /// host：当前参与输入聚合的玩家 idx（不含观察者、不含自己）。
    pub fn player_peers(&self) -> Vec<u16> {
        self.guests.keys().copied().collect()
    }

    /// host：把某成员踢出房间（人数已满的中途加入者等）。
    pub fn kick_peer(&mut self, idx: u16, reason: &str) {
        if let Side::Host(room) = &self.side {
            let _ = room.kick(idx, reason);
        }
    }

    fn build(
        side: Side,
        my_idx: u16,
        mut cfg: LockstepConfig,
        guests: HashMap<u16, GuestLag>,
    ) -> Self {
        // 预测模式必须留至少 1 tick 提交提前量（采样与上线不能同 tick）。
        if cfg.max_rollback_frames > 0 && cfg.input_delay == 0 {
            cfg.input_delay = 1;
        }
        let proto = match &side {
            Side::Host(_) => crate::PROTO,
            Side::Guest(room) => room.proto(),
        };
        let observer = match &side {
            Side::Host(_) => false,
            Side::Guest(room) => room.is_observer(),
        };
        let start = Instant::now();
        Self {
            side,
            my_idx,
            proto,
            observer,
            input_delay: cfg.input_delay,
            wire_base: 0,
            // 首个线上 tick = 应用首个 played（0）+ input_delay。
            // 应用从 played 0 开始提交，输入上线在 played+delay。
            next_wire_tick: u64::from(cfg.input_delay),
            local_pending: BTreeMap::new(),
            guests,
            hashes: HashMap::new(),
            next_frame_at: start + Duration::from_millis(100),
            frame_history: VecDeque::new(),
            guest_acked: HashMap::new(),
            snapshot_out: None,
            pending_inputs: BTreeMap::new(),
            frame_buf: BTreeMap::new(),
            prev_frame_inputs: Vec::new(),
            last_ack_tick: 0,
            last_ack_at: start,
            pending_ack: None,
            snap_ack_pending: None,
            pre_sync: None,
            // 预测模式 guest 本地步进从首个帧号起；host 不用此字段计时。
            local_tick: u64::from(cfg.input_delay),
            next_step_at: start + Duration::from_millis(100),
            used_inputs: BTreeMap::new(),
            latest_inputs: HashMap::new(),
            out: VecDeque::new(),
            hash_outbox: Vec::new(),
            control_outbox: Vec::new(),
            ticks_paused: false,
            emit_stall_since: None,
            adapt: cfg.adaptive_delay.then(|| Adapt {
                next_at: start + ADAPT_INTERVAL,
                candidate: None,
                candidate_streak: 0,
            }),
            pace: cfg.adaptive_pacing.then_some(Pace {
                window_start_tick: 0,
                padded_in_window: 0,
                multiplier: 1.0,
            }),
            cfg,
            closed: false,
        }
    }

    /// 自己的 peer_idx。
    pub fn idx(&self) -> u16 {
        self.my_idx
    }

    /// 与对端的底层连接路径摘要（Direct/Relay + RTT），排障用。
    /// host 取第一个 guest；无 guest 或连接已断返回 None。
    pub fn path_info(&self) -> Option<String> {
        match &self.side {
            Side::Host(room) => self
                .guests
                .keys()
                .next()
                .and_then(|i| room.peer_path_info(*i)),
            Side::Guest(room) => Some(room.path_info()),
        }
    }

    /// 与对端选中路径的 QUIC RTT（毫秒，网络层测量，不受帧泵节奏影响）。
    pub fn selected_path_rtt_ms(&self) -> Option<f64> {
        match &self.side {
            Side::Host(room) => self
                .guests
                .keys()
                .next()
                .and_then(|i| room.peer_selected_path_rtt_ms(*i)),
            Side::Guest(room) => room.selected_path_rtt_ms(),
        }
    }

    /// 最近一个已完成聚合帧的 wire tick（host = 已出帧，guest = 已收帧）。
    /// 双方按定义一致（帧流相同），用作 desync 哈希的对齐键——应用层
    /// 的帧计数器会被暂停冻结期的泵送节奏抖动带偏，不能作对齐键。
    pub fn wire_tick(&self) -> u64 {
        if self.cfg.max_rollback_frames > 0 && !matches!(self.side, Side::Host(_)) {
            // 预测模式 guest 的 wire 语义 = 已确认帧号（可能落后本地步进）。
            self.next_wire_tick.saturating_sub(1).min(self.local_tick)
        } else {
            self.next_wire_tick.saturating_sub(1)
        }
    }

    /// 当前生效的本地输入延迟。
    pub fn input_delay(&self) -> u32 {
        self.input_delay
    }

    /// 运行时增减本地输入延迟（纯本地属性，无需全网同步）。
    /// 增大：随后的输入映射后移，期间的 wire tick 由 host 垫帧（ggrs
    /// gap-fill 同效）。减小：随后的输入映射前移，个别输入可能落在已
    /// 出帧的 tick 上被忽略一拍，host 垫最近值，帧权威保证一致。
    pub fn set_input_delay(&mut self, delay: u32) {
        self.input_delay = delay.max(1);
    }

    /// SDK 是否处于暂停出帧状态（排障用）。
    pub fn ticks_paused(&self) -> bool {
        self.ticks_paused
    }

    /// SDK 出帧条件快照（排障用）：host 出帧需要「未暂停 + 到点 +
    /// 本地输入就绪（或垫帧宽限超时）」，死停时逐一比对即可定位。
    pub fn debug_state(&self) -> String {
        let mut s = format!(
            "paused={} wire={} delay={} proto={} ",
            self.ticks_paused, self.next_wire_tick, self.input_delay, self.proto
        );
        if let Side::Host(_) = &self.side {
            let due_ms = self
                .next_frame_at
                .saturating_duration_since(Instant::now())
                .as_millis();
            let keys: Vec<u64> = self.local_pending.keys().copied().collect();
            s.push_str(&format!("due_in={due_ms}ms local_pending={keys:?} "));
            let mut g: Vec<String> = self
                .guests
                .iter()
                .map(|(i, gl)| {
                    format!(
                        "g{i}:tick={}streak={}pad={}catch={}",
                        gl.last_tick,
                        gl.padded_streak,
                        !gl.inputs.is_empty(),
                        gl.catching_up
                    )
                })
                .collect();
            g.sort();
            s.push_str(&g.join(" "));
        } else {
            s.push_str(&format!(
                "guest-side buf={} pending_in={}",
                self.frame_buf.len(),
                self.pending_inputs.len()
            ));
        }
        s
    }

    /// 当前在线的 peer_idx（host 含自己 0；guest 为远端列表）。
    pub fn peers(&self) -> Vec<u16> {
        match &self.side {
            Side::Host(room) => room.peers().iter().map(|p| p.idx).collect(),
            Side::Guest(room) => room.peers().iter().map(|p| p.idx).collect(),
        }
    }

    /// 发送应用自定义数据帧（kind 由应用自定，避开 40..50 即可）。
    /// host 可指定任意 peer 或 [`BROADCAST`]；guest 一般发给 0（host）。
    pub async fn send_app_data(&mut self, target: u16, payload: Vec<u8>) -> Result<()> {
        match &mut self.side {
            Side::Host(room) => {
                if target == BROADCAST {
                    room.broadcast(channel::RELIABLE, payload).await
                } else {
                    room.send(target, channel::RELIABLE, payload).await
                }
            }
            Side::Guest(room) => room.send(target, channel::RELIABLE, payload).await,
        }
    }

    /// 发送应用自定义**非可靠**数据帧（QUIC datagram，可能丢/乱序，单包
    /// ≤ ~1.2KB）。host 可指定任意 peer 或 [`BROADCAST`]；guest 发给 0
    /// （host 按帧内 target 中继）。对端在 [`LockstepEvent::AppData`]
    /// 收到（datagram 入站与流帧同构路由）。适合语音帧这类低延迟、可
    /// 容忍丢失的小数据。
    pub fn send_app_datagram(&mut self, target: u16, payload: Vec<u8>) -> Result<()> {
        match &mut self.side {
            Side::Host(room) => {
                if target == BROADCAST {
                    room.broadcast_datagram(channel::UNRELIABLE, payload);
                    Ok(())
                } else {
                    room.send_datagram(target, channel::UNRELIABLE, payload)
                }
            }
            Side::Guest(room) => room.send_datagram(target, channel::UNRELIABLE, payload),
        }
    }

    /// 应用在模拟完 `played_tick` 后调用，提交下一 tick 要用的本地输入。
    /// 输入上线时映射为 `played_tick + wire_base + input_delay`（wire_base
    /// 恒 0，中途加入的 guest = 快照起始 tick）。
    pub fn submit_local_input(&mut self, played_tick: u64, input: Vec<u8>) {
        assert!(
            input.len() <= self.cfg.max_input_bytes,
            "输入超长：{} > {}",
            input.len(),
            self.cfg.max_input_bytes
        );
        let wire = played_tick + self.wire_base + u64::from(self.input_delay);
        let b0 = input.first().copied().unwrap_or(0);
        let b1 = input.get(1).copied().unwrap_or(0);
        crate::trace::probe(&format!(
            "submit: played={played_tick} wire={wire} bits={:04x} pending={}",
            u16::from_le_bytes([b0, b1]),
            self.local_pending.len()
        ));
        self.local_pending.insert(wire, input);
    }

    /// 应用上报模拟到 `played_tick` 后的状态 hash（每 `hash_every` tick）。
    /// host 本地直接入表；guest 排队到下一次 flush 发给 host。
    pub fn report_hash(&mut self, played_tick: u64, hash: u64) {
        if self.cfg.hash_every == 0 || !played_tick.is_multiple_of(self.cfg.hash_every) {
            return;
        }
        if self.my_idx == 0 {
            self.hashes.entry(played_tick).or_default().insert(0, hash);
            self.check_desync(played_tick);
        } else {
            self.hash_outbox.push((played_tick, hash));
        }
    }

    /// host 出帧暂停/恢复（resync 协议用：暂停期间 host 只收发数据，
    /// 不推进 wire tick；双方对齐后恢复，从暂停点继续）。
    pub fn set_ticks_paused(&mut self, paused: bool) {
        self.ticks_paused = paused;
        if paused {
            self.emit_stall_since = None;
        }
    }

    /// 推进事件循环，返回下一个事件。返回 `None` 表示房间已关闭。
    pub async fn recv(&mut self) -> Option<LockstepEvent> {
        // flush 必须先于 out 出队：host 一次 recv 可能因帧到点突发产出
        // 多个 Tick（第二帧入 out 队列），下一帧 exchange 会连续从 out
        // 快速弹出的同时**跳过 flush**——本端输入以半速上线（实测 guest
        // 输入前沿以恒定 ~0.5 比率落后 wire → host 垫「最近值」→ 释放
        // 帧丢失 = 按键粘滞/操作失灵）。flush 在无事可发时近乎零开销。
        self.flush_pending_sends().await;
        if let Some(ev) = self.out.pop_front() {
            return Some(ev);
        }
        if self.closed {
            return None;
        }
        let predict_guest = self.cfg.max_rollback_frames > 0 && matches!(self.side, Side::Guest(_));
        loop {
            // guest：循环开头就 flush（应用刚提交的输入尽快上线）。
            self.flush_pending_sends().await;
            let wait = if matches!(self.side, Side::Host(_)) {
                self.next_frame_at
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1))
            } else if predict_guest {
                // 预测模式：到步进时刻或帧到达（取更早者）都要醒。
                self.next_step_at
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(2))
                    .max(Duration::from_millis(1))
            } else {
                Duration::from_millis(2)
            };
            match tokio::time::timeout(wait, room_recv(&mut self.side)).await {
                Ok(Some(payload_ev)) => {
                    if let Some(ev) = self.handle_payload(payload_ev) {
                        return Some(ev);
                    }
                }
                Ok(None) => {
                    self.closed = true;
                    return Some(LockstepEvent::Closed);
                }
                Err(_) => {}
            }
            self.adapt_delay_if_due();
            // host 出帧：到点才出；本地输入就绪 + 全员输入齐（或宽限
            // 超时 / 预测模式不等）即出。
            // resync 暂停期间 host 不出帧（wire tick 不推进）。
            if matches!(self.side, Side::Host(_))
                && !self.ticks_paused
                && Instant::now() >= self.next_frame_at
            {
                let t = self.next_wire_tick;
                let predict = self.cfg.max_rollback_frames > 0;
                let local_ready = self.local_pending.contains_key(&t);
                if local_ready {
                    if predict {
                        if let Some(ev) = self.emit_frame().await {
                            return Some(ev);
                        }
                    } else {
                        let complete = self
                            .guests
                            .values()
                            .all(|g| g.inputs.contains_key(&t) || g.catching_up);
                        let period = self.frame_period();
                        let grace = period * self.cfg.lag_tolerance.max(1);
                        if complete {
                            self.emit_stall_since = None;
                            if let Some(ev) = self.emit_frame().await {
                                return Some(ev);
                            }
                        } else {
                            // 真 lockstep（无预测）：缺谁的输入就等谁，**绝不
                            // 垫帧推进 wire**。此前的宽限垫帧允许 wire 时钟
                            // 甩开 guest 的输入标签（标签 = guest played +
                            // delay，二者无耦合）：host recv 循环晚进一轮就
                            // 以 1ms 间隔突发追赶，一次 +N 永久偏移——guest
                            // 全部输入此后带旧标签到达 → 永久垫「最近值」→
                            // 按键粘滞/操作失灵 → padded_streak 无限增长 →
                            // 「对方已掉线」级联（2026-11-21 FBNeo 实测，
                            // e2e: realtime_transport_e2e_input_flow 复现）。
                            // 死 guest 由宽限踢兜底（独立于 next_frame_at
                            // 计时——else 分支每轮都会把它推到 now+1ms），
                            // 活 guest 慢则整房一起慢（锁步语义），偏移恒
                            // 为 delay，可恢复。
                            let since = self.emit_stall_since.get_or_insert_with(Instant::now);
                            if since.elapsed() >= grace {
                                self.emit_stall_since = None;
                                let stalled: Vec<u16> = self
                                    .guests
                                    .iter()
                                    .filter(|(_, g)| !g.inputs.contains_key(&t) && !g.catching_up)
                                    .map(|(i, _)| *i)
                                    .collect();
                                for idx in stalled {
                                    crate::trace::probe(&format!(
                                        "stall kick: idx={idx} tick={t}（宽限内无输入）"
                                    ));
                                    if let Some(ev) = self.drop_peer(idx, true) {
                                        return Some(ev);
                                    }
                                }
                            }
                            self.next_frame_at = Instant::now() + Duration::from_millis(1);
                        }
                    }
                } else {
                    // 等本地应用提交（lockstep 语义：整房等最慢的本地应用）。
                    self.next_frame_at = Instant::now() + Duration::from_millis(1);
                }
            }
            // 预测模式 guest 本地步进（不依赖帧到达）。
            if predict_guest
                && Instant::now() >= self.next_step_at
                && let Some(ev) = self.step_predicted()
            {
                return Some(ev);
            }
            if let Some(ev) = self.out.pop_front() {
                return Some(ev);
            }
        }
    }

    /// 处理一条房间层 DATA/事件，可能产出应用事件。
    fn handle_payload(&mut self, ev: RoomPayload) -> Option<LockstepEvent> {
        match ev {
            RoomPayload::Data { from, payload } => self.handle_data(from, payload),
            RoomPayload::PeerJoined(idx) => self.handle_join(idx),
            RoomPayload::PeerLeft(idx) => self.drop_peer(idx, false),
        }
    }

    fn handle_data(&mut self, from: u16, payload: Vec<u8>) -> Option<LockstepEvent> {
        if payload.is_empty() {
            return None;
        }
        match payload[0] {
            kind::INPUT if matches!(self.side, Side::Host(_)) => {
                if payload.len() < 9 || payload.len() > 9 + self.cfg.max_input_bytes {
                    return None;
                }
                let tick = u64::from_le_bytes(payload[1..9].try_into().unwrap());
                let g = self.guests.get_mut(&from)?;
                // 转正检查必须先于 catching_up 丢弃：否则丢弃的
                // early-return 永远轮不到这里，catching_up 无法解除，
                // 中途加入者输入被垫到被踢（2026-11-21 重连实测死锁）。
                // 中途加入者在 SNAP_ACK 后还要追帧：前沿追到 wire 附近
                // （一个缓冲窗内）才转正——转正太早其输入全是旧 tick，
                // 真锁步下会被宽限踢误杀。
                if g.snap_acked && g.catching_up && tick + 32 >= self.next_wire_tick {
                    g.catching_up = false;
                }
                if g.catching_up {
                    crate::trace::probe(&format!(
                        "INPUT from {from} 丢弃：catching_up 中（tick={tick}）"
                    ));
                    return None; // 追帧中的中途加入者输入尚未对齐，忽略
                }
                let input = payload[9..].to_vec();
                crate::trace::probe(&format!(
                    "input recv: from={from} tick={tick} bytes={:04x} wire={}",
                    if input.len() >= 2 {
                        u16::from_le_bytes([input[0], input[1]])
                    } else {
                        0
                    },
                    self.next_wire_tick
                ));
                // 输入前沿推进 = 该玩家还活着（host 追帧爆发时它只是
                // 慢，不该被垫帧计数踢掉）；同 tick 重发（ACK 补发
                // 路径）不算推进。
                let advancing = tick > g.last_tick;
                g.inputs.insert(tick, input);
                g.last_tick = g.last_tick.max(tick);
                if advancing {
                    g.padded_streak = 0;
                    g.flagged = false;
                }
                None
            }
            kind::FRAME if matches!(self.side, Side::Guest(_)) => self.handle_frame(payload),
            kind::ACK if matches!(self.side, Side::Host(_)) => {
                if payload.len() == 9 {
                    let acked = u64::from_le_bytes(payload[1..9].try_into().unwrap());
                    self.resend_on_ack(from, acked);
                }
                None
            }
            kind::SNAP if matches!(self.side, Side::Guest(_)) => {
                self.handle_snapshot(from, payload)
            }
            kind::SNAP_ACK if matches!(self.side, Side::Host(_)) => {
                if payload.len() == 9
                    && let Some(g) = self.guests.get_mut(&from)
                {
                    g.snap_acked = true;
                }
                None
            }
            kind::HASH if matches!(self.side, Side::Host(_)) => {
                if payload.len() == 17 {
                    let tick = u64::from_le_bytes(payload[1..9].try_into().unwrap());
                    let hash = u64::from_le_bytes(payload[9..17].try_into().unwrap());
                    self.hashes.entry(tick).or_default().insert(from, hash);
                    self.check_desync(tick);
                }
                None
            }
            kind::DESYNC if matches!(self.side, Side::Guest(_)) => {
                if payload.len() == 11 {
                    let tick = u64::from_le_bytes(payload[1..9].try_into().unwrap());
                    let idx = u16::from_le_bytes(payload[9..11].try_into().unwrap());
                    return Some(LockstepEvent::Desync { tick, idx });
                }
                None
            }
            kind::DROP if matches!(self.side, Side::Guest(_)) => {
                if payload.len() == 3 {
                    let idx = u16::from_le_bytes(payload[1..3].try_into().unwrap());
                    return Some(LockstepEvent::PeerDropped { idx });
                }
                None
            }
            _ => Some(LockstepEvent::AppData { from, payload }),
        }
    }

    /// 剔除 guest：kick 连接 + 广播 DROP + 事件。
    fn drop_peer(&mut self, idx: u16, kick: bool) -> Option<LockstepEvent> {
        crate::trace::probe(&format!(
            "drop_peer: idx={idx} kick={kick} wire={}",
            self.next_wire_tick
        ));
        let removed = self.guests.remove(&idx).is_some();
        self.guest_acked.remove(&idx);
        if !removed && !matches!(self.side, Side::Host(_)) {
            // guest 侧：远端转发的 DROP 已在 handle_data 处理。
            return None;
        }
        if kick && let Side::Host(room) = &mut self.side {
            let _ = room.kick(idx, "lockstep lag");
        }
        Some(LockstepEvent::PeerDropped { idx })
    }

    // ---------- flush：ACK / 输入重发 / 快照分片 / hash ----------

    async fn flush_pending_sends(&mut self) {
        // host：广播 DESYNC 控制帧 + 快照分片。
        if matches!(self.side, Side::Host(_)) {
            let frames = std::mem::take(&mut self.control_outbox);
            for frame in frames {
                self.broadcast(frame).await;
            }
            if let Some((target, from_tick, chunks, next)) = &mut self.snapshot_out {
                let target = *target;
                let from_tick = *from_tick;
                let Side::Host(room) = &mut self.side else {
                    unreachable!()
                };
                let cnt = chunks.len() as u16;
                for _ in 0..SNAP_CHUNKS_PER_FLUSH {
                    if *next >= chunks.len() {
                        break;
                    }
                    let payload =
                        encode_snap_at(from_tick, *next as u16, cnt, chunks[*next].clone());
                    if room.send(target, channel::RELIABLE, payload).await.is_err() {
                        break;
                    }
                    *next += 1;
                }
                // 分片全部进队即清（可靠流保证到达；SNAP_ACK 只负责转正）。
                if *next >= chunks.len() {
                    self.snapshot_out = None;
                }
            }
            return;
        }
        // guest：把应用提交的本地输入与 hash 上报发给 host。
        if let Side::Guest(room) = &mut self.side {
            let hashes = std::mem::take(&mut self.hash_outbox);
            for (tick, hash) in hashes {
                if room
                    .send(0, channel::RELIABLE, encode_hash(tick, hash))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            if let Some(watermark) = self.pending_ack.take() {
                let _ = room.send(0, channel::RELIABLE, encode_ack(watermark)).await;
            }
            if let Some(from_tick) = self.snap_ack_pending.take() {
                let _ = room
                    .send(0, channel::RELIABLE, encode_snap_ack(from_tick))
                    .await;
            }
            if self.observer || self.pre_sync.is_some() {
                // 观察者不发输入；追帧同步前输入标签未对齐不发。
                return;
            }
            let now = Instant::now();
            // 只发 ≤ 当前已玩 tick + 256 的输入（防失控）。
            let played = self.next_wire_tick.saturating_sub(1);
            let upto = played + 256;
            let ready: Vec<(u64, Vec<u8>)> = self
                .local_pending
                .range(..=upto)
                .map(|(t, b)| (*t, b.clone()))
                .collect();
            if self.local_pending.len() > ready.len() {
                crate::trace::probe(&format!(
                    "输入被 flush 上限扣住：pending={} 可发={}（gate upto={upto}，next_wire_tick={}）",
                    self.local_pending.len(),
                    ready.len(),
                    self.next_wire_tick
                ));
            }
            let use_dg = self.proto >= 2;
            for (tick, input) in ready {
                let frame = encode_input(tick, &input);
                let b0 = input.first().copied().unwrap_or(0);
                let b1 = input.get(1).copied().unwrap_or(0);
                crate::trace::probe(&format!(
                    "input sent: tick={tick} bytes={:04x}",
                    u16::from_le_bytes([b0, b1])
                ));
                if use_dg {
                    // datagram：记录未确认项，超时重发。
                    let resend = self
                        .pending_inputs
                        .get(&tick)
                        .is_some_and(|p| now.duration_since(p.sent_at) >= INPUT_RESEND);
                    if self.pending_inputs.contains_key(&tick) && !resend {
                        continue;
                    }
                    if room.send_datagram(0, channel::UNRELIABLE, frame).is_err() {
                        return;
                    }
                    self.pending_inputs.insert(
                        tick,
                        PendingInput {
                            input,
                            sent_at: now,
                        },
                    );
                } else if room.send(0, channel::RELIABLE, frame).await.is_err() {
                    return;
                }
                self.local_pending.remove(&tick);
            }
            // 未确认输入超时重发（含帧确认前被 flush 边界搁置的项）。
            let stale: Vec<u64> = self
                .pending_inputs
                .iter()
                .filter(|(_, p)| now.duration_since(p.sent_at) >= INPUT_RESEND)
                .map(|(t, _)| *t)
                .collect();
            for t in stale {
                if let Some(p) = self.pending_inputs.get_mut(&t) {
                    p.sent_at = now;
                    let frame = encode_input(t, &p.input.clone());
                    let _ = room.send_datagram(0, channel::UNRELIABLE, frame);
                }
            }
        }
    }

    async fn broadcast(&mut self, payload: Vec<u8>) {
        if let Side::Host(room) = &mut self.side {
            let _ = room.broadcast(channel::RELIABLE, payload).await;
        }
    }

    /// 立即把待发控制帧（DESYNC 广播）冲出去。通常它们在下一次
    /// `recv` 的 flush 才上线——应用层收到 Desync 事件后要进入自己的
    /// 恢复流程（如 resync 快照传输）而不再泵 recv 时，必须先手动
    /// flush，否则对端永远收不到暂停通知。
    pub async fn flush_control(&mut self) {
        if matches!(self.side, Side::Host(_)) {
            let frames = std::mem::take(&mut self.control_outbox);
            for frame in frames {
                self.broadcast(frame).await;
            }
        }
    }

    /// 关闭会话与底层房间。host 先把待发的控制帧（如 DESYNC 广播）
    /// 冲出去，让对端拿到具体原因而不是裸的连接断开；广播只是进
    /// host 的出站队列，给 writer 任务留一小段时间真正写上 QUIC 流，
    /// 再关 endpoint。
    pub async fn shutdown(mut self) {
        self.flush_pending_sends().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        match self.side {
            Side::Host(room) => room.close().await,
            Side::Guest(room) => room.leave().await,
        }
    }
}

// ---------- 房间事件的内部统一形状 ----------

enum RoomPayload {
    Data { from: u16, payload: Vec<u8> },
    PeerJoined(u16),
    PeerLeft(u16),
}

async fn room_recv(side: &mut Side) -> Option<RoomPayload> {
    match side {
        Side::Host(room) => {
            let ev = room.recv().await;
            match ev {
                Some(HostEvent::Data { from, payload, .. }) => {
                    Some(RoomPayload::Data { from, payload })
                }
                Some(HostEvent::GuestJoined { idx, .. }) => Some(RoomPayload::PeerJoined(idx)),
                Some(HostEvent::GuestLeft { idx }) => Some(RoomPayload::PeerLeft(idx)),
                None => None,
            }
        }
        Side::Guest(room) => match room.recv().await {
            Some(GuestEvent::Data { from, payload, .. }) => {
                Some(RoomPayload::Data { from, payload })
            }
            Some(GuestEvent::PeerJoined(info)) => Some(RoomPayload::PeerJoined(info.idx)),
            Some(GuestEvent::PeerLeft { idx, .. }) => Some(RoomPayload::PeerLeft(idx)),
            Some(GuestEvent::Closed) | None => None,
        },
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults() {
        let cfg = LockstepConfig::default();
        assert_eq!(cfg.tick_hz, 60);
        assert_eq!(cfg.input_delay, 2);
        assert_eq!(cfg.lag_tolerance, 5);
        assert!(!cfg.late_join);
        assert_eq!(cfg.max_rollback_frames, 0);
        assert!(!cfg.adaptive_delay);
        assert!(!cfg.adaptive_pacing);
    }
}
