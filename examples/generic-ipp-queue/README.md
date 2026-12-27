# Generic IPP/PostScript printer example

This example shows how to connect a non-Canon printer to paperline:

```
PDF / PNG / JPEG -> filter chain -> PostScript -> IPP backend
```

## 1. Install the filters

Create `/usr/local/bin/paperline-pdf2ps`:

```sh
#!/bin/sh
# stdin = PDF, stdout = PostScript
exec gs -q -dNOPAUSE -dBATCH -sDEVICE=ps2write -sOutputFile=- -
```

Create `/usr/local/bin/paperline-img2ps`:

```sh
#!/bin/sh
set -eu
tmp=$(mktemp "${TMPDIR:-/tmp}/paperline-img2ps.XXXXXX.pdf")
trap 'rm -f "$tmp"' EXIT
# ImageMagick 6: convert; ImageMagick 7: magick
convert - "$tmp"
exec gs -q -dNOPAUSE -dBATCH -sDEVICE=ps2write -sOutputFile=- "$tmp"
```

Make them executable:

```sh
chmod +x /usr/local/bin/paperline-pdf2ps /usr/local/bin/paperline-img2ps
```

## 2. Configure

Edit `paperline.toml`:

- `device_uri`: use `ipp://`, `socket://`, `lpd://`, or `usb://`.
- `filter_target`: the printer's native format (here `application/postscript`).
- `document_formats`: the input formats you want to accept.
- `color_modes`, `media_sizes`, `media_types`: optional; leave out to use the
  built-in defaults.

## 3. Run

```sh
paperline check-config --config .
paperline serve --config .
# in another terminal:
paperline print test.pdf --printer office-ipp --server 127.0.0.1:1631
```

## Filter contract

Each filter is an ordinary executable:

- stdin: source document
- stdout: destination document
- argv: `[program, job-id, user, title, copies, options, (file)]`
- `options` is a space-separated `KEY=VALUE` string. paperline passes both
  Canon/PPD-style keys and raw IPP keywords:

```
PageSize=A4 ColorModel=RGB CNGrayscale=False Duplex=None
Media=iso_a4_210x297mm ColorMode=auto Sides=one-sided
MediaType=plain MediaTypeKeyword=stationery
```

Use the raw keys (`Media`, `ColorMode`, `Sides`, `MediaTypeKeyword`) for a
generic printer; the Canon-style keys are kept for compatibility with the
bundled `img2raster` / `pdf2raster` / `canonij` filters.

## Adding a new transport

If the printer uses a protocol not listed above, add a `Backend` variant in
`src/backend.rs` (parse the URI in `from_uri`, implement `write` /
`write_file`), then rebuild. See `docs/extending.md` for details.

---

# 通用 IPP/PostScript 打印机示例

这个示例演示如何把非 Canon 打印机接入 paperline：

```
PDF / PNG / JPEG -> 过滤链 -> PostScript -> IPP 后端
```

## 1. 安装过滤器

创建 `/usr/local/bin/paperline-pdf2ps`：

```sh
#!/bin/sh
# stdin = PDF，stdout = PostScript
exec gs -q -dNOPAUSE -dBATCH -sDEVICE=ps2write -sOutputFile=- -
```

创建 `/usr/local/bin/paperline-img2ps`：

```sh
#!/bin/sh
set -eu
tmp=$(mktemp "${TMPDIR:-/tmp}/paperline-img2ps.XXXXXX.pdf")
trap 'rm -f "$tmp"' EXIT
# ImageMagick 6 用 convert，ImageMagick 7 用 magick
convert - "$tmp"
exec gs -q -dNOPAUSE -dBATCH -sDEVICE=ps2write -sOutputFile=- "$tmp"
```

赋予执行权限：

```sh
chmod +x /usr/local/bin/paperline-pdf2ps /usr/local/bin/paperline-img2ps
```

## 2. 配置

编辑 `paperline.toml`：

- `device_uri`：可用 `ipp://`、`socket://`、`lpd://`、`usb://`。
- `filter_target`：打印机的原生格式（这里是 `application/postscript`）。
- `document_formats`：希望接受的输入格式。
- `color_modes`、`media_sizes`、`media_types`：可选；不填则用内置默认值。

## 3. 运行

```sh
paperline check-config --config .
paperline serve --config .
# 另一个终端：
paperline print test.pdf --printer office-ipp --server 127.0.0.1:1631
```

## 过滤器契约

每个过滤器都是普通可执行文件：

- stdin：源文档
- stdout：目标文档
- argv：`[program, job-id, user, title, copies, options, (file)]`
- `options` 是空格分隔的 `KEY=VALUE` 串。paperline 同时传 Canon/PPD 风格和
  原始 IPP 关键字：

```
PageSize=A4 ColorModel=RGB CNGrayscale=False Duplex=None
Media=iso_a4_210x297mm ColorMode=auto Sides=one-sided
MediaType=plain MediaTypeKeyword=stationery
```

通用打印机请优先用原始关键字（`Media`、`ColorMode`、`Sides`、
`MediaTypeKeyword`）；Canon 风格键保留给自带的 `img2raster` /
`pdf2raster` / `canonij` 过滤器。

## 添加新的传输协议

如果打印机使用上面没有的协议，在 `src/backend.rs` 增加一个 `Backend` 变体
（在 `from_uri` 解析 URI，实现 `write` / `write_file`），然后重新构建。
详见 `docs/extending.md`。
