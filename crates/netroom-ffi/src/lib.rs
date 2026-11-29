//! netroom C ABI：给 Unity（P/Invoke）、Godot（GDExtension）等引擎的绑定层。
//!
//! 设计（见仓库的 docs/NETROOM_ROADMAP.md M3）：
//! - **轮询式**：引擎每帧调 [`netroom_poll`] 取事件，无回调、无跨 FFI async，
//!   无 GC/线程亲和问题
//! - tokio runtime 封装在句柄内部的专用线程里，引擎线程只做 mpsc 收发
//! - 非阻塞：`netroom_host` / `netroom_join` 立即返回句柄，
//!   房间码/连接结果经 [`EvKind::Ready`] / [`EvKind::Error`] 事件送达
//!
//! C 头文件由 cbindgen 生成（`cargo run -p netroom-ffi --example gen`），
//! 提交在本 crate 的 `bindings/netroom.h`，随 crate 包一起发布。C 侧的
//! 调用节奏：
//!
//! ```c
//! #include "netroom.h"
//!
//! /* 开局一次：建房（或 netroom_join）。立即返回句柄，结果稍后经事件送达；
//!    失败也是句柄 + Error 事件。 */
//! NetroomHandle *s = netroom_host("http://127.0.0.1:38198", NULL,
//!                                 "mygame", "1.0", NULL, 0);
//! ```
//!
//! ```c
//! /* 每帧一次。poll 不阻塞——没事件就返回 0，所以用 while 把攒下的取空。 */
//! NetroomEvent ev;
//! while (netroom_poll(s, &ev) == 1) {
//!     switch (ev.kind) {
//!     case Ready: break;   /* 房间就绪：ev.code 是房间码，ev.idx 是自己的 peer_idx */
//!     case Data:  break;   /* ev.idx 是发送方，ev.data[0..ev.len] 是负载 */
//!     case Error: break;   /* ev.msg 是错误信息 */
//!     default:    break;
//!     }
//! }
//! netroom_broadcast(s, 1, bytes, len); /* channel 1 = 可靠有序 */
//! ```
//!
//! ```c
//! netroom_close(s); /* 结束时一次：离开房间并释放句柄 */
//! ```

use std::{
    collections::VecDeque,
    ffi::{CStr, c_char},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI32, Ordering},
    },
    thread::JoinHandle,
};

use tokio::sync::mpsc;

use netroom_core::{GuestEvent, HostEvent, RoomGuest, RoomHost};

/// data 事件单帧上限（与 DATA 帧的 u16 长度上限一致）。
pub const NETROOM_MAX_DATA: usize = 65535;
pub const NETROOM_CODE_LEN: usize = 8;
pub const NETROOM_MSG_LEN: usize = 256;

/// 事件类型（[`NetroomEvent::kind`]）。
#[repr(i32)]
pub enum EvKind {
    Ready = 1,      // 房间就绪：code 填房间码，idx = 自身 peer_idx
    PeerJoined = 2, // idx = 新成员
    PeerLeft = 3,   // idx = 离开成员
    Data = 4,       // idx = 来源，channel/len/data 填充
    Closed = 5,     // 房间连接关闭
    Error = 6,      // msg 填错误信息，idx = -1
}

/// 与 C 侧布局对应的定长事件（FFI 安全：不含堆指针）。
#[repr(C)]
pub struct NetroomEvent {
    pub kind: i32,
    pub idx: i32,
    pub code: [c_char; NETROOM_CODE_LEN],
    pub channel: u8,
    pub len: u32,
    pub data: [u8; NETROOM_MAX_DATA],
    pub msg: [c_char; NETROOM_MSG_LEN],
}

impl NetroomEvent {
    fn empty() -> Self {
        Self {
            kind: 0,
            idx: -1,
            code: [0; NETROOM_CODE_LEN],
            channel: 0,
            len: 0,
            data: [0; NETROOM_MAX_DATA],
            msg: [0; NETROOM_MSG_LEN],
        }
    }
}

/// 内部事件（引擎侧可见前先排队）。
#[derive(Debug)]
pub enum FfiEvent {
    Ready {
        idx: u16,
        code: String,
    },
    PeerJoined(u16),
    PeerLeft(u16),
    Data {
        from: u16,
        channel: u8,
        payload: Vec<u8>,
    },
    Closed,
    Error(String),
}

#[derive(Debug)]
enum Cmd {
    Send {
        target: u16,
        channel: u8,
        payload: Vec<u8>,
    },
    Broadcast(u8, Vec<u8>),
    Quit,
}

struct Shared {
    queue: Mutex<VecDeque<FfiEvent>>,
    /// 自身 peer_idx（Ready 前为 -1）。
    my_idx: AtomicI32,
}

impl Shared {
    fn push(&self, ev: FfiEvent) {
        // 队列只是 FIFO 缓冲，panic 中毒不破坏任何不变量——恢复内层
        // 数据继续投递（这里 panic 不能跨 FFI unwind）。
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(ev);
    }
}

/// 引擎持有的会话句柄。指针经 FFI 传递；释放走 [`netroom_close`]。
pub struct NetroomHandle {
    cmd_tx: mpsc::Sender<Cmd>,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

enum StartMode {
    Host,
    Join { code: String },
}

/// 一次会话的建房参数（host/join 共用；FFI 入口解包后打包传入）。
struct SessionParams {
    server: String,
    token: Option<String>,
    app_id: String,
    version: String,
    meta: Option<String>,
    mode: StartMode,
}

fn spawn_session(params: SessionParams) -> Box<NetroomHandle> {
    let SessionParams {
        server,
        token,
        app_id,
        version,
        meta,
        mode,
    } = params;
    let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>(256);
    let shared = Arc::new(Shared {
        queue: Mutex::new(VecDeque::new()),
        my_idx: AtomicI32::new(-1),
    });
    let worker_shared = Arc::clone(&shared);
    let worker = std::thread::Builder::new()
        .name("netroom-ffi".into())
        .spawn(move || {
            // 工作线程 panic 不跨 FFI，但会静默杀掉会话——兜一层
            // catch_unwind，把死因作为 Error 事件送达宿主。
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_worker(
                    Arc::clone(&worker_shared),
                    server,
                    token,
                    app_id,
                    version,
                    meta,
                    cmd_rx,
                    mode,
                );
            }));
            if run.is_err() {
                worker_shared.push(FfiEvent::Error("netroom-ffi 工作线程 panic".into()));
            }
        });
    match worker {
        Ok(worker) => Box::new(NetroomHandle {
            cmd_tx,
            shared,
            worker: Some(worker),
        }),
        Err(e) => {
            // 线程创建失败不能 panic（宿主是 C/C++/Unity/Godot 进程）：
            // 回一个立即出错的句柄，错误经事件泵送达。
            shared.push(FfiEvent::Error(format!("spawn worker: {e}")));
            Box::new(NetroomHandle {
                cmd_tx,
                shared,
                worker: None,
            })
        }
    }
}

/// 工作线程主体：起 tokio runtime、建房/加入、进入事件泵。
#[allow(clippy::too_many_arguments)]
fn run_worker(
    shared: Arc<Shared>,
    server: String,
    token: Option<String>,
    app_id: String,
    version: String,
    meta: Option<String>,
    mut cmd_rx: mpsc::Receiver<Cmd>,
    mode: StartMode,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            shared.push(FfiEvent::Error(format!("tokio: {e}")));
            return;
        }
    };
    rt.block_on(async move {
        // 建房/加入（可能耗时数秒：iroh 上线 + 直连）。
        let started: Result<(RoomSide, u16, String), netroom_core::Error> = async {
            match mode {
                StartMode::Host => {
                    let (host, code) = RoomHost::host_via_server(
                        &server,
                        token,
                        &app_id,
                        &version,
                        meta,
                        0,
                        false,
                        None,
                        netroom_core::RoomCaps::default(),
                        || {},
                    )
                    .await?;
                    Ok((RoomSide::Host(host), 0, code))
                }
                StartMode::Join { code: room_code } => {
                    let guest = RoomGuest::join_via_server(
                        &server, token, &room_code, &app_id, &version, meta, None,
                    )
                    .await?;
                    let idx = guest.idx();
                    Ok((RoomSide::Guest(guest), idx, String::new()))
                }
            }
        }
        .await;
        let (room, me, code) = match started {
            Ok(v) => v,
            Err(e) => {
                shared.push(FfiEvent::Error(e.to_string()));
                return;
            }
        };
        shared.my_idx.store(me as i32, Ordering::Relaxed);
        shared.push(FfiEvent::Ready { idx: me, code });

        pump(room, &mut cmd_rx, &shared).await;
    });
}

/// 事件泵：命令与房间事件双路 select，直到退出。
async fn pump(room: RoomSide, cmd_rx: &mut mpsc::Receiver<Cmd>, shared: &Shared) {
    match room {
        RoomSide::Host(mut room) => loop {
            tokio::select! {
                cmd = cmd_rx.recv() => match cmd {
                    Some(Cmd::Send { target, channel, payload }) => {
                        if room.send(target, channel, payload).await.is_err() {
                            shared.push(FfiEvent::Closed);
                            break;
                        }
                    }
                    Some(Cmd::Broadcast(channel, payload)) => {
                        if room.broadcast(channel, payload).await.is_err() {
                            shared.push(FfiEvent::Closed);
                            break;
                        }
                    }
                    Some(Cmd::Quit) | None => {
                        room.close().await;
                        break;
                    }
                },
                ev = room.recv() => match ev {
                    Some(HostEvent::GuestJoined { idx, .. }) => {
                        shared.push(FfiEvent::PeerJoined(idx));
                    }
                    Some(HostEvent::Data { from, channel, payload }) => {
                        shared.push(FfiEvent::Data { from, channel, payload });
                    }
                    Some(HostEvent::GuestLeft { idx }) => {
                        shared.push(FfiEvent::PeerLeft(idx));
                    }
                    None => {
                        shared.push(FfiEvent::Closed);
                        break;
                    }
                },
            }
        },
        RoomSide::Guest(mut room) => loop {
            tokio::select! {
                cmd = cmd_rx.recv() => match cmd {
                    Some(Cmd::Send { target, channel, payload }) => {
                        if room.send(target, channel, payload).await.is_err() {
                            shared.push(FfiEvent::Closed);
                            break;
                        }
                    }
                    Some(Cmd::Broadcast(channel, payload)) => {
                        if room.broadcast(channel, payload).await.is_err() {
                            shared.push(FfiEvent::Closed);
                            break;
                        }
                    }
                    Some(Cmd::Quit) | None => {
                        room.leave().await;
                        break;
                    }
                },
                ev = room.recv() => match ev {
                    Some(GuestEvent::PeerJoined(info)) => {
                        shared.push(FfiEvent::PeerJoined(info.idx));
                    }
                    Some(GuestEvent::Data { from, channel, payload }) => {
                        shared.push(FfiEvent::Data { from, channel, payload });
                    }
                    Some(GuestEvent::PeerLeft { idx, .. }) => {
                        shared.push(FfiEvent::PeerLeft(idx));
                    }
                    Some(GuestEvent::Closed) | None => {
                        shared.push(FfiEvent::Closed);
                        break;
                    }
                },
            }
        },
    }
}

enum RoomSide {
    Host(RoomHost),
    Guest(RoomGuest),
}

// ---------- 安全 Rust API（测试与上层绑定共用） ----------

impl NetroomHandle {
    pub fn start_host(
        server: &str,
        token: Option<&str>,
        app_id: &str,
        version: &str,
        meta: Option<&str>,
    ) -> Box<NetroomHandle> {
        spawn_session(SessionParams {
            server: server.to_string(),
            token: token.map(str::to_string),
            app_id: app_id.to_string(),
            version: version.to_string(),
            meta: meta.map(str::to_string),
            mode: StartMode::Host,
        })
    }

    pub fn start_join(
        server: &str,
        token: Option<&str>,
        code: &str,
        app_id: &str,
        version: &str,
        meta: Option<&str>,
    ) -> Box<NetroomHandle> {
        spawn_session(SessionParams {
            server: server.to_string(),
            token: token.map(str::to_string),
            app_id: app_id.to_string(),
            version: version.to_string(),
            meta: meta.map(str::to_string),
            mode: StartMode::Join {
                code: code.to_string(),
            },
        })
    }

    /// 取一个事件；None = 暂无。
    pub fn poll(&self) -> Option<FfiEvent> {
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    /// 自身 peer_idx（Ready 事件之前为 None）。
    pub fn my_idx(&self) -> Option<u16> {
        let v = self.shared.my_idx.load(Ordering::Relaxed);
        (v >= 0).then_some(v as u16)
    }

    pub fn broadcast(&self, channel: u8, payload: Vec<u8>) {
        let _ = self.cmd_tx.try_send(Cmd::Broadcast(channel, payload));
    }

    pub fn send(&self, target: u16, channel: u8, payload: Vec<u8>) {
        let _ = self.cmd_tx.try_send(Cmd::Send {
            target,
            channel,
            payload,
        });
    }

    /// 关闭房间并等待工作线程退出（Drop 兜底 join）。
    pub fn close(self) {
        let _ = &self.cmd_tx.try_send(Cmd::Quit);
        // cmd_tx 与 worker 的清理由 Drop 完成。
    }
}

impl Drop for NetroomHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.try_send(Cmd::Quit);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

// ---------- C ABI ----------

fn push_event_into(out: &mut NetroomEvent, ev: FfiEvent) {
    *out = NetroomEvent::empty();
    match ev {
        FfiEvent::Ready { idx, code } => {
            out.kind = EvKind::Ready as i32;
            out.idx = idx as i32;
            for (i, b) in code.bytes().take(NETROOM_CODE_LEN - 1).enumerate() {
                out.code[i] = b as c_char;
            }
        }
        FfiEvent::PeerJoined(idx) => {
            out.kind = EvKind::PeerJoined as i32;
            out.idx = idx as i32;
        }
        FfiEvent::PeerLeft(idx) => {
            out.kind = EvKind::PeerLeft as i32;
            out.idx = idx as i32;
        }
        FfiEvent::Data {
            from,
            channel,
            payload,
        } => {
            out.kind = EvKind::Data as i32;
            out.idx = from as i32;
            out.channel = channel;
            let n = payload.len().min(NETROOM_MAX_DATA);
            out.len = n as u32;
            out.data[..n].copy_from_slice(&payload[..n]);
        }
        FfiEvent::Closed => out.kind = EvKind::Closed as i32,
        FfiEvent::Error(msg) => {
            out.kind = EvKind::Error as i32;
            for (i, b) in msg.bytes().take(NETROOM_MSG_LEN - 1).enumerate() {
                out.msg[i] = b as c_char;
            }
        }
    }
}

/// 建房（非阻塞）。返回句柄；失败也返回句柄，错误经 [`EvKind::Error`] 事件送达。
///
/// # Safety
/// `server`/`app_id`/`version` 必须为合法 C 字符串或 NULL（token/meta 可 NULL）。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn netroom_host(
    server: *const c_char,
    token: *const c_char,
    app_id: *const c_char,
    version: *const c_char,
    meta: *const c_char,
    max_players: i32,
) -> *mut NetroomHandle {
    let Some(server) = cstr(server) else {
        return std::ptr::null_mut();
    };
    let _ = max_players; // v1：人数上限由服务器建房参数控制，暂留占位
    Box::into_raw(spawn_session(SessionParams {
        server,
        token: costr(token),
        app_id: cstr_or(app_id, "app"),
        version: cstr_or(version, "1"),
        meta: costr(meta),
        mode: StartMode::Host,
    }))
}

/// 加入房间（非阻塞）。
///
/// # Safety
/// 同 [`netroom_host`]；`code` 不可为 NULL。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn netroom_join(
    server: *const c_char,
    token: *const c_char,
    code: *const c_char,
    app_id: *const c_char,
    version: *const c_char,
    meta: *const c_char,
) -> *mut NetroomHandle {
    let Some((server, code)) = cstr(server).zip(cstr(code)) else {
        return std::ptr::null_mut();
    };
    Box::into_raw(spawn_session(SessionParams {
        server,
        token: costr(token),
        app_id: cstr_or(app_id, "app"),
        version: cstr_or(version, "1"),
        meta: costr(meta),
        mode: StartMode::Join { code },
    }))
}

/// 轮询一个事件。返回 1 = 有事件，0 = 无，-1 = 句柄/输出指针无效。
///
/// # Safety
/// `handle` 须为 FFI 返回的句柄；`out` 指向调用方分配的 [`NetroomEvent`]。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn netroom_poll(handle: *mut NetroomHandle, out: *mut NetroomEvent) -> i32 {
    let Some(handle) = (unsafe { handle.as_mut() }) else {
        return -1;
    };
    let Some(out) = (unsafe { out.as_mut() }) else {
        return -1;
    };
    match handle.poll() {
        Some(ev) => {
            push_event_into(out, ev);
            1
        }
        None => 0,
    }
}

/// 广播 DATA（host 中继展开给其他成员）。
///
/// # Safety
/// `data` 须指向至少 `len` 字节可读内存。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn netroom_broadcast(
    handle: *mut NetroomHandle,
    channel: u8,
    data: *const u8,
    len: u32,
) {
    let Some(handle) = (unsafe { handle.as_ref() }) else {
        return;
    };
    if let Some(bytes) = unsafe { slice_of(data, len) } {
        handle.broadcast(channel, bytes);
    }
}

/// 定向发送 DATA。
///
/// # Safety
/// 同 [`netroom_broadcast`]。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn netroom_send(
    handle: *mut NetroomHandle,
    target: i32,
    channel: u8,
    data: *const u8,
    len: u32,
) {
    let Some(handle) = (unsafe { handle.as_ref() }) else {
        return;
    };
    if target < 0 {
        return;
    }
    if let Some(bytes) = unsafe { slice_of(data, len) } {
        handle.send(target as u16, channel, bytes);
    }
}

/// 自身 peer_idx；未知或句柄无效返回 -1。
///
/// # Safety
/// `handle` 须为 FFI 返回的句柄（可为空，空则返回 -1），且在本次调用期间
/// 不得被其他线程释放或转移。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn netroom_idx(handle: *mut NetroomHandle) -> i32 {
    match unsafe { handle.as_ref() } {
        Some(h) => h.my_idx().map(i32::from).unwrap_or(-1),
        None => -1,
    }
}

/// 关闭房间（leave/close）并释放句柄。
///
/// # Safety
/// `handle` 须为 FFI 返回的句柄，且不得重复释放。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn netroom_close(handle: *mut NetroomHandle) {
    if !handle.is_null() {
        drop(unsafe { Box::from_raw(handle) });
    }
}

// ---------- 内部工具 ----------

fn cstr(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    unsafe { Some(CStr::from_ptr(p).to_string_lossy().into_owned()) }
}

fn costr(p: *const c_char) -> Option<String> {
    cstr(p)
}

fn cstr_or(p: *const c_char, fallback: &str) -> String {
    cstr(p).unwrap_or_else(|| fallback.to_string())
}

/// # Safety
/// `data` 须指向至少 `len` 字节可读内存。
unsafe fn slice_of(data: *const u8, len: u32) -> Option<Vec<u8>> {
    if data.is_null() || len == 0 {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(data, len as usize) }.to_vec())
}
