//! 房间表：内存态成员登记与 TTL 清扫。

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    net::IpAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::Serialize;

/// 服务器配置。
#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    /// 可选全局 Bearer token（自托管够用；不做账号体系）。
    pub token: Option<String>,
    /// 可分发的客户端令牌预置列表（与 token 任一匹配即可过信令鉴权）；
    /// 管理后台可运行时再签发/吊销（持久化到 tokens_file）。
    pub tokens: Vec<String>,
    /// 客户端令牌持久化文件；None = 不持久化（重启后只剩配置预置）。
    /// 文件格式 `{"tokens": [{"value", "label"}]}`，签发时原子写盘。
    pub tokens_file: Option<std::path::PathBuf>,
    /// 管理后台密码（Bearer）。None = admin 只读（可看 overview，
    /// kick/ban 等变更操作一律 403）。
    pub admin_password: Option<String>,
    /// app_id 白名单：非空时只允许列表内的 app 建房。
    pub allow_apps: Vec<String>,
    /// 房间数上限，满时清掉最早创建的房间。
    pub room_limit: usize,
    /// 心跳 TTL：超时的成员被清除，host 超时则房间解散。
    pub ttl: Duration,
    /// IP 黑名单持久化文件；None = 不持久化（重启清空）。
    /// 文件格式 `{"bans": ["1.2.3.4", …]}`，启动时加载、增删时原子写盘。
    pub bans_file: Option<std::path::PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: crate::DEFAULT_PORT,
            token: None,
            tokens: Vec::new(),
            tokens_file: None,
            admin_password: None,
            allow_apps: Vec::new(),
            room_limit: 32,
            ttl: Duration::from_secs(90),
            bans_file: None,
        }
    }
}

/// 心跳/加入应答里的成员条目。
#[derive(Debug, Clone, Serialize)]
pub struct PeerEntry {
    pub idx: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<String>,
    pub node_id: String,
}

pub struct JoinInfo {
    pub code: String,
    pub you: u16,
    pub host_node_id: String,
    pub peers: Vec<PeerEntry>,
    /// 房间媒体能力（建房者声明；客户端据此决定是否开麦等）。
    pub caps: RoomCaps,
}

/// 加入失败的类型化原因（main 层映射 HTTP 状态码）。
#[derive(Debug)]
pub enum JoinError {
    NotFound,
    /// app_id 不存在于此房间 / version 不一致。
    Mismatch,
    Full,
    /// host 已闭房（对局开始），不再接受新成员。
    Closed,
    /// 该 node 已是房间成员（重复加入被幂等吸收时不会走到错误；此错误
    /// 专指房主 node 以 guest 身份重复加入自己的房间）。
    Duplicate,
    /// 房间受密码保护，未携带或密码不匹配。
    Password,
}

/// 建房失败的类型化原因（main 层映射 HTTP 状态码）。
#[derive(Debug)]
pub enum CreateError {
    /// 房间表满且清不出空位。
    Limit,
    /// app_id 不在白名单（`Config::allow_apps`）。
    NotAllowed,
}

/// 闭房失败的类型化原因。
#[derive(Debug)]
pub enum CloseError {
    NotFound,
    /// 只有 host（idx 0）能闭房。
    NotHost,
}

struct Member {
    idx: u16,
    meta: Option<String>,
    node_id: String,
    last_seen: Instant,
}

struct Room {
    app_id: String,
    version: String,
    /// 0 = 不限。
    max_players: u32,
    /// 是否出现在大厅列表（建房时可选择公开）。
    listed: bool,
    /// host 已闭房（对局开始），不再接受新成员。
    closed: bool,
    /// 房间密码的 SHA-256 哈希（None = 无锁）。明文不落盘不入内存原文。
    password_hash: Option<String>,
    /// 媒体能力声明（建房者配置，原样存储；大厅/加入应答下发）。
    voice: bool,
    camera: bool,
    created: Instant,
    members: Vec<Member>,
}

/// 大厅/加入应答下发的媒体能力（与客户端 RoomCaps 同形）。
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct RoomCaps {
    pub voice: bool,
    pub camera: bool,
}

/// 房间密码哈希（SHA-256 hex）。None 输入返回 None（无锁）。
fn hash_password(password: Option<&str>) -> Option<String> {
    let p = password?.trim();
    if p.is_empty() {
        return None;
    }
    use sha2::{Digest, Sha256};
    Some(
        Sha256::digest(p.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
    )
}

struct Inner {
    cfg: Config,
    map: Mutex<HashMap<String, Room>>,
    /// 每 IP 固定窗口限流（60s 内 120 次）。
    rate: Mutex<HashMap<IpAddr, Vec<Instant>>>,
    /// IP 黑名单：命中的信令请求直接 403（管理后台/CLI 可增删）。
    bans: Mutex<BTreeSet<IpAddr>>,
    /// 可分发的客户端令牌（token → 备注）。配置文件 tokens 字段预置，
    /// 管理后台可再签发/吊销；持久化到 tokens_file。
    dyn_tokens: Mutex<BTreeMap<String, String>>,
    /// 鉴权模式单向开关：配置了 token/预置令牌，或后台签发过第一条令牌
    /// 时置位。之后吊销全部令牌也不会退回无鉴权——否则「发完又全吊销」
    /// 会让服务器静默裸奔。
    auth_enabled: AtomicBool,
    seed: AtomicU64,
    /// 指标计数（/metrics 端点输出）。
    metrics: Metrics,
}

/// 服务器累计指标。
#[derive(Default)]
pub struct Metrics {
    pub rooms_created: AtomicU64,
    pub joins_total: AtomicU64,
    pub leaves_total: AtomicU64,
    pub rejected_total: AtomicU64,
    pub requests_total: AtomicU64,
}

/// 大厅房间条目。
#[derive(Debug, Clone, Serialize)]
pub struct RoomSummary {
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<String>,
    pub players: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_players: Option<u32>,
    /// host 最近一次心跳距今的秒数（查询时在服务器侧计算，避免客户端
    /// 时钟偏差）。浏览者据此判断房间存活度：host 死机后心跳停止，
    /// 此值会随 TTL 清扫窗口增长。
    pub last_seen_secs: u64,
    /// 是否受密码保护（只暴露「有锁」，密码/哈希不出服务器）。
    pub locked: bool,
    /// 媒体能力（语音/摄像头；建房者声明，浏览者据此显示可联功能）。
    pub caps: RoomCaps,
}

/// `GET /v1/stats`：全服务器聚合统计（含未公开房间，但不含任何房间码）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ServerStats {
    /// 当前存活房间总数（含未公开）。
    pub rooms: u64,
    /// 当前在线成员总数（各房间 members 之和）。
    pub users: u64,
    /// 按 app_id 的房间数分布。
    pub rooms_by_app: std::collections::BTreeMap<String, u64>,
}

/// 管理后台：单个成员快照（秒级相对时间，避免序列化 Instant）。
#[derive(Debug, Serialize)]
pub struct AdminMember {
    pub idx: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<String>,
    pub node_id: String,
    pub last_seen_secs_ago: u64,
}

/// 管理后台：单个房间快照（含未公开房间）。
#[derive(Debug, Serialize)]
pub struct AdminRoom {
    pub code: String,
    pub app_id: String,
    pub version: String,
    pub listed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_players: Option<u32>,
    pub players: usize,
    pub created_secs_ago: u64,
    pub voice: bool,
    pub camera: bool,
    pub members: Vec<AdminMember>,
}

/// 管理后台：累计指标快照。
#[derive(Debug, Serialize)]
pub struct MetricsSnapshot {
    pub rooms_created: u64,
    pub joins_total: u64,
    pub leaves_total: u64,
    pub rejected_total: u64,
    pub requests_total: u64,
}

/// 黑名单持久化文件格式。
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct BansFile {
    bans: Vec<IpAddr>,
}

/// 令牌持久化文件条目。
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct TokenEntry {
    value: String,
    #[serde(default)]
    label: String,
}

/// 令牌持久化文件格式。
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct TokensFile {
    tokens: Vec<TokenEntry>,
}

/// 房间表句柄（axum State）。
#[derive(Clone)]
pub struct Rooms(Arc<Inner>);

impl Rooms {
    pub fn new(cfg: Config) -> Self {
        let auth_enabled = cfg.token.is_some() || !cfg.tokens.is_empty();
        let seeded: BTreeMap<String, String> = cfg
            .tokens
            .iter()
            .map(|t| (t.clone(), String::new()))
            .collect();
        let this = Self(Arc::new(Inner {
            cfg,
            map: Mutex::new(HashMap::new()),
            rate: Mutex::new(HashMap::new()),
            bans: Mutex::new(BTreeSet::new()),
            dyn_tokens: Mutex::new(seeded),
            auth_enabled: AtomicBool::new(auth_enabled),
            metrics: Metrics::default(),
            seed: AtomicU64::new(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0),
            ),
        }));
        this.load_bans();
        this.load_tokens();
        this
    }

    pub fn config(&self) -> &Config {
        &self.0.cfg
    }

    /// 房间码生成：5 位去混淆字符集（继承自 anyemu-server）。
    fn gen_code(&self) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        let mut state = self
            .0
            .seed
            .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
            ^ Instant::now().elapsed().subsec_nanos() as u64;
        let mut code = String::with_capacity(5);
        for _ in 0..5 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            code.push(ALPHABET[((state >> 33) % ALPHABET.len() as u64) as usize] as char);
        }
        code
    }

    /// host 注册房间。满时清掉最早的房间。`password` = 房间密码
    /// （可选；只存哈希，加入时须携带一致密码）。`voice`/`camera` =
    /// 建房者的媒体能力开关（语音实际可用与否由客户端实现，服务器
    /// 只做声明存储与下发）。
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        &self,
        app_id: &str,
        version: &str,
        meta: Option<String>,
        max_players: u32,
        node_id: &str,
        listed: bool,
        password: Option<&str>,
        voice: bool,
        camera: bool,
    ) -> Result<String, CreateError> {
        // app 白名单：非空时拒绝列表外的 app（在清房之前先拒绝，避免恶意
        // app 靠「满员挤兑」清掉别人的房间）。
        if !self.0.cfg.allow_apps.is_empty() && !self.0.cfg.allow_apps.iter().any(|a| a == app_id) {
            return Err(CreateError::NotAllowed);
        }
        let mut map = self.0.map.lock().unwrap();
        while map.len() >= self.0.cfg.room_limit {
            let Some(oldest) = map
                .iter()
                .min_by_key(|(_, r)| r.created)
                .map(|(c, _)| c.clone())
            else {
                break;
            };
            let room = map.remove(&oldest);
            eprintln!(
                "[{}] [{oldest}] 房间数达到上限，已清除最早房间",
                crate::stamp()
            );
            drop(room);
        }
        let mut code = self.gen_code();
        while map.contains_key(&code) {
            code = self.gen_code();
        }
        self.0.metrics.rooms_created.fetch_add(1, Ordering::Relaxed);
        map.insert(
            code.clone(),
            Room {
                app_id: app_id.to_string(),
                version: version.to_string(),
                max_players,
                listed,
                closed: false,
                password_hash: hash_password(password),
                voice,
                camera,
                created: Instant::now(),
                members: vec![Member {
                    idx: 0,
                    meta,
                    node_id: node_id.to_string(),
                    last_seen: Instant::now(),
                }],
            },
        );
        Ok(code)
    }

    /// guest 加入。校验 app_id/version/密码；返回分配的 idx、host 地址
    /// 与成员表。
    pub fn join(
        &self,
        code: &str,
        app_id: &str,
        version: &str,
        meta: Option<String>,
        node_id: &str,
        password: Option<&str>,
    ) -> Result<JoinInfo, JoinError> {
        let mut map = self.0.map.lock().unwrap();
        let room = map.get_mut(code).ok_or(JoinError::NotFound)?;
        if room.app_id != app_id || room.version != version {
            return Err(JoinError::Mismatch);
        }
        if room.closed {
            return Err(JoinError::Closed);
        }
        // 密码校验在幂等重回判定之前——即使是已有成员，密码不对也不能
        // 刷新心跳（防止拿到的旧席位被无密码的人重放续命）。
        if room.password_hash.is_some() && hash_password(password) != room.password_hash {
            return Err(JoinError::Password);
        }
        // 同一 node 重复加入 → 幂等重回：刷新心跳与 meta、返回原席位，
        // 不新增成员（否则同一用户反复点击加入会占满房间，旧条目要等
        // TTL 清扫才消失）。房主 node（idx 0）例外——房主已在房间中，
        // 以 guest 身份加入自己的房间只会是误操作。
        if let Some(m) = room.members.iter_mut().find(|m| m.node_id == node_id) {
            if m.idx == 0 {
                return Err(JoinError::Duplicate);
            }
            m.meta = meta;
            m.last_seen = Instant::now();
            let you = m.idx;
            self.0.metrics.joins_total.fetch_add(1, Ordering::Relaxed);
            return Ok(JoinInfo {
                code: code.to_string(),
                you,
                host_node_id: room.members[0].node_id.clone(),
                caps: RoomCaps {
                    voice: room.voice,
                    camera: room.camera,
                },
                peers: room
                    .members
                    .iter()
                    .map(|m| PeerEntry {
                        idx: m.idx,
                        meta: m.meta.clone(),
                        node_id: m.node_id.clone(),
                    })
                    .collect(),
            });
        }
        if room.max_players > 0 && room.members.len() as u32 >= room.max_players {
            return Err(JoinError::Full);
        }
        let you = room
            .members
            .iter()
            .map(|m| m.idx)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(JoinError::Full)?;
        room.members.push(Member {
            idx: you,
            meta,
            node_id: node_id.to_string(),
            last_seen: Instant::now(),
        });
        self.0.metrics.joins_total.fetch_add(1, Ordering::Relaxed);
        Ok(JoinInfo {
            code: code.to_string(),
            you,
            host_node_id: room.members[0].node_id.clone(),
            caps: RoomCaps {
                voice: room.voice,
                camera: room.camera,
            },
            peers: room
                .members
                .iter()
                .map(|m| PeerEntry {
                    idx: m.idx,
                    meta: m.meta.clone(),
                    node_id: m.node_id.clone(),
                })
                .collect(),
        })
    }

    /// 心跳：刷新成员时间戳并返回当前成员表（用于兜底感知增减）。
    pub fn heartbeat(&self, code: &str, idx: u16) -> Result<Vec<PeerEntry>, String> {
        let mut map = self.0.map.lock().unwrap();
        let room = map.get_mut(code).ok_or_else(|| "房间不存在".to_string())?;
        let member = room
            .members
            .iter_mut()
            .find(|m| m.idx == idx)
            .ok_or_else(|| "成员不存在".to_string())?;
        member.last_seen = Instant::now();
        Ok(room
            .members
            .iter()
            .map(|m| PeerEntry {
                idx: m.idx,
                meta: m.meta.clone(),
                node_id: m.node_id.clone(),
            })
            .collect())
    }

    /// 主动离开。host（idx 0）离开 = 解散房间。
    pub fn leave(&self, code: &str, idx: u16) -> Result<(), String> {
        let mut map = self.0.map.lock().unwrap();
        if idx == 0 {
            map.remove(code).ok_or_else(|| "房间不存在".to_string())?;
            self.0.metrics.leaves_total.fetch_add(1, Ordering::Relaxed);
            println!("[{}] [{code}] host 离开，房间解散", crate::stamp());
            return Ok(());
        }
        let room = map.get_mut(code).ok_or_else(|| "房间不存在".to_string())?;
        room.members.retain(|m| m.idx != idx);
        self.0.metrics.leaves_total.fetch_add(1, Ordering::Relaxed);
        println!("[{}] [{code}] idx {idx} 离开", crate::stamp());
        Ok(())
    }

    /// 大厅：列出某 app_id 的公开房间。
    pub fn list_rooms(&self, app_id: &str) -> Vec<RoomSummary> {
        let map = self.0.map.lock().unwrap();
        map.iter()
            .filter(|(_, r)| r.listed && r.app_id == app_id)
            .map(|(code, r)| RoomSummary {
                code: code.clone(),
                meta: r.members.first().and_then(|m| m.meta.clone()),
                players: r.members.len(),
                max_players: (r.max_players > 0).then_some(r.max_players),
                last_seen_secs: r
                    .members
                    .first()
                    .map(|m| m.last_seen.elapsed().as_secs())
                    .unwrap_or(u64::MAX),
                locked: r.password_hash.is_some(),
                caps: RoomCaps {
                    voice: r.voice,
                    camera: r.camera,
                },
            })
            .collect()
    }

    /// 单个房间的媒体能力（未知房间码返回 None）。
    pub fn room_caps(&self, code: &str) -> Option<RoomCaps> {
        let map = self.0.map.lock().unwrap();
        map.get(code).map(|r| RoomCaps {
            voice: r.voice,
            camera: r.camera,
        })
    }

    /// 管理后台：全部房间（含未公开）的完整快照。
    pub fn admin_rooms(&self) -> Vec<AdminRoom> {
        let map = self.0.map.lock().unwrap();
        let mut rooms: Vec<AdminRoom> = map
            .iter()
            .map(|(code, r)| AdminRoom {
                code: code.clone(),
                app_id: r.app_id.clone(),
                version: r.version.clone(),
                listed: r.listed,
                max_players: (r.max_players > 0).then_some(r.max_players),
                players: r.members.len(),
                created_secs_ago: r.created.elapsed().as_secs(),
                voice: r.voice,
                camera: r.camera,
                members: r
                    .members
                    .iter()
                    .map(|m| AdminMember {
                        idx: m.idx,
                        meta: m.meta.clone(),
                        node_id: m.node_id.clone(),
                        last_seen_secs_ago: m.last_seen.elapsed().as_secs(),
                    })
                    .collect(),
            })
            .collect();
        rooms.sort_by(|a, b| b.players.cmp(&a.players).then(a.code.cmp(&b.code)));
        rooms
    }

    /// 服务器全景统计（`GET /v1/stats`）：全部房间/成员总数，含未公开
    /// 房间——但只出聚合数字与 app 分布，不含房间码等定位信息。
    pub fn stats(&self) -> ServerStats {
        let map = self.0.map.lock().unwrap();
        let mut by_app: std::collections::BTreeMap<String, u64> = Default::default();
        let mut rooms = 0u64;
        let mut users = 0u64;
        for r in map.values() {
            rooms += 1;
            users += r.members.len() as u64;
            *by_app.entry(r.app_id.clone()).or_default() += 1;
        }
        ServerStats {
            rooms,
            users,
            rooms_by_app: by_app,
        }
    }

    /// 管理后台：累计指标快照。
    pub fn metrics_snapshot(&self) -> MetricsSnapshot {
        let m = &self.0.metrics;
        MetricsSnapshot {
            rooms_created: m.rooms_created.load(Ordering::Relaxed),
            joins_total: m.joins_total.load(Ordering::Relaxed),
            leaves_total: m.leaves_total.load(Ordering::Relaxed),
            rejected_total: m.rejected_total.load(Ordering::Relaxed),
            requests_total: m.requests_total.load(Ordering::Relaxed),
        }
    }

    /// 管理后台：强制解散房间（无需 host 配合）。返回房间是否存在。
    pub fn kick_room(&self, code: &str) -> bool {
        let removed = self.0.map.lock().unwrap().remove(code).is_some();
        if removed {
            println!("[{}] [{code}] 管理员解散房间", crate::stamp());
        }
        removed
    }

    /// host 闭房：对局开始后不再接受新成员（成员心跳/离开不受影响）。
    /// 单向操作——要彻底散房走 host leave。
    pub fn close_room(&self, code: &str, idx: u16) -> Result<(), CloseError> {
        let mut map = self.0.map.lock().unwrap();
        let room = map.get_mut(code).ok_or(CloseError::NotFound)?;
        if idx != 0 {
            return Err(CloseError::NotHost);
        }
        if !room.closed {
            room.closed = true;
            println!("[{}] [{code}] host 闭房，不再接受新成员", crate::stamp());
        }
        Ok(())
    }

    /// Bearer 凭据校验：信令 token（全局或任一分发令牌）或管理密码
    /// 任一匹配即通过。两者都没配置时恒为 false（无豁免语义）。
    pub fn credential_valid(&self, headers: &axum::http::HeaderMap) -> bool {
        fn bearer_of(headers: &axum::http::HeaderMap) -> Option<&str> {
            headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
        }
        let Some(b) = bearer_of(headers) else {
            return false;
        };
        self.token_matches(b) || self.0.cfg.admin_password.as_deref().is_some_and(|p| b == p)
    }

    /// 信令鉴权：全局 token 或任一分发令牌匹配。
    pub fn token_valid(&self, headers: &axum::http::HeaderMap) -> bool {
        headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|b| self.token_matches(b))
    }

    fn token_matches(&self, bearer: &str) -> bool {
        if self.0.cfg.token.as_deref() == Some(bearer) {
            return true;
        }
        self.0.dyn_tokens.lock().unwrap().contains_key(bearer)
    }

    /// 是否处于鉴权模式（见 Inner::auth_enabled）。
    pub fn auth_enabled(&self) -> bool {
        self.0.auth_enabled.load(Ordering::Relaxed)
    }

    /// 签发客户端令牌（32 位 hex，服务器随机生成），返回值供分发给玩家。
    pub fn issue_token(&self, label: String) -> String {
        // 单向开启鉴权模式：之后吊销全部令牌也不会退回无鉴权。
        self.0.auth_enabled.store(true, Ordering::Relaxed);
        let token = loop {
            let t = self.gen_token();
            let mut tokens = self.0.dyn_tokens.lock().unwrap();
            if !tokens.contains_key(&t) {
                tokens.insert(t.clone(), label.clone());
                drop(tokens);
                self.save_tokens();
                break t;
            }
        };
        println!(
            "[{}] 签发客户端令牌 {}（{}）",
            crate::stamp(),
            &token[..8],
            if label.is_empty() {
                "无备注"
            } else {
                &label
            }
        );
        token
    }

    /// 吊销客户端令牌。返回是否确实存在。
    pub fn revoke_token(&self, token: &str) -> bool {
        let removed = self.0.dyn_tokens.lock().unwrap().remove(token).is_some();
        if removed {
            println!("[{}] 吊销客户端令牌 {}…", crate::stamp(), &token[..8]);
            self.save_tokens();
        }
        removed
    }

    /// 令牌列表（按备注、值排序）。
    pub fn tokens_list(&self) -> Vec<(String, String)> {
        self.0
            .dyn_tokens
            .lock()
            .unwrap()
            .iter()
            .map(|(v, l)| (v.clone(), l.clone()))
            .collect()
    }

    /// 令牌随机串：32 位 hex（xorshift 复用 gen_code 的种子流）。
    fn gen_token(&self) -> String {
        let mut state = self
            .0
            .seed
            .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
            ^ std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64)
                .unwrap_or(0);
        const HEX: &[u8] = b"0123456789abcdef";
        let mut s = String::with_capacity(32);
        for _ in 0..32 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            s.push(HEX[((state >> 33) % 16) as usize] as char);
        }
        s
    }

    /// 启动时从持久化文件加载令牌（文件不存在 = 空，不报错）。
    /// 配置 tokens 字段的预置令牌已在构造时注入，文件条目追加。
    fn load_tokens(&self) {
        let Some(path) = &self.0.cfg.tokens_file else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        match serde_json::from_str::<TokensFile>(&text) {
            Ok(file) => {
                let mut tokens = self.0.dyn_tokens.lock().unwrap();
                let mut loaded = 0;
                for e in file.tokens {
                    if tokens.insert(e.value, e.label).is_none() {
                        loaded += 1;
                    }
                }
                if loaded > 0 {
                    eprintln!(
                        "[{}] 从 {} 恢复 {loaded} 条客户端令牌",
                        crate::stamp(),
                        path.display()
                    );
                }
            }
            Err(e) => eprintln!(
                "[{}] 令牌文件 {} 解析失败（忽略）：{e}",
                crate::stamp(),
                path.display()
            ),
        }
    }

    /// 令牌写盘（临时文件 + rename 原子替换）。
    fn save_tokens(&self) {
        let Some(path) = &self.0.cfg.tokens_file else {
            return;
        };
        let file = TokensFile {
            tokens: self
                .tokens_list()
                .into_iter()
                .map(|(value, label)| TokenEntry { value, label })
                .collect(),
        };
        let Ok(json) = serde_json::to_string_pretty(&file) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        let result = std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, path));
        if let Err(e) = result {
            eprintln!(
                "[{}] 令牌写盘失败（{}）：{e}",
                crate::stamp(),
                path.display()
            );
        }
    }

    /// Prometheus 文本格式指标。
    pub fn metrics_text(&self) -> (String, usize, usize) {
        let rooms = self.0.map.lock().unwrap().len();
        let players: usize = self
            .0
            .map
            .lock()
            .unwrap()
            .values()
            .map(|r| r.members.len())
            .sum();
        let m = &self.0.metrics;
        let text = format!(
            "# HELP netroom_rooms_current 当前房间数\n# TYPE netroom_rooms_current gauge\nnetroom_rooms_current {rooms}\n# HELP netroom_players_current 当前在线玩家数\n# TYPE netroom_players_current gauge\nnetroom_players_current {players}\n# HELP netroom_rooms_created_total 累计建房数\n# TYPE netroom_rooms_created_total counter\nnetroom_rooms_created_total {}\n# HELP netroom_joins_total 累计加入数\n# TYPE netroom_joins_total counter\nnetroom_joins_total {}\n# HELP netroom_leaves_total 累计离开数\n# TYPE netroom_leaves_total counter\nnetroom_leaves_total {}\n# HELP netroom_rejected_total 累计拒绝数（版本不符/满员/限流）\n# TYPE netroom_rejected_total counter\nnetroom_rejected_total {}\n# HELP netroom_requests_total 累计请求数\n# TYPE netroom_requests_total counter\nnetroom_requests_total {}\n",
            m.rooms_created.load(Ordering::Relaxed),
            m.joins_total.load(Ordering::Relaxed),
            m.leaves_total.load(Ordering::Relaxed),
            m.rejected_total.load(Ordering::Relaxed),
            m.requests_total.load(Ordering::Relaxed),
        );
        (text, rooms, players)
    }

    pub fn count_rejected(&self) {
        self.0
            .metrics
            .rejected_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn count_request(&self) {
        self.0
            .metrics
            .requests_total
            .fetch_add(1, Ordering::Relaxed);
    }

    /// TTL 清扫：过期 guest 被移除，host 过期或房间为空则解散；
    /// 顺带清理限流表里 60s 无活动的 IP（防止伪造源 IP 撑大内存）。
    pub fn sweep(&self) {
        {
            let mut rate = self.0.rate.lock().unwrap();
            let now = Instant::now();
            rate.retain(|_, hits| {
                now.duration_since(*hits.last().unwrap_or(&now)) < Duration::from_secs(60)
            });
        }
        let mut map = self.0.map.lock().unwrap();
        let ttl = self.0.cfg.ttl;
        let dead: Vec<String> = map
            .iter()
            .filter(|(_, r)| r.members.is_empty() || r.members[0].last_seen.elapsed() > ttl)
            .map(|(c, _)| c.clone())
            .collect();
        for code in &dead {
            map.remove(code);
            eprintln!("[{}] [{code}] host 心跳超时，房间解散", crate::stamp());
        }
        for (code, room) in map.iter_mut() {
            let before = room.members.len();
            room.members.retain(|m| m.last_seen.elapsed() <= ttl);
            if room.members.len() != before {
                eprintln!(
                    "[{}] [{code}] 清除 {} 个过期成员",
                    crate::stamp(),
                    before - room.members.len()
                );
            }
        }
    }

    /// 起后台清扫任务（每 10s 一次）。
    pub fn spawn_sweeper(&self) {
        let this = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(10));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                this.sweep();
            }
        });
    }

    /// 每 IP 限流：60s 窗口 120 次请求。
    pub fn rate_limit(&self, ip: IpAddr) -> Result<(), String> {
        const WINDOW: Duration = Duration::from_secs(60);
        const MAX: usize = 120;
        let mut rate = self.0.rate.lock().unwrap();
        let now = Instant::now();
        let hits = rate.entry(ip).or_default();
        hits.retain(|t| now.duration_since(*t) < WINDOW);
        if hits.len() >= MAX {
            return Err("请求过于频繁".to_string());
        }
        hits.push(now);
        Ok(())
    }

    /// IP 是否在黑名单。
    pub fn is_banned(&self, ip: IpAddr) -> bool {
        self.0.bans.lock().unwrap().contains(&ip)
    }

    /// 拉黑 IP（已存在时静默）。配置了持久化文件则写盘。
    pub fn ban_ip(&self, ip: IpAddr) {
        if self.0.bans.lock().unwrap().insert(ip) {
            println!("[{}] 管理员拉黑 IP {ip}", crate::stamp());
            self.save_bans();
        }
    }

    /// 解除拉黑。返回 IP 是否原本在黑名单里。配置了持久化文件则写盘。
    pub fn unban_ip(&self, ip: &IpAddr) -> bool {
        let removed = self.0.bans.lock().unwrap().remove(ip);
        if removed {
            println!("[{}] 管理员解除拉黑 IP {ip}", crate::stamp());
            self.save_bans();
        }
        removed
    }

    /// 黑名单快照（BTreeSet 保证有序输出）。
    pub fn banned_ips(&self) -> Vec<IpAddr> {
        self.0.bans.lock().unwrap().iter().copied().collect()
    }

    /// 启动时从持久化文件加载黑名单（文件不存在 = 空名单，不报错）。
    fn load_bans(&self) {
        let Some(path) = &self.0.cfg.bans_file else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        match serde_json::from_str::<BansFile>(&text) {
            Ok(file) => {
                let mut bans = self.0.bans.lock().unwrap();
                let mut loaded = 0;
                for ip in file.bans {
                    if bans.insert(ip) {
                        loaded += 1;
                    }
                }
                if loaded > 0 {
                    eprintln!(
                        "[{}] 从 {} 恢复 {loaded} 条黑名单",
                        crate::stamp(),
                        path.display()
                    );
                }
            }
            Err(e) => eprintln!(
                "[{}] 黑名单文件 {} 解析失败（忽略）：{e}",
                crate::stamp(),
                path.display()
            ),
        }
    }

    /// 黑名单写盘（临时文件 + rename 原子替换，避免写一半损坏）。
    fn save_bans(&self) {
        let Some(path) = &self.0.cfg.bans_file else {
            return;
        };
        let file = BansFile {
            bans: self.banned_ips(),
        };
        let Ok(json) = serde_json::to_string_pretty(&file) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        let result = std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, path));
        if let Err(e) = result {
            eprintln!(
                "[{}] 黑名单写盘失败（{}）：{e}",
                crate::stamp(),
                path.display()
            );
        }
    }
}
