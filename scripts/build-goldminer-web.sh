#!/usr/bin/env bash
# 构建 netroom-bevy-goldminer 的 Web（wasm32）版本并产出 web/ 目录。
# 用法：scripts/build-goldminer-web.sh [--release]
# 完成后：python3 -m http.server 8000 -d crates/netroom-bevy-goldminer/web
# 注意：wasm-bindgen-cli 版本必须与 Cargo.lock 中的 wasm-bindgen 一致
#（当前 0.2.130）。Web 版仅支持本地双人（联机栈 iroh/tokio 无法在 wasm 运行）。
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ "${1:-}" == "--release" ]]; then
  # 发布：release-wasm 体积优化 profile（opt-level=z + fat LTO + strip）
  cargo build -p netroom-bevy-goldminer --target wasm32-unknown-unknown --profile release-wasm
  WASM=target/wasm32-unknown-unknown/release-wasm/netroom-bevy-goldminer.wasm
else
  # 调试：快速验证 Web 端能跑（体积大、加载慢，属预期）
  cargo build -p netroom-bevy-goldminer --target wasm32-unknown-unknown
  WASM=target/wasm32-unknown-unknown/debug/netroom-bevy-goldminer.wasm
fi
OUT=crates/netroom-bevy-goldminer/web
wasm-bindgen "$WASM" --target web --out-dir "$OUT"
echo "完成：python3 -m http.server 8000 -d $OUT  →  http://localhost:8000"
