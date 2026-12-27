#!/bin/sh
# 安装 paperline（需 root）。
#
# 用法：解压对应架构的 Release 安装包后，在包目录执行：
#   sudo sh install.sh
#
# 包内应包含：paperline / img2raster / pdf2raster / canonij / bjnp、
# lib/libpdfium.so、paperline.toml、paperline.service、VERSION、BUILD_INFO。
# 对应架构的二进制由 Release workflow 构建；本地构建见 scripts/build-aarch64.sh。
set -eu
cd "$(dirname "$0")"
D=/opt/paperline

# 版本信息（Release 包含 VERSION / BUILD_INFO；本地构建可能没有）。
version=$(cat VERSION 2>/dev/null | tr -d '[:space:]' || true)
version=${version:-unknown}
commit=$(sed -n 's/^commit=//p' BUILD_INFO 2>/dev/null | head -n 1 || true)
if [ -n "$commit" ]; then
    echo "[*] paperline $version (commit $commit)"
else
    echo "[*] paperline $version"
fi

# 部署包必须包含二进制与 libpdfium.so（见 deploy/nas/README.md）。
for f in paperline img2raster pdf2raster canonij lib/libpdfium.so; do
    if [ ! -e "$f" ]; then
        echo "缺少 $f：安装包不完整，请重新下载对应架构的 Release 包。" >&2
        exit 1
    fi
done

# 架构自检：装错架构会让 systemd 启动失败、日志难懂，提前拦住。
if command -v file >/dev/null 2>&1; then
    case "$(uname -m)" in
        aarch64|arm64) want="aarch64" ;;
        x86_64|amd64) want="x86-64" ;;
        *) want="" ;;
    esac
    if [ -n "$want" ]; then
        # 逐个校验，避免混架构（musl 静态 / glibc 动态）到运行期才暴露。
        for b in paperline img2raster canonij bjnp pdf2raster; do
            if [ -e "$b" ] && ! file -b "$b" 2>/dev/null | grep -q "$want"; then
                echo "[!] 架构不匹配：宿主机 $(uname -m) 期望 $want，但 $b 不符：" >&2
                file -b "$b" >&2
                echo "    请下载与 $(uname -m) 匹配的 Release 包（aarch64 / x86_64）" >&2
                exit 1
            fi
        done
    fi
fi

echo "[*] 安装二进制与运行库 -> $D"
mkdir -p "$D/lib" /etc/paperline /var/spool/paperline
# 运行用户：网络服务降权到专用系统用户（见 paperline.service）。
if ! id paperline >/dev/null 2>&1; then
    useradd --system --home-dir /var/spool/paperline --shell /usr/sbin/nologin paperline 2>/dev/null \
        || adduser --system --home /var/spool/paperline --shell /usr/sbin/nologin paperline 2>/dev/null \
        || echo "警告：无法创建 paperline 用户，请手动创建后重试" >&2
fi
chown -R paperline:paperline /var/spool/paperline 2>/dev/null || true
install -m 755 paperline img2raster pdf2raster canonij "$D/"
if [ -x ./bjnp ]; then
    # 可选工具：供 install.sh 首次安装时自动探测打印机，也留在系统里备查。
    install -m 755 bjnp "$D/"
fi
install -m 644 lib/libpdfium.so "$D/lib/"

echo "[*] 安装配置 -> /etc/paperline/paperline.toml"
if [ -f /etc/paperline/paperline.toml ]; then
    # 已存在本地配置（含手改的 device_uri 等）：保留不覆盖，避免升级把
    # 真实打印机地址冲回模板占位符。需要新模板字段时请手动合并。
    echo "    已存在 /etc/paperline/paperline.toml，保留不覆盖。"
    echo "    如需新模板字段，请参考本目录 paperline.toml 手动合并。"
else
    # 首次安装：用部署包里的 bjnp 自动探测打印机，省去手查 IP。
    # 也可用环境变量直接指定：sudo env PAPERLINE_PRINTER_IP=192.0.2.10 sh install.sh
    ip="${PAPERLINE_PRINTER_IP:-}"
    if [ -z "$ip" ] && [ -x ./bjnp ]; then
        echo "    正在探测局域网内的 Canon 打印机（约 3 秒）..."
        found=$(./bjnp discover 2>/dev/null || true)
        if [ -n "$found" ]; then
            n=$(printf '%s\n' "$found" | wc -l | tr -d ' ')
            if [ "$n" -eq 1 ]; then
                ip=$(printf '%s\n' "$found" | head -n 1 | cut -f1 | cut -d: -f1)
            else
                echo "    发现多台打印机，请手动选择并填写 device_uri："
                printf '%s\n' "$found" | sed 's/^/    /'
            fi
        else
            echo "    未探测到打印机。"
        fi
    elif [ -z "$ip" ]; then
        echo "    部署包未包含 bjnp，跳过自动探测。"
    fi

    if [ -n "$ip" ]; then
        echo "    使用打印机地址 $ip 填入 device_uri。"
        sed "s#bjnp://<printer-host>\.local:8611#bjnp://${ip}:8611#" paperline.toml \
            > /etc/paperline/paperline.toml
        chmod 644 /etc/paperline/paperline.toml
    else
        install -m 644 paperline.toml /etc/paperline/paperline.toml
        echo "    已写入模板，请手动编辑 /etc/paperline/paperline.toml 的 device_uri。"
    fi
fi
# 配置含 device_uri 等本机信息，收窄到 root:paperline 640。
chown root:paperline /etc/paperline/paperline.toml 2>/dev/null || true
chmod 640 /etc/paperline/paperline.toml 2>/dev/null || true

echo "[*] 安装 systemd 单元"
install -m 644 paperline.service /etc/systemd/system/paperline.service
systemctl daemon-reload
# restart 而非 enable --now：确保更新二进制后进程确实加载新版本
systemctl enable --now paperline 2>/dev/null || true
if ! systemctl restart paperline; then
    # 二进制/配置其实已装好，失败的是启动；给明确提示，避免「安装失败」假象。
    echo "[!] systemctl restart paperline 失败：文件已安装，但服务未启动。" >&2
    systemctl --no-pager --failed 2>/dev/null | head -20 || true
    journalctl -u paperline -n 40 --no-pager 2>/dev/null || true
    echo "    手动检查：systemctl status paperline；journalctl -u paperline -e" >&2
    exit 1
fi

echo "[+] paperline $version 安装完成。"
echo "    查看版本：paperline --version"
echo "    查看日志：journalctl -u paperline -e"
echo
echo "[*] 检查："
systemctl --no-pager status paperline | head -8 || true
ss -ltn | grep 1631 || echo "1631 未监听"
