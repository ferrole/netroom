# netroom-ffi

**netroom-ffi** is the C ABI of [netroom](https://github.com/ferrole/netroom), for engines that cannot embed Rust async code directly: Unity (P/Invoke), Godot (GDExtension), and anything else that can call a C function. It is a polling API with opaque handles — no callbacks, so nothing ever re-enters the engine from the FFI boundary; the async runtime lives on a thread inside each handle. Engines call `netroom_poll` once per frame.

The full documentation below is in Chinese.

---

## 简介

`netroom-ffi` 把 [`netroom-core`](https://crates.io/crates/netroom-core) 的房间层
（建房 / 加入 / 收发数据 / 成员事件）包成 7 个 C 函数和一个定长的事件结构体：

- **轮询式**：引擎每帧调一次 `netroom_poll` 取事件。没有回调，也就没有跨 FFI
  重入、GC、线程亲和的问题，事件天然落在引擎的主线程上。
- **非阻塞**：`netroom_host` / `netroom_join` 立即返回句柄；建房、连接都是
  几秒钟的事，结果（房间码，或错误）稍后以事件送达。
- **不跨 FFI unwind**：工作线程上的 panic 被接住，转成 `Error` 事件。

```c
#include <stdio.h>
#include <unistd.h>

#include "netroom.h"

int main(void) {
    /* 建房：立即返回句柄；失败也返回句柄，错误以事件送达 */
    NetroomHandle *s = netroom_host("http://127.0.0.1:38198", NULL,
                                    "mygame", "1.0", NULL, 0);

    for (int frame = 0; frame < 600; frame++) { /* 最多等 10 秒 */
        /* poll 不阻塞：没事件就返回 0。每帧把攒下的事件取空。 */
        NetroomEvent ev;
        while (netroom_poll(s, &ev) == 1) {
            switch (ev.kind) {
            case Ready:
                printf("房间码：%s，我是 %d 号\n", ev.code, ev.idx);
                netroom_close(s); /* 离开房间并释放句柄 */
                return 0;
            case Error:
                printf("出错：%s\n", ev.msg);
                netroom_close(s);
                return 1;
            default:
                break; /* PeerJoined / PeerLeft / Data / Closed */
            }
        }
        usleep(16000); /* 命令行演示才需要等；引擎里这段本来就是每帧跑一次 */
    }
    netroom_close(s);
    return 1;
}
```

`netroom_host` 走的是生产路径（iroh 的 N0 preset：n0 discovery + relay），所以
运行时需要联网。构建库并运行这个程序的命令见下面的
[拿到头文件和库](#拿到头文件和库)。

## 事件模型

| `ev.kind` | 含义 | 携带的字段 |
|---|---|---|
| `Ready`（1） | 房间就绪 | host：`code` 是房间码；`idx` 是自己的 peer_idx（host 是 0，guest 从 1 递增） |
| `PeerJoined`（2）/ `PeerLeft`（3） | 成员加入 / 离开 | `idx` |
| `Data`（4） | 收到数据帧 | `idx` 是发送方，`channel` 原样透传，`data[0..len]` 是负载（最多 65535 字节） |
| `Closed`（5） | 与房间的连接已关闭 | — |
| `Error`（6） | 出错（信令被拒、网络失败、内部错误） | `msg` |

头文件里的枚举叫 `EvKind`；C 里直接用 `Ready` / `Data` 这些名字，C++ 里还可以写
`EvKind::Ready`。`channel`：`1` 是可靠有序（QUIC 流），`2` 是非可靠（QUIC
datagram，单包不超过 1200 字节）。guest 发给 `0` 号就是发给 host。

## 函数

| 函数 | 说明 |
|---|---|
| `netroom_host(server, token, app_id, version, meta, max_players)` | 建房，返回句柄 |
| `netroom_join(server, token, code, app_id, version, meta)` | 凭房间码加入，返回句柄 |
| `netroom_poll(handle, out)` | 取一个事件：`1` 有、`0` 没有、`-1` 句柄或指针无效 |
| `netroom_broadcast(handle, channel, data, len)` | 广播数据帧（host 负责转发给其他成员） |
| `netroom_send(handle, target, channel, data, len)` | 定向发送数据帧 |
| `netroom_idx(handle)` | 自己的 peer_idx；未就绪返回 `-1` |
| `netroom_close(handle)` | 离开房间并释放句柄（空指针安全） |

字符串参数都是 UTF-8 的 C 字符串；`token` / `meta` 可以为 `NULL`。
`max_players` 目前是占位参数，人数上限由信令服务器的建房规则决定。

## 拿到头文件和库

头文件 `netroom.h` 随 crate 包一起发布（仓库里在
`crates/netroom-ffi/bindings/`）。它由 cbindgen 从源码生成，不要手改：

```sh
cargo run -p netroom-ffi --example gen     # 改了 src/lib.rs 后重新生成 netroom.h
cargo build -p netroom-ffi --release       # 构建库
```

把上面那个 C 程序存成 `demo.c`，配合一台本机的信令服务器，在 macOS 上链接
动态库并运行（在仓库根目录执行）：

```sh
netroom-server --port 38198 &
cc -I crates/netroom-ffi/bindings demo.c -L target/release -lnetroom_ffi \
   -Wl,-rpath,$PWD/target/release -o demo && ./demo
# 房间码：XXXXX，我是 0 号
```

一次构建同时产出动态库和静态库：macOS 是 `libnetroom_ffi.dylib` 和
`libnetroom_ffi.a`，Linux 是 `libnetroom_ffi.so` 和 `libnetroom_ffi.a`，Windows
是 `netroom_ffi.dll`（导入库 `netroom_ffi.dll.lib`）和静态库 `netroom_ffi.lib`。

macOS 上动态库的 install name 是构建时的绝对路径，在构建目录里原地链接就能
跑。要把库拷进引擎工程再链接，改用静态库，或先用
`install_name_tool -id @rpath/libnetroom_ffi.dylib` 改掉它（这时链接要带
`-Wl,-rpath,<库所在的目录>`）。

## 接进引擎

**Unity**：仓库里的 `bindings/unity/NetroomClient.cs` 是现成的 MonoBehaviour
（P/Invoke + 每帧轮询，事件以 C# event 在主线程分发）。把原生库放进
`Assets/Plugins/<平台>/`，场景里挂一个 `NetroomClient`，填好 `server` /
`appId` / `version`，调用 `Host()` 或 `Join(code)`。

**Godot 4**：同一仓库的 `crates/netroom-godot` 是 GDExtension，提供
`NetroomClient` 节点（`host()` / `join(code)` / `broadcast()` / `send()` 与
`room_code` / `peer_joined` / `data_received` 等信号）：

```sh
cargo build -p netroom-godot --release
```

`.gdextension` 的写法在该 crate 的 `src/lib.rs` 头注释里。

**其他引擎**：链接上面的库、带上头文件，每帧 `netroom_poll` 一次即可。

## 最低 Rust 版本

`rust-version = "1.98"`。

## 许可

MIT OR Apache-2.0，任选其一：[LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE)。
