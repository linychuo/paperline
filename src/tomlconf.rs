// SPDX-License-Identifier: GPL-2.0-or-later

//! `paperline.toml` 配置解析（现代格式，单文件）。
//!
//! 结构见 `docs/paperline.toml.example`。唯一配置来源是配置目录下的
//! `paperline.toml`，解析入口见 [`crate::config::load`]。

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::config::{parse_addr_spec, AclAction, AclOrder, AclRule, Config, Printer};
use crate::mime::Conv;

#[derive(Deserialize, Default)]
#[serde(default)]
struct FileToml {
    server: ServerToml,
    printers: Vec<PrinterToml>,
    filters: Vec<FilterToml>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ServerToml {
    listen: Vec<String>,
    request_root: Option<String>,
    mdns: Option<bool>,
    job_retries: Option<u32>,
    job_timeout: Option<u64>,
    bjnp_close_delay_secs: Option<u64>,
    job_retention_days: Option<u64>,
    qemu_prefix: Option<String>,
    filter_ld_library_path: Option<String>,
    security: SecurityToml,
    acl: Vec<AclToml>,
    acl_order: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SecurityToml {
    auth_type: Option<String>,
    auth_user_file: Option<String>,
    tls_certificate: Option<String>,
    tls_key: Option<String>,
}

#[derive(Deserialize)]
struct AclToml {
    action: String,
    address: String,
}

#[derive(Deserialize)]
struct PrinterToml {
    name: String,
    #[serde(default)]
    device_uri: Option<String>,
    #[serde(default)]
    info: Option<String>,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    accepting: Option<bool>,
    #[serde(default)]
    make_model: Option<String>,
    #[serde(default)]
    filter_target: Option<String>,
    #[serde(default)]
    duplex: Option<bool>,
    #[serde(default)]
    document_formats: Vec<String>,
    #[serde(default)]
    document_format_default: Option<String>,
    #[serde(default)]
    color_modes: Vec<String>,
    #[serde(default)]
    color_supported: Option<bool>,
    #[serde(default)]
    media_sizes: Vec<String>,
    #[serde(default)]
    media_default: Option<String>,
    #[serde(default)]
    media_types: Vec<String>,
    #[serde(default)]
    media_type_default: Option<String>,
    #[serde(default)]
    urf_supported: Vec<String>,
}

#[derive(Deserialize)]
struct FilterToml {
    source: String,
    destination: String,
    #[serde(default)]
    cost: Option<i32>,
    program: String,
}

impl From<PrinterToml> for Printer {
    fn from(t: PrinterToml) -> Self {
        Printer {
            name: t.name,
            device_uri: t.device_uri,
            info: t.info,
            location: t.location,
            state: t.state.unwrap_or_else(|| "idle".into()),
            accepting: t.accepting.unwrap_or(true),
            make_model: t.make_model,
            filter_target: t.filter_target,
            duplex: t.duplex.unwrap_or(false),
            document_formats: t.document_formats,
            document_format_default: t.document_format_default,
            color_modes: t.color_modes,
            color_supported: t.color_supported,
            media_sizes: t.media_sizes,
            media_default: t.media_default,
            media_types: t.media_types,
            media_type_default: t.media_type_default,
            urf_supported: t.urf_supported,
        }
    }
}

impl From<FilterToml> for Conv {
    fn from(t: FilterToml) -> Self {
        Conv {
            src: t.source.to_ascii_lowercase(),
            dst: t.destination.to_ascii_lowercase(),
            cost: t.cost.unwrap_or(0),
            program: t.program,
        }
    }
}

/// 解析 `paperline.toml`。
#[allow(clippy::field_reassign_with_default)]
pub fn load_toml(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let f: FileToml = toml::from_str(&text).map_err(|e| e.to_string())?;

    let mut cfg = Config::default();
    cfg.listen = f
        .server
        .listen
        .iter()
        .map(|l| crate::config::normalize_listen(l))
        .collect();
    if let Some(root) = f.server.request_root {
        cfg.spool_dir = PathBuf::from(root);
    }
    cfg.mdns_enabled = f.server.mdns.unwrap_or(true);
    cfg.job_retries = f.server.job_retries.unwrap_or(2);
    cfg.job_timeout = f.server.job_timeout.unwrap_or(900);
    cfg.bjnp_close_delay_secs = f.server.bjnp_close_delay_secs;
    cfg.job_retention_days = f.server.job_retention_days.unwrap_or(0);
    cfg.qemu_prefix = f.server.qemu_prefix;
    cfg.filter_ld_library_path = f.server.filter_ld_library_path;
    cfg.auth_type = f.server.security.auth_type;
    cfg.auth_user_file = f.server.security.auth_user_file.map(PathBuf::from);
    cfg.tls_cert = f.server.security.tls_certificate.map(PathBuf::from);
    cfg.tls_key = f.server.security.tls_key.map(PathBuf::from);

    // `acl_order` 未配置时默认 allow,deny；显式给出 deny,allow 时不能一律当成
    // allow,deny，否则语义静默反转。
    cfg.acl_order = match f.server.acl_order.as_deref() {
        None => AclOrder::AllowDeny,
        Some(s) => match s.to_ascii_lowercase().as_str() {
            "allow,deny" | "allowdeny" => AclOrder::AllowDeny,
            "deny,allow" | "denyallow" => AclOrder::DenyAllow,
            other => return Err(format!("未知 ACL order: {other}")),
        },
    };
    for a in f.server.acl {
        let action = match a.action.to_ascii_lowercase().as_str() {
            "allow" => AclAction::Allow,
            "deny" => AclAction::Deny,
            other => return Err(format!("未知 ACL action: {other}")),
        };
        match parse_addr_spec(&a.address) {
            Some(spec) => {
                cfg.acl_enabled = true;
                cfg.acl.push(AclRule { action, spec });
            }
            None => return Err(format!("无法识别的 ACL 地址: {}", a.address)),
        }
    }

    cfg.printers = f.printers.into_iter().map(Printer::from).collect();
    cfg.filter_convs = f.filters.into_iter().map(Conv::from).collect();

    if cfg.listen.is_empty() {
        // 与 CLI 默认值和文档保持一致；631 需要特权端口，默认部署用 1631。
        cfg.listen.push("127.0.0.1:1631".into());
    }
    if cfg.spool_dir.as_os_str().is_empty() {
        cfg.spool_dir = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("spool");
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[server]
listen = ["*:1631"]
request_root = "/tmp/paperline-spool"
mdns = true
job_retries = 3
job_timeout = 120
qemu_prefix = "/opt/paperline/arm64"
acl_order = "deny,allow"

[server.security]
auth_type = "basic"
auth_user_file = "/etc/paperline/users"

[[server.acl]]
action = "allow"
address = "192.0.2.0/24"

[[printers]]
name = "canon-g3800-paperline"
device_uri = "bjnp://192.0.2.10:8611"
filter_target = "application/vnd.canon-ij"
accepting = true
document_formats = ["application/pdf", "application/postscript"]
document_format_default = "application/postscript"
color_modes = ["monochrome"]
media_sizes = ["na_letter_8.5x11in"]
media_types = ["stationery"]
urf_supported = ["W8"]

[[filters]]
source = "image/png"
destination = "application/vnd.cups-raster"
cost = 100
program = "/opt/paperline/img2raster"
"#;

    #[test]
    fn parse_sample() {
        let mut p = std::env::temp_dir();
        p.push(format!("paperline-test-{}.toml", std::process::id()));
        std::fs::write(&p, SAMPLE).unwrap();
        let cfg = load_toml(&p).unwrap();
        let _ = std::fs::remove_file(&p);

        assert_eq!(cfg.listen, vec!["0.0.0.0:1631"]);
        assert_eq!(cfg.job_retries, 3);
        assert_eq!(cfg.job_timeout, 120);
        assert_eq!(cfg.qemu_prefix.as_deref(), Some("/opt/paperline/arm64"));
        assert_eq!(cfg.auth_type.as_deref(), Some("basic"));
        assert!(cfg.mdns_enabled);
        assert_eq!(cfg.acl.len(), 1);
        assert!(cfg.acl_enabled);
        assert_eq!(cfg.acl_order, AclOrder::DenyAllow);
        assert_eq!(cfg.printers.len(), 1);
        let pr = &cfg.printers[0];
        assert_eq!(pr.name, "canon-g3800-paperline");
        assert_eq!(
            pr.filter_target.as_deref(),
            Some("application/vnd.canon-ij")
        );
        assert!(pr.accepting);
        assert_eq!(
            pr.document_formats,
            vec!["application/pdf", "application/postscript"]
        );
        assert_eq!(
            pr.document_format_default.as_deref(),
            Some("application/postscript")
        );
        assert_eq!(pr.color_modes, vec!["monochrome"]);
        assert_eq!(pr.media_sizes, vec!["na_letter_8.5x11in"]);
        assert_eq!(pr.media_types, vec!["stationery"]);
        assert_eq!(pr.urf_supported, vec!["W8"]);
        assert_eq!(cfg.filter_convs.len(), 1);
        assert_eq!(cfg.filter_convs[0].src, "image/png");
    }

    #[test]
    fn default_listen_is_1631() {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "paperline-default-listen-{}.toml",
            std::process::id()
        ));
        std::fs::write(&p, "").unwrap();
        let cfg = load_toml(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(cfg.listen, vec!["127.0.0.1:1631"]);
    }

    #[test]
    fn unknown_acl_action_is_error() {
        let mut p = std::env::temp_dir();
        p.push(format!("paperline-bad-{}.toml", std::process::id()));
        std::fs::write(
            &p,
            "[[server.acl]]\naction = \"maybe\"\naddress = \"all\"\n",
        )
        .unwrap();
        assert!(load_toml(&p).is_err());
        let _ = std::fs::remove_file(&p);
    }
}
