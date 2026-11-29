//! netroom 信令服务器入口：配置文件 + CLI 参数，启动 HTTP 服务。
//!
//! 配置优先级：默认值 < 配置文件 < CLI 参数。配置文件默认找当前目录的
//! `netroom-server.toml`，`--config <path>` 可指定；见 config.example.toml。

use std::net::SocketAddr;

use netroom_server::{Config, DEFAULT_PORT, build_app};
use serde::Deserialize;

/// 配置文件格式（所有字段可选；与 CLI 一一对应）。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileConfig {
    port: Option<u16>,
    room_limit: Option<usize>,
    ttl_secs: Option<u64>,
    /// 信令鉴权 Bearer token；空串 = 不鉴权。
    token: Option<String>,
    /// 可分发的客户端令牌预置（与 token 任一匹配即可过鉴权）。
    tokens: Vec<String>,
    /// 客户端令牌持久化文件；空串 = 关闭持久化。
    tokens_file: Option<String>,
    /// 管理后台密码（Bearer）；不设 = admin 只读。
    admin_password: Option<String>,
    /// app_id 白名单；空 = 不限。
    allow_apps: Vec<String>,
    /// 黑名单持久化文件；空串 = 关闭持久化。
    bans_file: Option<String>,
    /// 启动时预拉黑的 IP。
    ban_ips: Vec<std::net::IpAddr>,
}

fn load_file_config(path: &std::path::Path) -> FileConfig {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return FileConfig::default(),
        Err(e) => {
            eprintln!(
                "读取配置文件 {} 失败：{e}（忽略，仅用默认值 + CLI）",
                path.display()
            );
            return FileConfig::default();
        }
    };
    match toml::from_str(&text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "配置文件 {} 解析失败：{e}（忽略，仅用默认值 + CLI）",
                path.display()
            );
            FileConfig::default()
        }
    }
}

#[tokio::main]
async fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();

    // 预扫描 --config（其余 CLI 参数在后面覆盖配置文件）。
    let config_path = raw
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| raw.get(i + 1))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "netroom-server.toml".into());
    let file = load_file_config(&config_path);

    // 黑名单/令牌持久化默认开（当前目录），配置文件/CLI 可改可关。
    let mut cfg = Config {
        bans_file: Some("netroom-bans.json".into()),
        tokens_file: Some("netroom-tokens.json".into()),
        ..Config::default()
    };
    if let Some(p) = file.port {
        cfg.port = p;
    }
    if let Some(v) = file.room_limit {
        cfg.room_limit = v;
    }
    if let Some(v) = file.ttl_secs {
        cfg.ttl = std::time::Duration::from_secs(v);
    }
    if let Some(v) = file.token {
        cfg.token = (!v.is_empty()).then_some(v);
    }
    if !file.tokens.is_empty() {
        cfg.tokens = file.tokens;
    }
    if let Some(v) = file.tokens_file {
        cfg.tokens_file = (!v.is_empty()).then_some(v.into());
    }
    if let Some(v) = file.admin_password {
        cfg.admin_password = (!v.is_empty()).then_some(v);
    }
    if !file.allow_apps.is_empty() {
        cfg.allow_apps = file.allow_apps;
    }
    if let Some(v) = file.bans_file {
        cfg.bans_file = (!v.is_empty()).then_some(v.into());
    }
    let mut ban_seeds = file.ban_ips;

    let mut args = raw.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--token" => {
                cfg.token = args.next().filter(|s| !s.is_empty());
            }
            "--tokens-file" => match args.next().as_deref() {
                Some("none") => cfg.tokens_file = None,
                Some(path) => cfg.tokens_file = Some(path.into()),
                None => {}
            },
            "--admin-password" => {
                cfg.admin_password = args.next().filter(|s| !s.is_empty());
            }
            "--allow-app" => {
                if let Some(app) = args.next() {
                    cfg.allow_apps.push(app);
                }
            }
            "--room-limit" => {
                cfg.room_limit = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(cfg.room_limit);
            }
            "--ttl-secs" => {
                cfg.ttl = std::time::Duration::from_secs(
                    args.next().and_then(|v| v.parse().ok()).unwrap_or(90),
                );
            }
            "--port" => {
                cfg.port = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(DEFAULT_PORT);
            }
            "--ban-ip" => {
                if let Some(ip) = args.next().and_then(|v| v.parse().ok()) {
                    ban_seeds.push(ip);
                }
            }
            "--bans-file" => match args.next().as_deref() {
                // `none` = 关闭持久化（内存态，重启清空）。
                Some("none") => cfg.bans_file = None,
                Some(path) => cfg.bans_file = Some(path.into()),
                None => {}
            },
            other => {
                // 兼容旧用法：位置参数是端口。
                if let Ok(port) = other.parse::<u16>() {
                    cfg.port = port;
                }
            }
        }
    }

    let rooms = netroom_server::Rooms::new(cfg.clone());
    for ip in ban_seeds {
        rooms.ban_ip(ip);
    }
    rooms.spawn_sweeper();

    let addr = SocketAddr::from(([0, 0, 0, 0], cfg.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("无法监听端口（可能被占用）");
    println!(
        "netroom 信令服务器已启动，监听 {addr}（房间上限 {}，TTL {}s{}{}{}，配置 {}）",
        cfg.room_limit,
        cfg.ttl.as_secs(),
        if cfg.token.is_some() || !cfg.tokens.is_empty() {
            "，Bearer 鉴权"
        } else {
            "，无鉴权"
        },
        match &cfg.admin_password {
            Some(_) => "，管理密码已设置",
            None => "，admin 只读（未设管理密码）",
        },
        if cfg.allow_apps.is_empty() {
            String::new()
        } else {
            format!("，app 白名单 {} 个", cfg.allow_apps.len())
        },
        config_path.display(),
    );
    println!("客户端数据面为 iroh P2P 直连，本服务器不转发任何游戏数据");
    println!("管理后台: http://localhost:{}/admin", cfg.port);
    if cfg.admin_password.is_none() {
        println!(
            "提示：未设置管理密码，admin 为只读。配置文件 admin_password 字段或 --admin-password 启用写操作。"
        );
    }

    // 优雅停机：Ctrl-C / SIGTERM 后停止接新请求，打完存量再退出。
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
        println!("收到退出信号，正在排空请求…");
    };
    let app = build_app(rooms);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    .expect("服务器退出");
    println!("已退出");
}
