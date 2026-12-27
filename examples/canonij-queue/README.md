# 自研 Canon 生成链队列

全自研链：**PNG/JPEG/PDF → 自研光栅化 → 自研 `canonij` → BJNP**，
零 Canon 二进制、零外部过滤器 SDK、零 PPD：

```
PNG/JPEG → img2raster ─┐
PDF      → pdf2raster ─┴→ raster → canonij(自研) → bjnp:// → 打印机
```

`canonij` 的 Canon IJ XML/PWG 与官方链逐字节一致（仅 BJL 块内动态时间戳不同），
见 `docs/自研-Canon-数据生成.md`。

## 部署

1. 构建并安装四个二进制：
   ```sh
   cargo build --release --bin paperline --bin img2raster --bin pdf2raster --bin canonij
   sudo install -m755 target/release/{paperline,img2raster,pdf2raster,canonij} /opt/paperline/
   # pdf2raster 需要 libpdfium.so（见 docs/部署.md）
   ```
2. 按实际路径/地址改 `paperline.toml`（`filter_ld_library_path` / `device_uri`）。
3. 启动：`paperline serve --config examples/canonij-queue`
4. 打印：`paperline print test.png --printer canon-g3800-paperline`

## 说明

- `canonij` 读取 argv[5] 选项：`PageSize=A4|Letter`、`MediaType=plain|semigloss|...`、
  `CNGrayscale=True|False`，缺省按 A4 内置打印区。
- 支持多页 PDF：逐页光栅化并拼接多页 PWG。
