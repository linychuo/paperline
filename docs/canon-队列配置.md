# Canon 队列配置

> **推荐**：全自研链（`img2raster`/`pdf2raster`/`canonij`，零 Canon 二进制、
> 零外部过滤器 SDK、零 PPD）。配置用单文件 `paperline.toml`（见
> `docs/paperline.toml.example`）。

## 1. 推荐配置（paperline.toml）

```toml
[server]
listen = ["*:1631"]
request_root = "/var/spool/paperline"
mdns = true
job_retries = 2
job_timeout = 900          # 秒；0 = 禁用看门狗
# pdf2raster 需要 libpdfium.so：
filter_ld_library_path = "/opt/paperline/lib"

[[printers]]
name = "canon-g3800-paperline"
device_uri = "bjnp://192.0.2.10:8611"
filter_target = "application/vnd.canon-ij"
make_model = "Canon G3000 series"
duplex = false             # G3800 无自动双面器

[[filters]]
source = "image/png"
destination = "application/vnd.cups-raster"
cost = 100
program = "/opt/paperline/img2raster"

[[filters]]
source = "image/jpeg"
destination = "application/vnd.cups-raster"
cost = 100
program = "/opt/paperline/img2raster"

[[filters]]
source = "application/pdf"
destination = "application/vnd.cups-raster"
cost = 100
program = "/opt/paperline/pdf2raster"

[[filters]]
source = "application/vnd.cups-raster"
destination = "application/vnd.canon-ij"
cost = 100
program = "/opt/paperline/canonij"
```

`filter_target` 是过滤链终点 MIME，Canon 队列为 `application/vnd.canon-ij`。

> 上面的链实际支持 `application/pdf` / `image/png` / `image/jpeg` /
> `application/vnd.cups-raster`。`document-format-supported` 和 mDNS `pdl`
> 会自动与过滤链求交集，因此不会广播 PWG/URF/octet-stream 这些没有过滤器的
> 格式；客户端提交它们会在提交阶段被拒绝。由于没有 `image/urf` 过滤器，
> `urf-supported` 也不会广播。

## 2. 作业执行模型（异步）

- `Print-Job` 立即返回 `job-id`（`pending`/`processing`），每台打印机一个
  worker 异步执行，大作业不阻塞 IPP 响应；同一打印机串行，不同打印机可并行。
- 状态机：`pending → processing → completed | aborted | canceled`；票与文档
  持久化在 `request_root`（`c<id>` / `d<id>-001`），原子写。
- 崩溃恢复：残留 `processing` 恢复为 `aborted`；单个损坏票只跳过，不影响其它
  作业。票里的自由文本字段会清洗 CR/LF；`JobState` 缺失/未知按 `aborted`
  恢复，不会回退成 `pending` 重新打印。
- 重试：过滤失败直接 `aborted`；后端失败按 `job_retries` 重试（仅「尚未发送数据」
  的连接类失败才重试，避免重复出纸）。

### 三层看门狗

| 层 | 超时 | 行为 |
|---|---|---|
| 过滤器 | 300s（`filter::filter_timeout()`，可用 `PAPERLINE_FILTER_TIMEOUT` 覆盖） | 卡死杀子进程，作业 `aborted` |
| BJNP | 120s 读写（`bjnp::ACK_TIMEOUT`） | 打印机不回 ack / 不读取即报错退出 |
| 作业级 | `job_timeout`（默认 900s，`0` 禁用） | 置取消标志 + 作业 `aborted`，队列继续 |

## 3. IPP 作业属性映射

| IPP 属性 | 过滤器选项（argv[5]） |
|---|---|
| `copies` | argv[4]；paperline 按份数逐份发送（多页文档整体复制 N 份） |
| `media=iso_a4_210x297mm` | `PageSize=A4` |
| `media=na_letter_8.5x11in` | `PageSize=Letter` |
| `print-color-mode=monochrome` / `auto-monochrome` | `ColorModel=Gray CNGrayscale=True` |
| `print-color-mode=color` / `auto` / `auto-color` | `ColorModel=RGB CNGrayscale=False` |
| 多值（iOS 可能同时发 `color` + `monochrome`） | 含黑白值时一律按**黑白** |
| `sides=two-sided-long-edge` | `Duplex=DuplexNoTumble`（需 `duplex = true`） |
| `sides=two-sided-short-edge` | `Duplex=DuplexTumble`（需 `duplex = true`） |
| `media-type=stationery` | `MediaType=plain` |
| `media-type=photographic-glossy` | `MediaType=glossygold` |
| `media-type=luster` | `MediaType=luster` |
| `media-type=semigloss` | `MediaType=semigloss` |

- **灰度实现**：`img2raster`/`pdf2raster` 在 `ColorModel=Gray` 时输出 8bpp Gray
  （公式 `(31R+61G+8B)/100`），`canonij` 的 `printcolormode` 恒为 `color`，
  黑白效果由光栅位深决定。
- **取值校验**：超出支持范围返回 `0x040B`；`copies` 越界返回 `0x0404`，不静默钳制。
  `media-col` 里不支持的 `media-size` 也按 `0x040B` 拒绝，不会静默按 A4 打印。
- **双面**：`duplex = false`（默认）不广播 `two-sided-*`，双面作业按 `0x040B`
  拒绝，而不是按单面打印却报成功；确有自动双面器才设 `duplex = true`。
- **`media-col` 集合**：`media-size`（`x/y-dimension`，0.01mm）→ `PageSize`，
  `media-type` → `MediaType`（A4=21000×29700、Letter=21590×27940，±1.5mm 容差）；
  扁平属性优先。

## 4. BJNP 行为与重试

- `PrintSession::start` 先 UDP job-details（0x10）拿 `session_id`，再连 TCP 8611；
  打印机在作业结束后会关闭 TCP 监听，下次 job-details 后重新监听。
- TCP 读写均设 120s 超时；ack 校验 `session_id`/`seq_no`，部分 ack 从已接收位置
  续传，单包 ≤4096。
- **忙等待**：打印机回 `accepted=0` 时最长等 120 秒（G3800 打一页可能超过 10 秒）；
  `bjnp_close_delay_secs`（默认 15 秒）让作业完成后先等打印机处理/吐纸，再开始下一份。
- **重试安全**：只对「尚未发送数据」的失败重试；数据开始发送后失败即中止。
- 发送失败时会尽力补发 UDP `CMD_UDP_CLOSE`，避免打印机停在 `canceling`。
- 打印机卡死（`processing`/`canceling`、TCP 8611 拒绝连接）时需断电重启。

## 5. 验证

```sh
paperline serve --config <config-dir>
paperline print test.png --printer canon-g3800-paperline
paperline jobs --completed
```

AirPrint：paperline 广播 `<队列名>._ipp._tcp.local`（含 `_universal` subtype），
声明 `application/pdf` / `image/png` / `image/jpeg`，iPhone 可直接发现并打印。
