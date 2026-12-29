# Deploying paperline

The whole print chain (image/PDF → raster → Canon IJ → BJNP) is written in
Rust: no Canon binaries, no external filter SDK, no PPD. paperline can also
drive non-Canon printers through generic backends and filter chains.

## Recommended: use a Release package

Release packages are versioned and installable on both architectures:

- `paperline-<version>-aarch64.tar.gz`: arm64 NAS / Raspberry Pi / most ARM NAS
- `paperline-<version>-x86_64.tar.gz`: x86_64 Linux

Example with `v0.2.4` / `aarch64`:

```sh
VERSION=v0.2.4
ARCH=aarch64   # use x86_64 on an x86_64 host

curl -LO "https://github.com/linychuo/paperline/releases/download/${VERSION}/paperline-${VERSION}-${ARCH}.tar.gz"
curl -LO "https://github.com/linychuo/paperline/releases/download/${VERSION}/SHA256SUMS"

# verify only the package for your architecture
grep "paperline-${VERSION}-${ARCH}.tar.gz" SHA256SUMS | sha256sum -c -

mkdir -p paperline-dist
tar -xzf "paperline-${VERSION}-${ARCH}.tar.gz" -C paperline-dist
cd paperline-dist
sudo sh install.sh
systemctl status paperline
```

Package contents:

| File | Description |
|---|---|
| `paperline` | server binary |
| `img2raster` | PNG/JPEG → raster (RaS3) |
| `pdf2raster` | PDF → raster (PDFium) |
| `canonij` | raster → Canon IJ data |
| `bjnp` | printer discovery tool (used on first install) |
| `lib/libpdfium.so` | PDFium runtime for this architecture |
| `install.sh` | installer (run with sudo) |
| `paperline.toml` | config template |
| `paperline.service` | systemd unit |
| `README.md` | package readme |
| `VERSION` | version (e.g. `v0.2.4`) |
| `BUILD_INFO` | version / commit / target / pdfium / cargo-zigbuild |

`install.sh` discovers a Canon printer on first install; an existing
`/etc/paperline/paperline.toml` is kept and never overwritten. Use
`paperline --version` to check the installed version.

## Build from source (developers)

### Architectures and linking

- **arm64 (NAS)**: cross-compile with `scripts/build-aarch64.sh`, or run
  `cargo build --release` directly on the NAS.
- **x86_64**: use `cargo zigbuild --target x86_64-unknown-linux-musl` for the
  four static binaries and `x86_64-unknown-linux-gnu` for `pdf2raster`.
- **Do not copy binaries built on NixOS**: they may link against
  `/nix/store` glibc.

### Option A: build on the arm64 NAS (simplest)

```sh
cargo build --release --bin paperline --bin img2raster --bin canonij --bin bjnp --bin pdf2raster
# plus libpdfium.so for the target architecture
```

### Option B: cross-compile (portable)

```sh
# On NixOS, fix the rustup ld wrapper first if needed:
scripts/fix-rustup-ld-wrapper.sh

# Build all aarch64 binaries (musl static x4 + glibc pdf2raster)
scripts/build-aarch64.sh
```

- `paperline` / `img2raster` / `canonij` / `bjnp`: static musl.
- `pdf2raster`: glibc dynamic (`dlopen libpdfium.so`), deploy it together with
  `libpdfium.so`.
- NixOS needs `zig` + `cargo-zigbuild`; the script uses
  `nix-shell -p zig cargo-zigbuild` automatically.

CI builds `paperline-<version>-aarch64.tar.gz` and
`paperline-<version>-x86_64.tar.gz` on every tag, including all binaries,
`libpdfium.so`, the install script, and the config template.

## Run

```sh
paperline --version
paperline serve --config /etc/paperline
paperline check-config --config /etc/paperline
paperline list-printers --server 127.0.0.1:1631
```

## Configuration

See `docs/configuration.md` and `docs/paperline.toml.example`. Canon queue
essentials:

```toml
[server]
listen = ["*:1631"]
# pdf2raster needs libpdfium.so: put it in the standard library path or set this
filter_ld_library_path = "/opt/paperline/lib"

[[printers]]
name = "canon-g3800-paperline"
device_uri = "bjnp://192.0.2.10:8611"
filter_target = "application/vnd.canon-ij"
duplex = false             # G3800 has no duplexer; do not advertise two-sided-*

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

> To debug arm64 binaries on an x86 host, set `qemu_prefix =
> "/opt/paperline/arm64"`.

## systemd

Use `deploy/nas/paperline.service` (`install.sh` installs it to
`/etc/systemd/system/`):

```ini
[Unit]
Description=paperline print server
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/opt/paperline/paperline serve --config /etc/paperline
Restart=on-failure
RestartSec=3

User=paperline
Group=paperline
NoNewPrivileges=yes
ProtectSystem=strict
PrivateTmp=yes
PrivateDevices=yes
ProtectHome=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
LimitNOFILE=65535
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
ReadWritePaths=/var/spool/paperline

[Install]
WantedBy=multi-user.target
```

## NAS deployment (arm64)

### 1. Download the Release package

```sh
VERSION=v0.2.4
ARCH=aarch64   # use x86_64 on an x86_64 host

curl -LO "https://github.com/linychuo/paperline/releases/download/${VERSION}/paperline-${VERSION}-${ARCH}.tar.gz"
curl -LO "https://github.com/linychuo/paperline/releases/download/${VERSION}/SHA256SUMS"
grep "paperline-${VERSION}-${ARCH}.tar.gz" SHA256SUMS | sha256sum -c -
```

### 2. Install

```sh
mkdir -p paperline-dist
tar -xzf "paperline-${VERSION}-${ARCH}.tar.gz" -C paperline-dist
cd paperline-dist
sudo sh install.sh
```

On first install, `install.sh` runs `bjnp discover`: if it finds exactly one
Canon printer it fills in its IP; if it finds several it lists them; if it
finds none (or the package has no `bjnp`) it writes the template and you edit
`device_uri` manually. Set `PAPERLINE_PRINTER_IP=<ip>` to skip discovery. An
existing `/etc/paperline/paperline.toml` is kept, never overwritten.

### 3. mDNS (AirPrint discovery)

Port 5353 must be owned by paperline; if the NAS runs `avahi-daemon`, they
conflict:

```sh
sudo apt-get purge -y avahi-daemon avahi-utils   # keep the libraries for samba etc.
sudo systemctl restart paperline
```

### 4. Verify

```sh
paperline --version
systemctl status paperline
paperline list-printers --server <nas>:1631
paperline jobs --completed --server <nas>:1631
# mDNS: canon-g3800-paperline._ipp._tcp.local (with _universal subtype)
```

### 5. Version

- Release asset filename: `paperline-<version>-<arch>.tar.gz`
- Package files: `VERSION`, `BUILD_INFO`
- CLI: `paperline --version`
- Server log: `journalctl -u paperline -e` (startup line `paperline <version> starting`)
- Web UI: version in the top bar

### Build from source (optional)

See the "Build from source" section above, then copy `deploy/nas/` plus the
binaries and `lib/libpdfium.so` to the NAS and run `sudo sh install.sh`.

## Security

By default paperline listens on `*:1631` with no authentication. Anyone who
can reach port 1631 can submit/cancel jobs and see job names. At minimum, add
an ACL that allows only your LAN and localhost:

```toml
acl_order = "allow,deny"

[[server.acl]]
action = "allow"
address = "127.0.0.0/8"      # local CLI/management

[[server.acl]]
action = "allow"
address = "192.168.1.0/24"   # your LAN
```

Edit `/etc/paperline/paperline.toml`, then `sudo systemctl restart paperline`.
Upgrades keep this file, so the ACL is not overwritten. If you access
paperline from Docker/Tailscale, add those subnets too.

For remote access, enable Basic auth + TLS. Note that this project's `{SHA}`
is `base64(SHA-256(password))`, **not** `htpasswd -s` (SHA-1):

```sh
printf '%s' 'your-password' | openssl dgst -sha256 -binary | openssl base64 -A
```

Write `user:{SHA}<base64>` to `/etc/paperline/users`.

## Runtime user and permissions

`paperline.service` runs as the dedicated system user `paperline` (created by
`install.sh`) with `NoNewPrivileges`, `ProtectSystem=strict`, `PrivateTmp`,
`PrivateDevices`, `ProtectHome`, `LimitNOFILE=65535`, and other hardening.

- `/etc/paperline/paperline.toml`: `640 root:paperline` (contains
  `device_uri` and local edits, not world-readable).
- Spool `/var/spool/paperline`: owned by `paperline:paperline`.
- If you move `request_root`, update `ReadWritePaths=` in the service unit.
- Ports below 1024 are covered by `CAP_NET_BIND_SERVICE`.

`install.sh` keeps an existing `/etc/paperline/paperline.toml` on upgrades, so
local edits (including ACL rules) are preserved. If you need a new template
field, merge it manually from the package's `paperline.toml`.

## Extending to other printers

See `docs/extending.md` for backends, filter chains, per-printer capability
keys, and how to add a new transport protocol.
