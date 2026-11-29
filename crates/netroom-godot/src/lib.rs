//! netroom Godot 4 绑定（GDExtension）。
//!
//! 提供 `NetroomClient` 节点：建房/加入、每物理帧轮询原生事件并转为 Godot 信号。
//!
//! 构建：`cargo build -p netroom-godot --release`
//! 部署：把产物（libnetroom_godot.dylib/.so/.dll）与下面的 `.gdextension`
//! 文件放进 Godot 工程的 `res://netroom/` 目录：
//!
//! ```ini
//! [configuration]
//! entry_symbol = "gdext_rust_init"
//! compatibility_minimum = "4.2"
//!
//! [libraries]
//! macos.debug = "res://netroom/libnetroom_godot.dylib"
//! macos.release = "res://netroom/libnetroom_godot.dylib"
//! windows.debug = "res://netroom/netroom_godot.dll"
//! windows.release = "res://netroom/netroom_godot.dll"
//! linux.debug = "res://netroom/libnetroom_godot.so"
//! linux.release = "res://netroom/libnetroom_godot.so"
//! ```

use godot::classes::{INode, Node};
use godot::prelude::*;

use netroom_ffi::{FfiEvent, NetroomHandle};

/// netroom 联机客户端节点。
///
/// 信号（编辑器里连接，或 `connect()`）：
/// - `ready(idx: int)`：自身 peer_idx
/// - `room_code(code: GString)`：host 侧房间码
/// - `peer_joined(idx: int)` / `peer_left(idx: int)`
/// - `data_received(from: int, channel: int, data: PackedByteArray)`
/// - `closed` / `error(msg: GString)`
#[derive(GodotClass)]
#[class(base = Node)]
struct NetroomClient {
    server: GString,
    app_id: GString,
    version: GString,
    token: GString,
    handle: Option<Box<NetroomHandle>>,
    base: Base<Node>,
}

#[godot_api]
impl INode for NetroomClient {
    fn init(base: Base<Node>) -> Self {
        Self {
            server: "http://127.0.0.1:38198".into(),
            app_id: "mygame".into(),
            version: "1.0".into(),
            token: GString::new(),
            handle: None,
            base,
        }
    }

    /// 每物理帧轮询原生事件并发出 Godot 信号。
    fn physics_process(&mut self, _delta: f64) {
        // 先收走事件再发信号，避免同时借用 self。
        let events: Vec<FfiEvent> = match &mut self.handle {
            Some(h) => std::iter::from_fn(|| h.poll()).collect(),
            None => return,
        };
        for ev in events {
            match ev {
                FfiEvent::Ready { idx, code } => {
                    self.signals().ready().emit(idx as i64);
                    if !code.is_empty() {
                        self.signals()
                            .room_code()
                            .emit(&GString::from(code.as_str()));
                    }
                }
                FfiEvent::PeerJoined(idx) => self.signals().peer_joined().emit(idx as i64),
                FfiEvent::PeerLeft(idx) => self.signals().peer_left().emit(idx as i64),
                FfiEvent::Data {
                    from,
                    channel,
                    payload,
                } => {
                    let bytes = PackedByteArray::from(payload.as_slice());
                    self.signals()
                        .data_received()
                        .emit(from as i64, channel as i64, &bytes);
                }
                FfiEvent::Closed => self.signals().closed().emit(),
                FfiEvent::Error(msg) => self.signals().error().emit(&GString::from(msg.as_str())),
            }
        }
    }
}

#[godot_api]
impl NetroomClient {
    #[signal]
    fn ready(idx: i64);
    #[signal]
    fn room_code(code: GString);
    #[signal]
    fn peer_joined(idx: i64);
    #[signal]
    fn peer_left(idx: i64);
    #[signal]
    fn data_received(from: i64, channel: i64, data: PackedByteArray);
    #[signal]
    fn closed();
    #[signal]
    fn error(msg: GString);

    /// 建房（非阻塞）。
    #[func]
    fn host(&mut self) {
        if self.handle.is_some() {
            godot_warn!("[netroom] 已在房间中");
            return;
        }
        self.handle = Some(NetroomHandle::start_host(
            &self.server.to_string(),
            opt_str(&self.token).as_deref(),
            &self.app_id.to_string(),
            &self.version.to_string(),
            None,
        ));
    }

    /// 加入房间（非阻塞）。
    #[func]
    fn join(&mut self, code: GString) {
        if self.handle.is_some() {
            godot_warn!("[netroom] 已在房间中");
            return;
        }
        self.handle = Some(NetroomHandle::start_join(
            &self.server.to_string(),
            opt_str(&self.token).as_deref(),
            &code.to_string(),
            &self.app_id.to_string(),
            &self.version.to_string(),
            None,
        ));
    }

    /// 广播 DATA。
    #[func]
    fn broadcast(&mut self, channel: i64, data: PackedByteArray) {
        if let Some(handle) = &self.handle {
            handle.broadcast(channel as u8, data.to_vec());
        }
    }

    /// 定向发送 DATA。
    #[func]
    fn send(&mut self, target: i64, channel: i64, data: PackedByteArray) {
        if let Some(handle) = &self.handle {
            handle.send(target as u16, channel as u8, data.to_vec());
        }
    }

    /// 自身 peer_idx（未就绪返回 -1）。
    #[func]
    fn my_idx(&mut self) -> i64 {
        self.handle
            .as_ref()
            .and_then(|h| h.my_idx())
            .map(i64::from)
            .unwrap_or(-1)
    }

    /// 离开并释放。
    #[func]
    fn close(&mut self) {
        self.handle = None; // Drop → Quit + join
    }
}

fn opt_str(s: &GString) -> Option<String> {
    let v = s.to_string();
    (!v.is_empty()).then_some(v)
}
