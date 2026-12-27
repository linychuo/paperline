# paperline 部署包

`docs/部署.md` 的完整说明在此。Release 页面提供版本化安装包：

- `paperline-<version>-aarch64.tar.gz`：arm64 NAS / Raspberry Pi / 大多数 ARM NAS
- `paperline-<version>-x86_64.tar.gz`：x86_64 Linux

解压后目录内容：

```
install.sh            # 安装脚本（sudo sh install.sh）
paperline.toml        # 配置模板（首次安装自动探测打印机；已存在配置时保留）
paperline.service     # systemd 单元
paperline             # 主程序
img2raster            # 图片 → raster
pdf2raster            # PDF → raster（dlopen libpdfium.so）
canonij               # raster → Canon IJ
bjnp                  # 打印机探测工具（可选）
lib/libpdfium.so      # 对应架构的 PDFium
VERSION               # 版本号（如 v0.1.0）
BUILD_INFO            # 版本 / commit / target
```

## 安装

```sh
mkdir -p paperline-dist
tar -xzf paperline-v0.1.0-aarch64.tar.gz -C paperline-dist
cd paperline-dist
sudo sh install.sh
systemctl status paperline
```

校验下载完整性（在 Release 页面下载的 `SHA256SUMS` 所在目录执行）：

```sh
sha256sum -c SHA256SUMS
```

`install.sh` 首次安装（`/etc/paperline/paperline.toml` 不存在）时会自动运行
`bjnp discover`：只发现一台 Canon 打印机就填入其 IP；多台则列出供选择；部署包
未含 `bjnp` 或探测失败则写入模板，需手动填 `device_uri`。也可用
`sudo env PAPERLINE_PRINTER_IP=<ip> sh install.sh` 直接指定、跳过探测。已存在配置时
`install.sh` 保留不覆盖。

## 运行用户与权限

`paperline.service` 以专用系统用户 `paperline` 运行（`install.sh` 会自动创建），
并启用 systemd 加固：`NoNewPrivileges`、`ProtectSystem=strict`、`PrivateTmp`、
`PrivateDevices`、`ProtectHome`、`LimitNOFILE=65535` 等，降低远程漏洞利用影响面。

- `/etc/paperline/paperline.toml`：`640 root:paperline`（含 `device_uri` /
  手改项，不 world-readable）。
- spool `/var/spool/paperline`：属主 `paperline:paperline`。
- 若把 `request_root` 改到非默认路径，请同步修改 `paperline.service` 的
  `ReadWritePaths=`，否则服务无法写 spool。
- 端口 <1024 时 service 已给 `CAP_NET_BIND_SERVICE`。
