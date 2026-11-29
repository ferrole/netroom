# netroom-server

**netroom-server** is the signaling server of [netroom](https://github.com/ferrole/netroom): a single self-hosted binary that keeps the room table and hands out node addresses over plain HTTP. Game data never passes through it — clients connect to each other directly over iroh/QUIC. It ships with an embedded web admin UI, bearer-token auth, per-IP rate limiting and banning, and Prometheus metrics. Run it as a binary, or embed it as a library in your own axum service.

```sh
cargo install netroom-server
netroom-server --port 38198
```

The full documentation below is in Chinese.

---

## 简介

netroom 把联机拆成两面：**信令面**负责「谁在哪个房间、怎么找到对方」，**数据面**
负责玩家之间的实际数据传输。本 crate 是信令面：

- **纯 HTTP**：建房 / 加入 / 心跳 / 离开都是普通的 JSON 请求，任何引擎内置的
  HTTP 客户端就能用。
- **零中转**：应答里给的是 host 的 iroh 地址，之后的数据在玩家之间直连
  （NAT 穿透失败时由 iroh 的 relay 兜底），服务器带宽与对局无关。
- **自托管够用**：可选的 Bearer 令牌、可分发的客户端令牌、房间密码、IP 黑名单、
  每 IP 限流、app 白名单。
- **自带管理后台**：内嵌的网页（房间 / 指标 / 黑名单 / 令牌）与 JSON API。

客户端是 [`netroom-core`](https://crates.io/crates/netroom-core)（Rust）或
[`netroom-ffi`](https://crates.io/crates/netroom-ffi)（C ABI），它们的
`host_via_server` / `join_via_server` 就是对着这台服务器工作的。

## 安装与运行

```sh
cargo install netroom-server
netroom-server --port 38198 --admin-password 换成你自己的
```

从源码运行：

```sh
cargo run -p netroom-server -- --port 38198
```

启动后：

- 信令 API 在 `http://<主机>:38198/v1/…`
- 管理后台在 `http://<主机>:38198/admin`
- 健康检查 `GET /healthz`，指标 `GET /metrics`

管理后台的网页已经内嵌在二进制里；crate 包里带着它的构建产物，所以
`cargo install` 不需要本机有 node。

## 配置

优先级：默认值 < 配置文件 < 命令行参数。配置文件默认读**启动时的工作目录**下的
`netroom-server.toml`，`--config <路径>` 可另行指定；完整示例见包里的
`config.example.toml`。

| 配置文件字段 | 命令行参数 | 默认值 | 说明 |
|---|---|---|---|
| `port` | `--port <端口>`（或唯一的位置参数） | `38198` | HTTP 监听端口 |
| `room_limit` | `--room-limit <n>` | `32` | 房间数上限，满时清掉最早创建的房间 |
| `ttl_secs` | `--ttl-secs <秒>` | `90` | 心跳 TTL：超时的成员被清除，host 超时则整个房间解散 |
| `token` | `--token <口令>` | 不鉴权 | 信令 API 的 Bearer 令牌 |
| `tokens` | — | 空 | 可分发给玩家的客户端令牌，与 `token` 任一匹配即通过鉴权 |
| `tokens_file` | `--tokens-file <路径\|none>` | `netroom-tokens.json` | 后台签发的令牌的持久化文件；`none` = 不落盘 |
| `admin_password` | `--admin-password <口令>` | 只读 | 管理后台密码；不设则后台只能看、不能改 |
| `allow_apps` | `--allow-app <id>`（可重复） | 不限 | app_id 白名单：列表外的 app 不能建房 |
| `bans_file` | `--bans-file <路径\|none>` | `netroom-bans.json` | IP 黑名单的持久化文件；`none` = 不落盘（重启清空） |
| `ban_ips` | `--ban-ip <ip>`（可重复） | 空 | 启动时预拉黑的 IP |

公网部署至少设一个 `admin_password`，并考虑开 `token`——不设令牌时任何知道
地址的人都能建房。

## HTTP API

| 方法 | 路径 | 说明 |
|---|---|---|
| POST | `/v1/rooms` | 建房，返回 `{code}`（5 位房间码） |
| POST | `/v1/rooms/{code}/join` | 加入，返回 `{you, host_node_id, peers, caps}` |
| POST | `/v1/rooms/{code}/heartbeat` | 心跳，返回最新的 `{peers}` |
| POST | `/v1/rooms/{code}/leave` | 离开；host 离开即解散房间 |
| POST | `/v1/rooms/{code}/close` | host 闭房：对局开始后拒绝新加入 |
| GET | `/v1/rooms?app_id=<id>` | 大厅：该 app 的公开房间列表 |
| GET | `/v1/rooms/{code}/caps` | 房间的媒体能力声明（语音 / 摄像头开关） |
| GET | `/v1/stats` | 全景统计 `{rooms, users, rooms_by_app}` |
| GET | `/healthz` | 健康检查，返回 `ok` |
| GET | `/metrics` | Prometheus 文本格式 |

建房与加入请求里的 `app_id` + `version` 两端必须一致，否则加入被拒（409）——
这是防止不同版本的游戏互相联机的第一道闸。Rust 侧不用手写这些请求，
`netroom_core::SignalClient` 已经封装好（含后台心跳）。

出错时：加入接口的响应体是 `{ "err": "<说明>" }`，其余接口是纯文本说明。

## 管理后台

浏览器打开 `/admin`。它调用的 JSON API 也可以直接用：

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/admin/api/overview` | 配置 + 指标 + 全部房间（含未公开的）+ 黑名单 + 令牌 |
| DELETE | `/admin/api/rooms/{code}` | 强制解散房间 |
| POST | `/admin/api/bans` | 拉黑 IP（立即生效） |
| DELETE | `/admin/api/bans/{ip}` | 解除拉黑 |
| GET / POST | `/admin/api/tokens` | 列出 / 签发客户端令牌 |
| DELETE | `/admin/api/tokens/{token}` | 吊销令牌 |

写操作要带 `Authorization: Bearer <admin_password>`；没设管理密码时写接口
一律返回 403。被拉黑的 IP 访问信令接口直接 403，但带有效凭据（令牌或管理
密码）的请求不受影响——管理员不会把自己锁在外面。

## 当库用：嵌进自己的服务

房间表和路由都在库里，`build_app` 返回一个 axum `Router`，可以单独监听，
也可以 merge 进你已有的服务：

```rust
use std::net::SocketAddr;

use netroom_server::{Config, Rooms, build_app};

#[tokio::main]
async fn main() {
    let rooms = Rooms::new(Config::default());
    rooms.spawn_sweeper(); // 每 10s 清掉心跳过期的成员与房间
    let listener = tokio::net::TcpListener::bind("0.0.0.0:38198")
        .await
        .unwrap();
    let app = build_app(rooms).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app).await.unwrap();
}
```

对应的依赖（`axum::serve` 在你这边调用，所以 axum 要直接依赖）：

```toml
[dependencies]
netroom-server = "0.1"
axum = "0.8"
tokio = { version = "1", features = ["full"] }
```

限流和访问日志中间件需要客户端地址，所以要带
`into_make_service_with_connect_info::<SocketAddr>()`。库的默认配置不落盘
（`Config::default()` 的 `tokens_file` / `bans_file` 都是 `None`）。

## 指标

`GET /metrics` 输出 Prometheus 文本格式：

| 指标 | 类型 | 含义 |
|---|---|---|
| `netroom_rooms_current` | gauge | 当前房间数 |
| `netroom_players_current` | gauge | 当前在线玩家数 |
| `netroom_rooms_created_total` | counter | 累计建房数 |
| `netroom_joins_total` | counter | 累计加入数 |
| `netroom_leaves_total` | counter | 累计离开数 |
| `netroom_rejected_total` | counter | 累计拒绝数（版本不符 / 满员 / 鉴权失败 / 限流 / 黑名单） |
| `netroom_requests_total` | counter | 累计请求数（含心跳） |

## 运维备忘

- **限流**：每个 IP 每 60 秒 120 次请求（固定窗口），超出返回 429。心跳每
  30 秒一次，正常游玩远够；带有效令牌的请求同样计数。
- **只开一个端口**：服务器只需要一个 HTTP 端口。玩家之间的连接走 iroh
  （直连，或经 iroh 的 relay 中转），不经过这台机器。
- **房间密码**：服务器只存 SHA-256 哈希，明文不出建房 / 加入请求。
- **日志**：标准输出，每个请求一行（心跳除外）。
- **数据文件**：`netroom-bans.json`、`netroom-tokens.json` 落在启动时的工作
  目录，增删时原子写盘；路径可用 `--bans-file` / `--tokens-file` 改。

## 从源码构建管理后台

仓库里 `web/` 是管理后台的 React 工程。改了它之后重新构建：

```sh
cd crates/netroom-server/web && pnpm install && pnpm run build
```

需要 node + pnpm。没构建过也能 `cargo build`：`build.rs` 会写一个占位页，
所以构建服务器本身不依赖 node。发布这个 crate 前必须先构建——crate 包里
带的是 `web/dist` 当时的内容。

## 最低 Rust 版本

`rust-version = "1.98"`。

## 许可

MIT OR Apache-2.0，任选其一：[LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE)。
