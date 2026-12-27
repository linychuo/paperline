// SPDX-License-Identifier: GPL-2.0-or-later

//! paperline 客户端 CLI（M6）：通过 IPP 与本地/远程 paperline 服务通信。
//!
//! 子命令：status / list-printers / jobs / cancel / print。
//! 默认连 `127.0.0.1:1631`，可用 `--server host:port` 覆盖。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;

use crate::ipp::{
    encode_attr, Attr, Group, Request, OP_CANCEL_JOB, OP_GET_JOBS, OP_GET_PRINTERS, OP_PRINT_JOB,
    TAG_INTEGER, TAG_KEYWORD, TAG_MIME, TAG_NAME, TAG_URI,
};

#[derive(Debug, Clone)]
pub struct Client {
    pub host: String,
    pub port: u16,
    credentials: Option<(String, String)>,
    use_tls: bool,
    tls_ca: Option<PathBuf>,
}

/// 明文字符段或 TLS 流的统一读写包装。
enum Sock {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Sock {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Sock::Plain(s) => s.read(buf),
            Sock::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Sock {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Sock::Plain(s) => s.write(buf),
            Sock::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Sock::Plain(s) => s.flush(),
            Sock::Tls(s) => s.flush(),
        }
    }
}

/// HTTP 层被拦截（ACL/认证）时的标记状态码。
pub const HTTP_BLOCKED: u16 = 0xFFFF;

fn blocked_hint() {
    eprintln!("paperline: 请求被服务端拒绝（HTTP 401/403）：检查凭据或 ACL");
}

#[derive(Debug, Clone)]
pub struct JobRow {
    pub id: u32,
    pub name: String,
    pub printer: String,
    pub state: i32,
    pub format: String,
    pub submitted: u64,
}

#[derive(Debug, Clone)]
pub struct PrinterRow {
    pub name: String,
    pub info: String,
    pub device_uri: String,
    pub state: i32,
    pub accepting: bool,
}

impl Client {
    pub fn new(host: &str, port: u16) -> Self {
        Self {
            host: host.to_string(),
            port,
            credentials: None,
            use_tls: false,
            tls_ca: None,
        }
    }

    /// 启用 TLS，并可选指定受信 CA（PEM）。未指定 CA 则无法验证服务端证书。
    pub fn set_tls(&mut self, ca: Option<PathBuf>) {
        self.use_tls = true;
        self.tls_ca = ca;
    }

    /// 设置 HTTP Basic 凭据（`user` / `password`）。
    pub fn set_credentials(&mut self, user: String, password: String) {
        self.credentials = Some((user, password));
    }

    /// 解析 `host:port` / `[v6]:port`；省略端口时用 1631。
    pub fn parse_target(s: &str) -> Self {
        if let Some(rest) = s.strip_prefix('[') {
            if let Some(end) = rest.find(']') {
                let host = rest[..end].to_string();
                let port = rest[end + 1..]
                    .strip_prefix(':')
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(1631);
                return Self::new(&host, port);
            }
        }
        match s.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
                Self::new(h, p.parse().unwrap_or(1631))
            }
            _ => Self::new(s, 1631),
        }
    }

    /// 建立连接（明文或 TLS），返回 `(HTTP 状态码, IPP 响应体)`。
    fn connect(&self) -> std::io::Result<Sock> {
        let tcp = TcpStream::connect((self.host.as_str(), self.port))?;
        if !self.use_tls {
            return Ok(Sock::Plain(tcp));
        }
        crate::tls::install_provider_once();

        let mut roots = rustls::RootCertStore::empty();
        let mut loaded = 0;
        if let Some(ca) = &self.tls_ca {
            let text = std::fs::read_to_string(ca)?;
            for der in crate::tls::pem_blocks_public(&text, "CERTIFICATE") {
                roots
                    .add(rustls::pki_types::CertificateDer::from(der))
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                loaded += 1;
            }
        }
        if loaded == 0 {
            return Err(std::io::Error::other(
                "TLS 需要 --ca <CA.pem> 指定受信 CA（当前无可信根）",
            ));
        }

        #[allow(deprecated)]
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let server_name = rustls::pki_types::ServerName::try_from(self.host.clone())
            .map_err(|e| std::io::Error::other(format!("非法服务端名: {e}")))?;
        let conn = rustls::ClientConnection::new(Arc::new(config), server_name)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let mut stream = rustls::StreamOwned::new(conn, tcp);
        if stream.conn.is_handshaking() {
            stream.conn.complete_io(&mut stream.sock)?;
        }
        Ok(Sock::Tls(Box::new(stream)))
    }

    fn post(&self, path: &str, body: &[u8]) -> std::io::Result<(u16, Vec<u8>)> {
        let mut s = self.connect()?;
        let auth = match &self.credentials {
            Some((u, p)) => {
                use base64::Engine as _;
                let token = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
                format!("Authorization: Basic {token}\r\n")
            }
            None => String::new(),
        };
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: {}:{}\r\n{}Content-Type: application/ipp\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            self.host,
            self.port,
            auth,
            body.len()
        );
        s.write_all(head.as_bytes())?;
        s.write_all(body)?;
        s.flush()?;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            match s.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                // TLS 对端可能未发 close_notify 就直接断开（如本服务端）；
                // 只要已收到 HTTP 头+体就照常解析，不因这个提示失败。
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            }
        }
        let pos = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| std::io::Error::other("malformed HTTP response"))?;
        let head = String::from_utf8_lossy(&buf[..pos]);
        let http_status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        Ok((http_status, buf[pos + 4..].to_vec()))
    }

    /// IPP 状态码（响应体第 3-4 字节）；过短返回 None。
    fn ipp_status(resp: &[u8]) -> Option<u16> {
        if resp.len() >= 4 {
            Some(u16::from_be_bytes([resp[2], resp[3]]))
        } else {
            None
        }
    }

    fn op_attrs() -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&encode_attr(
            crate::ipp::TAG_CHARSET,
            "attributes-charset",
            b"utf-8",
        ));
        v.extend_from_slice(&encode_attr(
            crate::ipp::TAG_NATURAL_LANG,
            "attributes-natural-language",
            b"en",
        ));
        v
    }

    /// Get-Printers：列出所有队列（CLI status / list-printers 的数据源）。
    pub fn printers(&self) -> std::io::Result<(u16, Vec<PrinterRow>)> {
        let mut body = Vec::new();
        body.extend_from_slice(&[2, 0]);
        body.extend_from_slice(&OP_GET_PRINTERS.to_be_bytes());
        body.extend_from_slice(&1u32.to_be_bytes());
        body.push(Group::Operation.tag());
        body.extend_from_slice(&Self::op_attrs());
        let uri = format!("ipp://{}:{}/", self.host, self.port);
        body.extend_from_slice(&encode_attr(TAG_URI, "printer-uri", uri.as_bytes()));
        body.push(crate::ipp::GROUP_END);
        let resp = self.post("/", &body)?;
        if resp.0 != 200 {
            return Ok((HTTP_BLOCKED, Vec::new()));
        }
        let attrs = Request::parse(&resp.1).map(|r| r.attrs).unwrap_or_default();
        Ok((
            Self::ipp_status(&resp.1).unwrap_or(0),
            group_printers(&attrs),
        ))
    }

    pub fn jobs(
        &self,
        printer: Option<&str>,
        completed: bool,
    ) -> std::io::Result<(u16, Vec<JobRow>)> {
        let path = format!("/printers/{}", printer.unwrap_or("_"));
        let mut body = Vec::new();
        body.extend_from_slice(&[2, 0]);
        body.extend_from_slice(&OP_GET_JOBS.to_be_bytes());
        body.extend_from_slice(&1u32.to_be_bytes());
        body.push(Group::Operation.tag());
        body.extend_from_slice(&Self::op_attrs());
        let uri = format!("ipp://{}:{}/", self.host, self.port);
        body.extend_from_slice(&encode_attr(TAG_URI, "printer-uri", uri.as_bytes()));
        if completed {
            body.extend_from_slice(&encode_attr(
                crate::ipp::TAG_KEYWORD,
                "which-jobs",
                b"completed",
            ));
        }
        body.push(crate::ipp::GROUP_END);
        let resp = self.post(&path, &body)?;
        if resp.0 != 200 {
            return Ok((HTTP_BLOCKED, Vec::new()));
        }
        let attrs = Request::parse(&resp.1).map(|r| r.attrs).unwrap_or_default();
        Ok((Self::ipp_status(&resp.1).unwrap_or(0), group_jobs(&attrs)))
    }

    /// 取消指定打印机上的作业。`printer` 为空时用 `_`（服务端会拒绝，
    /// 迫使调用方先解析队列，避免跨打印机取消）。
    pub fn cancel(&self, printer: &str, id: u32) -> std::io::Result<u16> {
        let path = format!("/printers/{printer}");
        let mut body = Vec::new();
        body.extend_from_slice(&[2, 0]);
        body.extend_from_slice(&OP_CANCEL_JOB.to_be_bytes());
        body.extend_from_slice(&1u32.to_be_bytes());
        body.push(Group::Operation.tag());
        body.extend_from_slice(&Self::op_attrs());
        let uri = format!("ipp://{}:{}{path}", self.host, self.port);
        body.extend_from_slice(&encode_attr(TAG_URI, "printer-uri", uri.as_bytes()));
        body.extend_from_slice(&encode_attr(
            TAG_INTEGER,
            "job-id",
            &(id as i32).to_be_bytes(),
        ));
        body.push(crate::ipp::GROUP_END);
        let resp = self.post(&path, &body)?;
        if resp.0 != 200 {
            return Ok(HTTP_BLOCKED);
        }
        Ok(Self::ipp_status(&resp.1).unwrap_or(0))
    }

    pub fn print(
        &self,
        printer: &str,
        file: &PathBuf,
        title: &str,
        format: &str,
        copies: u32,
        attrs: &crate::server::JobAttrs,
    ) -> std::io::Result<(u16, Option<u32>)> {
        let data = std::fs::read(file)?;
        let path = format!("/printers/{printer}");
        let mut body = Vec::new();
        body.extend_from_slice(&[2, 0]);
        body.extend_from_slice(&OP_PRINT_JOB.to_be_bytes());
        body.extend_from_slice(&1u32.to_be_bytes());
        body.push(Group::Operation.tag());
        body.extend_from_slice(&Self::op_attrs());
        let uri = format!("ipp://{}:{}{path}", self.host, self.port);
        body.extend_from_slice(&encode_attr(TAG_URI, "printer-uri", uri.as_bytes()));
        body.extend_from_slice(&encode_attr(TAG_NAME, "requesting-user-name", b"cli"));
        body.extend_from_slice(&encode_attr(TAG_NAME, "job-name", title.as_bytes()));
        if !format.is_empty() {
            body.extend_from_slice(&encode_attr(TAG_MIME, "document-format", format.as_bytes()));
        }
        if copies > 1 {
            // 份数会传给过滤器（argv[4]）；paperline 按份数逐份发送。
            body.extend_from_slice(&encode_attr(
                TAG_INTEGER,
                "copies",
                &(copies as i32).to_be_bytes(),
            ));
        }
        // 可选作业属性：media / media-type / print-color-mode / sides
        for (name, val) in [
            ("media", attrs.media.as_deref()),
            ("media-type", attrs.media_type.as_deref()),
            ("print-color-mode", attrs.color_mode.as_deref()),
            ("sides", attrs.sides.as_deref()),
        ] {
            if let Some(v) = val {
                body.extend_from_slice(&encode_attr(TAG_KEYWORD, name, v.as_bytes()));
            }
        }
        body.push(crate::ipp::GROUP_END);
        body.extend_from_slice(&data);

        let resp = self.post(&path, &body)?;
        if resp.0 != 200 {
            return Ok((HTTP_BLOCKED, None));
        }
        let status = Self::ipp_status(&resp.1).unwrap_or(0);
        let id = Request::parse(&resp.1)
            .and_then(|r| {
                r.attrs
                    .iter()
                    .find(|a| a.name.eq_ignore_ascii_case("job-id"))
                    .and_then(|a| a.as_i32())
            })
            .map(|v| v as u32);
        Ok((status, id))
    }
}

/// Get-Jobs 的响应里每个作业是连续属性；按 `job-id` 分段。
fn group_jobs(attrs: &[Attr]) -> Vec<JobRow> {
    let mut out: Vec<JobRow> = Vec::new();
    for a in attrs {
        if a.name.eq_ignore_ascii_case("job-id") {
            if let Some(id) = a.as_i32() {
                out.push(JobRow {
                    id: id as u32,
                    name: String::new(),
                    printer: String::new(),
                    state: 0,
                    format: String::new(),
                    submitted: 0,
                });
            }
            continue;
        }
        if let Some(j) = out.last_mut() {
            if a.name.eq_ignore_ascii_case("job-name") {
                j.name = a.as_str().unwrap_or_default();
            } else if a.name.eq_ignore_ascii_case("job-state") {
                j.state = a.as_i32().unwrap_or(0);
            } else if a.name.eq_ignore_ascii_case("job-uri") {
                let uri = a.as_str().unwrap_or_default();
                // .../printers/<name>/jobs/<id>
                if let Some(rest) = uri.split("/printers/").nth(1) {
                    j.printer = rest.split('/').next().unwrap_or("").to_string();
                }
            } else if a.name.eq_ignore_ascii_case("document-format") {
                j.format = a.as_str().unwrap_or_default();
            }
        }
    }
    out
}

/// Get-Printers 的响应里每个打印机是连续属性；按 `printer-name` 分段。
fn group_printers(attrs: &[Attr]) -> Vec<PrinterRow> {
    let mut out: Vec<PrinterRow> = Vec::new();
    for a in attrs {
        if a.name.eq_ignore_ascii_case("printer-name") {
            out.push(PrinterRow {
                name: a.as_str().unwrap_or_default(),
                info: String::new(),
                device_uri: String::new(),
                state: 0,
                accepting: false,
            });
            continue;
        }
        if let Some(p) = out.last_mut() {
            if a.name.eq_ignore_ascii_case("printer-info") {
                p.info = a.as_str().unwrap_or_default();
            } else if a.name.eq_ignore_ascii_case("device-uri") {
                p.device_uri = a.as_str().unwrap_or_default();
            } else if a.name.eq_ignore_ascii_case("printer-state") {
                p.state = a.as_i32().unwrap_or(0);
            } else if a.name.eq_ignore_ascii_case("printer-is-accepting-jobs") {
                p.accepting = a.as_bool().unwrap_or(false);
            }
        }
    }
    out
}

/// CLI 入口（子命令已在 main 里识别）。返回进程退出码。
pub fn run(args: &[String]) -> i32 {
    let mut server = "127.0.0.1:1631".to_string();
    let mut cmd = String::new();
    let mut printer: Option<String> = None;
    let mut title: Option<String> = None;
    let mut format: Option<String> = None;
    let mut copies: u32 = 1;
    let mut color_mode: Option<String> = None;
    let mut media: Option<String> = None;
    let mut media_type: Option<String> = None;
    let mut sides: Option<String> = None;
    let mut completed = false;
    let mut user: Option<String> = None;
    let mut password: Option<String> = None;
    let mut use_tls = false;
    let mut tls_ca: Option<PathBuf> = None;
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let take = |i: &mut usize| -> Option<String> {
            *i += 1;
            args.get(*i).cloned()
        };
        match a {
            "--server" | "-s" => {
                if let Some(v) = take(&mut i) {
                    server = v;
                }
            }
            "--printer" | "-p" => {
                if let Some(v) = take(&mut i) {
                    printer = Some(v);
                }
            }
            "--title" => {
                if let Some(v) = take(&mut i) {
                    title = Some(v);
                }
            }
            "--format" => {
                if let Some(v) = take(&mut i) {
                    format = Some(v);
                }
            }
            "--copies" | "-n" => {
                if let Some(v) = take(&mut i) {
                    copies = v.parse().unwrap_or(1);
                }
            }
            "--color-mode" => {
                if let Some(v) = take(&mut i) {
                    color_mode = Some(v);
                }
            }
            "--media" => {
                if let Some(v) = take(&mut i) {
                    media = Some(v);
                }
            }
            "--media-type" => {
                if let Some(v) = take(&mut i) {
                    media_type = Some(v);
                }
            }
            "--sides" => {
                if let Some(v) = take(&mut i) {
                    sides = Some(v);
                }
            }
            "--completed" => completed = true,
            "--user" | "-U" => {
                if let Some(v) = take(&mut i) {
                    user = Some(v);
                }
            }
            "--password" | "-P" => {
                if let Some(v) = take(&mut i) {
                    password = Some(v);
                }
            }
            "--tls" => use_tls = true,
            "--ca" => {
                if let Some(v) = take(&mut i) {
                    tls_ca = Some(PathBuf::from(v));
                }
            }
            s if s.starts_with('-') => {}
            s => {
                if cmd.is_empty() {
                    cmd = s.to_string();
                } else {
                    positional.push(s.to_string());
                }
            }
        }
        i += 1;
    }

    let mut client = Client::parse_target(&server);
    if use_tls {
        client.set_tls(tls_ca);
    }
    if let (Some(u), Some(p)) = (user, password) {
        client.set_credentials(u, p);
    }

    match cmd.as_str() {
        "status" => match client.printers() {
            Ok((st, list)) => {
                if st == HTTP_BLOCKED {
                    blocked_hint();
                    return 1;
                }
                let (n, pending) = match client.jobs(None, false) {
                    Ok((st, _rows)) if st == HTTP_BLOCKED => {
                        blocked_hint();
                        return 1;
                    }
                    Ok((_, rows)) => (
                        rows.len(),
                        rows.iter()
                            .filter(|j| j.state != 9 && j.state != 7 && j.state != 8)
                            .count(),
                    ),
                    Err(e) => {
                        // 不再吞掉错误显示「未完成作业: 0」（会误导）。
                        eprintln!("paperline: 查询作业失败: {e}");
                        return 1;
                    }
                };
                let _ = n;
                println!("paperline @ {}", client.host);
                println!("  IPP 状态: 0x{:04x}", st);
                println!("  打印机: {}", list.len());
                for p in &list {
                    println!(
                        "    - {:<16} state={:<10} accepting={} device={}",
                        p.name,
                        printer_state_label(p.state),
                        p.accepting,
                        if p.device_uri.is_empty() {
                            "-"
                        } else {
                            &p.device_uri
                        }
                    );
                }
                println!("  未完成作业: {}", pending);
                0
            }
            Err(e) => {
                eprintln!("paperline: 连接 {}:{} 失败: {e}", client.host, client.port);
                1
            }
        },
        "list-printers" => match client.printers() {
            Ok((st, list)) => {
                if st == HTTP_BLOCKED {
                    blocked_hint();
                    return 1;
                }
                if st != 0 {
                    eprintln!("paperline: IPP 状态 0x{st:04x}");
                    return 1;
                }
                for p in &list {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        p.name,
                        p.info,
                        p.device_uri,
                        printer_state_label(p.state),
                        if p.accepting { "yes" } else { "no" }
                    );
                }
                0
            }
            Err(e) => {
                eprintln!("paperline: {e}");
                1
            }
        },
        "jobs" => match client.jobs(None, completed) {
            Ok((st, rows)) => {
                if st == HTTP_BLOCKED {
                    blocked_hint();
                    return 1;
                }
                if st != 0 {
                    eprintln!("paperline: IPP 状态 0x{st:04x}");
                    return 1;
                }
                if rows.is_empty() {
                    println!("（无作业）");
                }
                for j in &rows {
                    println!(
                        "#{:<4} {:<24} printer={:<16} state={:<10} fmt={}",
                        j.id,
                        truncate(&j.name, 24),
                        j.printer,
                        job_state_label(j.state),
                        j.format
                    );
                }
                0
            }
            Err(e) => {
                eprintln!("paperline: {e}");
                1
            }
        },
        "cancel" => {
            let Some(id) = positional.first().and_then(|s| s.parse::<u32>().ok()) else {
                eprintln!("用法: paperline cancel JOB_ID [--server HOST:PORT]");
                return 2;
            };
            // 服务端要求 Cancel-Job 指明打印机（防止知道 job-id 就跨打印机
            // 取消），所以先取打印机列表，逐台尝试。
            let (st, printers) = match client.printers() {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("paperline: 连接失败: {e}");
                    return 1;
                }
            };
            if st == HTTP_BLOCKED {
                blocked_hint();
                return 1;
            }
            if printers.is_empty() {
                eprintln!("paperline: 服务端没有打印机");
                return 1;
            }
            let mut last_status = 0u16;
            for p in &printers {
                match client.cancel(&p.name, id) {
                    Ok(0) => {
                        println!("已取消作业 #{id}（{}）", p.name);
                        return 0;
                    }
                    Ok(HTTP_BLOCKED) => {
                        blocked_hint();
                        return 1;
                    }
                    Ok(st) => last_status = st,
                    Err(e) => {
                        eprintln!("paperline: 在 {} 上取消失败: {e}", p.name);
                        return 1;
                    }
                }
            }
            eprintln!("paperline: 作业 #{id} 不存在或已完成（IPP 状态 0x{last_status:04x}）");
            1
        }
        "print" => {
            let Some(file) = positional.first() else {
                eprintln!("用法: paperline print FILE --printer NAME [--title T] [--copies N] [--color-mode auto|color|monochrome] [--media iso_a4_210x297mm|na_letter_8.5x11in] [--media-type stationery|photographic-glossy|luster|semigloss] [--sides one-sided|two-sided-long-edge|two-sided-short-edge] [--server HOST:PORT]");
                return 2;
            };
            let Some(printer_name) = printer.clone() else {
                eprintln!("缺少 --printer NAME");
                return 2;
            };
            let title = title.clone().unwrap_or_else(|| {
                std::path::Path::new(file)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file.clone())
            });
            let path = PathBuf::from(file);
            // 未指定 --format 时按扩展名猜，避免 document-format 缺省导致 pass-through。
            let fmt = match format.as_deref() {
                Some("") | None => crate::util::guess_format(file),
                Some(f) => f.to_string(),
            };
            let attrs = crate::server::JobAttrs {
                media,
                media_type,
                color_mode,
                sides,
                copies: None,
                // 客户端只负责把选项放进 IPP 请求，是否支持双面由服务端按
                // 打印机配置判断。
                duplex_supported: true,
            };
            match client.print(&printer_name, &path, &title, &fmt, copies, &attrs) {
                Ok((st, id)) => {
                    if st == HTTP_BLOCKED {
                        blocked_hint();
                        1
                    } else if st == 0 {
                        println!("已提交：job-id={:?} printer={}", id, printer_name);
                        0
                    } else {
                        eprintln!("paperline: IPP 状态 0x{st:04x}");
                        1
                    }
                }
                Err(e) => {
                    eprintln!("paperline: {e}");
                    1
                }
            }
        }
        other => {
            eprintln!("未知子命令: {other}");
            2
        }
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n.saturating_sub(1)).collect::<String>() + "…"
    }
}

/// IPP printer-state 枚举 → 可读标签（3 idle / 4 processing / 5 stopped）。
fn printer_state_label(v: i32) -> &'static str {
    match v {
        4 => "processing",
        5 => "stopped",
        _ => "idle",
    }
}

/// IPP job-state 枚举 → 可读标签。
fn job_state_label(v: i32) -> &'static str {
    match v {
        3 => "pending",
        4 => "pending-held",
        5 => "processing",
        6 => "processing-stopped",
        7 => "canceled",
        8 => "aborted",
        9 => "completed",
        _ => "unknown",
    }
}
