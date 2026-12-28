#!/usr/bin/env bash
# 构建便携发行包 dist/folio-<ver>-linux-x86_64.tar.gz（含 foliod/folio/foliosyncd + 配置 + systemd + 安装脚本）。
set -euo pipefail
cd "$(dirname "$0")/.."
V="$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"(.*)".*/\1/')"
OUT="dist/folio-$V-linux-x86_64"
rm -rf "$OUT"; mkdir -p "$OUT"/{bin,config,systemd,scripts}
cargo build --release -p folio-server --bin foliod
cargo build --release -p folio-ctl
cargo build --release -p folio-client            # 默认桌面版
cp target/release/foliod target/release/folio target/release/foliosyncd "$OUT/bin/"
cp packaging/config/*.toml "$OUT/config/"
cp packaging/systemd/*.service "$OUT/systemd/"
cp scripts/gen-cert.sh "$OUT/scripts/folio-gen-cert.sh"
cp packaging/install.sh "$OUT/install.sh"
tar -C dist -czf "dist/folio-$V-linux-x86_64.tar.gz" "folio-$V-linux-x86_64"
echo "==> dist/folio-$V-linux-x86_64.tar.gz"
