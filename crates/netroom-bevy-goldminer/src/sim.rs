//! 黄金矿工确定性模拟核心。
//!
//! 全部状态只由「已模拟 tick 数 + 全员输入」驱动：无墙钟、无外部熵、
//! 无随机 API——摆角、绳长、移动矿袋的位置都是 tick 的纯函数（随机
//! 数用按局号播种的 xorshift），lockstep 双端逐 tick 必然一致。desync
//! 由 FNV 状态哈希检测（应用每 `hash_every` tick 上报给 host 比对）。

/// 模拟 tick 速率（lockstep `tick_hz` 与本地热座节拍共用此值）。
pub const TICK_HZ: u32 = 30;
pub const DT: f32 = 1.0 / TICK_HZ as f32;
/// 一局时长（tick）：75 秒。
pub const ROUND_TICKS: u64 = TICK_HZ as u64 * 75;
/// 局间结算停留时长（tick）。
pub const ROUND_END_TICKS: u32 = TICK_HZ * 3;

/// 世界尺寸（像素，y 向上）。
pub const WORLD_W: f32 = 960.0;
pub const WORLD_H: f32 = 640.0;
/// 两爪的悬挂点（矿口横梁上）。
pub const PIVOT_X: [f32; 2] = [280.0, 680.0];
pub const PIVOT_Y: f32 = 540.0;
/// 绳最大长度（够到矿井底部）。
pub const MAX_LEN: f32 = 480.0;
const CLAW_R: f32 = 10.0;
/// 摆动半角。
const SWING_HALF: f32 = 68.0_f32.to_radians();
/// 摆动相位每 tick 增量（全摆周期 2.4s）。
const SWING_RATE: f32 = std::f32::consts::TAU / (2.4 * TICK_HZ as f32);
/// 延长速度（px/tick）。
const EXTEND_STEP: f32 = 320.0 * DT;
/// 空爪回收速度（px/tick）。
const RETRACT_EMPTY: f32 = 360.0 * DT;
/// 负重回收基准：`RETRACT_BASE / sqrt(重量)`，夹取越重收得越慢。
const RETRACT_BASE: f32 = 400.0 * DT;
/// TNT 爆炸波及半径。
const BOOM_R: f32 = 95.0;
/// 移动矿袋摆动幅度与相位每 tick 增量。
const MOVER_AMP: f32 = 60.0;
const MOVER_RATE: f32 = 0.16;

/// desync 检查点间隔（tick）——须与 lockstep `hash_every` 一致。
pub const HASH_EVERY: u64 = 30;

/// 二维向量（模拟层自带，保持无 bevy 依赖）。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct V2 {
    pub x: f32,
    pub y: f32,
}

impl V2 {
    pub const ZERO: Self = Self { x: 0.0, y: 0.0 };

    pub fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub fn distance(self, o: V2) -> f32 {
        ((self.x - o.x).powi(2) + (self.y - o.y).powi(2)).sqrt()
    }
}

impl std::ops::Sub for V2 {
    type Output = V2;
    fn sub(self, o: V2) -> V2 {
        V2::new(self.x - o.x, self.y - o.y)
    }
}

/// 矿物种类。价值 / 重量 / 半径合一张表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    GoldS,
    GoldM,
    GoldL,
    Diamond,
    Rock,
    Tnt,
    Mover,
}

impl ItemKind {
    /// 分值（石头几乎不值钱；TNT 是纯陷阱）。
    pub fn value(self) -> i32 {
        match self {
            ItemKind::GoldS => 50,
            ItemKind::GoldM => 180,
            ItemKind::GoldL => 500,
            ItemKind::Diamond => 600,
            ItemKind::Rock => 15,
            ItemKind::Tnt => 0,
            ItemKind::Mover => 250,
        }
    }

    /// 重量：决定回收速度与手感。
    pub fn weight(self) -> f32 {
        match self {
            ItemKind::GoldS => 1.0,
            ItemKind::GoldM => 2.5,
            ItemKind::GoldL => 5.0,
            ItemKind::Diamond => 0.7,
            ItemKind::Rock => 6.5,
            ItemKind::Tnt => 1.0,
            ItemKind::Mover => 3.0,
        }
    }

    pub fn radius(self) -> f32 {
        match self {
            ItemKind::GoldS => 11.0,
            ItemKind::GoldM => 17.0,
            ItemKind::GoldL => 26.0,
            ItemKind::Diamond => 9.0,
            ItemKind::Rock => 22.0,
            ItemKind::Tnt => 12.0,
            ItemKind::Mover => 15.0,
        }
    }
}

pub struct Item {
    pub kind: ItemKind,
    pub pos: V2,
    /// Mover 的摆动中心与相位（其余种类不用）。
    pub base_x: f32,
    pub phase: f32,
    pub taken: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ClawState {
    /// 摆动待发。
    Swinging,
    /// 绳延长中。
    Extending,
    /// 回收中（可能夹着矿物）。
    Retracting,
}

pub struct Claw {
    pub state: ClawState,
    /// 摆动相位（弧度）。发射后冻结，回收完从冻结角继续摆。
    pub phase: f32,
    pub len: f32,
    /// 正在回收的矿物下标。
    pub carrying: Option<usize>,
    pub fired: u32,
    pub hauls: u32,
}

impl Claw {
    fn new(phase: f32) -> Self {
        Self {
            state: ClawState::Swinging,
            phase,
            len: 0.0,
            carrying: None,
            fired: 0,
            hauls: 0,
        }
    }

    /// 当前摆角（相对竖直向下，正 = 向右）。
    pub fn angle(&self) -> f32 {
        SWING_HALF * self.phase.sin()
    }

    /// 爪尖位置。
    pub fn tip(&self, i: usize) -> V2 {
        let a = self.angle();
        let (s, c) = a.sin_cos();
        V2::new(PIVOT_X[i] + s * self.len, PIVOT_Y - c * self.len)
    }
}

/// 对局阶段。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Phase {
    /// 尚未开局（等对手 / 等首帧）。
    Waiting,
    Playing,
    /// 本局结束，倒计时后自动开下一局。
    RoundEnd {
        winner: Option<usize>,
    },
}

#[derive(Debug)]
pub enum SimEv {
    RoundStart(u32),
    /// 夹回一件矿物入账。
    Haul {
        player: usize,
        kind: ItemKind,
        value: i32,
    },
    /// 夹到 TNT，波及范围内的矿石被炸毁。
    Boom {
        player: usize,
    },
    RoundOver {
        winner: Option<usize>,
        scores: [u32; 2],
    },
}

pub struct Sim {
    /// 全局已模拟 tick 数（跨局累计）——desync 哈希的对齐键。
    pub played: u64,
    pub round: u32,
    pub round_tick: u64,
    /// 累计分（跨局）。
    pub scores: [u32; 2],
    pub phase: Phase,
    pub end_countdown: u32,
    pub claws: [Claw; 2],
    pub items: Vec<Item>,
    rng: u64,
}

/// 点到线段距离（夹取命中判定用）。
fn dist_point_segment(p: V2, a: V2, b: V2) -> f32 {
    let abx = b.x - a.x;
    let aby = b.y - a.y;
    let len2 = abx * abx + aby * aby;
    if len2 <= f32::EPSILON {
        return p.distance(a);
    }
    let t = (((p.x - a.x) * abx + (p.y - a.y) * aby) / len2).clamp(0.0, 1.0);
    p.distance(V2::new(a.x + abx * t, a.y + aby * t))
}

impl Sim {
    pub fn new() -> Self {
        // 熵只用来决定**玩家侧无关**的摆动初始相位微差会被开局重置，
        // 这里直接给常量，保持严格确定性。
        Self {
            played: 0,
            round: 0,
            round_tick: 0,
            scores: [0, 0],
            phase: Phase::Waiting,
            end_countdown: 0,
            claws: [Claw::new(0.0), Claw::new(std::f32::consts::PI)],
            items: Vec::new(),
            rng: 1,
        }
    }

    /// 开新局：按局号播种生成矿脉图（双端局号一致 → 图一致）。
    pub fn start_round(&mut self) -> Vec<SimEv> {
        self.round += 1;
        self.round_tick = 0;
        self.rng = self.round_seed(self.round);
        self.claws = [Claw::new(0.0), Claw::new(std::f32::consts::PI)];
        self.items = self.gen_items();
        self.phase = Phase::Playing;
        vec![SimEv::RoundStart(self.round)]
    }

    fn round_seed(&self, round: u32) -> u64 {
        (u64::from(round)).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xC0FF_EE12_3456_789A
    }

    /// xorshift64* —— 任意平台位级行为一致。
    fn rng_next(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn rng_unit(&mut self) -> f32 {
        (self.rng_next() >> 40) as f32 / (1u64 << 24) as f32
    }

    /// 生成一局矿脉：小金×4 中金×2 大金×1 钻石×2 石头×2 TNT×1 矿袋×2。
    fn gen_items(&mut self) -> Vec<Item> {
        let recipe: [ItemKind; 14] = [
            ItemKind::GoldS,
            ItemKind::GoldS,
            ItemKind::GoldS,
            ItemKind::GoldS,
            ItemKind::GoldM,
            ItemKind::GoldM,
            ItemKind::GoldL,
            ItemKind::Diamond,
            ItemKind::Diamond,
            ItemKind::Rock,
            ItemKind::Rock,
            ItemKind::Tnt,
            ItemKind::Mover,
            ItemKind::Mover,
        ];
        let mut items: Vec<Item> = Vec::with_capacity(recipe.len());
        for kind in recipe {
            let mover = kind == ItemKind::Mover;
            let mut pos = V2::ZERO;
            // 摆放尝试若干次；矿袋只在矿井上半区活动。
            for attempt in 0..300u32 {
                let x = 70.0 + self.rng_unit() * (WORLD_W - 140.0);
                let y = if mover {
                    80.0 + self.rng_unit() * 240.0
                } else {
                    50.0 + self.rng_unit() * 420.0
                };
                pos = V2::new(x, y);
                let clear = items.iter().all(|it: &Item| {
                    it.pos.distance(pos) >= it.kind.radius() + kind.radius() + 18.0
                });
                if clear || attempt == 299 {
                    break;
                }
            }
            items.push(Item {
                kind,
                pos,
                base_x: pos.x,
                phase: self.rng_unit() * std::f32::consts::TAU,
                taken: false,
            });
        }
        items
    }

    /// 推进一个 tick。`inputs[i]` bit0 = 玩家 i 的发射键。
    pub fn step(&mut self, inputs: [u8; 2], evs: &mut Vec<SimEv>) {
        self.played += 1;
        match self.phase {
            Phase::Waiting => {}
            Phase::Playing => {
                self.round_tick += 1;
                for (i, &inp) in inputs.iter().enumerate() {
                    self.step_claw(i, inp & 1 != 0, evs);
                }
                for it in &mut self.items {
                    if it.kind == ItemKind::Mover && !it.taken {
                        it.phase += MOVER_RATE;
                        it.pos.x = it.base_x + MOVER_AMP * it.phase.sin();
                    }
                }
                // 局末判定：到时或有得分价值的矿物全部见底，且没有爪
                // 还在延长/回收（在途矿物必须落袋入账，否则局末冻结在
                // 半空永不到账）。
                let in_flight: Vec<usize> = self.claws.iter().filter_map(|c| c.carrying).collect();
                let grabbable_left = self
                    .items
                    .iter()
                    .enumerate()
                    .any(|(i, it)| !it.taken && it.kind.value() > 0 && !in_flight.contains(&i));
                let busy = self
                    .claws
                    .iter()
                    .any(|c| c.carrying.is_some() || c.state == ClawState::Extending);
                if (self.round_tick >= ROUND_TICKS || !grabbable_left) && !busy {
                    let winner = if self.scores[0] == self.scores[1] {
                        None
                    } else if self.scores[0] > self.scores[1] {
                        Some(0)
                    } else {
                        Some(1)
                    };
                    self.phase = Phase::RoundEnd { winner };
                    self.end_countdown = ROUND_END_TICKS;
                    evs.push(SimEv::RoundOver {
                        winner,
                        scores: self.scores,
                    });
                }
            }
            Phase::RoundEnd { .. } => {
                self.end_countdown = self.end_countdown.saturating_sub(1);
                if self.end_countdown == 0 {
                    evs.extend(self.start_round());
                }
            }
        }
    }

    fn step_claw(&mut self, i: usize, fire: bool, evs: &mut Vec<SimEv>) {
        let state = self.claws[i].state;
        match state {
            ClawState::Swinging => {
                let claw = &mut self.claws[i];
                if fire {
                    // 立即冻结当前角度（先采样后推进相位）：若先推进再
                    // 冻结，过零后一 tick 才发射会把最小偏角量化到
                    // ~0.2rad，近垂直下放变成不可能。
                    claw.state = ClawState::Extending;
                    claw.len = 0.0;
                    claw.fired += 1;
                } else {
                    claw.phase += SWING_RATE;
                }
            }
            ClawState::Extending => {
                {
                    let claw = &mut self.claws[i];
                    claw.len += EXTEND_STEP;
                    if claw.len >= MAX_LEN {
                        claw.len = MAX_LEN;
                        claw.state = ClawState::Retracting;
                    }
                }
                if self.claws[i].state != ClawState::Extending {
                    return;
                }
                let pivot = V2::new(PIVOT_X[i], PIVOT_Y);
                let tip = self.claws[i].tip(i);
                // 命中检测：爪尖到悬挂点的线段（绳扫过的路径）与矿物的
                // 距离——摆角有微小偏差时越长的绳尖偏得越多，只查爪尖
                // 一个点会让瞄准变成纯运气；按物品序遍历保证确定性。
                // 被夹走的矿石 grab 时即标记 taken（原位立即从矿脉移除，
                // 渲染层同步消失，只剩爪尖的跟随视图），故过滤只看 taken。
                let mut hit_idx: Option<usize> = None;
                for (idx, it) in self.items.iter().enumerate() {
                    if it.taken {
                        continue;
                    }
                    if dist_point_segment(it.pos, pivot, tip) <= it.kind.radius() + CLAW_R {
                        hit_idx = Some(idx);
                        break;
                    }
                }
                if let Some(idx) = hit_idx {
                    if self.items[idx].kind == ItemKind::Tnt {
                        let tnt_pos = self.items[idx].pos;
                        self.items[idx].taken = true;
                        for it in &mut self.items {
                            if !it.taken && it.pos.distance(tnt_pos) <= BOOM_R {
                                it.taken = true;
                            }
                        }
                        evs.push(SimEv::Boom { player: i });
                        self.claws[i].state = ClawState::Retracting;
                    } else {
                        self.items[idx].taken = true;
                        self.claws[i].carrying = Some(idx);
                        self.claws[i].state = ClawState::Retracting;
                    }
                }
            }
            ClawState::Retracting => {
                let speed = match self.claws[i].carrying {
                    Some(idx) => {
                        let w = self.items[idx].kind.weight().sqrt();
                        (RETRACT_BASE / w).clamp(60.0 * DT, 430.0 * DT)
                    }
                    None => RETRACT_EMPTY,
                };
                let claw = &mut self.claws[i];
                claw.len -= speed;
                if claw.len <= 0.0 {
                    claw.len = 0.0;
                    if let Some(idx) = claw.carrying.take() {
                        let kind = self.items[idx].kind;
                        self.items[idx].taken = true;
                        self.scores[i] += u32::try_from(kind.value().max(0)).unwrap_or(0);
                        claw.hauls += 1;
                        evs.push(SimEv::Haul {
                            player: i,
                            kind,
                            value: kind.value(),
                        });
                    }
                    claw.state = ClawState::Swinging;
                }
            }
        }
    }

    /// FNV-1a 状态哈希：双端逐位一致则同值。任意可影响后续行为的
    /// 状态字段都必须进哈希。
    pub fn hash(&self) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        fn mix(h: &mut u64, bytes: &[u8]) {
            for &b in bytes {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
        let mix_u64 = |h: &mut u64, v: u64| mix(h, &v.to_le_bytes());
        let mix_f32 = |h: &mut u64, v: f32| mix(h, &v.to_le_bytes());
        mix_u64(&mut h, self.played);
        mix_u64(&mut h, u64::from(self.round));
        mix_u64(&mut h, self.round_tick);
        mix_u64(&mut h, u64::from(self.scores[0]));
        mix_u64(&mut h, u64::from(self.scores[1]));
        mix_u64(&mut h, self.end_countdown as u64);
        mix_u64(
            &mut h,
            match self.phase {
                Phase::Waiting => 0,
                Phase::Playing => 1,
                Phase::RoundEnd { winner } => 2 + winner.unwrap_or(2) as u64,
            },
        );
        for c in &self.claws {
            mix_u64(
                &mut h,
                match c.state {
                    ClawState::Swinging => 0,
                    ClawState::Extending => 1,
                    ClawState::Retracting => 2,
                },
            );
            mix_f32(&mut h, c.phase);
            mix_f32(&mut h, c.len);
            mix_u64(&mut h, c.carrying.map_or(u64::MAX, |i| i as u64));
        }
        for it in &self.items {
            mix_u64(
                &mut h,
                match it.kind {
                    ItemKind::GoldS => 0,
                    ItemKind::GoldM => 1,
                    ItemKind::GoldL => 2,
                    ItemKind::Diamond => 3,
                    ItemKind::Rock => 4,
                    ItemKind::Tnt => 5,
                    ItemKind::Mover => 6,
                },
            );
            mix_f32(&mut h, it.pos.x);
            mix_f32(&mut h, it.pos.y);
            mix_f32(&mut h, it.phase);
            mix_u64(&mut h, u64::from(it.taken));
        }
        h
    }
}

/// bot 自动玩：摆到「价值最高且够得着」的矿物角度时发射。
/// 供联机对局自动化验证 / 单人陪练使用。
pub fn bot_wants_fire(sim: &Sim, i: usize) -> bool {
    if sim.phase != Phase::Playing {
        return false;
    }
    let claw = &sim.claws[i];
    if claw.state != ClawState::Swinging {
        return false;
    }
    let a = claw.angle();
    let pivot = V2::new(PIVOT_X[i], PIVOT_Y);
    let mut best: Option<(f32, i32)> = None; // (角度差, 价值)
    for it in sim.items.iter() {
        if it.taken || it.kind.value() <= 0 {
            continue;
        }
        let d = it.pos - pivot;
        if d.y >= -20.0 {
            continue; // 必须在爪下方
        }
        let reach = (d.x * d.x + d.y * d.y).sqrt();
        if reach > MAX_LEN - 12.0 {
            continue;
        }
        let at = (d.x / -d.y).atan();
        let diff = (at - a).abs();
        if best.is_none_or(|(bd, _)| diff < bd) {
            best = Some((diff, it.kind.value()));
        }
    }
    // 同价值优先不区分了：只要对准任意一件就打（角度差阈值给爪尖
    // 半径留余量，300px 远处 0.03rad ≈ 9px 偏移，仍在捕获半径内）。
    best.is_some_and(|(diff, _)| diff < 0.03)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 与本 crate 的输入流生成器（测试内联版 xorshift）。
    struct Rng(u64);
    impl Rng {
        fn next_u8(&mut self) -> u8 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8
        }
    }

    #[test]
    fn 相同输入流_双端哈希一致_输入不同则分叉() {
        let mut a = Sim::new();
        let mut b = Sim::new();
        let mut c = Sim::new();
        a.start_round();
        b.start_round();
        c.start_round();
        let mut rng = Rng(0xDEADBEEF);
        let mut evs = Vec::new();
        for t in 0..1500u64 {
            let i0 = rng.next_u8();
            let i1 = rng.next_u8();
            // 从中段起持续翻转发射键：单 tick 翻转可能恰好落在非摆动期
            // （发射键只在 Swinging 态生效）而不产生可见分叉。
            let diverge = t >= 800;
            a.step([i0, i1], &mut evs);
            b.step([i0, i1], &mut evs);
            c.step([i0 ^ u8::from(diverge), i1], &mut evs);
            assert_eq!(a.hash(), b.hash(), "同输入流必须逐位一致（tick {t}）");
        }
        assert_ne!(a.hash(), c.hash(), "输入不同必须分叉");
    }

    #[test]
    fn 发射_夹取_入账全链路() {
        let mut sim = Sim::new();
        sim.start_round();
        // 清场，只留一件正对 0 号爪悬挂点下方 120px 的小金块（过零发射
        // 的冻结角 ≤ 0.104rad，120px 深横向偏 ≤12.5px，在捕获半径 21px
        // 内必中——深处要掐准时机是玩法的一部分，不属于测试范围）。
        sim.items.clear();
        sim.items.push(Item {
            kind: ItemKind::GoldS,
            pos: V2::new(PIVOT_X[0], PIVOT_Y - 120.0),
            base_x: PIVOT_X[0],
            phase: 0.0,
            taken: false,
        });
        let mut evs = Vec::new();
        let mut hauled = false;
        // 摆速 ~0.1rad/tick，过零点附近角度最小也有 ±0.05 —— 按「自下
        // 而上穿过 0」的过零判定发射（一次全摆周期触发两次）。
        let mut prev_angle = sim.claws[0].angle();
        for _ in 0..300u32 {
            let angle = sim.claws[0].angle();
            let fire = matches!(sim.claws[0].state, ClawState::Swinging)
                && prev_angle < 0.0
                && angle >= 0.0;
            prev_angle = angle;
            sim.step([u8::from(fire), 0], &mut evs);
            if evs
                .iter()
                .any(|e| matches!(e, SimEv::Haul { player: 0, .. }))
            {
                hauled = true;
                break;
            }
        }
        assert!(hauled, "竖直下放应命中矿块并入账");
        assert_eq!(sim.scores[0], 50);
        assert!(sim.items[0].taken);
    }

    #[test]
    fn 局末自动开下一局且图随局号一致() {
        let mut a = Sim::new();
        let mut b = Sim::new();
        let evs = a.start_round();
        assert!(matches!(evs[0], SimEv::RoundStart(1)));
        b.start_round();
        // 双方都进入结算倒计时，倒完自动开第 2 局。
        for s in [&mut a, &mut b] {
            s.phase = Phase::RoundEnd { winner: Some(0) };
            s.end_countdown = 1;
        }
        let mut evs = Vec::new();
        a.step([0, 0], &mut evs);
        assert!(matches!(evs[0], SimEv::RoundStart(2)));
        assert_eq!(a.round, 2);
        b.step([0, 0], &mut evs);
        // 同局号双端生成的图必须一致。
        assert_eq!(a.items.len(), b.items.len());
        for (x, y) in a.items.iter().zip(&b.items) {
            assert_eq!(x.pos, y.pos);
            assert_eq!(x.kind, y.kind);
        }
    }
}
