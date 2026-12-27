# Canon 数据生成实现

> 许可证：本项目按 **GPL-2.0-or-later** 分发。实现参考了 Canon `cnijfilter2`
> 的 `tocnpwg` / `rastertocanonij`（GPL-2.0）源码与输出行为；不包含 Canon 专有二进制。

> 目标：不依赖外部过滤器 SDK 与 Canon 官方过滤器，paperline
> 直接生成 Canon IJ 打印数据。**状态：已完成**（PNG/JPEG/PDF → raster →
> Canon IJ → BJNP，零 Canon 二进制、零外部过滤器 SDK、零 PPD）。

## 1. 背景

官方链：

```
PNG/PDF → imagetoraster（系统过滤器） → rastertocanonij → tocnpwg | tocanij → Canon IJ
```

- `imagetoraster`：外部过滤器实现，链接外部过滤器 SDK 与 `libfontembed`。
- `rastertocanonij`：薄封装（解析选项 + 拼 shell 命令），Canon 开源。
- `tocnpwg`：raster → CNIJ-PWG（Canon 专有格式 + Canon 版 RLE），Canon 开源。
- `tocanij`：调用闭源 `libcnbpcnclapicom2.so`（`CNCL_*`）生成 Canon IJ XML。

本项目的实现：

| 官方 | 本项目 |
|---|---|
| `imagetoraster` | `src/bin/img2raster.rs`（PNG/JPEG → RaS3） |
| `pdftoraster` | `src/bin/pdf2raster.rs`（pdfium-render → RaS3，支持多页） |
| `rastertocanonij` + `tocnpwg` | `src/bin/canonij.rs` + `src/canon/tocnpwg.rs` |
| `tocanij` / `CNCL_*` | `src/canon/ij.rs`（Canon IJ XML） |

## 2. 组件

| 组件 | 位置 | 说明 |
|---|---|---|
| raster 解析 | `src/canon/raster.rs` | RaS3（小端）；多页切片 |
| Canon PackBits | `src/canon/pwg.rs` | `0`=字面1；`1..127`=重复 n+1；`128`=noop；`129..255`=字面 257-n；每行前缀 `repeat-1` |
| PWG 头构造 | `src/canon/pwg.rs` | 1800B 大端头（`RaS2` + `PwgRaster`） |
| 缩放 | `src/canon/tocnpwg.rs` | `ComputeDestinationSize` + `h_extend` + 垂直重采样；目标 = PPD `*%CNSizeToPrintArea`（A4=4800×6826） |
| CNDATA 封装 | `src/canon/tocnpwg.rs` | 128B 头：`magic=0x12340001`、`image_size`、`next_page`、`page_num`（从 2 起，多页递增） |
| Canon IJ XML | `src/canon/ij.rs` | StartJob/SetConfiguration/SendData/EndJob + BJL 块（本地时间 `SetTime`） |
| 图片光栅化 | `src/bin/img2raster.rs` | PNG/JPEG → RaS3，8bpp RGB/Gray |
| PDF 光栅化 | `src/bin/pdf2raster.rs` | pdfium-render 逐页渲染，输出多页 RaS3 |

## 3. 多页

- `pdf2raster` 遍历 PDF 每一页渲染，拼接为多页 raster
  （每页 `sync + 页头 + 行数据`）。
- `canonij` 用 `tocnpwg::build_pwg_pages_streaming` 逐页构建**裸 PWG 流**
  （顺序拼接），Canon IJ 的 `datasize` = 总长度；打印机按 PWG sync 分页。
  该接口一次只缓冲一页，避免大文档整体驻留内存。
- `tocnpwg::convert` / `build_pwg_pages`（带 CNDATA 头、`page_num` 递增、
  末页 `next_page=0`）保留给开发工具 `mkpwg` 与测试，**生产链不使用**。

## 4. 金标准验证

开发工具：`src/bin/mkpwg.rs`（raster → PWG）、`src/bin/mkcanon.rs`
（raster → 完整 Canon IJ）。

已验证：

- 本项目的 `tocnpwg` 与官方 `tocnpwg` 在多组参数上**逐字节一致**。
- 本项目的完整 Canon IJ（`mkcanon`）与官方 `rastertocanonij` 链**逐字节一致**
  （仅 BJL 块内动态 `SetTime` 时间戳不同），覆盖 A4 / Letter / 黑白 /
  semigloss / luster / photopaper。
- 本项目的 `img2raster` 与官方 `imagetoraster` 输出**不必逐字节相同**
  （重采样算法不同，Triangle 滤波最接近官方压缩率），渲染结果等效。

## 5. 打印机 BJNP 行为

- 打印作业结束后，打印机会**关闭 TCP 8611 监听**（UDP 仍响应）。
- 收到新的 **UDP job-details（0x10）** 后会**重新监听** TCP 8611。
- `bjnp::PrintSession::start` 即「先 UDP job-details，再 TCP 连接」，因此能
  正常连续打印。
- 打印机刚重启、UDP 服务未就绪时会话建立超时，稍等重试即可。

## 6. 相关文档

- `docs/bjnp.md` —— BJNP 协议细节
- `docs/canon-队列配置.md` —— 队列配置与选项映射
