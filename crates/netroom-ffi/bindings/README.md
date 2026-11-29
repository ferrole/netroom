# netroom 引擎绑定

`netroom-ffi` 是 C ABI 层（轮询式事件，tokio 封装在句柄内部线程里），
`bindings/` 下是各引擎的接入物。

## 构建

```bash
# 当前平台
cargo build -p netroom-ffi --release
# 产物：target/release/libnetroom_ffi.dylib / .so / netroom_ffi.dll

# Windows（macOS/Linux 上交叉）
# 装 mingw-w64 后：
cargo build -p netroom-ffi --release --target x86_64-pc-windows-gnu
```

本目录下的 `netroom.h` 由 cbindgen 生成，随 crate 包一起发布：
`cargo run -p netroom-ffi --example gen`。

## Unity

`unity/NetroomClient.cs`（drop-in MonoBehaviour）+ 平台原生库：

- `Assets/Plugins/macOS/libnetroom_ffi.dylib`
- `Assets/Plugins/Windows/x86_64/netroom_ffi.dll`
- `Assets/Plugins/Linux/x86_64/libnetroom_ffi.so`

场景挂 `NetroomClient`，配置 `server`/`appId`/`version`，`Host()` 或
`Join(code)`，事件经 C# event 在主线程分发（Update 轮询）。

## Godot 4

`crates/netroom-godot`（GDExtension，godot-rust 0.5）：

```bash
cargo build -p netroom-godot --release
```

产物 + `.gdextension` 配置放进 Godot 工程（见该 crate 的 lib.rs 头注释）。
`NetroomClient` 节点提供 `host()` / `join(code)` / `broadcast()` / `send()`
与信号 `ready` / `room_code` / `peer_joined` / `peer_left` /
`data_received` / `closed` / `error`。

## 事件模型（所有引擎一致）

| 事件 | 含义 |
|---|---|
| READY | 房间就绪（host：code=房间码；idx=自身 peer_idx） |
| PEER_JOINED / PEER_LEFT | 成员增减 |
| DATA | idx=来源，channel 透传，data ≤ 64KiB |
| CLOSED | 连接关闭 |
| ERROR | 错误信息（信令被拒、网络失败等） |

轮询式设计的原因：无回调 → 无跨 FFI 重入/GC/线程亲和问题，
引擎主线程每帧 poll 一次即可，事件在引擎侧天然主线程分发。
