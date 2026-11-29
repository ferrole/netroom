# netroom 常用命令入口 —— `just` 列出全部 recipe
# 开发调试一律 debug 构建（要出发布产物时另见 web-release）

set shell := ["bash", "-cu"]
set positional-arguments

root := justfile_directory()

# 默认：列出所有命令
default:
    @just --list

# ── 运行 ────────────────────────────────────────────────

# 起信令服务器（debug 构建，可透传参数）：just server 38198 --admin-password secret
server *args:
    cargo build -p netroom-server
    {{root}}/target/debug/netroom-server "$@"

# 构建管理后台 SPA（需 node + pnpm），产出 crates/netroom-server/web/dist；发布 netroom-server 前必跑
admin-ui:
    cd {{root}}/crates/netroom-server/web && pnpm install && pnpm run build

# 局域网/本机联机路径探针（生产同款 N0 endpoint + 进程内信令服务器）
probe:
    cargo run -p netroom-core --example localhost-path-probe

# 重新生成 C 头文件 crates/netroom-ffi/bindings/netroom.h
bindings:
    cargo run -p netroom-ffi --example gen

# ── 示例游戏 ──────────────────────────────────────────────

# goldminer Web 版（debug 快速验证）；发布用 just web-release
web:
    {{root}}/scripts/build-goldminer-web.sh

# goldminer Web 版发布构建（release-wasm 体积优化 profile）
web-release:
    {{root}}/scripts/build-goldminer-web.sh --release

# 本地起 Web 服务看 goldminer：http://localhost:8000
web-serve:
    python3 -m http.server 8000 -d {{root}}/crates/netroom-bevy-goldminer/web

# ── 代码质量 ────────────────────────────────────────────

# 只格式化本次改动/新增的 .rs 文件（勿用 fmt --all）
fmt:
    #!/usr/bin/env bash
    set -euo pipefail
    files=$( { git diff --name-only --diff-filter=ACMR HEAD -- '*.rs'; git ls-files -mo --exclude-standard -- '*.rs'; } | sort -u )
    if [ -z "$files" ]; then echo "没有改动的 .rs 文件"; exit 0; fi
    rustfmt --edition 2024 $files
    echo "已格式化: $files"

# 格式检查（只读，不改文件）
fmt-check:
    cargo fmt --all -- --check

# clippy 默认成员（= 根 Cargo.toml default-members，不含 bevy/godot 重型 crate）
clippy:
    cargo clippy --all-targets

# clippy 全工作区（含 bevy 示例 / Godot 绑定，会拖进 bevy / godot-rs，很慢）
clippy-all:
    cargo clippy --workspace --all-targets

# 默认成员测试（可透传参数：just test -- --nocapture）
test *args:
    cargo test {{args}}

# 全工作区测试（含 bevy/godot 示例 crate，很慢）
test-all *args:
    cargo test --workspace {{args}}

# 提交前自查：fmt-check → clippy → test（默认成员，任一步失败即停）
ci: fmt-check clippy test
