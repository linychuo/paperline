# paperline deployment package

This package is built by the Release workflow. It contains everything needed
to install paperline on a LAN machine (NAS, Raspberry Pi, or a small Linux
box).

## Contents

```
install.sh            # installer (run with sudo)
paperline             # server binary
img2raster            # PNG/JPEG -> raster
pdf2raster            # PDF -> raster (dlopen libpdfium.so)
canonij               # raster -> Canon IJ
bjnp                  # printer discovery tool (optional)
lib/libpdfium.so      # PDFium for this architecture
paperline.toml        # config template
paperline.service     # systemd unit
VERSION               # version (e.g. v0.1.0)
BUILD_INFO            # version / commit / target
README.md             # this file
extending.md          # how to use non-Canon printers
deploy.md             # full deployment guide (English)
configuration.md      # configuration reference (English)
```

## Install

```sh
mkdir -p paperline-dist
tar -xzf paperline-<version>-<arch>.tar.gz -C paperline-dist
cd paperline-dist
sudo sh install.sh
systemctl status paperline
```

Verify the download:

```sh
sha256sum -c SHA256SUMS
```

`install.sh` runs `bjnp discover` on first install: if it finds exactly one
Canon printer it fills in its IP; if it finds several it lists them; if it
finds none (or the package has no `bjnp`) it writes the template and you edit
`device_uri` manually. Set `PAPERLINE_PRINTER_IP=<ip>` to skip discovery.
An existing `/etc/paperline/paperline.toml` is kept, never overwritten.

See `deploy.md` and `configuration.md` for the full deployment and
configuration reference.

## Version

- Release asset filename: `paperline-<version>-<arch>.tar.gz`
- Package files: `VERSION`, `BUILD_INFO` (version / commit / target)
- CLI: `paperline --version`
- Server log: `journalctl -u paperline -e` (startup line `paperline <version> starting`)
- Web UI: the version is shown in the top bar

## Other printers

paperline is not Canon-only. Use an `ipp://`, `socket://`, `lpd://`, or
`usb://` backend plus a `[[filters]]` chain that converts PDF/PNG/JPEG to the
printer's native format. The per-printer keys `document_formats`,
`color_modes`, `media_sizes`, `media_types`, and `urf_supported` override the
built-in IPP/AirPrint capabilities. See `extending.md` for a complete guide
and examples.

## Security / ACL

By default paperline listens on `*:1631` with no authentication. Anyone who can
reach port 1631 can submit/cancel jobs and see job names. At minimum, add an
ACL that allows only your LAN and localhost:

```toml
acl_order = "allow,deny"

[[server.acl]]
action = "allow"
address = "127.0.0.0/8"

[[server.acl]]
action = "allow"
address = "192.168.1.0/24"   # your LAN
```

Edit `/etc/paperline/paperline.toml`, then `sudo systemctl restart paperline`.
Upgrades keep this file, so the ACL is not overwritten. If you access
paperline from Docker/Tailscale, add those subnets too.

## Runtime user and permissions

`paperline.service` runs as the dedicated system user `paperline` (created by
`install.sh`) with `NoNewPrivileges`, `ProtectSystem=strict`, `PrivateTmp`,
`PrivateDevices`, `ProtectHome`, `LimitNOFILE=65535`, and other hardening.

- `/etc/paperline/paperline.toml`: `640 root:paperline` (contains
  `device_uri` and local edits, not world-readable).
- Spool `/var/spool/paperline`: owned by `paperline:paperline`.
- If you move `request_root`, update `ReadWritePaths=` in the service unit.
- Ports below 1024 are covered by `CAP_NET_BIND_SERVICE`.

---

# paperline 部署包

本包由 Release workflow 构建，包含在局域网机器（NAS、树莓派或小型 Linux
主机）上安装 paperline 所需的全部文件。

## 包内容

```
install.sh            # 安装脚本（sudo 执行）
paperline             # 服务器二进制
img2raster            # PNG/JPEG -> raster
pdf2raster            # PDF -> raster（dlopen libpdfium.so）
canonij               # raster -> Canon IJ
bjnp                  # 打印机探测工具（可选）
lib/libpdfium.so      # 对应架构的 PDFium
paperline.toml        # 配置模板
paperline.service     # systemd 单元
VERSION               # 版本号（如 v0.1.0）
BUILD_INFO            # 版本 / commit / target
README.md             # 本文件
extending.md          # 非 Canon 打印机接入指南
deploy.md             # 完整部署指南（英文）
configuration.md      # 配置参考（英文）
```

## 安装

```sh
mkdir -p paperline-dist
tar -xzf paperline-<version>-<arch>.tar.gz -C paperline-dist
cd paperline-dist
sudo sh install.sh
systemctl status paperline
```

校验下载完整性：

```sh
sha256sum -c SHA256SUMS
```

`install.sh` 首次安装会运行 `bjnp discover`：只发现一台 Canon 打印机就填入
其 IP；多台则列出供选择；没有发现（或包内没有 `bjnp`）则写入模板，需手动
编辑 `device_uri`。可用 `PAPERLINE_PRINTER_IP=<ip>` 跳过探测。已存在的
`/etc/paperline/paperline.toml` 会保留，不会被覆盖。

完整部署和配置说明见 `deploy.md` 和 `configuration.md`。

## 版本

- Release 文件名：`paperline-<version>-<arch>.tar.gz`
- 安装包内：`VERSION`、`BUILD_INFO`（版本 / commit / target）
- 命令：`paperline --version`
- 启动日志：`journalctl -u paperline -e`（启动行 `paperline <version> starting`）
- Web 界面：页面顶部显示版本

## 其他打印机

paperline 不是只能打 Canon。用 `ipp://`、`socket://`、`lpd://` 或 `usb://`
后端，配合 `[[filters]]` 过滤链把 PDF/PNG/JPEG 转成打印机原生格式。按打印机
配置的 `document_formats`、`color_modes`、`media_sizes`、`media_types`、
`urf_supported` 可以覆盖内置的 IPP/AirPrint 能力。完整指南和示例见
`extending.md`。

## 安全 / ACL

默认监听 `*:1631` 且没有认证。能访问 1631 的任何人都可以提交/取消作业、看到
作业名。建议至少加一个只允许本机和家庭局域网的 ACL：

```toml
acl_order = "allow,deny"

[[server.acl]]
action = "allow"
address = "127.0.0.0/8"

[[server.acl]]
action = "allow"
address = "192.168.1.0/24"   # 你的 LAN
```

修改 `/etc/paperline/paperline.toml` 后 `sudo systemctl restart paperline`。
升级时 `install.sh` 保留该文件，不会覆盖 ACL。若从 Docker/Tailscale 访问，
需要把对应网段也加进 `[[server.acl]]`。

## 运行用户与权限

`paperline.service` 以专用系统用户 `paperline` 运行（`install.sh` 自动创建），
并启用 `NoNewPrivileges`、`ProtectSystem=strict`、`PrivateTmp`、
`PrivateDevices`、`ProtectHome`、`LimitNOFILE=65535` 等加固。

- `/etc/paperline/paperline.toml`：`640 root:paperline`（含 `device_uri` 和
  本地修改，不 world-readable）。
- spool `/var/spool/paperline`：属主 `paperline:paperline`。
- 若把 `request_root` 改到别处，请同步修改 service 的 `ReadWritePaths=`。
- 端口 <1024 时由 `CAP_NET_BIND_SERVICE` 覆盖。
