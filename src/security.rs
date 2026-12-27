// SPDX-License-Identifier: GPL-2.0-or-later

//! 访问控制（M7）：IP ACL + HTTP Basic 认证。
//!
//! ACL 语义（Apache/Apache 风格）：
//! - `Order allow,deny`：命中任一 Allow 且未命中任何 Deny → 放行；否则拒绝。
//! - `Order deny,allow`：命中任一 Deny 且未命中任何 Allow → 拒绝；否则放行。
//! - 没有任何规则时：**全部拒绝**（白名单默认收紧，避免误暴露）。
//!
//! 认证：简单 htpasswd 格式，支持 `{SHA}`，但这里的 `{SHA}` 是
//! `base64(SHA-256(password))`，**不是** `htpasswd -s` 的 SHA-1。
//! 生成：`printf '%s' 'password' | openssl dgst -sha256 -binary | openssl base64 -A`
//! 其它 scheme（如 `$apr1$`、标准 `{SHA}` SHA-1）视为不可验证。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

use base64::Engine as _;
use sha2::{Digest, Sha256};

use crate::config::{AclAction, AclOrder, AclRule, AddrSpec};

#[derive(Debug, Clone, Default)]
pub struct Acl {
    enabled: bool,
    order: AclOrder,
    rules: Vec<AclRule>,
}

impl Acl {
    pub fn new(enabled: bool, order: AclOrder, rules: Vec<AclRule>) -> Self {
        Self {
            enabled,
            order,
            rules,
        }
    }

    /// 未配置 `<Location>` 规则时不生效（向后兼容：旧配置行为不变）。
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 判定某 IP 是否允许访问。
    pub fn allows(&self, ip: IpAddr) -> bool {
        if !self.enabled {
            return true;
        }
        // 启用 ACL 但没有任何规则：默认全部拒绝（白名单收紧），
        // 与模块注释一致，不能因 order 不同而放行。
        if self.rules.is_empty() {
            return false;
        }
        // 监听 `[::]` 时 IPv4 对端会呈现为 `::ffff:a.b.c.d`；归一化后再匹配，
        // 否则 IPv4 ACL 规则全部失效（DenyAllow 下等于放行）。
        let ip = match ip {
            IpAddr::V6(v6) => v6
                .to_ipv4_mapped()
                .map(IpAddr::V4)
                .unwrap_or(IpAddr::V6(v6)),
            other => other,
        };
        let mut allow = false;
        let mut deny = false;
        for r in &self.rules {
            if r.spec.matches(ip) {
                match r.action {
                    AclAction::Allow => allow = true,
                    AclAction::Deny => deny = true,
                }
            }
        }
        match self.order {
            AclOrder::AllowDeny => allow && !deny,
            AclOrder::DenyAllow => !(deny && !allow),
        }
    }
}

impl AddrSpec {
    fn matches(&self, ip: IpAddr) -> bool {
        // 规则只配置 IPv4；IPv4-mapped IPv6 归一化后比较。
        let ip = match ip {
            IpAddr::V6(v6) => v6
                .to_ipv4_mapped()
                .map(IpAddr::V4)
                .unwrap_or(IpAddr::V6(v6)),
            other => other,
        };
        match self {
            AddrSpec::All => true,
            AddrSpec::Ip(v4) => ip == IpAddr::V4(*v4),
            AddrSpec::Cidr(net, prefix) => {
                let IpAddr::V4(addr) = ip else {
                    return false;
                };
                if *prefix == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - prefix);
                let net_u = u32::from(*net) & mask;
                let addr_u = u32::from(addr) & mask;
                net_u == addr_u
            }
        }
    }
}

/// 一条 htpasswd 记录。
#[derive(Debug, Clone)]
struct Entry {
    scheme: String,
    data: String,
}

#[derive(Debug, Clone, Default)]
pub struct Authenticator {
    users: HashMap<String, Entry>,
    enabled: bool,
}

impl Authenticator {
    /// 未配置 `auth_user_file` / `auth_type` 时处于关闭状态。
    pub fn disabled() -> Self {
        Self::default()
    }

    /// 由配置构造。先判 `auth_type`，避免「配了 basic 但漏 `auth_user_file`」
    /// 时静默禁用且无任何提示。
    pub fn from_config(auth_type: &Option<String>, file: &Option<std::path::PathBuf>) -> Self {
        match auth_type.as_deref().map(|s| s.to_ascii_lowercase()) {
            Some(t) if t.as_str() == "basic" => {
                let Some(file) = file else {
                    eprintln!(
                        "paperline: 配置了 auth_type = \"basic\" 但缺少 auth_user_file；\
                         认证未启用，请修正配置"
                    );
                    return Self::disabled();
                };
                Self::load(file)
            }
            // `auth_type = "none"` 的语义是「关闭认证」，不能因为提供了
            // `auth_user_file` 就强制启用 basic（旧实现语义反转）。
            Some(t) if t.as_str() == "none" => {
                eprintln!("paperline: auth_type = none，认证已关闭");
                Self::disabled()
            }
            Some(t) => {
                eprintln!("paperline: 不支持的 auth_type {t}（仅 basic/none）；不启用认证");
                Self::disabled()
            }
            None => {
                if file.is_some() {
                    eprintln!(
                        "paperline: 指定了 auth_user_file 但缺 auth_type = basic；不启用认证"
                    );
                }
                Self::disabled()
            }
        }
    }

    pub fn load(file: &Path) -> Self {
        let text = match std::fs::read_to_string(file) {
            Ok(t) => t,
            Err(e) => {
                // fail-closed：配置了 Basic 但文件不可读时拒绝一切请求，
                // 与「空文件」语义一致；绝不能静默关闭认证。
                eprintln!(
                    "paperline: 读取认证文件 {} 失败: {e}；Basic 认证将拒绝所有请求",
                    file.display()
                );
                return Self {
                    users: HashMap::new(),
                    enabled: true,
                };
            }
        };
        let mut users = HashMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((user, cred)) = line.split_once(':') else {
                continue;
            };
            let (scheme, data) = if let Some(rest) = cred.strip_prefix('{') {
                // {SHA}xxxx
                match rest.split_once('}') {
                    Some((sch, d)) => (format!("{{{sch}}}"), d.to_string()),
                    None => (cred.to_string(), String::new()),
                }
            } else {
                (cred.to_string(), String::new())
            };
            users.insert(user.to_string(), Entry { scheme, data });
        }
        if users.is_empty() {
            // 配置了 auth_type = basic 却没有有效用户：必须 fail-closed（拒绝所有
            // 请求），不能静默 fail-open，否则管理员以为启用了认证。
            eprintln!("paperline: 认证文件里没有有效用户；Basic 认证将拒绝所有请求");
        } else {
            eprintln!("paperline: 已加载 {} 个认证用户", users.len());
        }
        Self {
            users,
            enabled: true,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 校验 `Authorization` 头并返回已认证用户名。
    /// 未启用认证时返回 `None`（表示「无认证身份」，调用方不应据此限制访问）。
    pub fn verify_user(&self, header: Option<&str>) -> Option<String> {
        if !self.is_enabled() {
            return None;
        }
        let h = header?;
        let (scheme, b64) = h.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("Basic") {
            return None;
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .ok()?;
        let pairs = String::from_utf8(decoded).ok()?;
        let (user, pass) = pairs.split_once(':')?;
        let e = self.users.get(user)?;
        if !e.scheme.eq_ignore_ascii_case("{SHA}") {
            return None;
        }
        let mut hasher = Sha256::new();
        hasher.update(pass.as_bytes());
        let digest = hasher.finalize();
        let expected = base64::engine::general_purpose::STANDARD.encode(digest);
        if constant_time_eq(expected.as_bytes(), e.data.as_bytes()) {
            Some(user.to_string())
        } else {
            None
        }
    }

    /// 校验 `Authorization` 头。`None` 表示未提供。
    pub fn verify(&self, header: Option<&str>) -> bool {
        if !self.is_enabled() {
            return true;
        }
        let Some(h) = header else { return false };
        // RFC 7617：scheme 不区分大小写（`Basic` / `basic` / `BASIC`）。
        let Some((scheme, b64)) = h.split_once(' ') else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("Basic") {
            return false;
        };
        let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else {
            return false;
        };
        let Ok(pairs) = String::from_utf8(decoded) else {
            return false;
        };
        let Some((user, pass)) = pairs.split_once(':') else {
            return false;
        };
        match self.users.get(user) {
            Some(e) if e.scheme.eq_ignore_ascii_case("{SHA}") => {
                let mut hasher = Sha256::new();
                hasher.update(pass.as_bytes());
                let digest = hasher.finalize();
                let expected = base64::engine::general_purpose::STANDARD.encode(digest);
                constant_time_eq(expected.as_bytes(), e.data.as_bytes())
            }
            _ => false,
        }
    }
}

/// 常数时间比较，避免按字节短路泄露。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    // 长度差也并入比较，避免提前返回；哈希 base64 长度固定，泄露有限。
    let mut diff = (a.len() ^ b.len()) as u8;
    let n = a.len().max(b.len());
    for i in 0..n {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

pub fn peer_ip(peer: IpAddr) -> Ipv4Addr {
    match peer {
        IpAddr::V4(v) => v,
        IpAddr::V6(v) => v.to_ipv4_mapped().unwrap_or(Ipv4Addr::UNSPECIFIED),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acl_allow_then_deny() {
        use crate::config::*;
        // 常见写法：Order allow,deny + 仅 Allow 子网 ⇒ 其余全部拒绝。
        let acl = Acl::new(
            true,
            AclOrder::AllowDeny,
            vec![AclRule {
                action: AclAction::Allow,
                spec: AddrSpec::Cidr("192.0.2.0".parse().unwrap(), 24),
            }],
        );
        assert!(acl.allows("192.0.2.98".parse().unwrap()));
        assert!(!acl.allows("10.0.0.1".parse().unwrap()));
    }

    #[test]
    fn acl_deny_overrides_allow() {
        use crate::config::*;
        let acl = Acl::new(
            true,
            AclOrder::AllowDeny,
            vec![
                AclRule {
                    action: AclAction::Allow,
                    spec: AddrSpec::Cidr("192.0.2.0".parse().unwrap(), 24),
                },
                AclRule {
                    action: AclAction::Deny,
                    spec: AddrSpec::Ip("192.0.2.50".parse().unwrap()),
                },
            ],
        );
        assert!(acl.allows("192.0.2.98".parse().unwrap()));
        assert!(!acl.allows("192.0.2.50".parse().unwrap()));
    }

    #[test]
    fn acl_deny_then_allow() {
        use crate::config::*;
        let acl = Acl::new(
            true,
            AclOrder::DenyAllow,
            vec![AclRule {
                action: AclAction::Deny,
                spec: AddrSpec::Ip("192.0.2.50".parse().unwrap()),
            }],
        );
        assert!(!acl.allows("192.0.2.50".parse().unwrap()));
        assert!(acl.allows("192.0.2.98".parse().unwrap()));
    }

    #[test]
    fn acl_no_rules_denies_all_when_enabled() {
        let acl = Acl::new(true, AclOrder::AllowDeny, vec![]);
        assert!(!acl.allows("127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn acl_deny_allow_with_no_rules_denies_all() {
        use crate::config::*;
        // 注释语义是「无规则全部拒绝」，不能因 order 不同而放行。
        let acl = Acl::new(true, AclOrder::DenyAllow, vec![]);
        assert!(!acl.allows("192.0.2.98".parse().unwrap()));
    }

    #[test]
    fn acl_matches_ipv4_mapped_ipv6_peer() {
        use crate::config::*;
        let acl = Acl::new(
            true,
            AclOrder::AllowDeny,
            vec![AclRule {
                action: AclAction::Allow,
                spec: AddrSpec::Cidr("192.0.2.0".parse().unwrap(), 24),
            }],
        );
        // 监听 [::] 时 IPv4 对端呈现为 ::ffff:a.b.c.d。
        let mapped: IpAddr = "::ffff:192.0.2.98".parse().unwrap();
        assert!(acl.allows(mapped), "IPv4-mapped IPv6 应命中 IPv4 ACL");
    }

    #[test]
    fn basic_scheme_is_case_insensitive() {
        use base64::Engine as _;
        let mut hasher = Sha256::new();
        hasher.update(b"s3cret");
        let b64 = base64::engine::general_purpose::STANDARD.encode(hasher.finalize());
        let dir = std::env::temp_dir().join(format!("paperline-auth-case-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("htpasswd");
        std::fs::write(&f, format!("alice:{{SHA}}{b64}\n")).unwrap();
        let auth = Authenticator::load(&f);
        let token = base64::engine::general_purpose::STANDARD.encode("alice:s3cret");
        assert!(auth.verify(Some(&format!("BASIC {token}"))));
        assert!(auth.verify(Some(&format!("basic {token}"))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_auth_file_fails_closed() {
        let dir = std::env::temp_dir().join(format!("paperline-auth-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("htpasswd");
        std::fs::write(&f, "# 只有注释\n\n").unwrap();
        let auth = Authenticator::load(&f);
        assert!(auth.is_enabled(), "配置了 Basic 就应启用（拒绝所有）");
        assert!(!auth.verify(None));
        assert!(!auth.verify(Some("Basic eA==")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acl_disabled_allows_everything() {
        // 未配置 <Location> Allow/Deny：ACL 不生效，保持向后兼容。
        let acl = Acl::default();
        assert!(acl.allows("127.0.0.1".parse().unwrap()));
        assert!(acl.allows("10.1.2.3".parse().unwrap()));
    }

    #[test]
    fn basic_sha_roundtrip() {
        use base64::Engine as _;
        let mut hasher = Sha256::new();
        hasher.update(b"s3cret");
        let digest = hasher.finalize();
        let b64 = base64::engine::general_purpose::STANDARD.encode(digest);
        let dir = std::env::temp_dir().join(format!("paperline-auth-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("htpasswd");
        std::fs::write(&f, format!("alice:{{SHA}}{b64}\n")).unwrap();

        let auth = Authenticator::load(&f);
        assert!(auth.is_enabled());
        let token = base64::engine::general_purpose::STANDARD.encode("alice:s3cret");
        assert!(auth.verify(Some(&format!("Basic {token}"))));
        let bad = base64::engine::general_purpose::STANDARD.encode("alice:wrong");
        assert!(!auth.verify(Some(&format!("Basic {bad}"))));
        assert!(!auth.verify(None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsupported_scheme_rejected() {
        let dir = std::env::temp_dir().join(format!("paperline-auth-test2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("htpasswd");
        std::fs::write(&f, "bob:$apr1$xyz$abc\n").unwrap();
        let auth = Authenticator::load(&f);
        let token = base64::engine::general_purpose::STANDARD.encode("bob:x");
        assert!(!auth.verify(Some(&format!("Basic {token}"))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_accepts_everything() {
        let auth = Authenticator::disabled();
        assert!(auth.verify(None));
    }

    #[test]
    fn auth_type_none_disables_authentication() {
        use base64::Engine as _;
        let mut hasher = Sha256::new();
        hasher.update(b"s3cret");
        let b64 = base64::engine::general_purpose::STANDARD.encode(hasher.finalize());
        let dir = std::env::temp_dir().join(format!("paperline-auth-none-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("htpasswd");
        std::fs::write(&f, format!("alice:{{SHA}}{b64}\n")).unwrap();

        let auth = Authenticator::from_config(&Some("none".into()), &Some(f));
        assert!(!auth.is_enabled(), "auth_type = none 不应启用认证");
        assert!(auth.verify(None), "关闭认证后应放行");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_user_returns_authenticated_name() {
        use base64::Engine as _;
        let mut hasher = Sha256::new();
        hasher.update(b"s3cret");
        let b64 = base64::engine::general_purpose::STANDARD.encode(hasher.finalize());
        let dir = std::env::temp_dir().join(format!("paperline-auth-user-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("htpasswd");
        std::fs::write(&f, format!("alice:{{SHA}}{b64}\n")).unwrap();

        let auth = Authenticator::load(&f);
        let token = base64::engine::general_purpose::STANDARD.encode("alice:s3cret");
        assert_eq!(
            auth.verify_user(Some(&format!("Basic {token}"))).as_deref(),
            Some("alice")
        );
        assert_eq!(auth.verify_user(None), None);
        // 未启用认证：无身份，且不据此限制访问。
        assert_eq!(Authenticator::disabled().verify_user(None), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_type_basic_enables_authentication() {
        use base64::Engine as _;
        let mut hasher = Sha256::new();
        hasher.update(b"s3cret");
        let b64 = base64::engine::general_purpose::STANDARD.encode(hasher.finalize());
        let dir = std::env::temp_dir().join(format!("paperline-auth-basic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("htpasswd");
        std::fs::write(&f, format!("alice:{{SHA}}{b64}\n")).unwrap();

        let auth = Authenticator::from_config(&Some("basic".into()), &Some(f));
        assert!(auth.is_enabled(), "auth_type = basic 应启用认证");
        let token = base64::engine::general_purpose::STANDARD.encode("alice:s3cret");
        assert!(auth.verify(Some(&format!("Basic {token}"))));
        assert!(!auth.verify(None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_file_read_failure_fails_closed() {
        let missing =
            std::env::temp_dir().join(format!("paperline-no-such-{}.htpasswd", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        let auth = Authenticator::load(&missing);
        assert!(auth.is_enabled(), "读取失败必须 fail-closed（拒绝一切）");
        assert!(!auth.verify(None));
        assert!(!auth.verify(Some("Basic eA==")));
    }

    #[test]
    fn basic_without_user_file_is_disabled_with_warning() {
        let auth = Authenticator::from_config(&Some("basic".into()), &None);
        assert!(
            !auth.is_enabled(),
            "basic 缺 auth_user_file：不启用（有告警）"
        );
        assert!(auth.verify(None), "未启用时放行");
    }
}
