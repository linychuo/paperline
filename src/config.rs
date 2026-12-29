// SPDX-License-Identifier: GPL-2.0-or-later

//! 配置模型与 ACL 地址解析（M0）。
//!
//! 唯一配置来源是配置目录下的 `paperline.toml`（解析见 `tomlconf.rs`）。

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Printer {
    pub name: String,
    pub device_uri: Option<String>,
    pub info: Option<String>,
    pub location: Option<String>,
    pub state: String,
    pub accepting: bool,
    pub make_model: Option<String>,
    /// 过滤链的输出 MIME（默认 `application/vnd.cups-raster`）。
    /// Canon 队列设为 `application/vnd.canon-ij`。
    pub filter_target: Option<String>,
    /// 是否声明/接受自动双面。默认 `false`：Canon G3800 等机型没有
    /// 自动双面器，广播 `two-sided-*` 属于「承诺了不支持的功能」。
    pub duplex: bool,
    /// 接受的输入格式（`document-format-supported`）。默认空 = 内置列表。
    pub document_formats: Vec<String>,
    /// 默认输入格式。默认空 = 第一个 `document_formats` 或 `application/pdf`。
    pub document_format_default: Option<String>,
    /// 支持的打印颜色模式（`print-color-mode-supported`）。默认空 = 内置列表。
    pub color_modes: Vec<String>,
    /// 是否支持彩色。默认空 = 由 `color_modes` 推导。
    pub color_supported: Option<bool>,
    /// 支持的纸张尺寸（`media-supported`）。默认空 = A4/Letter。
    pub media_sizes: Vec<String>,
    /// 默认纸张尺寸。默认空 = 第一个 `media_sizes`。
    pub media_default: Option<String>,
    /// 支持的纸型（`media-type-supported`）。默认空 = 内置列表。
    pub media_types: Vec<String>,
    /// 默认纸型。默认空 = `stationery`。
    pub media_type_default: Option<String>,
    /// AirPrint URF 能力（`urf-supported`）。默认空 = 内置列表。
    pub urf_supported: Vec<String>,
}

/// 内置输入格式（与旧版硬编码列表一致，便于 Canon 队列零配置迁移）。
pub const DEFAULT_DOCUMENT_FORMATS: &[&str] = &[
    "application/pdf",
    "image/png",
    "image/jpeg",
    "image/pwg-raster",
    "image/urf",
    "application/vnd.cups-raster",
    "application/octet-stream",
];

/// 内置颜色模式。
pub const DEFAULT_COLOR_MODES: &[&str] = &[
    "auto",
    "color",
    "monochrome",
    "auto-color",
    "auto-monochrome",
];

/// 内置纸张尺寸。
pub const DEFAULT_MEDIA_SIZES: &[&str] = &["iso_a4_210x297mm", "na_letter_8.5x11in"];

/// 内置纸型。
pub const DEFAULT_MEDIA_TYPES: &[&str] =
    &["stationery", "photographic-glossy", "luster", "semigloss"];

/// 内置 AirPrint URF 能力。
pub const DEFAULT_URF_SUPPORTED: &[&str] = &["V1.4", "CP1", "W8", "PQ4", "SRGB24", "RS600", "FN3"];

impl Printer {
    /// 该队列的 IPP 地址（相对路径）。
    pub fn uri_path(&self) -> String {
        format!("/printers/{}", self.name)
    }

    /// 该打印机接受的输入格式。
    pub fn document_formats(&self) -> Vec<&str> {
        if self.document_formats.is_empty() {
            DEFAULT_DOCUMENT_FORMATS.to_vec()
        } else {
            self.document_formats.iter().map(String::as_str).collect()
        }
    }

    /// 默认输入格式。
    pub fn document_format_default(&self) -> String {
        self.document_format_default
            .clone()
            .or_else(|| self.document_formats.first().cloned())
            .unwrap_or_else(|| DEFAULT_DOCUMENT_FORMATS[0].to_string())
    }

    /// 该打印机支持的颜色模式。
    pub fn color_modes(&self) -> Vec<&str> {
        if self.color_modes.is_empty() {
            DEFAULT_COLOR_MODES.to_vec()
        } else {
            self.color_modes.iter().map(String::as_str).collect()
        }
    }

    /// 是否支持彩色（显式配置优先，否则从颜色模式推导）。
    pub fn color_supported(&self) -> bool {
        self.color_supported.unwrap_or_else(|| {
            self.color_modes()
                .iter()
                .any(|m| matches!(*m, "color" | "auto-color"))
        })
    }

    /// 该打印机支持的纸张尺寸。
    pub fn media_sizes(&self) -> Vec<&str> {
        if self.media_sizes.is_empty() {
            DEFAULT_MEDIA_SIZES.to_vec()
        } else {
            self.media_sizes.iter().map(String::as_str).collect()
        }
    }

    /// 默认纸张尺寸。
    pub fn media_default(&self) -> String {
        self.media_default
            .clone()
            .or_else(|| self.media_sizes.first().cloned())
            .unwrap_or_else(|| DEFAULT_MEDIA_SIZES[0].to_string())
    }

    /// 该打印机支持的纸型。
    pub fn media_types(&self) -> Vec<&str> {
        if self.media_types.is_empty() {
            DEFAULT_MEDIA_TYPES.to_vec()
        } else {
            self.media_types.iter().map(String::as_str).collect()
        }
    }

    /// 默认纸型。
    pub fn media_type_default(&self) -> String {
        self.media_type_default
            .clone()
            .unwrap_or_else(|| "stationery".to_string())
    }

    /// 该打印机广播的 AirPrint URF 能力。
    pub fn urf_supported(&self) -> Vec<&str> {
        if self.urf_supported.is_empty() {
            DEFAULT_URF_SUPPORTED.to_vec()
        } else {
            self.urf_supported.iter().map(String::as_str).collect()
        }
    }
}

/// 过滤链实际能处理的输入格式。
///
/// `document-format-supported` / mDNS `pdl` 必须与此一致：广播了过滤链
/// 无法转换的格式，客户端会在提交后才收到 `0x040A`。
pub fn supported_document_formats<'a>(convs: &[crate::mime::Conv], p: &'a Printer) -> Vec<&'a str> {
    let target = p
        .filter_target
        .as_deref()
        .unwrap_or("application/vnd.cups-raster");
    p.document_formats()
        .into_iter()
        .filter(|f| crate::mime::resolve(convs, f, target).is_some())
        .collect()
}

/// ACL 匹配顺序（Apache/Apache 风格语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AclOrder {
    /// 先 Allow：命中 Allow 且未被 Deny → 放行；否则拒绝。
    #[default]
    AllowDeny,
    /// 先 Deny：命中 Deny 且未被 Allow → 拒绝；否则放行。
    DenyAllow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AclAction {
    Allow,
    Deny,
}

#[derive(Debug, Clone)]
pub enum AddrSpec {
    Ip(Ipv4Addr),
    Cidr(Ipv4Addr, u8),
    All,
}

#[derive(Debug, Clone)]
pub struct AclRule {
    pub action: AclAction,
    pub spec: AddrSpec,
}

#[derive(Debug, Clone, Default)]
pub struct Config {
    /// 监听地址，例如 `127.0.0.1:631`。
    pub listen: Vec<String>,
    pub printers: Vec<Printer>,
    /// 配置中定义的过滤链（`[[filters]]`）。
    pub filter_convs: Vec<crate::mime::Conv>,
    /// 作业 spool 目录（`request_root`）。
    pub spool_dir: PathBuf,
    // ---- M7 安全 ----
    /// `auth_type = "basic"` / `"none"`。
    pub auth_type: Option<String>,
    /// `auth_user_file = "<path>"`（htpasswd 格式）。
    pub auth_user_file: Option<PathBuf>,
    /// `tls_certificate` / `tls_key`：存在则对该监听启用 TLS。
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// `QemuPrefix <path>`：运行 arm64 过滤器时的 `QEMU_LD_PREFIX`（x86 主机）。
    pub qemu_prefix: Option<String>,
    /// `FilterLdLibraryPath <path>`：过滤器进程的 `LD_LIBRARY_PATH`（如指向自带
    /// libpdfium.so 等共享库的目录）。
    pub filter_ld_library_path: Option<String>,
    /// `job_retries = <n>`：后端失败后的重试次数（默认 2）。
    pub job_retries: u32,
    /// `job_timeout = <秒>`：单个作业的最长执行时间（看门狗，默认 900）。
    pub job_timeout: u64,
    /// `bjnp_close_delay_secs = <秒>`：BJNP 作业完成后、下一份作业开始前
    /// 等待的时间（默认 15 秒），对齐上游 cups-bjnp 的 close 后延迟，避免
    /// 下一份作业立刻撞上打印机“忙”。`Some(0)` 可关闭；`None` = 默认 15 秒。
    pub bjnp_close_delay_secs: Option<u64>,
    /// 终态作业保留天数（默认 0 = 永不自动删除）。
    /// 设为 N>0 时启动清理 `finished` 超过 N 天的 Completed/Aborted/Canceled
    /// 作业的票与文档，避免 spool 无限增长。
    pub job_retention_days: u64,
    /// `MDNS On|Off`：默认 On；设为 Off 时改用外部 avahi 发 AirPrint 公告。
    pub mdns_enabled: bool,
    pub acl_order: AclOrder,
    pub acl: Vec<AclRule>,
    /// 是否出现 `<Location>` 里的 Allow/Deny 规则；未配置时 ACL 不生效（向后兼容）。
    pub acl_enabled: bool,
}

impl Default for Printer {
    fn default() -> Self {
        Self {
            name: String::new(),
            device_uri: None,
            info: None,
            location: None,
            state: "idle".into(),
            accepting: true,
            make_model: None,
            filter_target: None,
            duplex: false,
            document_formats: Vec::new(),
            document_format_default: None,
            color_modes: Vec::new(),
            color_supported: None,
            media_sizes: Vec::new(),
            media_default: None,
            media_types: Vec::new(),
            media_type_default: None,
            urf_supported: Vec::new(),
        }
    }
}

/// `listen = "*:port"` 归一化为 `0.0.0.0:port`（Rust 的 bind 不认识 `*`）。
pub fn normalize_listen(l: &str) -> String {
    if let Some(rest) = l.strip_prefix('*') {
        format!("0.0.0.0{rest}")
    } else {
        l.to_string()
    }
}

/// 加载配置：只读取 `paperline.toml`。
pub fn load(dir: &Path) -> std::io::Result<Config> {
    let toml_path = dir.join("paperline.toml");
    if toml_path.exists() {
        return crate::tomlconf::load_toml(&toml_path).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{}: {e}", toml_path.display()),
            )
        });
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("{}: paperline.toml 不存在", dir.display()),
    ))
}

/// 从 `listen` 列表里取一个 TCP 端口（供 mDNS TXT / adminurl 使用）。
pub fn listen_port(listen: &[String]) -> Option<u16> {
    for l in listen {
        if l.starts_with('/') || l.starts_with('(') {
            continue; // Unix domain socket
        }
        let port = match l.rsplit_once(':') {
            Some((_, p)) => p,
            None => l.as_str(),
        };
        if let Ok(v) = port.parse::<u16>() {
            return Some(v);
        }
    }
    None
}

/// 解析 ACL 地址项：`all`/`*`、单个 IPv4、CIDR。
pub fn parse_addr_spec(s: &str) -> Option<AddrSpec> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("all") || s == "*" {
        return Some(AddrSpec::All);
    }
    if let Some((addr, len)) = s.split_once('/') {
        let ip: Ipv4Addr = addr.parse().ok()?;
        let prefix: u8 = len.parse().ok()?;
        if prefix > 32 {
            return None;
        }
        return Some(AddrSpec::Cidr(ip, prefix));
    }
    s.parse::<Ipv4Addr>().ok().map(AddrSpec::Ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printer_capability_defaults_and_overrides() {
        let p = Printer::default();
        assert_eq!(p.document_formats(), DEFAULT_DOCUMENT_FORMATS.to_vec());
        assert_eq!(p.document_format_default(), "application/pdf");
        assert_eq!(p.color_modes(), DEFAULT_COLOR_MODES.to_vec());
        assert!(p.color_supported());
        assert_eq!(p.media_sizes(), DEFAULT_MEDIA_SIZES.to_vec());
        assert_eq!(p.media_default(), "iso_a4_210x297mm");
        assert_eq!(p.media_types(), DEFAULT_MEDIA_TYPES.to_vec());
        assert_eq!(p.media_type_default(), "stationery");
        assert_eq!(p.urf_supported(), DEFAULT_URF_SUPPORTED.to_vec());

        let p = Printer {
            document_formats: vec!["application/postscript".into()],
            color_modes: vec!["monochrome".into()],
            media_sizes: vec!["na_letter_8.5x11in".into()],
            media_types: vec!["stationery".into()],
            urf_supported: vec!["W8".into()],
            ..Default::default()
        };
        assert_eq!(p.document_format_default(), "application/postscript");
        assert!(!p.color_supported());
        assert_eq!(p.media_default(), "na_letter_8.5x11in");
        assert_eq!(p.urf_supported(), vec!["W8"]);
    }
}
