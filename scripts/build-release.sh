#!/bin/sh
# 在部署目标机上本地构建 release 二进制（推荐：直接在 arm64 NAS 上执行）。
#
# 产物：target/release/paperline
#
# 说明：从 NixOS x86 交叉编译到 arm64 需要额外的工具链（见 docs/部署.md）；
# 在目标机本机构建最简单、也最不容易踩链接/架构的坑。
set -eu
cd "$(dirname "$0")/.."

cargo build --release --bin paperline

BIN=target/release/paperline
echo
echo "[+] 产物: $BIN"
file "$BIN" 2>/dev/null || true
ls -la "$BIN"
