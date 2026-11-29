//! 信令面 HTTP 客户端 + 「建房/加入」高层流程。
//!
//! 流程：本地起 iroh endpoint → 向信令服务器注册 node id →
//! 对方拿到 node id 后 iroh/QUIC 直连。信令只交换地址，数据零中转。

use serde::{Deserialize, Serialize};

use iroh::{Endpoint, EndpointAddr};

use crate::{Error, PeerInfo, Result, RoomGuest, RoomHost, guest::parse_ticket};

/// 房间媒体能力声明：建房者配置，信令服务器原样存储，经大厅列表
/// （[`RoomSummary`]）与加入应答（[`JoinReply`]）下发。语义上这是
/// **房间开关**——加入端据它决定是否启用对应媒体（如开麦），与
/// 本端硬件能力无关。摄像头目前只是声明占位（传输未实现）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomCaps {
    /// 允许语音。旧服务器不字段 → 缺省 true（与历史行为一致：语音默认可用）。
    #[serde(default = "default_true")]
    pub voice: bool,
    /// 允许摄像头（预留）。
    #[serde(default)]
    pub camera: bool,
}

impl Default for RoomCaps {
    fn default() -> Self {
        Self {
            voice: true,
            camera: false,
        }
    }
}

fn default_true() -> bool {
    true
}

impl RoomCaps {
    /// 解析信令应答里的 caps 字段（老服务器无此字段 → 全部视为缺省值）。
    pub(crate) fn from_reply(v: &serde_json::Value) -> Self {
        serde_json::from_value(v.clone()).unwrap_or_default()
    }
}

/// 信令服务器客户端。
#[derive(Debug, Clone)]
pub struct SignalClient {
    base: String,
    token: Option<String>,
    http: reqwest::Client,
}

impl SignalClient {
    /// `base_url` 形如 `http://127.0.0.1:38198`（无尾斜杠也可）。
    pub fn new(base_url: &str, token: Option<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|e| Error::Protocol(format!("HTTP 客户端构建失败: {e}")))?;
        Ok(Self {
            base: base_url.trim_end_matches('/').to_string(),
            token,
            http,
        })
    }

    async fn post(&self, path: &str, body: &impl Serialize) -> Result<serde_json::Value> {
        let mut req = self.http.post(format!("{}{path}", self.base));
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let resp = req
            .json(body)
            .send()
            .await
            .map_err(|e| Error::Protocol(format!("信令请求失败: {e}")))?;
        let status = resp.status().as_u16();
        // 错误体可能是 JSON（{"err": …}）也可能是纯文本（老版服务器），
        // 都读出来——「未知错误」等于让用户瞎猜。
        let body = resp.text().await.unwrap_or_default();
        let json: serde_json::Value =
            serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
        if status >= 400 {
            let msg = json["err"]
                .as_str()
                .or_else(|| json["msg"].as_str())
                .map(str::to_string)
                .or_else(|| {
                    let t = body.trim();
                    (!t.is_empty() && json.is_null()).then(|| t.to_string())
                })
                .unwrap_or_else(|| "未知错误".to_string());
            return Err(Error::Rejected { status, msg });
        }
        Ok(json)
    }

    /// 注册房间，返回房间码。`password` = 房间密码（可选；服务器只存
    /// 哈希，加入时须携带一致密码）。`caps` = 媒体能力声明（语音/
    /// 摄像头开关，随大厅列表与加入应答下发）。
    // 平铺参数（调用方锁定签名），与下方 host/join 同款豁免。
    #[allow(clippy::too_many_arguments)]
    pub async fn create_room(
        &self,
        app_id: &str,
        version: &str,
        meta: Option<String>,
        max_players: u32,
        node_id: &str,
        listed: bool,
        password: Option<&str>,
        caps: RoomCaps,
    ) -> Result<String> {
        let reply = self
            .post(
                "/v1/rooms",
                &serde_json::json!({
                    "app_id": app_id,
                    "version": version,
                    "meta": meta,
                    "max_players": max_players,
                    "listed": listed,
                    "node_id": node_id,
                    "password": password,
                    "voice": caps.voice,
                    "camera": caps.camera,
                }),
            )
            .await?;
        reply["code"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| Error::Protocol("应答缺少房间码".into()))
    }

    /// 加入房间：拿到自身 idx、host node id 与成员表。房间带密码时
    /// `password` 必须与房主创建时一致。
    pub async fn join_room(
        &self,
        code: &str,
        app_id: &str,
        version: &str,
        meta: Option<String>,
        node_id: &str,
        password: Option<&str>,
    ) -> Result<JoinReply> {
        let reply = self
            .post(
                &format!("/v1/rooms/{code}/join"),
                &serde_json::json!({
                    "app_id": app_id,
                    "version": version,
                    "meta": meta,
                    "node_id": node_id,
                    "password": password,
                }),
            )
            .await?;
        let you = reply["you"]
            .as_u64()
            .ok_or_else(|| Error::Protocol("应答缺少 you".into()))? as u16;
        let host_node_id = reply["host_node_id"]
            .as_str()
            .ok_or_else(|| Error::Protocol("应答缺少 host_node_id".into()))?
            .to_string();
        let peers: Vec<PeerInfo> = serde_json::from_value(reply["peers"].clone())
            .map_err(|e| Error::Protocol(format!("应答 peers 解析失败: {e}")))?;
        // 老服务器无 caps 字段 → Value::Null → from_reply 落到缺省值。
        let caps = RoomCaps::from_reply(&reply["caps"]);
        Ok(JoinReply {
            you,
            host_node_id,
            peers,
            caps,
        })
    }

    /// 大厅查询：某 app_id 的公开房间列表（M4）。
    pub async fn list_rooms(&self, app_id: &str) -> Result<Vec<RoomSummary>> {
        let reply = self
            .http
            .get(format!("{}/v1/rooms?app_id={}", self.base, app_id))
            .send()
            .await
            .map_err(|e| Error::Protocol(format!("信令请求失败: {e}")))?;
        let status = reply.status().as_u16();
        let json: serde_json::Value = reply.json().await.unwrap_or(serde_json::Value::Null);
        if status >= 400 {
            return Err(Error::Rejected {
                status,
                msg: "大厅查询失败".into(),
            });
        }
        let rooms = json["rooms"].clone();
        serde_json::from_value(rooms).map_err(|e| Error::Protocol(format!("应答解析失败: {e}")))
    }

    /// 单个房间的媒体能力（含未公开房间——已知房间码即可查）。老服务
    /// 器无此端点 → `Error::Rejected`，调用方按缺省值兜底。
    pub async fn room_caps(&self, code: &str) -> Result<RoomCaps> {
        let resp = self
            .http
            .get(format!("{}/v1/rooms/{code}/caps", self.base))
            .send()
            .await
            .map_err(|e| Error::Protocol(format!("信令请求失败: {e}")))?;
        let status = resp.status().as_u16();
        let json: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
        if status >= 400 {
            return Err(Error::Rejected {
                status,
                msg: "能力查询失败".into(),
            });
        }
        Ok(RoomCaps::from_reply(&json))
    }

    /// 健康检查：GET /healthz，返回往返延迟毫秒。服务器不可达 / 非 200
    /// 时报错（http 客户端超时 10s，调用方可自行包一层短超时）。
    pub async fn health(&self) -> Result<u64> {
        let start = std::time::Instant::now();
        let mut req = self.http.get(format!("{}/healthz", self.base));
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| Error::Protocol(format!("健康检查失败: {e}")))?;
        if !resp.status().is_success() {
            return Err(Error::Rejected {
                status: resp.status().as_u16(),
                msg: "健康检查失败".into(),
            });
        }
        let _ = resp.text().await;
        Ok(start.elapsed().as_millis() as u64)
    }

    /// 服务器全景统计：GET /v1/stats，全量房间/成员聚合数（含未公开
    /// 房间，但不含房间码）。老服务器（无此端点）会 404 → `Error::Rejected`，
    /// 调用方应兜底显示「未知」而不是断连。
    pub async fn server_stats(&self) -> Result<ServerStats> {
        let mut req = self.http.get(format!("{}/v1/stats", self.base));
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| Error::Protocol(format!("统计查询失败: {e}")))?;
        let status = resp.status().as_u16();
        if status >= 400 {
            return Err(Error::Rejected {
                status,
                msg: "统计查询失败".into(),
            });
        }
        resp.json()
            .await
            .map_err(|e| Error::Protocol(format!("应答解析失败: {e}")))
    }

    /// 心跳（维持信令表项存活；TTL 由服务器判定）。
    pub async fn heartbeat(&self, code: &str, idx: u16) -> Result<()> {
        self.post(
            &format!("/v1/rooms/{code}/heartbeat"),
            &serde_json::json!({ "idx": idx }),
        )
        .await?;
        Ok(())
    }

    /// 离开（idx 0 = host 离开 = 解散房间）。
    pub async fn leave(&self, code: &str, idx: u16) -> Result<()> {
        self.post(
            &format!("/v1/rooms/{code}/leave"),
            &serde_json::json!({ "idx": idx }),
        )
        .await?;
        Ok(())
    }

    /// 起后台心跳任务（30s 间隔），随 JoinHandle drop 自动停止。
    /// 心跳失败（房间解散/过期）时调用 `on_expired`——典型场景是 host
    /// 机器睡眠超过 TTL 后恢复，UI 需要感知房间已死而不是继续挂着
    /// 失效的房间码。
    pub fn spawn_heartbeat(
        &self,
        code: &str,
        idx: u16,
        on_expired: impl Fn() + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let client = self.clone();
        let code = code.to_string();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await; // interval 首跳立即触发，跳过
            loop {
                tick.tick().await;
                if client.heartbeat(&code, idx).await.is_err() {
                    // 房间已解散。
                    on_expired();
                    break;
                }
            }
        })
    }
}

/// 服务器全景统计（`GET /v1/stats`）。
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct ServerStats {
    pub rooms: u64,
    pub users: u64,
    /// 按 app_id 的房间数分布（老服务器无此字段 → 空 map）。
    #[serde(default)]
    pub rooms_by_app: std::collections::BTreeMap<String, u64>,
}

/// 大厅房间条目。
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct RoomSummary {
    pub code: String,
    #[serde(default)]
    pub meta: Option<String>,
    pub players: usize,
    #[serde(default)]
    pub max_players: Option<u32>,
    /// host 最近一次心跳距今秒数（服务器侧计算；老服务器不下发 = None）。
    #[serde(default)]
    pub last_seen_secs: Option<u64>,
    /// 是否受密码保护（只暴露「有锁」，密码本身不出服务器）。
    #[serde(default)]
    pub locked: bool,
    /// 媒体能力（老服务器不下发 = 缺省，语音视为可用）。
    #[serde(default)]
    pub caps: RoomCaps,
}

/// 加入应答。
#[derive(Debug, Clone)]
pub struct JoinReply {
    pub you: u16,
    pub host_node_id: String,
    pub peers: Vec<PeerInfo>,
    /// 房间媒体能力（老服务器无此字段 = 缺省）。
    pub caps: RoomCaps,
}

impl RoomHost {
    /// 生产路径完整流程：绑定 N0 endpoint（n0 discovery + relay）→
    /// 向信令服务器注册 → 返回（房间, 房间码），并起后台心跳。
    /// `max_players` 为 0 表示不限；`on_expired` 在心跳失败（房间解散/
    /// 过期）时回调。
    // 参数全部是平铺的原始值，抽 struct 反而增加调用点样板；且签名已被
    // anyemu 等外部调用方使用，不能随意重组。
    #[allow(clippy::too_many_arguments)]
    pub async fn host_via_server(
        signal_url: &str,
        token: Option<String>,
        app_id: &str,
        version: &str,
        meta: Option<String>,
        max_players: u32,
        listed: bool,
        password: Option<String>,
        caps: RoomCaps,
        on_expired: impl Fn() + Send + 'static,
    ) -> Result<(Self, String)> {
        let endpoint = crate::host::bind_prod_endpoint().await?;
        let signal = SignalClient::new(signal_url, token)?;
        Self::host_via_server_on(
            endpoint,
            &signal,
            app_id,
            version,
            meta,
            max_players,
            listed,
            password.as_deref(),
            caps,
            on_expired,
        )
        .await
    }

    /// 用外部 endpoint 走信令流程（测试/局域网）。
    ///
    /// 发布给服务器的「node_id」实际是完整 [`EndpointAddr`] 的 JSON 序列化
    /// （node id + 直连地址 + relay URL），无 discovery 的局域网 endpoint
    /// 也能被解析；纯 node id 字符串同样合法（靠 n0 discovery 解析）。
    /// `listed` = 是否出现在大厅列表。
    // 同 [`RoomHost::host_via_server`]：平铺参数 + 外部调用方锁定签名。
    #[allow(clippy::too_many_arguments)]
    pub async fn host_via_server_on(
        endpoint: Endpoint,
        signal: &SignalClient,
        app_id: &str,
        version: &str,
        meta: Option<String>,
        max_players: u32,
        listed: bool,
        password: Option<&str>,
        caps: RoomCaps,
        on_expired: impl Fn() + Send + 'static,
    ) -> Result<(Self, String)> {
        let node_id = serde_json::to_string(&endpoint.addr())
            .map_err(|e| Error::Protocol(format!("EndpointAddr 序列化失败: {e}")))?;
        let mut host = RoomHost::host_on(endpoint, meta.clone()).await?;
        let code = signal
            .create_room(
                app_id,
                version,
                meta,
                max_players,
                &node_id,
                listed,
                password,
                caps,
            )
            .await?;
        signal.spawn_heartbeat(&code, 0, on_expired);
        // 记录信令注册：close() 时据此注销房间（防幽灵房）。
        host.signal = Some((signal.clone(), code.clone()));
        Ok((host, code))
    }
}

impl RoomGuest {
    /// 生产路径完整流程：绑定 N0 endpoint → 向信令服务器查询房间 →
    /// iroh 直连 host。`password` = 房间密码（房间带锁时必填）。
    pub async fn join_via_server(
        signal_url: &str,
        token: Option<String>,
        code: &str,
        app_id: &str,
        version: &str,
        meta: Option<String>,
        password: Option<&str>,
    ) -> Result<Self> {
        Self::join_via_server_with_role(
            signal_url, token, code, app_id, version, meta, None, password,
        )
        .await
    }

    /// 带 role 的加入：`Some(Role::Observer)` = 观战（只收帧不发输入）。
    /// role 只进 iroh HELLO，信令面不带。
    // 平铺参数（调用方锁定签名），与 host_via_server 同款豁免。
    #[allow(clippy::too_many_arguments)]
    pub async fn join_via_server_with_role(
        signal_url: &str,
        token: Option<String>,
        code: &str,
        app_id: &str,
        version: &str,
        meta: Option<String>,
        role: Option<crate::Role>,
        password: Option<&str>,
    ) -> Result<Self> {
        let endpoint = crate::guest::bind_prod_endpoint().await?;
        let signal = SignalClient::new(signal_url, token)?;
        Self::join_via_server_on_with_role(
            endpoint, &signal, code, app_id, version, meta, role, password,
        )
        .await
    }

    /// 用外部 endpoint 走信令流程（测试/局域网）。
    pub async fn join_via_server_on(
        endpoint: Endpoint,
        signal: &SignalClient,
        code: &str,
        app_id: &str,
        version: &str,
        meta: Option<String>,
        password: Option<&str>,
    ) -> Result<Self> {
        Self::join_via_server_on_with_role(
            endpoint, signal, code, app_id, version, meta, None, password,
        )
        .await
    }

    /// [`Self::join_via_server_on`] 的带 role 版本。
    // 平铺参数（调用方锁定签名），与 host_via_server 同款豁免。
    #[allow(clippy::too_many_arguments)]
    pub async fn join_via_server_on_with_role(
        endpoint: Endpoint,
        signal: &SignalClient,
        code: &str,
        app_id: &str,
        version: &str,
        meta: Option<String>,
        role: Option<crate::Role>,
        password: Option<&str>,
    ) -> Result<Self> {
        let node_id = serde_json::to_string(&endpoint.addr())
            .map_err(|e| Error::Protocol(format!("EndpointAddr 序列化失败: {e}")))?;
        let reply = signal
            .join_room(code, app_id, version, meta.clone(), &node_id, password)
            .await?;
        // 优先解析完整 EndpointAddr（JSON），退回裸 node id（discovery 解析）。
        let addr = match serde_json::from_str::<EndpointAddr>(&reply.host_node_id) {
            Ok(addr) => addr,
            Err(_) => parse_ticket(&reply.host_node_id)?,
        };
        let mut guest = Self::join_on_with_role(endpoint, addr, meta, role).await?;
        signal.spawn_heartbeat(code, reply.you, || {});
        // 记录信令注册：leave() 时据此注销成员表项。
        guest.signal = Some((signal.clone(), code.to_string()));
        // 房间媒体能力（语音/摄像头开关）随加入应答下发，应用按它决定
        // 是否启用对应媒体。
        guest.caps = reply.caps;
        Ok(guest)
    }
}
