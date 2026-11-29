# netroom

**netroom** is a self-hosted netplay SDK for games. Players join with a short room code (plain HTTP signaling), then connect peer-to-peer over iroh/QUIC. The Rust core provides star-topology rooms, a lockstep session with desync detection and late join, and a determinism self-test that runs in CI. A C ABI covers engines that cannot embed Rust directly (Unity, Godot). The reference host is the emulator front end anyemu.

- **Room codes, no accounts**: create a room, share a 5-character code, join.
- **No game data on the server**: the server only keeps the room table and hands out addresses; data flows player to player.
- **Lockstep first**: per-tick input aggregation as a first-class abstraction, with state-hash desync detection.
- **Bring your own simulation**: netroom is the pipe; determinism is your job, and the SDK gives you the tools to test it.

The full documentation below is in Chinese.

---

## 简介

netroom 是一套自托管的联机 SDK：「HTTP 信令面 + iroh/QUIC 数据面」。最初长在
模拟器前端 anyemu 里，2026 年 11 月拆成独立项目；anyemu 仍是它的第一个用户。

```text
┌─ netroom-server   信令面：axum 纯 HTTP（建房/加入/心跳/大厅/metrics）
│                    只做房间表 + node 地址簿，数据零中转
├─ netroom-core     数据面 + 会话层（纯 Rust crate，async API）
│   ├─ RoomHost / RoomGuest   星型房间（连接、转发、成员事件）
│   ├─ LockstepSession        host 聚合的逐 tick 输入分发
│   ├─ SyncTestSession        确定性自测（本地双实例对拍，CI 可跑）
│   └─ SignalClient           HTTP 信令客户端 + 心跳
└─ 宿主绑定
    ├─ netroom-ffi          C ABI（cbindgen），轮询式，给 Unity/Godot
    └─ netroom-godot        GDExtension 包装
```

## 仓库里的 crate

| crate | 内容 |
|---|---|
| [`netroom-core`](crates/netroom-core) | Rust 客户端 SDK：房间、锁步会话、确定性自测、信令客户端 |
| [`netroom-server`](crates/netroom-server) | 信令服务器（二进制 + 库），内嵌管理后台 |
| [`netroom-ffi`](crates/netroom-ffi) | C ABI：轮询式事件 + 句柄，给 Unity / Godot 等引擎 |
| [`netroom-godot`](crates/netroom-godot) | Godot 4 绑定（GDExtension） |
| [`netroom-bevy-example`](crates/netroom-bevy-example) | Bevy 多人小游戏示例（金币争夺战） |
| [`netroom-bevy-goldminer`](crates/netroom-bevy-goldminer) | Bevy 双人黄金矿工：真锁步，可编成 wasm |

前三个 crate 都发布在 crates.io 上；后三个要按本机的 Godot / wasm 工具链构建，
只留在仓库里。

## 怎么用

```toml
[dependencies]
netroom-core = "0.1"    # Rust 客户端 SDK
netroom-server = "0.1"  # 信令服务器：当库嵌进自己的服务时才需要
netroom-ffi = "0.1"     # C ABI：给 Unity / Godot 等引擎
```

只想起一台信令服务器的话，不需要写代码：

```sh
cargo install netroom-server
netroom-server --port 38198
```

要用未发布的修订版：clone 下来按 path 依赖用（仓库内部几个 crate 之间用的是
path + version）。

```toml
[dependencies]
netroom-core = { path = "../netroom/crates/netroom-core" }
```

各 crate 的用法见它们的 README：[netroom-core](crates/netroom-core)（建房 /
加入 / 锁步 / 确定性自测）、[netroom-server](crates/netroom-server)（配置、
HTTP API、管理后台、当库用）、[netroom-ffi](crates/netroom-ffi)（C ABI 与
引擎接入）。

## 文档

- [docs/NETROOM_ARCHITECTURE.md](docs/NETROOM_ARCHITECTURE.md)：技术架构与
  设计决策（线协议、传输路径、锁步内核、测试矩阵）。
- [docs/NETROOM_ROADMAP.md](docs/NETROOM_ROADMAP.md)：路线图与各阶段的验收记录。
- `docs/netroom/`：专项排查实录（输入管线、重连、语音、摄像头）与 wasm 支持
  设计稿。
- [crates/netroom-ffi/bindings/README.md](crates/netroom-ffi/bindings/README.md)：
  引擎绑定的构建与部署。

## 开发

```sh
cargo test                          # 三个主 crate 的测试（默认成员）
cargo clippy --all-targets
cargo run -p netroom-core --example quickstart   # 单进程跑通建房 → 加入 → 收发

cargo build -p netroom-godot           # 以下三个不在默认成员里（拖进 bevy / godot-rs）
cargo build -p netroom-bevy-example
cargo build -p netroom-bevy-goldminer
```

`just --list` 列出全部常用命令（起服务器、构建管理后台、goldminer 的 Web
构建等）。Godot 绑定按 Godot 扩展 API 构建，构建期要取对应版本的头文件，
做法见 gdext（godot-rust）的文档。

## 最低 Rust 版本

六个 crate 的 `rust-version` 统一是 **1.98**。

## 许可

MIT OR Apache-2.0，任选其一：[LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE)。
内嵌的 fusion-pixel 像素字体（`crates/netroom-bevy-goldminer/assets/fonts/`）
是 OFL 协议，许可见同目录。
