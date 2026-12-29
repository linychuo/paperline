# Configuration reference

paperline reads a single file: `paperline.toml` in the config directory
(default `/etc/paperline`). Validate it with:

```sh
paperline check-config --config /etc/paperline
```

A complete annotated example is in `docs/paperline.toml.example`.

## `[server]`

| Key | Default | Description |
|---|---|---|
| `listen` | `["127.0.0.1:1631"]` | Listen addresses. Use `["*:1631"]` for all interfaces (normalized to `0.0.0.0:1631`). |
| `request_root` | `/var/spool/paperline` | Spool directory for jobs, documents, and preferences. |
| `mdns` | `true` | Publish AirPrint/mDNS. Set `false` to use an external avahi daemon. |
| `job_retries` | `2` | Backend retries after a failure. |
| `job_timeout` | `900` | Per-job watchdog in seconds; `0` disables it. |
| `bjnp_close_delay_secs` | `15` | After a BJNP job closes, wait this long before starting the next job so the printer can finish/eject. `0` disables the wait. |
| `job_retention_days` | `0` | Delete terminal jobs older than N days; `0` keeps them forever. |
| `qemu_prefix` | unset | `QEMU_LD_PREFIX` for running arm64 filters on an x86 host. |
| `filter_ld_library_path` | unset | `LD_LIBRARY_PATH` for filter processes (e.g. `/opt/paperline/lib` for `libpdfium.so`). |
| `acl_order` | `allow,deny` | ACL order: `allow,deny` or `deny,allow`. |

### `[[server.acl]]`

ACL rules are applied to every HTTP request (IPP and Web). With
`acl_order = "allow,deny"`, a source that matches no rule is denied.

| Key | Description |
|---|---|
| `action` | `allow` or `deny`. |
| `address` | `all`, a single IPv4 address, or a CIDR (e.g. `192.168.1.0/24`). |

Minimal example (localhost + LAN only):

```toml
acl_order = "allow,deny"

[[server.acl]]
action = "allow"
address = "127.0.0.0/8"      # local CLI/management

[[server.acl]]
action = "allow"
address = "192.168.1.0/24"   # your LAN
```

If you access paperline from Docker/Tailscale, add those subnets too.

## `[server.security]`

| Key | Description |
|---|---|
| `auth_type` | `none` (default) or `basic`. |
| `auth_user_file` | htpasswd-style file. **Only `{SHA}` is supported, and it means `base64(SHA-256(password))`, not `htpasswd -s` (SHA-1).** |
| `tls_certificate` | TLS certificate path. If set, TLS is required. |
| `tls_key` | TLS private key path. |

Generate a `{SHA}` entry:

```sh
printf '%s' 'your-password' | openssl dgst -sha256 -binary | openssl base64 -A
```

Write `user:{SHA}<base64>` to the user file, e.g.
`/etc/paperline/users`.

## `[[printers]]`

| Key | Default | Description |
|---|---|---|
| `name` | required | Printer/queue name (used in URIs and CLI). |
| `device_uri` | unset | Backend URI: `file://`, `socket://`, `ipp://`, `lpd://`, `usb://`, `bjnp://`. |
| `info` | empty | `printer-info` text. |
| `location` | empty | `printer-location` text. |
| `state` | `idle` | `idle`, `processing`, or `stopped`. |
| `accepting` | `true` | Whether the queue accepts jobs. |
| `make_model` | `IPP Everywhere` | `printer-make-and-model` text. |
| `filter_target` | `application/vnd.cups-raster` | MIME type the filter chain must produce. |
| `duplex` | `false` | Advertise automatic duplex. |
| `document_formats` | built-in list | Candidate input formats; intersected with the filter chain for `document-format-supported` / mDNS `pdl`. |
| `document_format_default` | first supported format / `application/pdf` | Default input format; falls back to the first supported format. |
| `color_modes` | built-in list | `print-color-mode-supported`. |
| `color_supported` | derived from `color_modes` | `color-supported`. |
| `media_sizes` | A4, Letter | `media-supported`. |
| `media_default` | first media size | `media-default`. |
| `media_types` | built-in list | `media-type-supported`. |
| `media_type_default` | `stationery` | `media-type-default`. |
| `urf_supported` | built-in list | AirPrint `urf-supported` (IPP and mDNS). |

Built-in defaults:

- `document_formats`: `application/pdf`, `image/png`, `image/jpeg`,
  `image/pwg-raster`, `image/urf`, `application/vnd.cups-raster`,
  `application/octet-stream`.
- `color_modes`: `auto`, `color`, `monochrome`, `auto-color`,
  `auto-monochrome`.
- `media_sizes`: `iso_a4_210x297mm`, `na_letter_8.5x11in`.
- `media_types`: `stationery`, `photographic-glossy`, `luster`, `semigloss`.
- `urf_supported`: `V1.4`, `CP1`, `W8`, `PQ4`, `SRGB24`, `RS600`, `FN3`.

Leave a key out to use the built-in default. The built-in
`document_formats` list is only a candidate set: paperline intersects it with
the filter chain before advertising `document-format-supported` or mDNS `pdl`,
so formats without a filter are not promised to clients.

The Canon example needs no changes. For a non-Canon printer, override the keys
that differ; see `docs/extending.md`.

## `[[filters]]`

Each entry is one step in the filter chain. The server finds the lowest-cost
path from the input MIME to the printer's `filter_target` (Dijkstra).

| Key | Description |
|---|---|
| `source` | Source MIME type. |
| `destination` | Destination MIME type. |
| `cost` | Cost; lower is preferred. Default `0`. |
| `program` | Executable path. |

Filter contract:

- stdin: source document
- stdout: destination document
- argv: `[program, job-id, user, title, copies, options, (file)]`
- `options`: space-separated `KEY=VALUE` string. paperline passes both
  Canon/PPD-style keys and raw IPP keywords:

```
PageSize=A4 ColorModel=RGB CNGrayscale=False Duplex=None
Media=iso_a4_210x297mm ColorMode=auto Sides=one-sided
MediaType=plain MediaTypeKeyword=stationery
```

- stderr: optional status lines. `PAGE: <pages> <copies>` is parsed for
  progress; `STATE:`, `ATTR:`, `INFO:` are logged.
- exit code: non-zero fails the job (and triggers retries).

## Examples

### Canon BJNP

```toml
[[printers]]
name = "canon-g3800-paperline"
device_uri = "bjnp://192.0.2.10:8611"
filter_target = "application/vnd.canon-ij"
duplex = false

[[filters]]
source = "image/png"
destination = "application/vnd.cups-raster"
program = "/opt/paperline/img2raster"

[[filters]]
source = "image/jpeg"
destination = "application/vnd.cups-raster"
program = "/opt/paperline/img2raster"

[[filters]]
source = "application/pdf"
destination = "application/vnd.cups-raster"
program = "/opt/paperline/pdf2raster"

[[filters]]
source = "application/vnd.cups-raster"
destination = "application/vnd.canon-ij"
program = "/opt/paperline/canonij"
```

### Generic IPP/PostScript printer

See `examples/generic-ipp-queue/` for a complete example with wrapper
scripts. The key idea:

```toml
[[printers]]
name = "office-ipp"
device_uri = "ipp://192.0.2.50:631/printers/office"
filter_target = "application/postscript"
document_formats = ["application/pdf", "image/png", "image/jpeg"]

[[filters]]
source = "application/pdf"
destination = "application/postscript"
program = "/usr/local/bin/paperline-pdf2ps"
```

## Notes

- `document-format-supported` is computed as the intersection of the printer's
  configured formats and the formats the filter chain can actually convert.
  mDNS `pdl` uses the same list, so a format the chain cannot convert is never
  advertised. Advertising it anyway would make clients fail at submission time
  with `0x040A`.
- `urf-supported` in mDNS comes from the per-printer `urf_supported` list, but
  it is only advertised when the filter chain supports `image/urf`. Likewise,
  `print-quality` and `printer-resolution` are not advertised because the
  current filters do not consume them.
- `media-col` supports `media-size`, `media-source`, and `media-type`.
  Unsupported `media-size` values are rejected with `0x040B` instead of
  silently falling back to A4.
- `Get-Printers` returns `device-uri`; the Web UI also shows it. Use ACL/Basic
  if that is sensitive on your network.
- Filter-side limits: `img2raster` rejects images larger than 20000×20000,
  `pdf2raster` caps rendering to the target page size, and `tocnpwg` rejects a
  single page whose output would exceed 512MB.
- `install.sh` keeps an existing `/etc/paperline/paperline.toml` on upgrades,
  so local edits (including ACL rules) are preserved.
