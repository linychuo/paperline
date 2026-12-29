# paperline

[![CI](https://github.com/linychuo/paperline/actions/workflows/ci.yml/badge.svg)](https://github.com/linychuo/paperline/actions/workflows/ci.yml)

English | [简体中文](README.zh-CN.md)

A **lightweight print server** written in Rust: a single crate with a compact
IPP/AirPrint server, a configurable filter pipeline, and a Canon BJNP direct
backend. It can also drive non-Canon printers through generic backends
(IPP/socket/LPD/USB) and custom filters. The goal is **zero external print
service dependencies** while printing the right content to LAN printers.

## Supported printers

- **Canon PIXMA (BJNP)**: `bjnp://` direct, with the built-in Canon IJ/PWG
  data chain (e.g. G3800).
- **Other printers**: use the `ipp://`, `socket://`, `lpd://`, or `usb://`
  backend plus a `[[filters]]` chain that converts PDF/PNG/JPEG to the
  printer's native format (PostScript, PCL, URF, PWG, ...). No code change is
  needed; add a `Backend` variant only for a new transport protocol.
- Extension guide: `docs/extending.md` ([中文](docs/扩展其他打印机.md)).

## Features

- **Rust print chain**: PNG/JPEG/PDF → Rust rasterization → Canon IJ XML/PWG
  (GPL reference implementation) → BJNP. **No Canon binaries, no external
  filter SDK, no PPD.**
- **AirPrint / IPP Everywhere**: self-contained mDNS (`_ipp._tcp` +
  `_universal` subtype), AirPrint TXT attributes (URF when the filter chain
  supports `image/urf`), works with iPhone.
- **Multi-page documents**: PDF rendered page by page, multi-page raster/PWG
  (`page_num` increments).
- **Async job queue**: persistence, crash recovery, watchdog, retries, copies.
- **Per-user print preferences**: remembers color/copies/media/media-type/
  sides and uses them as the next print dialog defaults.
- **Robustness and security**: request-size limits, recursion limits, atomic
  persistence, ACL/Basic/TLS, filter write-failure detection, cross-printer
  isolation, duplicate-submit protection.
- **Bilingual Web UI**: automatically follows the browser/system language,
  with a manual language switcher.
- **Versioned release packages**: aarch64 and x86_64 tarballs with an install
  script, systemd unit, config template, `VERSION`, and `BUILD_INFO`.

## Structure

| Path | Contents |
|---|---|
| `src/` | server: config / IPP / AirPrint (mDNS) / filter pipeline / backends / async queue + watchdog / CLI/Web / ACL/TLS / LPD client |
| `src/bjnp/` | Canon BJNP transport (reference: `cups-bjnp`): discovery / identity / status / print session + mock printer |
| `src/canon/` | Canon data chain (reference: `cnijfilter2`/`tocnpwg`): raster parsing, PWG header, Canon PackBits, Canon IJ XML |
| `src/prefs.rs` | per-user print preferences (`prefs.toml`) |
| `src/bin/` | `paperline` + `bjnp` discovery tool + filters (`img2raster`/`pdf2raster`/`canonij`) + dev tools (`mkpwg`/`mkcanon`) |
| `docs/` | deployment, configuration, protocol, architecture, and extension docs |
| `examples/` | example configs; `generic-ipp-queue/` for non-Canon printers, `file-queue/` for no-printer regression |
| `deploy/nas/` | release package layout (binaries + systemd + install script) |

## Quick start

```sh
# 1) write paperline.toml (see docs/configuration.md / docs/deploy.md)

# 2) start the server and print
cargo run -- serve --config <config-dir>
cargo run -- print test.png --printer canon-g3800-paperline

# discover a printer (optional)
cargo run --bin bjnp -- discover
```

## Release packages

Tagging a release builds versioned installers; download them from
[Releases](https://github.com/linychuo/paperline/releases):

- `paperline-<version>-aarch64.tar.gz`: arm64 NAS / Raspberry Pi
- `paperline-<version>-x86_64.tar.gz`: x86_64 Linux

Install:

```sh
mkdir -p paperline-dist
tar -xzf paperline-v0.1.0-aarch64.tar.gz -C paperline-dist
cd paperline-dist
sudo sh install.sh
```

The package includes the binaries, `lib/libpdfium.so`, `install.sh`, the
config template, the systemd unit, `VERSION`, and `BUILD_INFO`. Use
`paperline --version` to check the installed version.

## Releasing a new version

```sh
git tag v0.1.1
git push origin v0.1.1
```

The Release workflow builds the aarch64/x86_64 packages and creates the
GitHub Release automatically.

## Version

You can see the installed version in several places:

- Release asset filename: `paperline-v0.2.5-aarch64.tar.gz`
- Package files: `VERSION` and `BUILD_INFO` (version, commit, target)
- CLI: `paperline --version`
- Server log: `journalctl -u paperline -e` (startup line `paperline 0.2.5 starting`)
- Web UI: the version is shown in the top bar

## Documentation

- `docs/deploy.md` — **deployment (start here)**
- `docs/extending.md` — **non-Canon printers / extension guide (start here)**
- `docs/configuration.md` — configuration reference
- `docs/paperline.toml.example` — configuration example (Chinese comments)
- `docs/canon-队列配置.md` (Chinese) — Canon queue details
- `docs/server.md` (Chinese) — architecture, IPP attributes, CLI/Web, limitations
- `docs/bjnp.md` (Chinese) — Canon BJNP protocol and implementation
- `docs/自研-Canon-数据生成.md` (Chinese) — Canon data chain and validation
- `examples/generic-ipp-queue/` — non-Canon printer example
- `examples/file-queue/` — **no-printer regression**: verifies job options

## License

**GPL-2.0-or-later**. This project references the public implementations and
protocol behaviour of [cups-bjnp](https://sourceforge.net/projects/cups-bjnp/)
and Canon `cnijfilter2` (`tocnpwg` / `rastertocanonij`); it does not include
Canon proprietary binaries, filter SDKs, or PPDs. See [`LICENSE`](LICENSE)
and [`NOTICE`](NOTICE).
