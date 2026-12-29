// SPDX-License-Identifier: GPL-2.0-or-later

//! mDNS / DNS-SD 广播（M5）。
//!
//! 把每个队列以 `_ipp._tcp` 服务广播出去，让 iOS/macOS 的 AirPrint、
//! IPP 客户端能自动发现。TXT 记录对齐 栅格格式的字段（rp / pdl / URF / UUID …），
//! 这是「iPhone 能发现并打印」的关键。
//!
//! 自研最小实现见 `src/mdns.rs`：显式绑定 LAN IPv4 发送，支持 `_universal` subtype。

use crate::config::Printer;

/// 选一个可用于 mDNS 广播的本机 IPv4：优先 LAN 地址，排除回环/链路本地。
pub fn lan_ipv4() -> Option<std::net::Ipv4Addr> {
    use std::net::{IpAddr, UdpSocket};
    // UDP connect 只设置默认路由、并不真正发包。
    let probe = ["8.8.8.8:80", "192.0.2.1:80", "192.168.1.1:80"];
    for dst in probe {
        if let Ok(s) = UdpSocket::bind(("0.0.0.0", 0)) {
            if s.connect(dst).is_ok() {
                if let Ok(IpAddr::V4(v4)) = s.local_addr().map(|a| a.ip()) {
                    if !v4.is_loopback()
                        && !v4.is_unspecified()
                        && !v4.is_link_local()
                        && !v4.is_multicast()
                    {
                        return Some(v4);
                    }
                }
            }
        }
    }
    None
}

/// 本机在 `.local` 域下的主机名。
pub fn hostname() -> String {
    if let Ok(h) = std::env::var("HOSTNAME") {
        let h = h.trim().trim_end_matches('.');
        if !h.is_empty() {
            return h.to_lowercase();
        }
    }
    if let Ok(h) = std::fs::read_to_string("/etc/hostname") {
        let h = h.trim().trim_end_matches('.');
        if !h.is_empty() {
            return h.to_lowercase();
        }
    }
    "paperline".to_string()
}

/// 从队列名派生一个**确定性**的 UUID（URN 形式）。
///
/// 同一队列每次启动得到相同 UUID，避免设备反复“新装”打印机。
pub fn printer_uuid(name: &str) -> String {
    let mut buf = [0u8; 16];
    for (i, b) in name.bytes().take(16).enumerate() {
        buf[i] = b;
    }
    // 版本位标成 v4（随机）风格，仅用于稳定标识，不声称符合 RFC 4122。
    buf[6] = (buf[6] & 0x0f) | 0x40;
    buf[8] = (buf[8] & 0x3f) | 0x80;
    let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "urn:uuid:{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// 构造服务实例的 TXT 记录（key/value 对）。
///
/// `tls` 为真时 `adminurl` 用 `https://`，否则 `http://`——TLS 部署下指向
/// `http://` 会让浏览器/客户端跳去明文端口而失败。
pub fn txt_records(
    p: &Printer,
    host: &str,
    port: u16,
    tls: bool,
    formats: &[String],
    urf: &[String],
) -> Vec<(String, String)> {
    let make_model = p
        .make_model
        .clone()
        .unwrap_or_else(|| "IPP Everywhere".to_string());
    let note = p
        .location
        .clone()
        .or_else(|| p.info.clone())
        .unwrap_or_default();
    let path = p.uri_path();
    // host 可能是 IP 字面量或已含 .local；直接拼 `{host}.local` 会失效或拼重。
    let url_host = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.to_string(),
        Err(_) if host.ends_with(".local") => host.to_string(),
        Err(_) => format!("{host}.local"),
    };
    let mut txt = vec![
        ("txtvers".into(), "1".into()),
        ("qtotal".into(), "1".into()),
        ("rp".into(), format!("printers/{}", p.name)),
        ("ty".into(), make_model.clone()),
        ("note".into(), note),
        ("product".into(), make_model),
        (
            "adminurl".into(),
            format!(
                "{}://{url_host}:{port}{path}",
                if tls { "https" } else { "http" }
            ),
        ),
        ("UUID".into(), printer_uuid(&p.name)),
    ];
    // pdl / URF 必须来自实际配置和过滤链，不能硬编码：否则 AirPrint 会
    // 选择 paperline 根本转换不了的格式。
    if !formats.is_empty() {
        txt.push(("pdl".into(), formats.join(",")));
    }
    if !urf.is_empty() {
        txt.push(("URF".into(), urf.join(",")));
    }
    txt
}

/// 只有过滤链支持 `image/urf` 时才广播 URF 能力，避免 AirPrint 选择
/// paperline 实际转换不了的格式。
fn urf_for_formats(p: &Printer, formats: &[String]) -> Vec<String> {
    if formats.iter().any(|f| f == "image/urf") {
        p.urf_supported().into_iter().map(str::to_string).collect()
    } else {
        Vec::new()
    }
}

/// mDNS 广播器（自研最小实现，见 `crate::mdns`）。
pub struct Advertiser {
    handle: Option<crate::mdns::Handle>,
}

impl Advertiser {
    /// 启动公告线程并注册所有队列（`_ipp._tcp` + `_universal` subtype）。
    ///
    /// 失败只警告、返回 `None`——mDNS 不应拖垮打印服务本身。
    pub fn new(
        printers: &[Printer],
        host: &str,
        port: u16,
        tls: bool,
        filter_convs: &[crate::mime::Conv],
    ) -> Option<Self> {
        let ip = lan_ipv4().unwrap_or(std::net::Ipv4Addr::UNSPECIFIED);
        let host_fqdn = format!("{host}.local.");
        let mut services: Vec<std::sync::Arc<crate::mdns::Service>> = Vec::new();
        for p in printers {
            let full = format!("{}.{}", p.name, "_ipp._tcp.local");
            eprintln!("paperline: mDNS 广播 {full} @ {ip}:{port}");
            let formats: Vec<String> = crate::config::supported_document_formats(filter_convs, p)
                .into_iter()
                .map(str::to_string)
                .collect();
            let urf = urf_for_formats(p, &formats);
            services.push(std::sync::Arc::new(crate::mdns::Service {
                ty: "_ipp._tcp.local",
                full,
                host: host_fqdn.clone(),
                port,
                ip,
                txt: txt_records(p, host, port, tls, &formats, &urf),
            }));
        }
        match crate::mdns::spawn(services, std::time::Duration::from_secs(60)) {
            Ok(handle) => Some(Self {
                handle: Some(handle),
            }),
            Err(e) => {
                eprintln!("paperline: mDNS 不可用（{e}）；继续运行");
                None
            }
        }
    }

    /// 停止公告（`Handle` 的 Drop 会唤醒并结束线程）。
    pub fn stop(self) {
        std::mem::drop(self.handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_is_stable_and_well_formed() {
        let a = printer_uuid("test");
        let b = printer_uuid("test");
        assert_eq!(a, b);
        assert!(a.starts_with("urn:uuid:"));
        assert_eq!(a.len(), "urn:uuid:".len() + 36);
        // 不同队列名应得到不同 UUID
        assert_ne!(printer_uuid("test"), printer_uuid("other"));
    }

    #[test]
    fn uuid_differs_only_where_name_differs() {
        // 短名字按字节前 16 字节填充，前 8 字符之后的 hex 应稳定。
        let h = printer_uuid("a");
        assert!(h.contains("61")); // 'a' == 0x61
    }

    #[test]
    fn txt_has_airprint_fields() {
        let p = Printer {
            name: "office".into(),
            info: Some("Office printer".into()),
            location: Some("2F".into()),
            make_model: Some("Canon G3800".into()),
            ..Default::default()
        };
        let formats = vec!["application/pdf".to_string(), "image/png".to_string()];
        let urf = vec!["W8".to_string(), "CP1".to_string()];
        let txt = txt_records(&p, "nas", 1631, false, &formats, &urf);
        let get = |k: &str| {
            txt.iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get("txtvers").as_deref(), Some("1"));
        assert_eq!(get("rp").as_deref(), Some("printers/office"));
        assert_eq!(get("ty").as_deref(), Some("Canon G3800"));
        assert_eq!(
            get("adminurl").as_deref(),
            Some("http://nas.local:1631/printers/office")
        );
        assert!(get("pdl").unwrap().contains("application/pdf"));
        assert!(get("pdl").unwrap().contains("image/png"));
        assert!(get("URF").unwrap().contains("CP1"));
        assert_eq!(get("UUID").unwrap(), printer_uuid("office"));
    }

    #[test]
    fn urf_only_advertised_when_image_urf_supported() {
        let p = Printer {
            urf_supported: vec!["W8".into(), "CP1".into()],
            ..Default::default()
        };
        assert!(urf_for_formats(&p, &["application/pdf".into()]).is_empty());
        assert_eq!(
            urf_for_formats(&p, &["image/urf".into()]),
            vec!["W8".to_string(), "CP1".to_string()]
        );
    }

    #[test]
    fn adminurl_uses_https_when_tls_enabled() {
        let p = Printer {
            name: "office".into(),
            ..Default::default()
        };
        let plain = txt_records(&p, "nas", 1631, false, &[], &[]);
        assert!(plain
            .iter()
            .any(|(k, v)| k == "adminurl" && v == "http://nas.local:1631/printers/office"));
        let tls = txt_records(&p, "nas", 1631, true, &[], &[]);
        assert!(tls
            .iter()
            .any(|(k, v)| k == "adminurl" && v == "https://nas.local:1631/printers/office"));
    }

    #[test]
    fn txt_values_fit_mdns_limit() {
        let p = Printer {
            name: "x".repeat(40),
            info: Some("y".repeat(120)),
            ..Default::default()
        };
        for (k, v) in txt_records(&p, "host", 631, false, &[], &[]) {
            assert!(k.len() + v.len() < 255, "TXT {k} 超长");
        }
    }

    #[test]
    fn adminurl_uses_ip_or_existing_local() {
        let p = crate::config::Printer {
            name: "canon".into(),
            ..Default::default()
        };
        let admin = |host: &str| {
            txt_records(&p, host, 631, false, &[], &[])
                .into_iter()
                .find(|(k, _)| k == "adminurl")
                .unwrap()
                .1
        };
        assert!(
            admin("192.168.1.10").starts_with("http://192.168.1.10:631/"),
            "IP host 不应拼 .local"
        );
        assert!(
            admin("nas.local").starts_with("http://nas.local:631/"),
            "已含 .local 不应拼重"
        );
        assert!(
            admin("nas").starts_with("http://nas.local:631/"),
            "普通主机名应拼 .local"
        );
    }

    #[test]
    fn hostname_nonempty() {
        assert!(!hostname().is_empty());
    }

    #[test]
    fn lan_ipv4_is_usable_or_unknown() {
        if let Some(ip) = lan_ipv4() {
            assert!(!ip.is_loopback(), "不能广播回环地址");
            assert!(!ip.is_unspecified());
            assert!(!ip.is_link_local());
            assert!(!ip.is_multicast());
        }
    }
}
