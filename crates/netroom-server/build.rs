//! 确保 `web/dist/` 在编译期存在，rust-embed（经 anycms-spa 的 `spa!` 宏在
//! `src/admin.rs` 展开）才有东西可内嵌。若 React UI 还没构建过（无 node /
//! 未跑 `pnpm run build`），写入占位 `index.html`，`cargo build` 零 node 依赖
//! 也能通过。真实 UI 由 `web/` 下 `pnpm install && pnpm run build` 产出；
//! rust-embed 在 debug 构建跟踪目录变化，下次 `cargo build` 自动重嵌。
use std::path::Path;

const PLACEHOLDER: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<title>netroom 管理后台</title>
</head>
<body style="font:14px/1.5 -apple-system,Segoe UI,sans-serif;padding:2rem;max-width:42rem;color:#222">
<h1>🛰️ netroom 管理后台 — UI 未构建</h1>
<p>React 前端还没构建，当前是占位页。JSON API 已可用 —— 试试
<code>GET /admin/api/overview</code>。在仓库根目录运行：</p>
<pre style="background:#f4f4f4;padding:.75rem 1rem;border-radius:6px">cd crates/netroom-server/web &amp;&amp; pnpm install &amp;&amp; pnpm run build</pre>
<p>然后重启 netroom-server。占位页保证 <code>cargo build</code> 不依赖 node。</p>
</body>
</html>"#;

fn main() {
    let dist = Path::new("web/dist");
    let index = dist.join("index.html");
    if !index.exists() {
        std::fs::create_dir_all(dist).expect("netroom-server build.rs: create web/dist");
        std::fs::write(&index, PLACEHOLDER)
            .expect("netroom-server build.rs: write placeholder index.html");
        println!(
            "cargo:warning=netroom-server: web/dist 缺失 —— 已写占位页。\
             在 crates/netroom-server/web/ 下运行 `pnpm install && pnpm run build` 得到真实 UI。"
        );
    }
    // 目录变化（真实构建覆盖占位页）时重跑构建脚本、重嵌资产。
    println!("cargo:rerun-if-changed=web/dist");
}
