# paperline 架构与功能

**精简打印服务骨架**：单文件 `paperline.toml` 配置，提供 IPP/AirPrint、过滤管线、
作业队列与多种后端。Canon BJNP 传输为内部模块 `src/bjnp/`；mDNS 为自研最小实现
（不依赖 `mdns-sd`）。

## 架构

```
接入层   HTTP/1.1 + IPP（含 IPPS）  │  mDNS/DNS-SD（AirPrint）  │  Web UI
调度层   作业状态机 │ spool 持久化 │ 看门狗/重试 │ 用户偏好 │ 重复提交防护
处理层   过滤链(Dijkstra 最低成本) │ PNG/JPEG/PDF → raster │ Canon IJ
后端层   file │ socket(9100) │ usblp │ ipp │ bjnp │ lpd(客户端)
安全层   IP ACL │ HTTP Basic │ TLS(rustls) │ 请求体/递归上限
```

### 内部调用链

```
IPP Print-Job / Web 上传
  → dispatch_ipp / web::handle
  → submit_job / submit_job_direct
  → JobStore（Pending；票 c<id> + 文档 d<id>-001 落盘）
  → 每打印机 worker：take_pending_for
  → run_job
  → filter::run_chain_streaming（阶段间临时文件，不整体驻留内存）
  → backend.write_file_with_mime / write_with_mime
  → set_completed / set_state(Aborted)
```

- `Print-Job` 立即返回 `job-id`，实际过滤/打印在 worker 里异步执行。
- 过滤失败直接 `Aborted`；后端只在「尚未发送数据」的连接类失败时重试，
  避免重复出纸。
- `Get-Jobs` / `Get-Job-Attributes` / Web 列表只取 `JobMeta`，不克隆文档数据。

### 并发与内存模型

- **每打印机一个 worker**：同一打印机的作业严格串行，不同打印机可并行；
  作业队列本身由 `Mutex<JobStore>` 保护。
- **连接模型**：每个监听一个 accept 线程，每个连接一个处理线程；并发连接
  上限 256，单连接有 idle/总时长上限。
- **文档生命周期**：HTTP body → `document_data(body)` 借用切片 → 一次
  `Vec` 复制 → spool 落盘；`take_pending_for` 后清空 `JobStore` 里的内存副本；
  过滤链阶段间用临时文件；终态/取消/孤儿作业会释放内存中的文档副本。
- **`Request` 不复制文档**：只记录文档在原始 body 中的 `data_start/data_len`，
  需要时用 `document_data(body)` 取借用切片。

### 认证与授权矩阵

| 操作 | 未启用认证 | 启用 Basic |
|---|---|---|
| `Print-Job` | 使用客户端 `requesting-user-name` | **强制使用 Basic 用户名**，忽略自报用户 |
| `Cancel-Job` | 只校验作业属于目标打印机 | 额外校验 `job.user == 认证用户` |
| `Get-Jobs` | 可按 `requesting-user-name` 过滤 | 只看认证用户自己的作业 |
| `Get-Job-Attributes` | 同上 | 同上 |
| Web 首页 / 打印机详情 | 显示全部作业 | 只显示认证用户自己的作业 |
| Web `POST /cancel` | 只校验打印机（表单带 printer 时） | 额外校验作业所属用户 |

### TLS 下的 URI

启用 TLS（`tls_certificate` + `tls_key` 都存在）时：

- `printer-uri-supported` / `job-uri` 使用 `ipps://`；
- `printer-more-info` / `printer-strings-uri` 使用 `https://`；
- `uri-security-supported` 广播 `tls`；
- 启用 Basic 时 `uri-authentication-supported` 广播 `basic`，否则广播
  `requesting-user-name`。

### `which-jobs` 语义

- `completed`：`completed` / `canceled` / `aborted` 三种终态；
- `not-completed`：仅 `pending` / `processing`；
- `queued-job-count` 和 Web 首页的 `Pending` 只统计 `pending` / `processing`，
  失败/取消的作业不计入队列。

### spool 票文件

- 票是行式 `Key Value` 文本；`JobName` / `JobOriginatingUserName` /
  `JobDocumentFormat` / `JobPrinter` / `JobOptions` / `JobLastError` 里的
  控制字符（含 CR/LF）会替换成空格，防止注入额外票字段。
- `JobState` 缺失或未知时按 `Aborted` 恢复，**绝不回退成 Pending**，
  避免损坏/被篡改的票让已完成作业重新排队出纸。

## 构建 / 运行

```bash
cargo build
# 校验配置
./target/debug/paperline check-config --config <config-dir>
# 启动（监听配置里的 `listen`，默认 127.0.0.1:1631）
./target/debug/paperline serve --config <config-dir>
```

> AirPrint 需要非 loopback 监听（`*:1631` 或 LAN IP）；只绑 `127.0.0.1` 时
> 设备能发现但连不上。

## CLI

客户端与 `serve` 是同一个二进制，默认连 `127.0.0.1:1631`：

```bash
paperline status                          # 服务/队列/作业概览
paperline list-printers                   # 队列列表
paperline jobs [--completed]              # 作业列表
paperline cancel 3                        # 取消作业
paperline print doc.pdf --printer test --title "报告" --copies 2
paperline print doc.pdf --printer test --server 192.0.2.20:1631
```

- `--user/--password`：HTTP Basic（注意密码会出现在 `ps`，生产建议用
  凭据文件/受限 shell）。
- `--tls --ca <ca.crt>`：走 IPPS；rustls 不接受未受信证书。
- `print` 未指定 `--format` 时按扩展名猜 MIME；Web 上传同理。
- `print` 打印选项：`--color-mode auto|color|monochrome`、
  `--media iso_a4_210x297mm|na_letter_8.5x11in`、
  `--media-type stationery|photographic-glossy|luster|semigloss`、
  `--sides one-sided|two-sided-long-edge|two-sided-short-edge`。

## Web

浏览器打开 `http(s)://<host>:1631/`（启用 TLS 时为 `https://`）：打印机表、
作业表、multipart 上传打印表单、逐条取消按钮。

```
GET  /        概览 + 上传表单
POST /print   multipart: printer / file / title / copies / media / color-mode / sides
POST /cancel  form: job-id
GET  /printers/<name>  队列详情
```

`POST /print` / `/cancel` 要求 `Origin`/`Referer` 与请求 `Host` 同源（缺失或跨源
返回 403），防 CSRF。

## 配置

配置只读配置目录下的 `paperline.toml`。完整示例见
`docs/paperline.toml.example`。

```toml
[server]
listen = ["*:1631"]
request_root = "/var/spool/paperline"
mdns = true
job_retries = 2
job_timeout = 900          # 0 = 禁用看门狗
filter_ld_library_path = "/opt/paperline/lib"   # pdf2raster 找 libpdfium.so
acl_order = "allow,deny"   # allow,deny | deny,allow

[server.security]
auth_type = "none"         # none = 关闭认证；basic = 启用 Basic
auth_user_file = "/etc/paperline/users"
tls_certificate = "/etc/paperline/server.crt"
tls_key = "/etc/paperline/server.key"

[[server.acl]]
action = "allow"           # allow | deny
address = "192.0.2.0/24"   # all | 单 IP | CIDR

[[printers]]
name = "canon-g3800-paperline"
device_uri = "bjnp://192.0.2.10:8611"
filter_target = "application/vnd.canon-ij"
duplex = false             # 仅确有自动双面器的机型设 true

[[filters]]
source = "image/png"
destination = "application/vnd.cups-raster"
cost = 100
program = "/opt/paperline/img2raster"
```

> 非 Canon 打印机：用 `ipp://` / `socket://` / `lpd://` / `usb://` 后端 +
> `[[filters]]` 过滤链，并用 `document_formats` / `color_modes` /
> `media_sizes` / `media_types` / `urf_supported` 覆盖内置能力。
> 详见 `docs/扩展其他打印机.md`（[English](extending.md)）。

## IPP 行为

- **操作**：`Print-Job` / `Validate-Job` / `Cancel-Job` / `Get-Jobs` /
  `Get-Job-Attributes` / `Get-Printer-Attributes` / `Get-Printers`。
- **属性映射**：`media` / `media-type` / `print-color-mode` / `sides` /
  `copies` → 过滤器选项；超出支持范围返回 `0x040B`，`copies` 越界返回
  `0x0404`（不静默钳制）。`media-col` 里不支持的 `media-size` 同样按
  `0x040B` 拒绝，不会静默回退到 A4。
- **能力与过滤链一致**：`document-format-supported` 只广播过滤链真正能转换的
  输入格式；mDNS 的 `pdl` 同理。`urf-supported` 来自每打印机的
  `urf_supported` 配置，但只有过滤链支持 `image/urf` 时才广播。未实现的选项
  （`subscription-object`、`print-scaling`、`media-col` margins、`output-bin`、
  `print-quality`、`printer-resolution`）不再广播。
- **跨打印机隔离**：`Get-Jobs` / `Get-Job-Attributes` 带 `printer-uri` 时只返回
  该队列作业；`_` 表示全部（CLI 的 `jobs`/`status` 使用）。认证启用时，
  无论是否带 `requesting-user-name`，只返回已认证用户自己的作业。
- **规范 URI**：`printer-uri-supported` / `job-uri` 用请求 `Host` 构造，
  不回显客户端提供的任意 URI；TLS 下用 `ipps://`，Web URI 用 `https://`。
- **Get-Printers**：返回 `device-uri`，CLI 的 `status` / `list-printers`
  会显示后端地址。
- **作业选项默认值**：`Get-Printer-Attributes` 按 `requesting-user-name`
  返回该用户上次成功提交的选项（颜色/份数/介质/纸型/单双面），见
  `docs/paperline.toml.example` 与「用户偏好」。
- **双面**：仅 `duplex = true` 的队列广播 `two-sided-*`；否则只广播
  `one-sided`，双面作业按 `0x040B` 拒绝（避免「承诺了不支持的功能」）。
- **多页**：PDF 逐页渲染为多页 raster，`canonij` 输出多页 PWG，
  Canon IJ 数据段按页拼接。
- **PDF 页数**：`pdf2raster` 上限 100 页；彩色 A4 300dpi 每页约 23MB，
  受过滤器输出 1GiB 上限约束，实际约 45 页即会被中止（灰度可到 100 页）。

## 用户偏好

`src/prefs.rs` 按 `requesting-user-name` 记住上次成功提交的选项，持久化到
`<request_root>/prefs.toml`：

- `Get-Printer-Attributes` 用 `*-default` 属性返回，iPhone 打印界面据此预选；
- 提交成功时更新；删除 `prefs.toml` 恢复出厂默认；
- 无记录的用户使用默认（彩色 / 1 份 / A4 / 单面 / auto）。

## 安全 / 健壮性

- **请求体上限**：`Content-Length` / chunked 超过 64 MB 返回 413，不预分配。
- **文档格式校验**：声明 `application/pdf` / `image/png` / `image/jpeg` 时校验
  内容魔数，不符按 `0x040B` 拒绝；空文档按 400 拒绝。
- **IPP 递归深度**：集合嵌套上限 64 层，超限按 400 拒绝。
- **认证**：`auth_type = "none"` 真正关闭；`basic` 用 htpasswd `{SHA}`。
  启用后 `Print-Job` 强制使用认证用户名，`Cancel-Job` 额外校验作业所有者，
  Web 列表只显示自己的作业。注意这里的 `{SHA}` 是
  `base64(SHA-256(password))`，**不是** `htpasswd -s` 的 SHA-1。生成：
  ```sh
  printf '%s' 'your-password' | openssl dgst -sha256 -binary | openssl base64 -A
  ```
  写入 `/etc/paperline/users`，格式：`user:{SHA}<base64>`。
- **TLS**：证书/私钥存在则强制启用；初始化失败**拒绝启动**（不降级明文）。
- **ACL**：`[[server.acl]]`（allow/deny + 单 IP/CIDR）与 `acl_order`；未配置
  规则时不生效。
- **持久化**：票文件原子写（临时文件 + rename）；自由文本字段会清洗 CR/LF，
  防止注入额外票字段；`JobState` 缺失/未知按 `Aborted` 恢复，不回退 Pending。
  单个损坏票只跳过，不影响其它作业恢复。
- **过滤器**：stdout 写失败（EPIPE/ENOSPC）报错退出，不把半截输出当成功。
- **过滤器资源上限**：`img2raster` 解码图片最大 20000×20000；`pdf2raster`
  渲染不超过目标页面尺寸；`tocnpwg` 单页输出超过 512MB 直接拒绝，防止
  解压炸弹/伪造头把过滤器进程撑爆。
- **重复提交防护**：同用户/打印机/文档（sha256）120 秒内重复提交返回
  `0x0409`。
- **作业看门狗**：`job_timeout`（秒）超时置取消标志并标记 `aborted`；`0` 禁用。
- **BJNP**：ack 校验 `session_id`/`seq_no`，部分 ack 断点续传，单包 ≤4096，
  UDP 响应校验源地址；TCP 读写超时避免永久阻塞。
- **LPD 客户端**：`lpd://host[:port]/queue` 后端，单文件 64 MB 上限。

## 代码结构

| 文件 | 内容 |
|---|---|
| `src/config.rs` | 配置模型 + ACL 地址解析 + 过滤链支持格式交集 |
| `src/tomlconf.rs` | `paperline.toml` 解析 |
| `src/mime.rs` | 过滤链图 + **Dijkstra** 最低成本路径 |
| `src/filter.rs` | 过滤器进程契约与超时 |
| `src/backend.rs` | 后端：file / socket(9100) / ipp / usblp / bjnp / lpd(客户端) |
| `src/store.rs` | spool 持久化（原子写、崩溃恢复） |
| `src/jobs.rs` | 作业模型、队列、重复提交防护 |
| `src/dnssd.rs` | AirPrint TXT / 服务信息 |
| `src/mdns.rs` | 自研最小 mDNS：公告 + 查询应答，`_universal` subtype |
| `src/security.rs` | IP ACL + Basic 认证 |
| `src/ipp.rs` | 最小 IPP 编解码（含集合深度限制） |
| `src/server.rs` | HTTP/1.1 + IPP 分发、作业执行、看门狗 |
| `src/tls.rs` | rustls 服务端/客户端 + 手写 PEM 解析 |
| `src/cli.rs` | IPP 客户端 CLI |
| `src/web.rs` | 内置 Web 界面 + multipart/表单解析 |
| `src/prefs.rs` | 用户打印偏好记忆 |
| `src/canon/` | Canon 数据链（参考 `cnijfilter2`）：raster / PWG / PackBits / Canon IJ XML |
| `src/bjnp/` | Canon BJNP 协议（参考 `cups-bjnp`）+ mock 打印机 |
| `src/util.rs` | HTML 转义 / 时间格式化 / MIME 猜测 |

## 已知限制

- **驱动范围**：driverless（IPP Everywhere / AirPrint）；**明确不做** PPD /
  legacy 驱动、classes（打印机池）、subscriptions（IPP 事件通知）。
- **认证**：仅 HTTP Basic，htpasswd 仅支持 `{SHA}`（sha256）；ACL 只按来源
  IP/CIDR，不支持用户级授权。
- **TLS**：证书须由受信 CA 签发（自签 CA 当根可以）；客户端必须显式 `--ca`。
  配置了证书但初始化失败时**直接退出**，不降级明文。
- **Web 与 CLI 共用同一 HTTP 端口**，没有 HTTPS→HTTP 跳转或 HSTS。
- **AirPrint 兜底**：自研 mDNS 在部分 Wi‑Fi 环境下可能不被 iOS 发现；此时设
  `MDNS Off`，改用系统 **avahi** 发布 `_ipp._tcp`。
- **双面**：仅对确有自动双面器的机型启用；手动双面（翻面提示）未实现。
- **IPP 操作**：只实现 Print-Job / Validate-Job / Cancel-Job / Get-Jobs /
  Get-Job-Attributes / Get-Printer-Attributes / Get-Printers；**不**支持
  Create-Job / Send-Document 分段提交（也不广播这两个操作）。
- **spool 保留**：终态作业的票与文档默认**永不自动删除**；需要回收磁盘时设
  `job_retention_days = N`（启动时清理 `finished` 超过 N 天的终态作业）。
- **并发**：每台打印机一个 worker，同一打印机串行、不同打印机并行；连接数
  上限 256，超出直接关闭。

## 测试

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

覆盖：IPP 解析（含畸形/深度嵌套）、作业状态机、ACL/Basic 与作业所有权、
过滤链 Dijkstra、后端往返（socket/BJNP mock/LPD）、全链路 `process_job → BJNP`、
持久化与崩溃恢复、票字段清洗/未知状态、重复提交防护、用户偏好、
`which-jobs` 终态语义、TLS URI scheme、Canon 光栅/PWG roundtrip、
Web multipart/表单/按用户过滤、mDNS 编解码与 pdl/URF 来源。
