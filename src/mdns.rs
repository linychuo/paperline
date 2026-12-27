// SPDX-License-Identifier: GPL-2.0-or-later

//! 自研最小 mDNS/DNS-SD 公告器（M5 替代 mdns-sd）。
//!
//! 目标：让 iPhone/iPad 的 AirPrint 能发现 paperline。相比 `mdns-sd`：
//! - 显式绑定 LAN IPv4 作为组播源，保证从正确的网卡（Wi-Fi）发出；
//! - 同时广播 `_ipp._tcp` 与 AirPrint 常见的 `_universal._sub._ipp._tcp` subtype；
//! - 主动应答 mDNS 查询（iPhone 刷新打印列表时会查询）。
//!
//! 仅实现够用的子集：PTR/SRV/TXT/A 记录的编码、查询名的解析。

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// mDNS 组播地址与端口。
const MDNS_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;

/// 一个服务的公告信息。
pub struct Service {
    pub ty: &'static str,
    pub full: String,
    pub host: String,
    pub port: u16,
    pub ip: Ipv4Addr,
    pub txt: Vec<(String, String)>,
}

/// 启动公告线程；返回句柄用于停止。`ip` 为 LAN IPv4（组播源与 A 记录）。
pub fn spawn(services: Vec<Arc<Service>>, interval: Duration) -> std::io::Result<Handle> {
    let bind_ip = services
        .first()
        .map(|s| s.ip)
        .unwrap_or(Ipv4Addr::UNSPECIFIED);
    // 绑定通配地址（多接口下由内核按默认路由选路）；
    // 加入组播时指定 LAN IP，确保从 Wi-Fi 接口收发。
    let sock = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, MDNS_PORT)))?;
    sock.set_read_timeout(Some(Duration::from_millis(500)))?;
    sock.join_multicast_v4(&MDNS_V4, &bind_ip)?;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        // 启动时连发几次公告
        for _ in 0..4 {
            for s in &services {
                match build_announce(s) {
                    Some(pkt) => {
                        let _ = sock.send_to(&pkt, SocketAddr::from((MDNS_V4, MDNS_PORT)));
                    }
                    None => eprintln!(
                        "paperline: mDNS 跳过服务 {}：域名 label 超长或记录过大",
                        s.full
                    ),
                }
            }
            if stop_thread.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(700));
        }

        let mut last = Instant::now();
        let mut buf = [0u8; 9000];
        while !stop_thread.load(Ordering::Relaxed) {
            if let Ok((n, from)) = sock.recv_from(&mut buf) {
                if let Some(resp) = handle_query(&buf[..n], &services) {
                    let _ = sock.send_to(&resp, from);
                }
            }
            if last.elapsed() >= interval {
                last = Instant::now();
                for s in &services {
                    match build_announce(s) {
                        Some(pkt) => {
                            let _ = sock.send_to(&pkt, SocketAddr::from((MDNS_V4, MDNS_PORT)));
                        }
                        None => eprintln!(
                            "paperline: mDNS 跳过服务 {}：域名 label 超长或记录过大",
                            s.full
                        ),
                    }
                }
            }
        }
    });

    Ok(Handle {
        stop,
        thread: Some(handle),
    })
}

pub struct Handle {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---------------- 公告包 ----------------

fn build_announce(s: &Service) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    // Header: response, authoritative
    out.extend_from_slice(&[0, 0, 0x84, 0x00]);
    out.extend_from_slice(&[0, 0]); // QDCOUNT
    let an_pos = out.len();
    out.extend_from_slice(&[0, 0]); // ANCOUNT 占位
    out.extend_from_slice(&[0, 0, 0, 0]); // NSCOUNT / ARCOUNT

    let mut count = 0u16;
    // PTR 主类型；再发一条 AirPrint 通用的 `_universal` subtype（iOS 据此发现 AirPrint 设备）。
    if push_record(
        &mut out,
        encode_name(s.ty)?,
        12,
        encode_name(&s.full)?,
        true,
    ) {
        count += 1;
    }
    let sub_ty = format!("_universal._sub.{}", s.ty);
    if push_record(
        &mut out,
        encode_name(&sub_ty)?,
        12,
        encode_name(&s.full)?,
        true,
    ) {
        count += 1;
    }
    // SRV
    let mut srv = Vec::new();
    srv.extend_from_slice(&[0, 0, 0, 0]); // priority/weight
    srv.extend_from_slice(&s.port.to_be_bytes());
    srv.extend_from_slice(&encode_name(&s.host)?);
    push_record_raw(&mut out, encode_name(&s.full)?, 33, srv, true)?;
    count += 1;
    // TXT
    let mut txt = Vec::new();
    for (k, v) in &s.txt {
        let item = format!("{k}={v}");
        // DNS/TXT 单项长度字段是 u8，超长项直接跳过（不截断成畸形包）。
        if item.len() > u8::MAX as usize {
            eprintln!("paperline: mDNS TXT 项过长，已跳过: {k}");
            continue;
        }
        txt.push(item.len() as u8);
        txt.extend_from_slice(item.as_bytes());
    }
    push_record_raw(&mut out, encode_name(&s.full)?, 16, txt, true)?;
    count += 1;
    // A（地址记录不需要 cache-flush 位）
    push_record_raw(
        &mut out,
        encode_name(&s.host)?,
        1,
        s.ip.octets().to_vec(),
        false,
    )?;
    count += 1;

    out[an_pos..an_pos + 2].copy_from_slice(&count.to_be_bytes());
    Some(out)
}

fn push_record(
    out: &mut Vec<u8>,
    name: Vec<u8>,
    ty: u16,
    rdata: Vec<u8>,
    cache_flush: bool,
) -> bool {
    push_record_raw(out, name, ty, rdata, cache_flush).is_some()
}

/// 写一条资源记录；`rdata` 超过 u16 长度字段时返回 `None`（调用方放弃整包），
/// 不静默截断成长度字段与实际数据不符的畸形 DNS 包。
fn push_record_raw(
    out: &mut Vec<u8>,
    name: Vec<u8>,
    ty: u16,
    rdata: Vec<u8>,
    cache_flush: bool,
) -> Option<()> {
    let rdlen = u16::try_from(rdata.len()).ok()?;
    out.extend_from_slice(&name);
    out.extend_from_slice(&ty.to_be_bytes());
    let class = if cache_flush { 0x8001u16 } else { 0x0001u16 };
    out.extend_from_slice(&class.to_be_bytes());
    out.extend_from_slice(&120u32.to_be_bytes()); // TTL
    out.extend_from_slice(&rdlen.to_be_bytes());
    out.extend_from_slice(&rdata);
    Some(())
}

/// 编码 `.local.` 域名（不压缩）。单个 label 超过 DNS 上限 63 字节返回 `None`。
fn encode_name(name: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        if label.len() > 63 {
            return None;
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    Some(out)
}

// ---------------- 查询应答 ----------------

fn handle_query(query: &[u8], services: &[Arc<Service>]) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }
    let qd = u16::from_be_bytes([query[4], query[5]]);
    if qd == 0 {
        return None;
    }
    // 解析第一个问题
    let mut off = 12usize;
    let (qname, end) = decode_name(query, off)?;
    off = end;
    if off + 4 > query.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([query[off], query[off + 1]]);

    // 命中任一服务相关类型才应答；多队列时按查询名匹配对应服务
    let mut target: Option<&Service> = None;
    for s in services {
        let ty_labels = s.ty.trim_end_matches('.').to_string();
        let sub_ty = format!("_universal._sub.{}", s.ty);
        let n = qname.trim_end_matches('.').to_lowercase();
        if (qtype == 12 && (n == ty_labels.to_lowercase() || n == sub_ty.to_lowercase()))
            || n == s.full.trim_end_matches('.').to_lowercase()
            || n == s.host.trim_end_matches('.').to_lowercase()
        {
            target = Some(s.as_ref());
            break;
        }
    }
    let s = target?;

    // 复用公告包结构应答
    let mut resp = build_announce(s)?;
    resp[2] = 0x84;
    resp[3] = 0x00;
    Some(resp)
}

/// 压缩指针最大递归深度。mDNS 名字实际只有一两层，超过说明是恶意报文。
const MAX_NAME_DEPTH: usize = 32;

/// 解码域名（处理压缩指针），返回 `(点分全名, 结束偏移)`。
fn decode_name(pkt: &[u8], off: usize) -> Option<(String, usize)> {
    let mut visited = HashSet::new();
    decode_name_inner(pkt, off, 0, &mut visited)
}

fn decode_name_inner(
    pkt: &[u8],
    mut off: usize,
    depth: usize,
    visited: &mut HashSet<usize>,
) -> Option<(String, usize)> {
    if depth > MAX_NAME_DEPTH {
        return None;
    }
    let mut labels: Vec<String> = Vec::new();
    let end: usize;
    loop {
        let n = *pkt.get(off)?;
        if n == 0 {
            off += 1;
            end = off;
            break;
        }
        if n & 0xC0 == 0xC0 {
            // 两个字节都要存在，否则越界 panic。
            let b1 = *pkt.get(off)?;
            let b2 = *pkt.get(off + 1)?;
            let ptr = u16::from_be_bytes([b1, b2]) & 0x3FFF;
            // 指针：名字结束于指针两字节之后，目标递归解码。
            end = off + 2;
            // 防循环指针（自指 / 互指）导致无限递归。
            // `visited` 只记录**当前递归链**：递归返回后移除，允许同一
            // 压缩目标在合法的多处被重复引用（全局共享会误拒）。
            if !visited.insert(ptr as usize) {
                return None;
            }
            let (target, _) = decode_name_inner(pkt, ptr as usize, depth + 1, visited)?;
            visited.remove(&(ptr as usize));
            labels.push(target);
            break;
        }
        off += 1;
        let label = std::str::from_utf8(pkt.get(off..off + n as usize)?).ok()?;
        labels.push(label.to_string());
        off += n as usize;
    }
    Some((labels.join("."), end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_and_decode_name() {
        let enc = encode_name("_ipp._tcp.local.").unwrap();
        let (decoded, end) = decode_name(&enc, 0).unwrap();
        assert_eq!(decoded, "_ipp._tcp.local");
        assert_eq!(end, enc.len());
    }

    #[test]
    fn announce_has_records() {
        let s = Service {
            ty: "_ipp._tcp.local.",
            full: "canon-g3800._ipp._tcp.local".into(),
            host: "paperline-host.local.".into(),
            port: 1631,
            ip: Ipv4Addr::new(192, 168, 31, 98),
            txt: vec![("rp".into(), "printers/canon-g3800".into())],
        };
        let pkt = build_announce(&s).unwrap();
        assert_eq!(u16::from_be_bytes([pkt[6], pkt[7]]), 5);
        // DNS 名按 label 编码，检查 `_ipp` / `_universal` / 实例名在。
        assert!(pkt.windows(4).any(|w| w == b"_ipp"));
        assert!(pkt.windows(10).any(|w| w == b"_universal"));
        assert!(pkt.windows(11).any(|w| w == b"canon-g3800"));
    }

    #[test]
    fn decode_name_rejects_truncated_or_out_of_range_pointer() {
        // 0xc0 需要后一个字节
        assert!(decode_name(&[0xc0u8], 0).is_none());
        // 指针目标越界
        assert!(decode_name(&[0xc0, 0xff], 0).is_none());
    }

    #[test]
    fn decode_name_rejects_self_pointer() {
        let pkt = [0xc0u8, 0x00];
        assert!(decode_name(&pkt, 0).is_none(), "自指指针应拒绝");
    }

    #[test]
    fn decode_name_handles_compression() {
        let mut pkt = encode_name("_ipp._tcp.local").unwrap();
        let start = pkt.len();
        pkt.extend_from_slice(&[0xc0, 0x00]);
        let (name, end) = decode_name(&pkt, start).unwrap();
        assert_eq!(name, "_ipp._tcp.local");
        assert_eq!(end, pkt.len());
    }

    #[test]
    fn decode_name_enforces_depth_limit() {
        // 前向指针链：位置 i 指向 i+2，链长超过深度上限。
        let mut pkt = vec![0u8; 2 * (MAX_NAME_DEPTH + 10)];
        for i in 0..pkt.len() / 2 {
            pkt[2 * i] = 0xc0;
            pkt[2 * i + 1] = (2 * (i + 1)) as u8;
        }
        assert!(decode_name(&pkt, 0).is_none());
    }

    #[test]
    fn query_response_matches_type() {
        let mk = || {
            Arc::new(Service {
                ty: "_ipp._tcp.local.",
                full: "canon-g3800._ipp._tcp.local".into(),
                host: "paperline-host.local.".into(),
                port: 1631,
                ip: Ipv4Addr::new(192, 168, 31, 98),
                txt: vec![],
            })
        };
        let mut q = vec![0u8, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        q.extend_from_slice(&encode_name("_ipp._tcp.local").unwrap());
        q.extend_from_slice(&12u16.to_be_bytes());
        q.extend_from_slice(&1u16.to_be_bytes());
        assert!(handle_query(&q, &[mk()]).is_some());

        let mut q2 = vec![0u8, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        q2.extend_from_slice(&encode_name("_http._tcp.local").unwrap());
        q2.extend_from_slice(&12u16.to_be_bytes());
        q2.extend_from_slice(&1u16.to_be_bytes());
        assert!(handle_query(&q2, &[mk()]).is_none());
    }
}
