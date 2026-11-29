//! M3 验收：FFI 层端到端——两个句柄经信令服务器互通，
//! 直接以 unsafe extern "C" 调用（与引擎侧 P/Invoke 同构）。

use std::ffi::c_void;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use netroom_ffi::{EvKind, NETROOM_MAX_DATA, NetroomEvent};

use netroom_server::{Config, build_app};

fn spawn_signal_server() -> String {
    let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let rooms = netroom_server::Rooms::new(Config::default());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let app = build_app(rooms);
            tx.send(addr).unwrap();
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
    });
    format!("http://{}", rx.recv().unwrap())
}

unsafe extern "C" {
    fn netroom_host(
        server: *const std::ffi::c_char,
        token: *const std::ffi::c_char,
        app_id: *const std::ffi::c_char,
        version: *const std::ffi::c_char,
        meta: *const std::ffi::c_char,
        max_players: i32,
    ) -> *mut c_void;
    fn netroom_join(
        server: *const std::ffi::c_char,
        token: *const std::ffi::c_char,
        code: *const std::ffi::c_char,
        app_id: *const std::ffi::c_char,
        version: *const std::ffi::c_char,
        meta: *const std::ffi::c_char,
    ) -> *mut c_void;
    fn netroom_poll(handle: *mut c_void, out: *mut NetroomEvent) -> i32;
    fn netroom_broadcast(handle: *mut c_void, channel: u8, data: *const u8, len: u32);
    fn netroom_send(handle: *mut c_void, target: i32, channel: u8, data: *const u8, len: u32);
    fn netroom_idx(handle: *mut c_void) -> i32;
    fn netroom_close(handle: *mut c_void);
}

fn cstring(s: &str) -> std::ffi::CString {
    std::ffi::CString::new(s).unwrap()
}

/// 泵事件直到谓词满足或超时；返回是否满足。
fn pump_until(
    handle: *mut c_void,
    label: &str,
    timeout: Duration,
    pred: &dyn Fn(&NetroomEvent) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    let mut ev = NetroomEvent {
        kind: 0,
        idx: -1,
        code: [0; 8],
        channel: 0,
        len: 0,
        data: [0; NETROOM_MAX_DATA],
        msg: [0; 256],
    };
    while Instant::now() < deadline {
        unsafe {
            while netroom_poll(handle, &mut ev) == 1 {
                if pred(&ev) {
                    return true;
                }
                if ev.kind == EvKind::Error as i32 {
                    let msg = std::ffi::CStr::from_ptr(ev.msg.as_ptr()).to_string_lossy();
                    panic!("[{label}] 收到错误事件: {msg}");
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = label;
    false
}

#[test]
fn two_handles_via_signaling() {
    let server = spawn_signal_server();

    let host = unsafe {
        netroom_host(
            cstring(&server).as_ptr(),
            std::ptr::null(),
            cstring("ffi-demo").as_ptr(),
            cstring("1.0").as_ptr(),
            std::ptr::null(),
            0,
        )
    };
    assert!(!host.is_null());

    // 等双方 READY，拿到房间码（host 事件里）。
    let mut code = String::new();
    {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut ev = NetroomEvent {
            kind: 0,
            idx: -1,
            code: [0; 8],
            channel: 0,
            len: 0,
            data: [0; NETROOM_MAX_DATA],
            msg: [0; 256],
        };
        while Instant::now() < deadline {
            unsafe {
                if netroom_poll(host, &mut ev) == 1 {
                    if ev.kind == EvKind::Error as i32 {
                        let msg = std::ffi::CStr::from_ptr(ev.msg.as_ptr()).to_string_lossy();
                        panic!("host 错误: {msg}");
                    }
                    if ev.kind == EvKind::Ready as i32 {
                        let bytes: Vec<u8> = ev
                            .code
                            .iter()
                            .map(|c| *c as u8)
                            .take_while(|b| *b != 0)
                            .collect();
                        code = String::from_utf8(bytes).unwrap();
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(!code.is_empty(), "host 未拿到房间码");

    // guest 加入。
    let guest = unsafe {
        netroom_join(
            cstring(&server).as_ptr(),
            std::ptr::null(),
            cstring(&code).as_ptr(),
            cstring("ffi-demo").as_ptr(),
            cstring("1.0").as_ptr(),
            std::ptr::null(),
        )
    };
    assert!(!guest.is_null());

    // 双方 idx。
    assert!(
        pump_until(host, "host", Duration::from_secs(30), &|e| e.kind
            == EvKind::PeerJoined as i32
            && e.idx == 1),
        "host 未看到 guest 加入"
    );
    assert!(
        pump_until(guest, "guest", Duration::from_secs(30), &|e| e.kind
            == EvKind::Ready as i32),
        "guest 未就绪"
    );
    assert_eq!(unsafe { netroom_idx(guest) }, 1);

    // guest 广播 → host 收到 DATA。
    unsafe {
        netroom_broadcast(guest, 1, [7u8, 8, 9].as_ptr(), 3);
    }
    assert!(
        pump_until(host, "host", Duration::from_secs(30), &|e| {
            e.kind == EvKind::Data as i32 && e.idx == 1 && e.len == 3 && e.data[0] == 7
        }),
        "host 未收到 guest 广播"
    );

    // host 定向发给 guest → guest 收到 DATA。
    unsafe {
        netroom_send(host, 1, 1, [42u8].as_ptr(), 1);
    }
    assert!(
        pump_until(guest, "guest", Duration::from_secs(30), &|e| {
            e.kind == EvKind::Data as i32 && e.idx == 0 && e.len == 1 && e.data[0] == 42
        }),
        "guest 未收到 host 定向帧"
    );

    unsafe {
        netroom_close(guest);
        netroom_close(host);
    }
}
