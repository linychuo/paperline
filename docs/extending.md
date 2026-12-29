# Extending paperline to other printers

paperline is not Canon-only. The Canon BJNP path is one backend plus one
filter chain. The core server is generic: it accepts documents over
IPP/Web/CLI, runs a configurable filter chain, and sends the result to a
backend.

## 1. Data path

```
client (IPP / Web / CLI)
  -> job queue / spool
  -> filter chain (MIME source -> target)
  -> backend (device_uri)
  -> printer
```

Each printer has a `filter_target`: the MIME type the chain must produce.
The backend is selected by the `device_uri` scheme.

For the `ipp://` backend, `filter_target` is also sent to the remote printer as
the IPP `document-format`. Make sure it matches what the printer actually
accepts (for example `application/postscript` for a PostScript queue). The
`document-format-supported` attribute and mDNS `pdl` are computed from the
filter chain, so formats the chain cannot produce are not advertised.
`urf-supported` is advertised only when the chain supports `image/urf`.

## 2. Choose a backend

| `device_uri` | Backend | Typical use |
|---|---|---|
| `file:///path/out` | write to a file | testing / debugging |
| `socket://host:9100` | raw TCP | JetDirect, many network printers |
| `ipp://host:631/printers/q` | IPP | IPP Everywhere, most modern printers |
| `lpd://host:515/queue` | LPD (RFC 1179) | older printers |
| `usb:///dev/usb/lp0` | usblp | USB printers |
| `bjnp://host:8611` | Canon BJNP | Canon PIXMA |

If your printer speaks IPP, raw TCP, LPD, or USB, you usually need no code
change. Only the filter chain and the capability keys need to be set.

## 3. Choose a filter chain

The chain is a list of `[[filters]]` entries. Each entry is an ordinary
executable that reads stdin and writes stdout. The server picks the
lowest-cost path from the input MIME to `filter_target` (Dijkstra).

### 3.1 Pass-through (printer accepts PDF or URF)

If the printer accepts PDF or URF directly, set `filter_target` to that
format and add no filters:

```toml
[[printers]]
name = "office"
device_uri = "ipp://192.0.2.50:631/printers/office"
filter_target = "application/pdf"
document_formats = ["application/pdf"]
```

`mime::resolve` returns an empty chain when source and target are equal, so
the document is sent unchanged.

### 3.2 PostScript printer via Ghostscript

```toml
[[printers]]
name = "ps"
device_uri = "socket://192.0.2.50:9100"
filter_target = "application/postscript"
document_formats = ["application/pdf", "image/png", "image/jpeg"]

[[filters]]
source = "application/pdf"
destination = "application/postscript"
cost = 100
program = "/usr/local/bin/paperline-pdf2ps"

[[filters]]
source = "image/png"
destination = "application/postscript"
cost = 120
program = "/usr/local/bin/paperline-img2ps"

[[filters]]
source = "image/jpeg"
destination = "application/postscript"
cost = 120
program = "/usr/local/bin/paperline-img2ps"
```

See `examples/generic-ipp-queue/` for the wrapper scripts.

### 3.3 PCL printer

Use Ghostscript with a PCL device, for example:

```sh
#!/bin/sh
exec gs -q -dNOPAUSE -dBATCH -sDEVICE=ljet4 -sOutputFile=- -
```

Set `filter_target = "application/vnd.hp-PCL"` and point the filter at the
wrapper. For PCL XL / PCLm, use the `pxlmono` or `pxlcolor` device, or your
vendor's converter.

### 3.4 AirPrint / URF printer

If the printer accepts URF directly, use pass-through:

```toml
filter_target = "image/urf"
document_formats = ["image/urf"]
```

Otherwise, install a URF generator and add a filter from `application/pdf`
(or `image/pwg-raster`) to `image/urf`.

### 3.5 Vendor filter

Write a wrapper script or binary that reads stdin and writes the vendor
format. Add a `[[filters]]` entry. The wrapper can use the raw IPP keywords
in the options string (see below).

## 4. Filter contract

Each filter is an ordinary executable:

- **stdin**: source document
- **stdout**: destination document
- **argv**: `[program, job-id, user, title, copies, options, (file)]`
- **options**: a space-separated `KEY=VALUE` string. paperline passes both
  Canon/PPD-style keys and raw IPP keywords:

```
PageSize=A4 ColorModel=RGB CNGrayscale=False Duplex=None
Media=iso_a4_210x297mm ColorMode=auto Sides=one-sided
MediaType=plain MediaTypeKeyword=stationery
```

Use the raw keys (`Media`, `ColorMode`, `Sides`, `MediaTypeKeyword`) for a
generic printer. The Canon-style keys are kept for compatibility with the
bundled `img2raster` / `pdf2raster` / `canonij` filters.

- **stderr**: optional status lines. `PAGE: <pages> <copies>` is parsed for
  progress; `STATE:`, `ATTR:`, `INFO:` are logged.
- **exit code**: non-zero fails the job (and triggers the configured
  retries).

## 5. Configure capabilities

The following `[[printers]]` keys override the built-in IPP/AirPrint
attributes. Leave a key out to use the built-in default.

| Key | Built-in default | Meaning |
|---|---|---|
| `document_formats` | PDF, PNG, JPEG, PWG, URF, CUPS-raster, octet-stream | input formats (`document-format-supported`) |
| `document_format_default` | first format, or `application/pdf` | default input format |
| `color_modes` | auto, color, monochrome, auto-color, auto-monochrome | `print-color-mode-supported` |
| `color_supported` | derived from `color_modes` | `color-supported` |
| `media_sizes` | A4, Letter | `media-supported` |
| `media_default` | first media size | `media-default` |
| `media_types` | stationery, photographic-glossy, luster, semigloss | `media-type-supported` |
| `media_type_default` | `stationery` | `media-type-default` |
| `urf_supported` | V1.4, CP1, W8, PQ4, SRGB24, RS600, FN3 | AirPrint `urf-supported` |
| `duplex` | `false` | advertise automatic duplex |
| `make_model`, `info`, `location` | `IPP Everywhere`, empty | identity attributes |

The Canon example needs no changes: the built-in defaults match the Canon
G3800 behaviour.

## 6. Add a new backend

If the printer uses a protocol that paperline does not support, add a
`Backend` variant in `src/backend.rs`:

1. Add the variant to the `Backend` enum.
2. Parse the URI in `Backend::from_uri`.
3. Implement `write_cancelable` and `write_file_cancelable`.
4. Add a test with a mock server when possible.
5. Rebuild and release.

Sketch:

```rust
pub enum Backend {
    // ...
    /// MyVendor protocol: myvendor://host[:port]
    MyVendor { host: String, port: u16 },
}
```

In `from_uri`:

```rust
if let Some(rest) = uri.strip_prefix("myvendor://") {
    let (host, port) = split_host_port(rest, 9999)?;
    return Some(Backend::MyVendor { host, port });
}
```

In `write_file_cancelable`:

```rust
Backend::MyVendor { host, port } => {
    myvendor_send_file(host, *port, path, cancel.as_ref())
}
```

Stream from the file instead of reading the whole document into memory.
Check the cancellation flag in the send loop.

## 7. Add a new filter

No code change is required. Install the executable and add a `[[filters]]`
entry. If the filter needs a different option format, parse the raw IPP
keywords (`Media`, `ColorMode`, `Sides`, `MediaTypeKeyword`).

## 8. Customize IPP/AirPrint attributes

The per-printer keys above cover the common cases. For anything else, edit
`printer_attributes` and `job_presets` in `src/server.rs`.

Keep `document-format-supported` in sync with the filter chain's source
types. Advertising a format that the chain cannot convert causes the server
to reject the job at submission time.

## 9. Test

```sh
paperline check-config --config .
paperline serve --config .
paperline print test.pdf --printer <name> --server 127.0.0.1:1631
cargo test --workspace
```

Use a `file://` backend to inspect the filter output without a printer.

## 10. Examples

- `examples/generic-ipp-queue/` — PDF/PNG/JPEG → PostScript → IPP
- `examples/canonij-queue/` — Canon BJNP
- `examples/file-queue/` — no-printer regression

## 11. Code map

| Area | File |
|---|---|
| Config model / capability defaults | `src/config.rs` |
| TOML parsing | `src/tomlconf.rs` |
| Filter chain resolution | `src/mime.rs`, `src/filter.rs` |
| Backends | `src/backend.rs` |
| IPP/AirPrint attributes | `src/server.rs` |
| Canon data chain (example vendor) | `src/canon/` |
| Canon BJNP transport (example vendor) | `src/bjnp/` |
