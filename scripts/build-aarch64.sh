#!/bin/sh
# 交叉编译部署所需的全部 arm64 二进制。
#
# 产物：
#   paperline / img2raster / canonij / bjnp → aarch64-unknown-linux-musl（静态）
#   pdf2raster                               → aarch64-unknown-linux-gnu（glibc 动态，
#                                              运行时要 dlopen libpdfium.so）
#
# libpdfium.so（arm64）需另行获取：
#   https://github.com/bblanchon/pdfium-binaries/releases 的 pdfium-linux-arm64.tgz
#
# 依赖：
#   - zig + cargo-zigbuild（aarch64 的 C 工具链/链接器，ring 需要）
#   - NixOS 上若 `cargo build` 默认链接报 ld-wrapper.sh 缺失，先跑
#     scripts/fix-rustup-ld-wrapper.sh
#
# 用法：
#   scripts/build-aarch64.sh
set -eu
cd "$(dirname "$0")/.."

MUSL=aarch64-unknown-linux-musl
GNU=aarch64-unknown-linux-gnu
rustup target add "$MUSL" >/dev/null 2>&1 || true
rustup target add "$GNU" >/dev/null 2>&1 || true

run() {
    if command -v cargo-zigbuild >/dev/null 2>&1 && command -v zig >/dev/null 2>&1; then
        "$@"
    elif command -v nix-shell >/dev/null 2>&1; then
        nix-shell -p zig cargo-zigbuild --run "$*"
    else
        echo "需要 zig + cargo-zigbuild（aarch64 的 C 工具链/链接器）" >&2
        exit 1
    fi
}

echo "[*] musl 静态：paperline / img2raster / canonij / bjnp"
run cargo zigbuild --release --target "$MUSL" \
    --bin paperline --bin img2raster --bin canonij --bin bjnp

echo "[*] glibc 动态：pdf2raster（dlopen libpdfium.so）"
run cargo zigbuild --release --target "$GNU" --bin pdf2raster

echo
echo "[+] 产物："
ls -la "target/$MUSL/release/paperline" \
       "target/$MUSL/release/img2raster" \
       "target/$MUSL/release/canonij" \
       "target/$MUSL/release/bjnp" \
       "target/$GNU/release/pdf2raster"
echo
echo "提示：libpdfium.so 从 pdfium-binaries 的 pdfium-linux-arm64.tgz 获取，"
echo "      与上述二进制一起放到部署目录（见 deploy/nas/install.sh）。"
