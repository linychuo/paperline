# 免打印回归：作业选项贯通

用 `file://` 后端队列验证 IPP 作业属性是否正确翻译成过滤器选项，**不用真机出纸**。
过滤链使用自研的 `img2raster` / `canonij`；队列配置 `duplex = true`，所以双面
示例能通过（真实无自动双面器的机型应设 `duplex = false`，双面会被拒绝）。

## 用法

```sh
# 1) 启动 file-q 队列（127.0.0.1:2631）
paperline serve --config examples/file-queue

# 2) 另开终端提交各种选项
P=test.png
paperline print $P --printer file-q --server 127.0.0.1:2631
paperline print $P --printer file-q --server 127.0.0.1:2631 --media-type semigloss
paperline print $P --printer file-q --server 127.0.0.1:2631 --media-type photographic-glossy --media na_letter_8.5x11in
paperline print $P --printer file-q --server 127.0.0.1:2631 --color-mode monochrome --sides two-sided-long-edge
paperline print $P --printer file-q --server 127.0.0.1:2631 --media iso_a3_297x420mm   # 期望 0x040b

# 3) 看服务端日志：每个作业都会打印下发的过滤选项
#    期望示例：
#      job 2 过滤选项: PageSize=A4 ColorModel=RGB CNGrayscale=False Duplex=None MediaType=semigloss
#      拒绝作业（0x040b）：不支持的 media: iso_a3_297x420mm
```

## 验证点

| 输入 | 期望的过滤选项 |
|---|---|
| 默认 | `PageSize=A4 ColorModel=RGB CNGrayscale=False Duplex=None` |
| `--media-type semigloss` | 追加 `MediaType=semigloss` |
| `--media-type photographic-glossy --media na_letter_8.5x11in` | `PageSize=Letter` + `MediaType=glossygold` |
| `--color-mode monochrome` | `ColorModel=Gray CNGrayscale=True` |
| `--sides two-sided-long-edge` | `Duplex=DuplexNoTumble` |
| `--media iso_a3_297x420mm` | 拒绝，IPP `0x040b` |

产物 `out.canon`（Canon IJ 数据）可用于比对不同选项的输出差异（例如不同纸型的 md5 不同）。
