#!/bin/sh
# 修复 NixOS 上 rustup 的 `ld.lld` 包装脚本指向已过期 store 哈希的问题。
#
# 症状：`cargo build`（默认 cc 链接）报
#   .../gcc-ld/ld.lld: line 5: /nix/store/<旧哈希>-rustup-*/nix-support/ld-wrapper.sh: No such file or directory
#
# 原因：rustup 升级后，包装脚本里的 /nix/store 哈希没更新。
# 处理：把包装里的路径替换成当前实际存在的 ld-wrapper.sh。
set -eu

WRAP=$(find "$HOME/.rustup/toolchains" -path '*/gcc-ld/ld.lld' 2>/dev/null | head -1)
if [ -z "$WRAP" ]; then
    echo "未找到 gcc-ld/ld.lld（可能不是 NixOS rustup 安装）" >&2
    exit 1
fi

GOOD=$(find /nix/store -maxdepth 4 -name 'ld-wrapper.sh' -path '*rustup*' 2>/dev/null | head -1)
if [ -z "$GOOD" ]; then
    echo "未找到当前 rustup 的 ld-wrapper.sh" >&2
    exit 1
fi

cp -n "$WRAP" "$WRAP.bak"
sed -i -E "s|\"/nix/store/[^\"]*ld-wrapper.sh\"|\"$GOOD\"|" "$WRAP"
echo "[+] 已修复: $WRAP"
echo "    -> $GOOD"
echo "    （原文件备份为 $WRAP.bak）"
