# NAS 部署包（arm64）

`docs/部署.md` 的完整说明在此。目录内容：

```
install.sh            # 在 NAS 上用 sudo 执行
paperline.toml        # 配置模板（部署时把 device_uri 的 <printer-host> 换成打印机 mDNS 名或 IP；duplex 按需改）
paperline.service     # systemd 单元
paperline             # 二进制（需自行放入，或用 CI 产物 / tar.gz）
img2raster pdf2raster canonij
bjnp                  # 打印机探测工具（install.sh 首次安装时自动发现打印机；可选）
lib/libpdfium.so      # arm64 PDFium（需自行放入）
```

二进制来源：

- `paperline` / `img2raster` / `canonij` / `bjnp`：`scripts/build-aarch64.sh`
  （musl 静态）；
- `pdf2raster`：`cargo zigbuild --release --target aarch64-unknown-linux-gnu`
  （glibc 动态，运行时 `dlopen libpdfium.so`）；
- `lib/libpdfium.so`：`bblanchon/pdfium-binaries` 的
  `pdfium-linux-arm64.tgz`。

仓库不跟踪二进制与 `libpdfium.so`（`.gitignore` 忽略 `*.so`）；打 tag 时
CI 会产出 `paperline-aarch64.tar.gz`（含全部二进制与 lib）。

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
