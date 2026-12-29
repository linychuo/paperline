# paperline

[![CI](https://github.com/linychuo/paperline/actions/workflows/ci.yml/badge.svg)](https://github.com/linychuo/paperline/actions/workflows/ci.yml)

[English](README.md) | 简体中文

用 Rust 编写的**轻量打印服务器**：单 crate，内置精简打印服务骨架 + Canon BJNP
直连，也可通过通用后端 + 过滤链接入其他打印机。目标是**零外部打印服务依赖**，
把局域网里的打印机接入 IPP/AirPrint 并打对内容。

## 支持的打印机

- **Canon PIXMA（BJNP）**：`bjnp://` 直连，内置 Canon IJ/PWG 数据链（如 G3800）。
- **其他打印机**：用 `ipp://`、`socket://`、`lpd://`、`usb://` 后端，配合
  `[[filters]]` 过滤链把 PDF/PNG/JPEG 转成打印机原生格式（PostScript、PCL、
  URF、PWG 等）。通常不需要改代码；只有新传输协议才需要加 `Backend` 变体。
- 扩展指南：`docs/扩展其他打印机.md`（[English](docs/extending.md)）。

## 特性

- **自研 Rust 打印链**：PNG/JPEG/PDF → Rust 光栅化 → Canon IJ XML/PWG（参考 GPL 实现）→ BJNP，
  **零 Canon 二进制、零外部过滤器 SDK、零 PPD**
- **AirPrint / IPP Everywhere**：自研 mDNS（`_ipp._tcp` + `_universal` subtype）、
  AirPrint TXT 属性（过滤链支持 `image/urf` 时才广播 URF）、iPhone 真机可用
- **多页文档**：PDF 逐页渲染，多页 raster / PWG（`page_num` 递增）
- **异步作业队列**：持久化 + 崩溃恢复 + 看门狗 + 失败重试 + 份数复制
- **记住打印选项**：按用户记住上次颜色/份数/介质/纸型/单双面，下次作为打印
  界面默认值（iPhone 自身不会记住）
- **健壮性与安全**：请求体上限、递归深度限制、原子持久化、ACL/Basic/TLS、
  过滤器写失败检测、跨打印机隔离、重复提交防护
- **双语 Web 界面**：自动跟随浏览器/NAS 系统语言，也可手动切换
- **版本化安装包**：aarch64 / x86_64 双架构，含安装脚本、systemd 单元、
  配置模板、`VERSION`、`BUILD_INFO`

## 结构

| 路径 | 内容 |
|---|---|
| `src/` | 服务器主体：配置 / IPP / AirPrint(mDNS) / 过滤管线 / 后端 / 异步队列 + 看门狗 / CLI/Web / ACL/TLS / LPD 客户端 |
| `src/bjnp/` | BJNP 传输层（参考 `cups-bjnp`）：发现 / 身份 / 状态 / 打印会话 + mock 打印机 |
| `src/canon/` | Canon 数据链（参考 `cnijfilter2`/`tocnpwg`）：raster 解析、PWG 头、Canon PackBits、Canon IJ XML |
| `src/prefs.rs` | 用户打印偏好记忆（`prefs.toml`） |
| `src/bin/` | `paperline` 主程序 + `bjnp` 探测工具 + 过滤器（`img2raster`/`pdf2raster`/`canonij`）+ 开发工具（`mkpwg`/`mkcanon`） |
| `docs/` | 部署、配置、协议、架构与扩展文档 |
| `examples/` | 示例配置；`generic-ipp-queue/` 用于非 Canon 打印机，`file-queue/` 为免打印选项回归 |
| `deploy/nas/` | Release 安装包布局（二进制 + systemd + 安装脚本） |

## 快速开始

```sh
# 1) 写配置 paperline.toml（见 docs/paperline.toml.example / docs/部署.md）

# 2) 启动服务并打印
cargo run -- serve --config <config-dir>
cargo run -- print test.png --printer canon-g3800-paperline

# 探测打印机（可选）
cargo run --bin bjnp -- discover
```

## Release 安装包

打 tag 后 CI 会构建版本化安装包，直接在 [Releases](https://github.com/linychuo/paperline/releases) 下载：

- `paperline-<version>-aarch64.tar.gz`：arm64 NAS / Raspberry Pi
- `paperline-<version>-x86_64.tar.gz`：x86_64 Linux

安装：

```sh
mkdir -p paperline-dist
tar -xzf paperline-v0.1.0-aarch64.tar.gz -C paperline-dist
cd paperline-dist
sudo sh install.sh
```

包内包含二进制、`lib/libpdfium.so`、`install.sh`、配置模板、systemd 单元、
`VERSION`、`BUILD_INFO`。已安装版本可用 `paperline --version` 查看。

## 发布新版本

```sh
git tag v0.1.1
git push origin v0.1.1
```

Release workflow 会构建 aarch64 / x86_64 安装包并自动创建 GitHub Release。

## 版本

安装后可以从这些地方确认版本：

- Release 文件名：`paperline-v0.2.5-aarch64.tar.gz`
- 安装包内：`VERSION`、`BUILD_INFO`（版本 / commit / target）
- 命令：`paperline --version`
- 启动日志：`journalctl -u paperline -e`（启动行 `paperline 0.2.5 starting`）
- Web 界面：页面顶部显示版本

## 文档

- `docs/部署.md` —— **NAS/arm64 部署（先看）**
- `docs/扩展其他打印机.md` —— **接入非 Canon 打印机（先看）**
- `docs/deploy.md` —— Deployment guide (English)
- `docs/configuration.md` —— Configuration reference (English)
- `docs/extending.md` —— Extension guide (English)
- `docs/paperline.toml.example` —— 配置示例
- `docs/canon-队列配置.md` —— 队列配置细节
- `docs/server.md` —— 架构、IPP 属性、CLI/Web、已知限制
- `docs/bjnp.md` —— Canon BJNP 协议与实现
- `docs/自研-Canon-数据生成.md` —— Canon 数据链与验证
- `examples/file-queue/` —— **免打印回归**：验证作业选项贯通

## 许可证

**GPL-2.0-or-later**。本项目参考了 [cups-bjnp](https://sourceforge.net/projects/cups-bjnp/) 与 Canon `cnijfilter2`（`tocnpwg` / `rastertocanonij`）的公开实现与协议行为；不包含 Canon 专有二进制、过滤器 SDK 或 PPD。详见 [`LICENSE`](LICENSE) 与 [`NOTICE`](NOTICE)。
