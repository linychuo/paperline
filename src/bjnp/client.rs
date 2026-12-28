// SPDX-License-Identifier: GPL-2.0-or-later

//! High-level BJNP client: discovery, identity, status and printing.
//!
//! Implementation informed by the BJNP protocol and the GPL-2.0-or-later
//! cups-bjnp backend. This project is distributed under GPLv2+.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::protocol::*;

/// Default socket timeout for UDP request/response exchanges.
const UDP_TIMEOUT: Duration = Duration::from_secs(3);
/// How many times a UDP request is retried before giving up.
const UDP_RETRIES: u32 = 3;
/// 单个 `CMD_TCP_PRINT` 包的 ack 最长等待时间（看门狗）。
///
/// 打印机边收边渲染，ack 可能有几秒延迟，但正常不会到分钟级。超过这个时间
/// 说明打印机卡死，直接报错，避免发送方永久挂起、作业队列停摆。
pub const ACK_TIMEOUT: Duration = Duration::from_secs(120);

/// 打印机因接收缓冲满返回 `accepted == 0` 时的最长等待时间。
///
/// Canon G3800 打印一页时可能较长时间不接收新数据（边收边渲染）。原来的
/// `250 × 40ms ≈ 10s` 上限会把这种正常流控当成致命错误，导致第二页/大文档
/// 在打印机还在处理上一页时直接中止。上游 `cups-bjnp` 遇到 throttle 会持续
/// 等待，并没有这个 10 秒硬上限；这里放宽到 120 秒，与 `ACK_TIMEOUT` 对齐。
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(120);

/// A printer found on the network.
#[derive(Debug, Clone)]
pub struct Discovered {
    pub addr: SocketAddr,
    pub model: String,
    pub ieee1284_id: String,
}

/// Errors produced by the BJNP client.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Protocol(String),
    Timeout,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io: {e}"),
            Error::Protocol(s) => write!(f, "protocol: {s}"),
            Error::Timeout => write!(f, "timed out waiting for printer"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Send one UDP request and return the full response packet (header + payload).
fn udp_request(
    sock: &UdpSocket,
    addr: SocketAddr,
    dev_type: u8,
    cmd: u8,
    seq_no: u16,
    session_id: u16,
    payload: &[u8],
) -> Result<Vec<u8>> {
    let header = Header::new(dev_type, cmd, seq_no, session_id, payload.len() as u32);
    let packet = encode_packet(&header, payload);

    let mut buf = vec![0u8; 65536];
    let mut last_err = None;
    for _ in 0..UDP_RETRIES {
        sock.send_to(&packet, addr)?;
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => {
                // 只接受目标打印机发来的响应，忽略伪造源地址/端口的包。
                if from == addr {
                    return Ok(buf[..n].to_vec());
                }
            }
            Err(e) => last_err = Some(e),
        }
    }
    match last_err {
        Some(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
            Err(Error::Timeout)
        }
        Some(e) => Err(Error::Io(e)),
        None => Err(Error::Timeout),
    }
}

/// Parse a response packet into (header, payload).
fn parse_response(packet: &[u8]) -> Result<(Header, &[u8])> {
    let header = Header::decode(packet).map_err(Error::Protocol)?;
    let end = HEADER_LEN + header.payload_len as usize;
    if packet.len() < end {
        return Err(Error::Protocol(format!(
            "truncated response: header says {} payload bytes, got {}",
            header.payload_len,
            packet.len().saturating_sub(HEADER_LEN)
        )));
    }
    Ok((header, &packet[HEADER_LEN..end]))
}

/// Broadcast a discovery request and collect printer responses.
pub fn discover(timeout: Duration) -> Result<Vec<Discovered>> {
    // 绑定临时端口：固定 8611 会与同一台机器上正在运行的 paperline/客户端
    // 冲突，导致 discover 直接失败。
    let sock = UdpSocket::bind(("0.0.0.0", 0))?;
    sock.set_broadcast(true)?;
    sock.set_read_timeout(Some(timeout))?;

    let target = SocketAddr::from(([255, 255, 255, 255], BJNP_PORT));
    let header = Header::new(DEV_PRINT, CMD_UDP_DISCOVER, 0, 0, 0);
    sock.send_to(&header.encode(), target)?;

    let mut buf = vec![0u8; 65536];
    let mut found = Vec::new();
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        sock.set_read_timeout(Some(
            deadline.saturating_duration_since(std::time::Instant::now()),
        ))?;
        let (n, from) = match sock.recv_from(&mut buf) {
            Ok(v) => v,
            Err(_) => break,
        };
        // 伪造源端口防护：只接受 BJNP 端口发来的发现响应。
        if from.port() != BJNP_PORT {
            continue;
        }
        if let Ok((hdr, _payload)) = parse_response(&buf[..n]) {
            // Discovery *responses* carry the printer response device type;
            // our own broadcast (looped back by the OS) has the command type.
            if hdr.dev_type != DEV_PRINT_RESPONSE {
                continue;
            }
            if !found.iter().any(|d: &Discovered| d.addr == from) {
                found.push(Discovered {
                    addr: from,
                    model: String::new(),
                    ieee1284_id: String::new(),
                });
            }
        }
    }

    // 并行查询各打印机身份：串行时最多 N×3s，探测大网段会慢到不可用。
    std::thread::scope(|scope| {
        for d in &mut found {
            scope.spawn(|| {
                if let Ok((model, id)) = get_id(d.addr) {
                    d.model = model;
                    d.ieee1284_id = id;
                }
            });
        }
    });
    Ok(found)
}

/// Query the IEEE-1284 identity string and derive a make/model from it.
pub fn get_id(addr: SocketAddr) -> Result<(String, String)> {
    let sock = UdpSocket::bind(("0.0.0.0", 0))?;
    sock.set_read_timeout(Some(UDP_TIMEOUT))?;
    let packet = udp_request(&sock, addr, DEV_PRINT, CMD_UDP_GET_ID, 0, 0, &[])?;
    let (hdr, payload) = parse_response(&packet)?;
    if hdr.dev_type != DEV_PRINT_RESPONSE {
        return Err(Error::Protocol(format!(
            "unexpected response device type 0x{:02x}",
            hdr.dev_type
        )));
    }
    // payload: id_len (u16 BE) followed by the identity string.
    if payload.len() < 2 {
        return Err(Error::Protocol("identity response too short".into()));
    }
    let id_len = u16::from_be_bytes([payload[0], payload[1]]) as usize;
    let end = (2 + id_len).min(payload.len());
    let id = String::from_utf8_lossy(&payload[2..end]).to_string();
    Ok((model_from_id(&id), id))
}

/// Query the printer status (an XML document for newer printers).
pub fn get_status(addr: SocketAddr) -> Result<String> {
    let sock = UdpSocket::bind(("0.0.0.0", 0))?;
    sock.set_read_timeout(Some(UDP_TIMEOUT))?;
    let packet = udp_request(&sock, addr, DEV_PRINT, CMD_UDP_GET_STATUS, 0, 0, &[])?;
    let (hdr, payload) = parse_response(&packet)?;
    if hdr.dev_type != DEV_PRINT_RESPONSE {
        return Err(Error::Protocol(format!(
            "unexpected response device type 0x{:02x}",
            hdr.dev_type
        )));
    }
    Ok(String::from_utf8_lossy(payload).to_string())
}

/// Derive "Make Model" from an IEEE-1284 id string (`MFG:Canon;MDL:G3000 series;...`).
fn model_from_id(id: &str) -> String {
    let mut make = "";
    let mut model = "";
    for field in id.split(';') {
        let field = field.trim();
        if let Some(v) = field.strip_prefix("MFG:") {
            make = v;
        } else if let Some(v) = field.strip_prefix("MDL:") {
            model = v;
        }
    }
    match (make.is_empty(), model.is_empty()) {
        (false, false) => format!("{make} {model}"),
        (false, true) => make.to_string(),
        (true, false) => model.to_string(),
        (true, true) => "Unknown Canon printer".to_string(),
    }
}

/// Encode a job-details payload: 8 reserved bytes + UTF-16LE hostname,
/// username and job title (64/64/256 bytes).
fn job_details_payload(hostname: &str, user: &str, title: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(8 + 64 + 64 + 256);
    p.extend_from_slice(&[0u8; 8]);
    p.extend_from_slice(&utf16le_pad(hostname, 64));
    p.extend_from_slice(&utf16le_pad(user, 64));
    p.extend_from_slice(&utf16le_pad(title, 256));
    p
}

fn utf16le_pad(s: &str, bytes: usize) -> Vec<u8> {
    let mut out = vec![0u8; bytes];
    for (i, u) in s.encode_utf16().take(bytes / 2).enumerate() {
        out[2 * i..2 * i + 2].copy_from_slice(&u.to_le_bytes());
    }
    out
}

/// An open print job.
pub struct PrintSession {
    tcp: TcpStream,
    /// 打印机地址。UDP 关闭会话用；TCP 断开后仍可用来发 `CMD_UDP_CLOSE`。
    peer: SocketAddr,
    seq_no: u16,
    session_id: u16,
    pending: Vec<u8>,
    /// 已成功 ack 的字节数（用于诊断发送进度）。
    sent_bytes: usize,
    /// 已成功发送的包数。
    packets: u32,
    /// 作业取消标志（worker 检查点用）。发送循环每包前检查。
    cancel: Option<Arc<AtomicBool>>,
    /// 是否已经发送过 `CMD_UDP_CLOSE`（避免 finish/Drop 重复关闭）。
    closed: bool,
}

impl PrintSession {
    /// Negotiate a session with the printer (UDP job details) and open the
    /// TCP print channel.
    pub fn start(addr: SocketAddr, user: &str, title: &str) -> Result<Self> {
        let hostname = hostname();
        let sock = UdpSocket::bind(("0.0.0.0", 0))?;
        sock.set_read_timeout(Some(UDP_TIMEOUT))?;
        let payload = job_details_payload(&hostname, user, title);
        let packet = udp_request(
            &sock,
            addr,
            DEV_PRINT,
            CMD_UDP_PRINT_JOB_DET,
            0,
            0,
            &payload,
        )?;
        let (hdr, _resp) = parse_response(&packet)?;
        // 上游 上游 bjnp 只检查响应长度，不校验 cmd_code，也接受 session_id=0。
        // 这里保留 dev_type 校验（避免把扫描器等其他响应当打印响应），其余放宽，
        // 防止真机响应差异导致会话建立失败。
        if hdr.dev_type != DEV_PRINT_RESPONSE {
            return Err(Error::Protocol(format!(
                "job details rejected: dev=0x{:02x}",
                hdr.dev_type
            )));
        }
        let session_id = hdr.session_id;

        let tcp = TcpStream::connect_timeout(&addr, UDP_TIMEOUT)?;
        tcp.set_nodelay(true)?;
        // 设一个较长的读超时作为「看门狗」：既容忍打印机边收边渲染的秒级延迟，
        // 又能在打印机卡死时报错退出，避免发送方永久阻塞。
        // 写也要有超时：否则打印机保持连接却不读取时，发送缓冲写满会让
        // write_all 永久阻塞，作业看门狗也无法中断该线程。
        tcp.set_write_timeout(Some(ACK_TIMEOUT))?;
        tcp.set_read_timeout(Some(ACK_TIMEOUT))?;

        Ok(Self {
            tcp,
            peer: addr,
            seq_no: 0,
            session_id,
            pending: Vec::new(),
            sent_bytes: 0,
            packets: 0,
            cancel: None,
            closed: false,
        })
    }

    /// 注册取消标志：发送循环在每个包前检查，作业取消时尽快停止出纸。
    pub fn set_cancel(&mut self, flag: Arc<AtomicBool>) {
        self.cancel = Some(flag);
    }

    /// 当前作业使用的会话 id（由打印机在作业详情响应中分配）。
    pub fn session_id(&self) -> u16 {
        self.session_id
    }

    /// 已成功发送（被打印机 ack）的字节数与包数，用于诊断发送进度。
    pub fn progress(&self) -> (usize, u32) {
        (self.sent_bytes, self.packets)
    }

    /// Queue print data. Data is split on BJL command boundaries and sent in
    /// packets of at most [`PRINT_BUF_MAX`] bytes; each packet is acknowledged
    /// by the printer before the next is sent.
    ///
    /// 实现上先**线性**扫一遍收集所有 BJL 边界（O(n)），再顺序发包，避免
    /// 「每发一包都重扫整个缓冲」的 O(n²)—— Canon IJ 数据里 BJL 标记很少
    /// （实测一页只有 1 个），大包时旧实现会被拖到几分钟并触发打印机断连。
    pub fn send(&mut self, data: &[u8]) -> Result<()> {
        self.send_with_timeout(data, BUSY_TIMEOUT)
    }

    /// 同 [`send`](Self::send)，但允许测试指定较短的忙等待上限。
    fn send_with_timeout(&mut self, data: &[u8], busy_timeout: Duration) -> Result<()> {
        self.pending.extend_from_slice(data);
        let buf = std::mem::take(&mut self.pending);

        // 1) 线性收集所有 BJL 边界位置（窗口递增，不回头）。
        let mut bjl = Vec::new();
        let mut i = 0usize;
        while i + BJL_START.len() <= buf.len() {
            if buf[i..].starts_with(BJL_START) {
                bjl.push(i);
                i += BJL_START.len();
            } else {
                i += 1;
            }
        }

        // 2) 顺序发包：优先在 BJL 边界切，否则按 PRINT_BUF_MAX。
        let mut pos = 0usize;
        let mut bi = 0usize;
        while buf.len() - pos >= PRINT_BUF_MAX {
            let split = loop {
                match bjl.get(bi) {
                    Some(&p) if p <= pos => bi += 1,
                    Some(&p) => break (p - pos).max(1),
                    None => break PRINT_BUF_MAX,
                }
            };
            // 即使没有 BJL 边界，也绝不能发出超过 PRINT_BUF_MAX 的包
            // （打印机契约为 ≤4096，超大会触发部分 ack → 作业中止）。
            let split = split.min(PRINT_BUF_MAX).min(buf.len() - pos);
            self.send_packet_with_timeout(&buf[pos..pos + split], busy_timeout)?;
            pos += split;
        }
        // 不足一包的部分留给下次 send / finish。
        self.pending.extend_from_slice(&buf[pos..]);
        Ok(())
    }

    /// Flush any buffered data, then signal end-of-job and close.
    ///
    /// 注意：不要发送空的 `CMD_TCP_PRINT` 包。官方 上游 bjnp 在发完最后一包
    /// 数据后直接发 UDP `CMD_UDP_CLOSE`；多发的空包会被打印机当作“立即吐纸”，
    /// 导致作业还没渲染就出纸（走纸但空白）。
    pub fn finish(mut self) -> Result<()> {
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            self.send_packet(&rest)?;
        }
        if self
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
        {
            return Err(Error::Protocol("job canceled".into()));
        }
        self.close()?;
        Ok(())
    }

    /// 发送 UDP `CMD_UDP_CLOSE`，通知打印机结束/取消当前会话。
    ///
    /// 正常路径由 [`finish`](Self::finish) 调用；发送失败等异常路径也会调用
    /// （显式调用或 [`Drop`] 兜底），否则打印机可能一直停在 `canceling`，
    /// 只能断电重启。重复调用是安全的。
    pub fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        // 先置位：即使 UDP 发送失败也不在 Drop 里无限重试。
        self.closed = true;
        self.send_close()
    }

    fn next_seq(&mut self) -> u16 {
        self.seq_no = self.seq_no.wrapping_add(1);
        self.seq_no
    }

    /// 读 ack；把超时（看门狗触发）映射为 [`Error::Timeout`]。
    fn read_ack(&mut self, buf: &mut [u8]) -> Result<()> {
        match read_exact(&self.tcp, buf) {
            Ok(()) => Ok(()),
            Err(Error::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                Err(Error::Timeout)
            }
            Err(e) => Err(e),
        }
    }

    fn send_packet(&mut self, data: &[u8]) -> Result<()> {
        self.send_packet_with_timeout(data, BUSY_TIMEOUT)
    }

    fn send_packet_with_timeout(&mut self, data: &[u8], busy_timeout: Duration) -> Result<()> {
        // 打印机回 `accepted == 0` 表示“正忙，稍后再发”，不是错误。官方
        // 上游 bjnp 会退避 40ms 后重发同一包；我们这里同样重试，否则作业会
        // 在打印机端被挂起（打印机状态一直 processing，等后面的数据）。
        //
        // 忙等待按总时长限制，而不是固定次数：G3800 处理一页时可能长时间
        // 不接收新数据，10 秒上限会误杀正常作业。
        let mut throttled = 0u32;
        // 部分 ack（0 < accepted < len）时，从已接收位置继续发剩余部分。
        // 每次**实际发包**都用新的 seq：对齐 上游 bjnp 的 bjnp_write2()
        // （每次调用都自增 seq，退避重发也不例外）。ack 里带回本次的 seq，
        // 由上层校验，不会把重发误当新包。
        let mut offset = 0usize;
        // 单包总 ack 期限：部分 ack 反复重发时也要有上限，不能无限等。
        let packet_deadline = Instant::now() + Duration::from_secs(ACK_TIMEOUT.as_secs() * 2);
        // 打印机忙（accepted == 0）的最长等待期限。
        let busy_deadline = Instant::now() + busy_timeout;
        while offset < data.len() {
            if self
                .cancel
                .as_ref()
                .is_some_and(|c| c.load(Ordering::Relaxed))
            {
                return Err(Error::Protocol("job canceled".into()));
            }
            if Instant::now() > packet_deadline {
                return Err(Error::Timeout);
            }
            let rest = &data[offset..];
            let seq = self.next_seq();
            let header = Header::new(
                DEV_PRINT,
                CMD_TCP_PRINT,
                seq,
                self.session_id,
                rest.len() as u32,
            );
            let mut packet = encode_packet(&header, rest);
            if let Err(e) = self.tcp.write_all(&packet) {
                return Err(match e.kind() {
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Error::Timeout,
                    _ => Error::Io(e),
                });
            }
            packet.clear();

            // Read the acknowledgement: 16-byte header + accepted counter.
            let mut hdr_buf = [0u8; HEADER_LEN];
            self.read_ack(&mut hdr_buf)?;
            let resp = Header::decode(&hdr_buf).map_err(Error::Protocol)?;
            if resp.dev_type != DEV_PRINT_RESPONSE || resp.cmd_code != CMD_TCP_PRINT {
                return Err(Error::Protocol(format!(
                    "unexpected ack: dev=0x{:02x} cmd=0x{:02x}",
                    resp.dev_type, resp.cmd_code
                )));
            }
            // 上游 上游 bjnp 接受 payload_len >= 4（取 accepted 后忽略多余字节）。
            // 这里对齐上游，但拒绝异常大的 payload，避免无上限分配。
            if resp.payload_len < 4 || resp.payload_len > 4096 {
                return Err(Error::Protocol(format!(
                    "ack payload_len 应在 4..=4096，收到 {}",
                    resp.payload_len
                )));
            }
            // ack 必须属于本会话/本包，否则可能是别的会话的延迟 ack，
            // 当成成功会导致数据丢失。
            if resp.session_id != self.session_id {
                return Err(Error::Protocol(format!(
                    "ack session_id 不匹配: 收到 0x{:04x}，期望 0x{:04x}",
                    resp.session_id, self.session_id
                )));
            }
            if resp.seq_no != seq {
                return Err(Error::Protocol(format!(
                    "ack seq_no 不匹配: 收到 {}，期望 {}",
                    resp.seq_no, seq
                )));
            }
            let mut acc = [0u8; 4];
            self.read_ack(&mut acc)?;
            if resp.payload_len > 4 {
                // 上游忽略多余字节；这里消费掉，避免残留影响后续读取。
                let mut rest = vec![0u8; (resp.payload_len - 4) as usize];
                self.read_ack(&mut rest)?;
            }
            let accepted = u32::from_be_bytes(acc) as usize;
            if accepted > rest.len() {
                return Err(Error::Protocol(format!(
                    "printer accepted {accepted} of {} bytes",
                    rest.len()
                )));
            }
            if accepted == rest.len() {
                break;
            }
            if accepted == 0 {
                throttled += 1;
                if Instant::now() >= busy_deadline {
                    return Err(Error::Protocol(format!(
                        "printer busy: still rejected {}-byte packet after {throttled} retries ({busy_timeout:?})",
                        rest.len()
                    )));
                }
                std::thread::sleep(std::time::Duration::from_millis(40));
                continue;
            }
            // 部分接收：只补发尚未被接收的字节。
            offset += accepted;
        }
        self.sent_bytes += data.len();
        self.packets += 1;
        Ok(())
    }

    fn send_close(&mut self) -> Result<()> {
        let sock = UdpSocket::bind(("0.0.0.0", 0))?;
        sock.set_read_timeout(Some(UDP_TIMEOUT))?;
        let seq = self.next_seq();
        let _ = udp_request(
            &sock,
            self.peer,
            DEV_PRINT,
            CMD_UDP_CLOSE,
            seq,
            self.session_id,
            &[],
        )?;
        Ok(())
    }
}

impl Drop for PrintSession {
    fn drop(&mut self) {
        // 异常路径（send 失败、调用方提前丢弃）也要尽量通知打印机关闭会话，
        // 避免打印机停在 `canceling`，只能断电重启。`close()` 是幂等的。
        let _ = self.close();
    }
}

fn read_exact(mut stream: &TcpStream, buf: &mut [u8]) -> Result<()> {
    let mut got = 0;
    while got < buf.len() {
        match stream.read(&mut buf[got..]) {
            Ok(0) => return Err(Error::Protocol("connection closed by printer".into())),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                return Err(Error::Timeout)
            }
            Err(e) => return Err(Error::Io(e)),
        }
    }
    Ok(())
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "rust-bjnp".to_string())
}

/// Resolve a `host` or `host:port` string to a socket address.
pub fn resolve(host: &str) -> Result<SocketAddr> {
    // 裸 IPv6（`::1` / `2001:db8::1`）含冒号但不是 host:port，
    // 直接补 `:8611` 会解析失败；用方括号包起来再补端口。
    let with_port = if host.starts_with('[') {
        if host.contains("]:") {
            host.to_string()
        } else {
            format!("{host}:{BJNP_PORT}")
        }
    } else if host.matches(':').count() > 1 {
        format!("[{host}]:{BJNP_PORT}")
    } else if host.contains(':') {
        host.to_string()
    } else {
        format!("{host}:{BJNP_PORT}")
    };
    with_port
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| Error::Protocol(format!("could not resolve {host}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bjnp::mock::{MockMode, MockPrinter};

    #[test]
    fn busy_once_is_retried_and_succeeds() {
        let mock = MockPrinter::start_mode(MockMode::BusyOnce).expect("start mock");
        let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let mut session =
            PrintSession::start(mock.addr(), "tester", "busy once").expect("session should start");
        session.send(&data).expect("busy once should recover");
        session.finish().expect("finish should succeed");
        assert_eq!(mock.received(), data, "重试后应完整送达");
    }

    #[test]
    fn busy_timeout_is_bounded_and_drop_sends_close() {
        let mock = MockPrinter::start_mode(MockMode::BusyAlways).expect("start mock");
        let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let mut session = PrintSession::start(mock.addr(), "tester", "busy timeout")
            .expect("session should start");

        let started = Instant::now();
        let err = session
            .send_with_timeout(&data, Duration::from_millis(100))
            .expect_err("always-busy printer should time out");
        assert!(err.to_string().contains("printer busy"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "忙等待应在指定时限内退出，实际 {:?}",
            started.elapsed()
        );

        let before = mock.close_count();
        drop(session);
        let deadline = Instant::now() + Duration::from_secs(1);
        while mock.close_count() == before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            mock.close_count() > before,
            "异常路径 Drop 也应发送 CMD_UDP_CLOSE"
        );
    }
}
