// SPDX-License-Identifier: GPL-2.0-or-later

//! HTTP/1.1 + IPP 服务端（M1）。
//!
//! 每连接一个线程；解析 IPP 请求，分发到各操作，返回 IPP 响应。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::config::{Config, Printer};
use crate::ipp::{
    CollectionMember, Group, Request, Response, OP_CANCEL_JOB, OP_GET_JOBS, OP_GET_JOB_ATTRIBUTES,
    OP_GET_PRINTERS, OP_GET_PRINTER_ATTRIBUTES, OP_PRINT_JOB, OP_VALIDATE_JOB,
    STATUS_ATTR_NOT_SUPPORTED, STATUS_BAD_REQUEST, STATUS_CONFLICT,
    STATUS_DOC_FORMAT_NOT_SUPPORTED, STATUS_NOT_FOUND, STATUS_NOT_POSSIBLE, STATUS_OK, TAG_CHARSET,
    TAG_KEYWORD, TAG_MIME, TAG_NAME, TAG_NATURAL_LANG, TAG_RANGE, TAG_TEXT, TAG_URI,
};
use crate::jobs::{JobState, JobStore, WhichJobs};

pub struct Server {
    pub config: Config,
    pub jobs: Arc<Mutex<JobStore>>,
    /// 用户打印偏好（颜色/份数/介质/纸型/单双面），按 requesting-user-name 记忆。
    prefs: Arc<Mutex<crate::prefs::Prefs>>,
    acl: crate::security::Acl,
    auth: crate::security::Authenticator,
}

/// 未认证请求体上限（64 MB）。超限直接拒绝，**不预分配**，避免
/// `Content-Length: 10^18` 这类头部触发 `vec![0u8; len]` 直接把进程搞 abort。
pub(crate) const MAX_BODY_LEN: usize = 64 * 1024 * 1024;

/// 单行（请求行 / header 行 / chunk 尺寸行）长度上限。
/// 没有上限时，慢速/恶意对端可以无限增长一行，直到 OOM。
const MAX_LINE_LEN: usize = 8 * 1024;
/// 单个请求的 header 条数上限。
const MAX_HEADERS: usize = 100;
/// 明文/LPD socket 读写超时。慢速 DoS（每秒 1 字节）不能永久占用线程。
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
/// keep-alive 连接两次请求之间的最大空闲时间。
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// 单个连接的总生命周期上限（防止永久 keep-alive 累积线程）。
const MAX_CONN_DURATION: Duration = Duration::from_secs(3600);
/// 并发连接数上限。超出直接关闭，避免线程耗尽。
const MAX_CONNS: usize = 256;

/// 取 jobs 锁：线程 panic 导致锁中毒时恢复内部数据，而不是让所有请求
/// 继续在 poisoned 锁上 panic（雪崩）。
fn jobs_guard(jobs: &Mutex<JobStore>) -> MutexGuard<'_, JobStore> {
    jobs.lock().unwrap_or_else(|e| e.into_inner())
}

impl Server {
    pub fn new(config: Config) -> Self {
        let store = crate::store::Store::new(config.spool_dir.clone());
        match store.cleanup_orphan_docs() {
            Ok(n) if n > 0 => eprintln!("paperline: 已清理 {n} 个孤立文档"),
            Ok(_) => {}
            Err(e) => eprintln!("paperline: 清理孤立文档失败: {e}"),
        }
        if config.job_retention_days > 0 {
            let older = Duration::from_secs(config.job_retention_days.saturating_mul(86_400));
            match store.cleanup_terminal(older) {
                Ok(n) if n > 0 => {
                    eprintln!(
                        "paperline: 已清理 {n} 个超过 {} 天的终态作业",
                        config.job_retention_days
                    );
                }
                Ok(_) => {}
                Err(e) => eprintln!("paperline: 清理终态作业失败: {e}"),
            }
        }
        let jobs = match JobStore::open(Some(store)) {
            Ok(j) => Arc::new(Mutex::new(j)),
            Err(e) => {
                // 拒绝启动：回退内存存储会从 id=1 覆盖已有 spool 票/文档。
                eprintln!("paperline: spool 恢复失败，拒绝启动以避免覆盖已有作业: {e}");
                std::process::exit(1);
            }
        };
        let acl =
            crate::security::Acl::new(config.acl_enabled, config.acl_order, config.acl.clone());
        let auth =
            crate::security::Authenticator::from_config(&config.auth_type, &config.auth_user_file);
        if acl.is_enabled() {
            eprintln!(
                "paperline: ACL 生效（{} 条规则，order={:?}）",
                config.acl.len(),
                config.acl_order
            );
        } else if config.listen.iter().any(|l| !listen_is_loopback(l)) {
            // 默认部署最容易踩的坑：照抄示例监听 `*:1631` 且认证全关，
            // 等于把 Web 管理页（上传/取消/看作业名）与 IPP 对整个局域网开放。
            eprintln!(
                "paperline: 警告：监听非回环地址（{:?}）且未启用 ACL/Basic 认证；\
                 Web 管理页与 IPP 对能访问该端口的所有人开放",
                config.listen
            );
        }
        if !auth.is_enabled() && config.tls_cert.is_none() {
            eprintln!("paperline: 警告：未启用 TLS，文档与 Basic 凭据将明文传输");
        }
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::load(&config.spool_dir)));
        if let Ok(p) = prefs.lock() {
            if !p.users.is_empty() {
                eprintln!("paperline: 已加载 {} 个用户的打印偏好", p.users.len());
            }
        }
        Self {
            config,
            jobs,
            prefs,
            acl,
            auth,
        }
    }

    pub fn run(&self) -> std::io::Result<()> {
        // 配置里已不存在的打印机：其 Pending 作业没有 worker 会取走，
        // 启动时直接置 Aborted，避免永久孤儿。
        let printer_names: Vec<String> = self
            .config
            .printers
            .iter()
            .map(|p| p.name.clone())
            .collect();
        jobs_guard(&self.jobs).abort_orphan_pending(&printer_names);
        // 后台作业 worker：从队列取 Pending 作业执行；看门狗负责超时中止。
        let watches: WatchMap = Arc::new(Mutex::new(HashMap::new()));
        // 每台打印机一个 worker：同一打印机仍串行（避免并发出纸/顺序错乱），
        // 不同打印机可并行，避免单线程 worker 被一个大作业卡住整个队列。
        for p in &self.config.printers {
            spawn_worker(
                self.config.clone(),
                Arc::clone(&self.jobs),
                watches.clone(),
                p.name.clone(),
            );
        }
        spawn_watchdog(self.config.clone(), Arc::clone(&self.jobs), watches);

        // M5：mDNS 广播（失败不影响打印服务）
        let host = crate::dnssd::hostname();
        let port = crate::config::listen_port(&self.config.listen).unwrap_or(631);
        let tls_enabled = self.config.tls_cert.is_some() && self.config.tls_key.is_some();
        let advertiser = if self.config.mdns_enabled {
            crate::dnssd::Advertiser::new(
                &self.config.printers,
                &host,
                port,
                tls_enabled,
                &self.config.filter_convs,
            )
        } else {
            eprintln!("paperline: mDNS 已按配置关闭（MDNS Off），请用外部 avahi 发公告");
            None
        };

        let result = self.serve_listeners();

        if let Some(a) = advertiser {
            a.stop();
        }
        result
    }

    fn serve_listeners(&self) -> std::io::Result<()> {
        crate::tls::install_provider_once();
        let tls: Option<std::sync::Arc<crate::tls::TlsAcceptor>> =
            match (&self.config.tls_cert, &self.config.tls_key) {
                (Some(c), Some(k)) => match crate::tls::TlsAcceptor::load(c, k) {
                    Ok(a) => {
                        eprintln!("paperline: TLS 已启用（{} / {}）", c.display(), k.display());
                        Some(std::sync::Arc::new(a))
                    }
                    Err(e) => {
                        // 不降级明文：否则 Basic 凭据与文档会明文传输。
                        return Err(std::io::Error::other(format!(
                            "TLS 初始化失败（拒绝降级明文）: {e}"
                        )));
                    }
                },
                _ => None,
            };

        let mut handles = Vec::new();
        // 并发连接上限：超出直接关闭，避免每连接一线程被打爆。
        let conns = Arc::new(AtomicUsize::new(0));
        for listen in &self.config.listen {
            let listener = TcpListener::bind(listen)?;
            eprintln!("paperline: listening on {listen}");
            let cfg = self.config.clone();
            let jobs = Arc::clone(&self.jobs);
            let acl = self.acl.clone();
            let auth = self.auth.clone();
            let tls = tls.clone();
            let prefs = Arc::clone(&self.prefs);
            let conns = Arc::clone(&conns);
            handles.push(std::thread::spawn(move || {
                for stream in listener.incoming() {
                    match stream {
                        Ok(mut s) => {
                            let peer = match s.peer_addr() {
                                Ok(p) => p,
                                Err(_) => continue,
                            };
                            // 连接级读写超时：慢速 DoS（每秒 1 字节）不能
                            // 把线程和内存永久占住。
                            // 读超时用 IDLE_TIMEOUT，使 keep-alive 空闲上限真正
                            // 生效（否则 30s 的 SOCKET_TIMEOUT 会先断开连接）；
                            // 写超时仍用 SOCKET_TIMEOUT。
                            let _ = s.set_read_timeout(Some(IDLE_TIMEOUT));
                            let _ = s.set_write_timeout(Some(SOCKET_TIMEOUT));
                            if conns.fetch_add(1, Ordering::AcqRel) >= MAX_CONNS {
                                conns.fetch_sub(1, Ordering::AcqRel);
                                eprintln!("paperline: 并发连接超过 {MAX_CONNS}，关闭 {peer}");
                                continue;
                            }
                            let conn_guard = ConnGuard {
                                counter: Arc::clone(&conns),
                            };
                            let cfg = cfg.clone();
                            let jobs = Arc::clone(&jobs);
                            let acl = acl.clone();
                            let auth = auth.clone();
                            let tls = tls.clone();
                            let prefs = Arc::clone(&prefs);
                            std::thread::spawn(move || {
                                let _guard = conn_guard;
                                match &tls {
                                    Some(acc) => match acc.accept(s) {
                                        Ok(mut ts) => {
                                            let _ = ts.sock.set_read_timeout(Some(IDLE_TIMEOUT));
                                            let _ = ts.sock.set_write_timeout(Some(SOCKET_TIMEOUT));
                                            let _ = serve_stream(
                                                &mut ts, &peer, &cfg, &jobs, &prefs, &acl, &auth,
                                            );
                                        }
                                        Err(e) => {
                                            eprintln!("paperline: TLS 握手失败 {peer}: {e}")
                                        }
                                    },
                                    None => {
                                        let _ = serve_stream(
                                            &mut s, &peer, &cfg, &jobs, &prefs, &acl, &auth,
                                        );
                                    }
                                }
                            });
                        }
                        Err(e) => eprintln!("accept error: {e}"),
                    }
                }
            }));
        }
        for h in handles {
            let _ = h.join();
        }
        Ok(())
    }
}

/// 连接计数守卫：连接线程结束时递减，避免计数只增不减。
struct ConnGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 从监听串取主机部分：去掉端口，并剥掉 IPv6 方括号。
/// `[::1]:1631` → `::1`；`*:1631` → `*`（调用方按未指定处理）。
fn listen_host(l: &str) -> &str {
    let host = l.rsplit_once(':').map(|(h, _)| h).unwrap_or(l);
    let host = host.trim_start_matches('*');
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

/// 监听地址是否为回环（用于暴露面警告）。
fn listen_is_loopback(l: &str) -> bool {
    if l.starts_with('/') || l.starts_with('(') {
        return true; // Unix socket 不对外
    }
    let host = listen_host(l);
    if host.is_empty() || host == "0.0.0.0" || host == "::" {
        return false;
    }
    host.parse::<std::net::Ipv4Addr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
        || host
            .parse::<std::net::Ipv6Addr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
fn serve_stream<S: Read + Write>(
    stream: &mut S,
    peer: &std::net::SocketAddr,
    cfg: &Config,
    jobs: &Mutex<JobStore>,
    prefs: &Arc<Mutex<crate::prefs::Prefs>>,
    acl: &crate::security::Acl,
    auth: &crate::security::Authenticator,
) -> std::io::Result<()> {
    // 整个连接复用同一个 BufReader：否则每次 read_request 新建 BufReader，
    // 预读进缓冲的下一个请求会随 drop 丢失（HTTP keep-alive 第二个请求消失）。
    let mut reader = BufReader::new(stream);
    let conn_start = Instant::now();
    let mut last_activity = Instant::now();
    loop {
        // 空闲 / 总时长上限：keep-alive 连接不能无限累积。
        if last_activity.elapsed() > IDLE_TIMEOUT {
            return Ok(());
        }
        if conn_start.elapsed() > MAX_CONN_DURATION {
            return Ok(());
        }
        let (method, path, version, headers, body) = match read_request(&mut reader) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                write_response(
                    reader.get_mut(),
                    413,
                    "text/plain",
                    b"request body too large\n",
                    false,
                    None,
                )?;
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                write_response(
                    reader.get_mut(),
                    400,
                    "text/plain",
                    b"bad request\n",
                    false,
                    None,
                )?;
                return Ok(());
            }
            Err(_) => return Ok(()),
        };
        let keep_alive = keep_alive_requested(&version, &headers);
        // 诊断：打印请求行与关键头，定位 iPhone 的请求格式。
        {
            let mut hs = String::new();
            for (k, v) in &headers {
                let lk = k.to_ascii_lowercase();
                if matches!(
                    lk.as_str(),
                    "content-length"
                        | "transfer-encoding"
                        | "user-agent"
                        | "expect"
                        | "connection"
                        | "content-type"
                ) {
                    // {:?} 转义控制字符，避免 CR/LF 注入日志行。
                    hs.push_str(&format!(" {k}={v:?}"));
                }
            }
            eprintln!("[req] {method} {path} body_len={}{hs}", body.len());
        }

        // ---- M7：先 ACL，再认证；/healthz 豁免（监控友好）----
        // 认证通过后记下身份，供 Get-Jobs/属性查询与 Web 提交绑定，
        // 防止客户端用 requesting-user-name 冒充他人。
        let mut auth_user: Option<String> = None;
        if path != "/healthz" {
            if !acl.allows(peer.ip()) {
                write_response(
                    reader.get_mut(),
                    403,
                    "text/plain",
                    b"forbidden by acl\n",
                    keep_alive,
                    None,
                )?;
                eprintln!("{peer} {method} {path} -> 403 (acl)");
                if !keep_alive {
                    return Ok(());
                }
                continue;
            }
            let auth_header = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .map(|(_, v)| v.as_str());
            if auth.is_enabled() {
                match auth.verify_user(auth_header) {
                    Some(u) => auth_user = Some(u),
                    None => {
                        write_response(
                            reader.get_mut(),
                            401,
                            "text/plain",
                            b"authentication required\n",
                            keep_alive,
                            Some("WWW-Authenticate: Basic realm=\"paperline\""),
                        )?;
                        eprintln!("{peer} {method} {path} -> 401 (auth)");
                        if !keep_alive {
                            return Ok(());
                        }
                        continue;
                    }
                }
            }
        }

        let (status, ctype, out) = if method == "GET" && path == "/healthz" {
            (200u16, "text/plain", b"ok\n".to_vec())
        } else if let Some((s, c, o)) = crate::web::handle(
            cfg,
            jobs,
            prefs,
            &cfg.spool_dir,
            &method,
            &path,
            &headers,
            &body,
            auth_user.as_deref(),
        ) {
            (s, c, o)
        } else if method == "POST" && (path.starts_with("/printers/") || path == "/") {
            // 用请求的 Host 构造规范 URI：既不回显客户端可能伪造的
            // printer-uri，又保证返回的地址对客户端可达（iPhone 会继续
            // 用它发后续 IPP 请求）。
            let host_header = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("host"))
                .map(|(_, v)| v.clone());
            let (s, o) = dispatch_ipp(
                cfg,
                jobs,
                &path,
                &body,
                host_header.as_deref(),
                prefs,
                auth_user.as_deref(),
                auth.is_enabled(),
            );
            let ipp = if o.len() >= 4 {
                u16::from_be_bytes([o[2], o[3]])
            } else {
                0
            };
            eprintln!(
                "  [ipp] {method} {path} body={} http={s} ipp=0x{ipp:04x}",
                body.len()
            );
            (s, "application/ipp", o)
        } else {
            (404, "text/plain", b"not found".to_vec())
        };

        write_response(reader.get_mut(), status, ctype, &out, keep_alive, None)?;
        eprintln!("{peer} {method} {path} -> {status}");
        last_activity = Instant::now();
        if !keep_alive {
            return Ok(());
        }
    }
}

type RequestLine = (String, String, String, Vec<(String, String)>, Vec<u8>);

/// HTTP keep-alive 语义：HTTP/1.1 默认保持连接（除非 `Connection: close`）；
/// HTTP/1.0 默认关闭（除非显式 `Connection: keep-alive`）。
fn keep_alive_requested(version: &str, headers: &[(String, String)]) -> bool {
    let conn = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("connection"))
        .map(|(_, v)| v.to_ascii_lowercase());
    if version == "HTTP/1.0" {
        conn.as_deref() == Some("keep-alive")
    } else {
        conn.as_deref() != Some("close")
    }
}

/// 读取一行（含换行），带长度上限。
///
/// 不用 `BufRead::read_line`：它会把整行读进 `String`，恶意/异常对端发一条
/// 永不换行的超长行就能让内存无限增长。这里按块填充，超过上限立即报错。
fn read_line_limited<R: BufRead>(reader: &mut R, max: usize) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            return Ok(if buf.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&buf).into_owned())
            });
        }
        let avail_len = avail.len();
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            buf.extend_from_slice(&avail[..pos + 1]);
            reader.consume(pos + 1);
            if buf.len() > max {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "line too long",
                ));
            }
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }
        if buf.len() + avail_len > max {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "line too long",
            ));
        }
        buf.extend_from_slice(avail);
        reader.consume(avail_len);
    }
}

fn read_request<R: BufRead>(reader: &mut R) -> std::io::Result<RequestLine> {
    let Some(line) = read_line_limited(reader, MAX_LINE_LEN)? else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "eof",
        ));
    };
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    while let Some(h) = read_line_limited(reader, MAX_LINE_LEN)? {
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "too many headers",
            ));
        }
        if let Some((k, v)) = h.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim().to_string();
            if k == "content-length" {
                match v.parse::<usize>() {
                    Ok(n) => content_length = Some(n),
                    Err(_) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "bad content-length",
                        ))
                    }
                }
            } else if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
            headers.push((k, v));
        }
    }

    let body = if chunked {
        read_chunked(reader)?
    } else {
        let len = content_length.unwrap_or(0);
        if len > MAX_BODY_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("content-length {len} exceeds limit {MAX_BODY_LEN}"),
            ));
        }
        let mut b = vec![0u8; len];
        reader.read_exact(&mut b)?;
        b
    };
    Ok((method, path, version, headers, body))
}

/// 读取 HTTP chunked 请求体（iPhone AirPrint / CFNetwork 使用）。
fn read_chunked<R: BufRead>(reader: &mut R) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(line) = read_line_limited(reader, MAX_LINE_LEN)? {
        let size_str = line.trim().split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| std::io::Error::other(format!("bad chunk size: {line:?}")))?;
        if size > MAX_BODY_LEN || out.len() + size > MAX_BODY_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("chunk size {size} exceeds limit {MAX_BODY_LEN}"),
            ));
        }
        if size == 0 {
            // 读完 trailers 直到空行
            while let Some(t) = read_line_limited(reader, MAX_LINE_LEN)? {
                if t.trim().is_empty() {
                    break;
                }
            }
            break;
        }
        let mut buf = vec![0u8; size];
        reader.read_exact(&mut buf)?;
        out.extend_from_slice(&buf);
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if crlf != *b"\r\n" {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("chunk 数据后应为 CRLF，收到 {crlf:?}"),
            ));
        }
    }
    Ok(out)
}

fn write_response<W: Write>(
    stream: &mut W,
    status: u16,
    content_type: &str,
    body: &[u8],
    keep_alive: bool,
    extra_header: Option<&str>,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        303 => "See Other",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "OK",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: {}\r\n{}\r\n",
        body.len(),
        if keep_alive { "keep-alive" } else { "close" },
        extra_header.map(|h| format!("{h}\r\n")).unwrap_or_default()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

#[allow(clippy::too_many_arguments)]
fn dispatch_ipp(
    cfg: &Config,
    jobs: &Mutex<JobStore>,
    path: &str,
    body: &[u8],
    host: Option<&str>,
    prefs: &Arc<Mutex<crate::prefs::Prefs>>,
    auth_user: Option<&str>,
    auth_enabled: bool,
) -> (u16, Vec<u8>) {
    let scheme = uri_scheme(cfg);
    let web_scheme = web_scheme(cfg);
    let req = match Request::parse(body) {
        Some(r) => r,
        None => {
            return ipp_error(STATUS_BAD_REQUEST, req_id(body));
        }
    };

    let printer = resolve_printer(cfg, path, &req);

    let op = req.operation;
    {
        let head: Vec<String> = body.iter().take(8).map(|b| format!("{b:02x}")).collect();
        eprintln!("  [ipp-hdr] {}", head.join(" "));
    }
    eprintln!(
        "  [ipp-req] op=0x{op:04x} path={path} printer-uri={:?} doc-format={:?}",
        req.get_str("printer-uri"),
        req.get_str("document-format")
    );
    if op == OP_GET_PRINTER_ATTRIBUTES {
        let mut wanted = Vec::new();
        for a in &req.attrs {
            let v = String::from_utf8_lossy(&a.value);
            if !v.is_empty() {
                // 按 **char** 截断：按字节切可能落在多字节 UTF-8 的续字节上，
                // Rust 的 str 索引会 panic（未认证远程可触发）。
                let trunc: String = v.chars().take(60).collect();
                wanted.push(format!("{}={}", a.name, trunc));
            } else {
                wanted.push(a.name.clone());
            }
        }
        eprintln!("  [ipp-req] requested-attrs: {wanted:?}");
    }
    let resp = match req.operation {
        OP_GET_PRINTER_ATTRIBUTES => match &printer {
            PrinterSel::One(p) => printer_attributes(
                jobs,
                &req,
                p,
                host,
                prefs,
                auth_user,
                scheme,
                web_scheme,
                auth_enabled,
                &cfg.filter_convs,
            ),
            PrinterSel::All => err_resp(STATUS_BAD_REQUEST, &req),
            PrinterSel::None => err_resp(STATUS_NOT_FOUND, &req),
        },
        OP_PRINT_JOB => match &printer {
            PrinterSel::One(p) => {
                print_job(cfg, jobs, &req, body, p, host, prefs, auth_user, scheme)
            }
            _ => {
                eprintln!(
                    "  [ipp] Print-Job 找不到队列 path={path} printer-uri={:?}",
                    req.get_str("printer-uri")
                );
                err_resp(STATUS_NOT_FOUND, &req)
            }
        },
        OP_VALIDATE_JOB => match &printer {
            PrinterSel::One(p) => validate_job(&req, p),
            _ => err_resp(STATUS_BAD_REQUEST, &req),
        },
        OP_CANCEL_JOB => match req.get_i32("job-id") {
            Some(id) => {
                let id = id as u32;
                let owner_ok = {
                    let store = jobs_guard(jobs);
                    match &printer {
                        PrinterSel::One(p) => store
                            .get(id)
                            .map(|j| {
                                j.printer == p.name
                                    && auth_user.map(|u| j.user == u).unwrap_or(true)
                            })
                            .unwrap_or(false),
                        // `_` 不是合法队列：Cancel-Job 必须指明打印机，
                        // 否则知道自增 job-id 就能取消任意打印机上的作业。
                        // （CLI 会先取打印机列表，逐台尝试。）
                        PrinterSel::All => false,
                        PrinterSel::None => false,
                    }
                };
                if !owner_ok {
                    err_resp(STATUS_CONFLICT, &req)
                } else {
                    let ok = jobs_guard(jobs).cancel(id);
                    let status = if ok { STATUS_OK } else { STATUS_CONFLICT };
                    err_resp(status, &req)
                }
            }
            None => err_resp(STATUS_BAD_REQUEST, &req),
        },
        // Get-Jobs / Get-Job-Attributes 必须按 printer-uri 限定到本打印机，
        // 否则可跨打印机枚举 job-name / job-originating-user-name。
        OP_GET_JOBS => match &printer {
            PrinterSel::One(p) => get_jobs(jobs, &req, Some(p), host, auth_user, scheme),
            PrinterSel::All => get_jobs(jobs, &req, None, host, auth_user, scheme),
            PrinterSel::None => err_resp(STATUS_BAD_REQUEST, &req),
        },
        OP_GET_PRINTERS => get_printers(cfg, &req),
        OP_GET_JOB_ATTRIBUTES => match req.get_i32("job-id") {
            Some(id) => {
                let id = id as u32;
                // 已认证时强制用认证身份，忽略客户端自报的 requesting-user-name。
                let user = match auth_user {
                    Some(u) => u.to_string(),
                    None => req.get_str("requesting-user-name").unwrap_or_default(),
                };
                // 借用而非 clone：作业 data 可达 64MB，属性查询不需要它。
                let store = jobs_guard(jobs);
                let job = match &printer {
                    PrinterSel::One(p) => store.get(id).filter(|j| j.printer == p.name),
                    PrinterSel::All => store.get(id),
                    PrinterSel::None => None,
                }
                .filter(|j| match auth_user {
                    Some(u) => j.user == u,
                    None => user.is_empty() || j.user == user,
                });
                match job {
                    Some(j) => job_attributes(&req, j, host, scheme),
                    None => {
                        if matches!(printer, PrinterSel::None) {
                            err_resp(STATUS_BAD_REQUEST, &req)
                        } else {
                            err_resp(STATUS_NOT_FOUND, &req)
                        }
                    }
                }
            }
            None => err_resp(STATUS_BAD_REQUEST, &req),
        },
        _ => err_resp(STATUS_BAD_REQUEST, &req),
    };
    (200, resp)
}

/// 打印机解析结果：指定队列 / 全部（`_`）/ 无法解析。
#[allow(clippy::large_enum_variant)]
enum PrinterSel {
    One(Printer),
    All,
    None,
}

/// 从请求路径或 `printer-uri` 解析目标队列。
///
/// `_` / 空名表示「全部」，供 CLI 的 `jobs`/`status` 使用；其它未知名返回
/// `None`（调用方按操作决定 400/404）。
fn resolve_printer(cfg: &Config, path: &str, req: &Request) -> PrinterSel {
    let from_path = path
        .strip_prefix("/printers/")
        .map(|s| s.trim_end_matches('/').trim());
    let name = match from_path {
        Some(n) if !n.is_empty() => Some(n.to_string()),
        _ => req.get_str("printer-uri").and_then(|uri| {
            let name = uri.trim_end_matches('/').rsplit('/').next().unwrap_or("");
            if name.is_empty() {
                None
            } else {
                Some(name.to_string())
            }
        }),
    };
    let Some(name) = name else {
        return PrinterSel::None;
    };
    if name == "_" {
        return PrinterSel::All;
    }
    match cfg.printers.iter().find(|p| p.name == name) {
        Some(p) => PrinterSel::One(p.clone()),
        None => PrinterSel::None,
    }
}

/// Validate-Job：与 Print-Job 走同一套取值校验，避免「验证通过、提交被拒」
/// 或反之。没有文档可校验，只校验作业属性。
fn validate_job(req: &Request, p: &Printer) -> Vec<u8> {
    let mut attrs = JobAttrs::from_req(req);
    attrs.duplex_supported = p.duplex;
    match attrs.to_options_for(p) {
        Ok(_) => err_resp(STATUS_OK, req),
        Err(e) => {
            eprintln!("paperline: Validate-Job 拒绝：{e}");
            err_resp(STATUS_ATTR_NOT_SUPPORTED, req)
        }
    }
}

fn err_resp(status: u16, req: &Request) -> Vec<u8> {
    op_group_with_status(req, status).finish()
}

fn op_group(req: &Request) -> Response {
    op_group_with_status(req, STATUS_OK)
}

fn op_group_with_status(req: &Request, status: u16) -> Response {
    let charset = req
        .get_str("attributes-charset")
        .unwrap_or_else(|| "utf-8".into());
    let lang = req
        .get_str("attributes-natural-language")
        .unwrap_or_else(|| "en".into());
    Response::new(status, req.request_id)
        .group(Group::Operation)
        .attr(TAG_CHARSET, "attributes-charset", charset.as_bytes())
        .attr(
            TAG_NATURAL_LANG,
            "attributes-natural-language",
            lang.as_bytes(),
        )
}

fn ipp_error(status: u16, request_id: u32) -> (u16, Vec<u8>) {
    // RFC 8011 §4.1.4：即使出错也须带 operation-attributes-tag。
    let resp = Response::new(status, request_id)
        .group(Group::Operation)
        .attr(TAG_CHARSET, "attributes-charset", b"utf-8")
        .attr(TAG_NATURAL_LANG, "attributes-natural-language", b"en")
        .finish();
    (200, resp)
}

fn req_id(body: &[u8]) -> u32 {
    if body.len() >= 8 {
        u32::from_be_bytes([body[4], body[5], body[6], body[7]])
    } else {
        1
    }
}

/// 清洗请求 `Host` 头：只允许主机名字符与端口，拒绝空白/控制字符/斜杠。
/// Host 会被拼进返回给客户端的 `printer-uri` / `job-uri`，不校验就能注入
/// 换行或多余 URI 成分。
fn sanitize_host(h: &str) -> Option<&str> {
    let h = h.trim();
    if h.is_empty() {
        return None;
    }
    // 只放行主机名/IPv6 字面量/端口所需字符，拒绝 `# ? @ \` 等可能被
    // 客户端解析出歧义的字符。
    if !h
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':' | b'[' | b']'))
    {
        return None;
    }
    Some(h)
}

/// 本地规范打印机 URI：优先用请求的 `Host`（对客户端可达），缺省
/// `localhost`。绝不直接回显客户端提供的 `printer-uri` 属性。
fn canonical_printer_uri(p: &Printer, host: Option<&str>, scheme: &str) -> String {
    match host.and_then(sanitize_host) {
        Some(h) => format!("{scheme}://{}{}", h, p.uri_path()),
        None => format!("{scheme}://localhost{}", p.uri_path()),
    }
}

/// 本地规范 Web URI（`printer-more-info` / `printer-strings-uri` 用）。
fn canonical_web_uri(p: &Printer, host: Option<&str>, scheme: &str) -> String {
    match host.and_then(sanitize_host) {
        Some(h) => format!("{scheme}://{}{}", h, p.uri_path()),
        None => format!("{scheme}://localhost{}", p.uri_path()),
    }
}

/// TLS 配置存在时用 `ipps`，否则 `ipp`。
fn uri_scheme(cfg: &Config) -> &'static str {
    if cfg.tls_cert.is_some() && cfg.tls_key.is_some() {
        "ipps"
    } else {
        "ipp"
    }
}

/// TLS 配置存在时用 `https`，否则 `http`。
fn web_scheme(cfg: &Config) -> &'static str {
    if cfg.tls_cert.is_some() && cfg.tls_key.is_some() {
        "https"
    } else {
        "http"
    }
}

/// 按打印机颜色能力生成 AirPrint 预设（Color / Black & White）。
fn job_presets(p: &Printer) -> Vec<Vec<CollectionMember>> {
    let media_type = p.media_type_default();
    let media_col = || {
        vec![
            CollectionMember::attr("media-type", TAG_KEYWORD, media_type.as_bytes().to_vec()),
            CollectionMember::attr("media-source", TAG_KEYWORD, b"auto".to_vec()),
        ]
    };
    let mut presets = Vec::new();
    if p.color_supported() {
        presets.push(vec![
            CollectionMember::attr("preset-name", TAG_NAME, b"Color".to_vec()),
            CollectionMember::attr("print-color-mode", TAG_KEYWORD, b"color".to_vec()),
            CollectionMember::attr("sides", TAG_KEYWORD, b"one-sided".to_vec()),
            CollectionMember::collection("media-col", media_col()),
        ]);
    }
    if p.color_modes()
        .iter()
        .any(|m| matches!(*m, "monochrome" | "auto-monochrome"))
    {
        presets.push(vec![
            CollectionMember::attr("preset-name", TAG_NAME, b"Black & White".to_vec()),
            CollectionMember::attr("print-color-mode", TAG_KEYWORD, b"monochrome".to_vec()),
            CollectionMember::attr("sides", TAG_KEYWORD, b"one-sided".to_vec()),
            CollectionMember::collection("media-col", media_col()),
        ]);
    }
    if presets.is_empty() {
        let mode = p
            .color_modes()
            .first()
            .map(|m| (*m).to_string())
            .unwrap_or_else(|| "auto".to_string());
        presets.push(vec![
            CollectionMember::attr("preset-name", TAG_NAME, b"Default".to_vec()),
            CollectionMember::attr("print-color-mode", TAG_KEYWORD, mode.into_bytes()),
            CollectionMember::attr("sides", TAG_KEYWORD, b"one-sided".to_vec()),
            CollectionMember::collection("media-col", media_col()),
        ]);
    }
    presets
}

/// 标准的操作属性组（charset / natural-language）。
/// AirPrint/driverless 打印需要的完整打印机属性集。
#[allow(clippy::too_many_arguments)]
fn printer_attributes(
    jobs: &Mutex<JobStore>,
    req: &Request,
    p: &Printer,
    host: Option<&str>,
    prefs: &Arc<Mutex<crate::prefs::Prefs>>,
    auth_user: Option<&str>,
    scheme: &str,
    web_scheme: &str,
    auth_enabled: bool,
    filter_convs: &[crate::mime::Conv],
) -> Vec<u8> {
    let supported_formats = crate::config::supported_document_formats(filter_convs, p);
    // 不回显客户端提供的 printer-uri（否则可把客户端引导到攻击者 URI）；
    // 用请求的 Host 构造本地规范地址。
    let canonical_uri = canonical_printer_uri(p, host, scheme);
    // AirPrint 1.8 §9.2.79：printer-strings-uri 指向打印机本地的 text/strings
    // 目录，按请求语言返回对应 URI。TLS 部署必须用 https，否则客户端会去连
    // 明文端口。
    let lang = req
        .get_str("attributes-natural-language")
        .unwrap_or_else(|| "en".to_string());
    let strings_uri = match host.and_then(sanitize_host) {
        Some(h) => format!("{web_scheme}://{h}/strings/{lang}.strings"),
        None => format!("{web_scheme}://localhost/strings/{lang}.strings"),
    };
    let more_info = canonical_web_uri(p, host, web_scheme);
    // 按请求用户返回上次成功提交的选项作为默认值，让 iPhone 打印界面
    // 预选上次的选择（iOS 自身不会记住）。
    // 已认证时忽略客户端自报用户，避免读取他人保存的默认选项。
    let user = match auth_user {
        Some(u) => u.to_string(),
        None => req.get_str("requesting-user-name").unwrap_or_default(),
    };
    let (pref, copies_default) = {
        let ps = prefs.lock().unwrap_or_else(|e| e.into_inner());
        let pref = ps.get(&user).cloned().unwrap_or_default();
        // 复用 Prefs 的清洗逻辑，避免与内联过滤漂移。
        let c = ps.sanitized_copies(&user).unwrap_or(1) as i32;
        (pref, c)
    };
    // prefs 来自本地文件，可能手写/损坏；只广播合法范围，避免客户端
    // 拿到 copies-default=0 这类非法值。
    let color_modes = p.color_modes();
    let media_sizes = p.media_sizes();
    let media_types = p.media_types();
    let sides_default = pref
        .sides
        .as_deref()
        .filter(|s| SIDES_SUPPORTED.contains(s))
        .unwrap_or("one-sided");
    let color_default = pref
        .color_mode
        .as_deref()
        .filter(|c| color_modes.contains(c))
        .map(str::to_string)
        .unwrap_or_else(|| {
            p.color_modes()
                .first()
                .map(|s| (*s).to_string())
                .unwrap_or_else(|| "auto".to_string())
        });
    let media_default = pref
        .media
        .as_deref()
        .filter(|m| media_sizes.contains(m))
        .map(str::to_string)
        .unwrap_or_else(|| p.media_default());
    let media_type_default = pref
        .media_type
        .as_deref()
        .filter(|m| media_types.contains(m))
        .map(str::to_string)
        .unwrap_or_else(|| p.media_type_default());
    let make_model = p.make_model.as_deref().unwrap_or("IPP Everywhere");
    // 只取计数，不克隆文档数据（否则每次 iPhone 查属性都会复制整队文档）。
    let queued = jobs_guard(jobs).list_meta(WhichJobs::NotCompleted).len();
    let presets = job_presets(p);

    let mut r = op_group(req)
        .group(Group::Printer)
        .attr(TAG_URI, "printer-uri-supported", canonical_uri.as_bytes())
        .attr(TAG_NAME, "printer-name", p.name.as_bytes())
        .attr(
            TAG_URI,
            "printer-uuid",
            crate::dnssd::printer_uuid(&p.name).as_bytes(),
        )
        .attr(
            TAG_TEXT,
            "printer-device-id",
            format!("MFG:{make_model};MDL:{make_model};CMD:PDF;").as_bytes(),
        )
        .attr(
            TAG_TEXT,
            "printer-info",
            p.info.as_deref().unwrap_or("").as_bytes(),
        )
        .attr(
            TAG_TEXT,
            "printer-location",
            p.location.as_deref().unwrap_or("").as_bytes(),
        )
        .attr(TAG_TEXT, "printer-make-and-model", make_model.as_bytes())
        .enumv("printer-state", state_enum(&p.state))
        .text("printer-state-reasons", "none")
        .boolean("printer-is-accepting-jobs", p.accepting)
        .integer("queued-job-count", queued as i32);

    // charset / 语言
    r = r
        .attr(TAG_CHARSET, "charset-supported", b"utf-8")
        .attr(
            TAG_NATURAL_LANG,
            "generated-natural-language-supported",
            b"en",
        )
        .attr(TAG_NATURAL_LANG, "natural-language-configured", b"en");

    // URI 安全：TLS 部署广播 tls；认证启用时广播 basic，否则用
    // requesting-user-name（与 Get-Jobs 的用户过滤行为一致）。
    let uri_security = if scheme == "ipps" { "tls" } else { "none" };
    let uri_auth = if auth_enabled {
        "basic"
    } else {
        "requesting-user-name"
    };
    r = r
        .attr(
            TAG_KEYWORD,
            "uri-security-supported",
            uri_security.as_bytes(),
        )
        .attr(
            TAG_KEYWORD,
            "uri-authentication-supported",
            uri_auth.as_bytes(),
        );

    // 支持的操作（1setOf enum）
    for op in [
        crate::ipp::OP_PRINT_JOB,
        crate::ipp::OP_VALIDATE_JOB,
        // 不广播 Create-Job / Send-Document：本服务未实现分段提交，
        // 广播会让这类客户端在提交阶段失败（不如不承诺）。
        crate::ipp::OP_CANCEL_JOB,
        crate::ipp::OP_GET_JOB_ATTRIBUTES,
        crate::ipp::OP_GET_JOBS,
        crate::ipp::OP_GET_PRINTER_ATTRIBUTES,
    ] {
        r = r.enumv("operations-supported", op as i32);
    }

    // 文档格式：只广播过滤链真正能转换的格式。广播了不支持的格式会让客户端
    // 在提交后才收到 0x040A。
    for f in &supported_formats {
        r = r.attr(TAG_MIME, "document-format-supported", f.as_bytes());
    }
    let configured_default = p.document_format_default();
    let doc_default = if supported_formats.contains(&configured_default.as_str()) {
        configured_default
    } else {
        supported_formats
            .first()
            .map(|s| (*s).to_string())
            .unwrap_or(configured_default)
    };
    r = r
        .attr(TAG_MIME, "document-format-default", doc_default.as_bytes())
        .attr(TAG_KEYWORD, "pdl-override-supported", b"attempted");

    // 份数 / 双面 / 颜色
    r = r
        .attr(TAG_RANGE, "copies-supported", &[1, 0, 0, 0, 99, 0, 0, 0])
        .integer("copies-default", copies_default)
        .attr(TAG_KEYWORD, "sides-supported", b"one-sided");
    // 只有带自动双面器的机型才广播 two-sided-*（G3800 没有双面器）。
    if p.duplex {
        r = r
            .attr(TAG_KEYWORD, "sides-supported", b"two-sided-long-edge")
            .attr(TAG_KEYWORD, "sides-supported", b"two-sided-short-edge");
    }
    r = r.attr(TAG_KEYWORD, "sides-default", sides_default.as_bytes());
    for c in p.color_modes() {
        r = r.attr(TAG_KEYWORD, "print-color-mode-supported", c.as_bytes());
    }
    r = r.attr(
        TAG_KEYWORD,
        "print-color-mode-default",
        color_default.as_bytes(),
    );

    // 介质（按打印机配置；默认 A4/Letter）。
    for size in p.media_sizes() {
        r = r.attr(TAG_KEYWORD, "media-supported", size.as_bytes());
    }
    r = r
        .attr(TAG_KEYWORD, "media-default", media_default.as_bytes())
        .attr(
            TAG_KEYWORD,
            "media-type-default",
            media_type_default.as_bytes(),
        )
        // iOS 点名查询的输入源/必备作业属性
        .attr(TAG_KEYWORD, "media-source-supported", b"auto")
        .attr(TAG_KEYWORD, "media-ready", media_default.as_bytes());

    // IPP 版本/能力（对齐真实打印服务，iOS 会检查）
    r = r
        .attr(TAG_KEYWORD, "ipp-versions-supported", b"1.0")
        .attr(TAG_KEYWORD, "ipp-versions-supported", b"1.1")
        .attr(TAG_KEYWORD, "ipp-versions-supported", b"2.0")
        // 不广播 subscription-object：本服务没有实现 IPP 订阅/事件通知。
        .attr(TAG_CHARSET, "charset-configured", b"utf-8")
        .boolean("color-supported", p.color_supported())
        // 不广播 print-quality：JobAttrs 没有解析它，广播了也不会生效。
        .enumv("printer-type", 0x0080_100c)
        .integer("pages-per-minute", 5)
        // 灰度能力（彩色能力在下面按配置追加）。
        .attr(
            TAG_KEYWORD,
            "pwg-raster-document-type-supported",
            b"sgray_8",
        )
        // 预设：iOS/macOS 打印界面的「彩色 / 黑白」选项来自 Presets。
        // 参照 Merlin AirPrint 的预设补丁：
        // 只有同时带 color/sides/media-col 的「完整」预置才会被广播，
        // iOS 才会把选项页行值显示成 preset-name；缺成员会回退。
        .collection("job-presets-supported", &presets);

    if p.color_supported() {
        r = r.attr(TAG_KEYWORD, "pwg-raster-document-type-supported", b"srgb_8");
    }

    // 不广播 printer-resolution：过滤器固定 300dpi，客户端请求其它分辨率
    // 也不会生效。

    // 补齐 iPhone 点名、且真机 栅格服务提供的属性（值对齐 NAS 打印服务）
    r = r
        .enumv("finishings-supported", 3) // none
        .enumv("finishings-default", 3)
        .attr(
            TAG_RANGE,
            "jpeg-k-octets-supported",
            &[0, 0, 0, 0, 0x01, 0xc4, 0xcd, 0x54],
        )
        .attr(
            TAG_RANGE,
            "jpeg-x-dimension-supported",
            &[0, 0, 0, 0, 0, 0, 0xff, 0xff],
        )
        .attr(
            TAG_RANGE,
            "jpeg-y-dimension-supported",
            &[0, 0, 0, 1, 0, 0, 0xff, 0xff],
        )
        .attr(
            TAG_RANGE,
            "pdf-k-octets-supported",
            &[0, 0, 0, 0, 0x01, 0xc4, 0xcd, 0x54],
        )
        // 只广播 JobAttrs 真正解析的 media-col 成员；margins / output-bin /
        // print-scaling 目前未实现，广播出去等于承诺了不会生效的选项。
        .attr(TAG_KEYWORD, "media-col-supported", b"media-size")
        .attr(TAG_KEYWORD, "media-col-supported", b"media-source")
        .attr(TAG_KEYWORD, "media-col-supported", b"media-type");

    for mt in p.media_types() {
        r = r.attr(TAG_KEYWORD, "media-type-supported", mt.as_bytes());
    }

    let dns_name = format!("{} @ {}", p.name, crate::dnssd::hostname());
    r = r
        .attr(TAG_NAME, "printer-dns-sd-name", dns_name.as_bytes())
        .attr(TAG_URI, "printer-more-info", more_info.as_bytes())
        .attr(TAG_URI, "printer-strings-uri", strings_uri.as_bytes())
        .attr(
            TAG_NATURAL_LANG,
            "printer-strings-languages-supported",
            b"en",
        )
        .attr(
            TAG_NATURAL_LANG,
            "printer-strings-languages-supported",
            b"zh",
        );

    // AirPrint URF 能力：只有过滤链真的支持 image/urf 时才广播，否则
    // 客户端可能选择 URF 然后在提交时被拒。
    if supported_formats.contains(&"image/urf") {
        for u in p.urf_supported() {
            r = r.attr(TAG_KEYWORD, "urf-supported", u.as_bytes());
        }
    }

    r.finish()
}

fn state_enum(state: &str) -> i32 {
    match state.trim().to_ascii_lowercase().as_str() {
        "processing" => 4,
        "stopped" => 5,
        _ => 3, // idle
    }
}

/// 构造过滤器进程的环境变量。
///
/// 自研过滤器（img2raster / pdf2raster / canonij）只需要 `CONTENT_TYPE` /
/// `OUTPUT_TYPE` / `PRINTER*`；`QEMU_LD_PREFIX` 仅在 x86 主机跑 arm64 二进制时需要。
fn build_filter_env(cfg: &Config, p: &Printer, fmt: &str) -> Vec<(String, String)> {
    let mut env = vec![
        ("CHARSET".to_string(), "utf-8".to_string()),
        ("CONTENT_TYPE".to_string(), fmt.to_string()),
        (
            "OUTPUT_TYPE".to_string(),
            "application/vnd.cups-raster".to_string(),
        ),
        (
            "DEVICE_URI".to_string(),
            p.device_uri.clone().unwrap_or_default(),
        ),
        ("PRINTER".to_string(), p.name.clone()),
        (
            "PRINTER_INFO".to_string(),
            p.info.clone().unwrap_or_default(),
        ),
        (
            "PRINTER_LOCATION".to_string(),
            p.location.clone().unwrap_or_default(),
        ),
        ("PRINTER_STATE_REASONS".to_string(), "none".to_string()),
        // 过滤器（canonij）的临时中间产物落这里，崩溃残留可由启动清理回收。
        (
            "PAPERLINE_SPOOL_DIR".to_string(),
            cfg.spool_dir.display().to_string(),
        ),
    ];
    if let Some(q) = &cfg.qemu_prefix {
        env.push(("QEMU_LD_PREFIX".to_string(), q.clone()));
    }
    if let Some(p) = &cfg.filter_ld_library_path {
        env.push(("LD_LIBRARY_PATH".to_string(), p.clone()));
    }
    env
}

/// 从 IPP 请求提取打印选项：份数 + 过滤器选项串（argv[5]）。
/// 支持的介质（纸型尺寸）。
pub(crate) const MEDIA_SUPPORTED: &[&str] = &["iso_a4_210x297mm", "na_letter_8.5x11in"];
/// 支持的纸型（media-type，IPP 关键字 → PPD `MediaType`）。
pub(crate) const MEDIA_TYPE_SUPPORTED: &[&str] =
    &["stationery", "photographic-glossy", "luster", "semigloss"];
const COLOR_MODE_SUPPORTED: &[&str] = &[
    "auto",
    "color",
    "monochrome",
    // IPP 标准扩展值：iOS 选「黑白」时发 auto-monochrome
    "auto-color",
    "auto-monochrome",
];
const SIDES_SUPPORTED: &[&str] = &["one-sided", "two-sided-long-edge", "two-sided-short-edge"];

/// IPP 作业属性 → 过滤器选项（argv[5]）。
#[derive(Debug, Clone, Default)]
pub struct JobAttrs {
    pub media: Option<String>,
    pub media_type: Option<String>,
    pub color_mode: Option<String>,
    pub sides: Option<String>,
    pub copies: Option<u32>,
    /// 目标打印机是否有自动双面器。无则拒绝 `two-sided-*`，
    /// 避免「承诺了不支持的功能」却按单面打印还报成功。
    pub duplex_supported: bool,
}

impl JobAttrs {
    /// 从 IPP 请求读取作业属性（缺失表示「用默认」）。
    pub fn from_req(req: &Request) -> Self {
        // iOS 的打印选项里「彩色 / 黑白」可能两个都带（多选），于是同一个
        // print-color-mode 会出现多个值。只要其中包含黑白就以黑白为准，
        // 避免用户明明选了黑白、实际却按彩色打印（数据量翻倍、更易断连）。
        let color_modes = req.get_all_str("print-color-mode");
        if color_modes.len() > 1 {
            eprintln!("  [ipp] print-color-mode 多值: {color_modes:?}（优先黑白）");
        }
        let color_mode = color_modes
            .iter()
            .find(|v| matches!(v.as_str(), "monochrome" | "auto-monochrome"))
            .cloned()
            .or_else(|| color_modes.last().cloned());
        let mut a = Self {
            media: req.get_str("media"),
            media_type: req.get_str("media-type"),
            color_mode,
            sides: req.get_str("sides"),
            // 不在此处 clamp：超出 1..=99 应在 validate/提交时按
            // client-error-not-possible 拒绝，而不是静默改成 99。
            copies: req.get_i32("copies").map(|c| c as u32),
            // from_req 拿不到打印机配置；提交前由调用方用 `p.duplex` 覆盖。
            duplex_supported: true,
        };
        // media-col（集合）：media-size -> PageSize，media-type -> MediaType
        if let Some(col) = req.get("media-col") {
            if a.media.is_none() {
                if let Some(size) = col.member("media-size") {
                    let x = size.member("x-dimension").and_then(|m| m.as_i32());
                    let y = size.member("y-dimension").and_then(|m| m.as_i32());
                    // 不支持的尺寸不能静默回退到 A4：把它放进 media，
                    // 让 validate_for 按 0x040B 拒绝。
                    a.media = match (x, y) {
                        (Some(x), Some(y)) => Some(
                            media_size_to_media(x, y)
                                .unwrap_or_else(|| format!("unsupported-media-size:{x}x{y}")),
                        ),
                        _ => Some("unsupported-media-size".into()),
                    };
                }
            }
            if a.media_type.is_none() {
                if let Some(mt) = col.member("media-type").and_then(|m| m.as_str()) {
                    a.media_type = Some(mt);
                }
            }
        }
        a
    }

    /// 用内置能力列表校验（测试/无打印机上下文）。
    pub fn validate(&self) -> Result<(), String> {
        self.validate_for(None)
    }

    /// 用指定打印机的能力列表校验；`None` 时使用内置列表。
    pub fn validate_for(&self, p: Option<&Printer>) -> Result<(), String> {
        let media_sizes = p
            .map(|p| p.media_sizes())
            .unwrap_or_else(|| MEDIA_SUPPORTED.to_vec());
        let media_types = p
            .map(|p| p.media_types())
            .unwrap_or_else(|| MEDIA_TYPE_SUPPORTED.to_vec());
        let color_modes = p
            .map(|p| p.color_modes())
            .unwrap_or_else(|| COLOR_MODE_SUPPORTED.to_vec());
        if let Some(m) = &self.media {
            if !media_sizes.contains(&m.as_str()) {
                return Err(format!("不支持的 media: {m}"));
            }
        }
        if let Some(m) = &self.media_type {
            if !media_types.contains(&m.as_str()) {
                return Err(format!("不支持的 media-type: {m}"));
            }
        }
        if let Some(c) = &self.color_mode {
            if !color_modes.contains(&c.as_str()) {
                return Err(format!("不支持的 print-color-mode: {c}"));
            }
        }
        if let Some(s) = &self.sides {
            if !SIDES_SUPPORTED.contains(&s.as_str()) {
                return Err(format!("不支持的 sides: {s}"));
            }
            if s.starts_with("two-sided") && !self.duplex_supported {
                return Err(format!("打印机不支持自动双面: {s}"));
            }
        }
        if let Some(c) = self.copies {
            if !(1..=99).contains(&c) {
                return Err(format!("不支持的 copies: {c}（仅支持 1..=99）"));
            }
        }
        Ok(())
    }

    /// 生成 `(份数, 过滤器选项串)`；用内置能力列表校验。
    pub fn to_options(&self) -> Result<(u32, String), String> {
        self.to_options_impl(None)
    }

    /// 用指定打印机的能力列表生成选项串。
    pub fn to_options_for(&self, p: &Printer) -> Result<(u32, String), String> {
        self.to_options_impl(Some(p))
    }

    fn to_options_impl(&self, p: Option<&Printer>) -> Result<(u32, String), String> {
        self.validate_for(p)?;
        let copies = self.copies.unwrap_or(1);

        // media -> PPD PageSize
        let page_size = match self.media.as_deref() {
            Some(m) if m.contains("letter") => "Letter",
            _ => "A4",
        };
        // print-color-mode -> ColorModel / CNGrayscale（auto 按彩色处理）
        let mono = matches!(
            self.color_mode.as_deref(),
            Some("monochrome") | Some("auto-monochrome")
        );
        let color_model = if mono { "Gray" } else { "RGB" };
        let grayscale = if mono { "True" } else { "False" };
        // sides -> Duplex
        let duplex = match self.sides.as_deref() {
            Some("two-sided-long-edge") => "DuplexNoTumble",
            Some("two-sided-short-edge") => "DuplexTumble",
            _ => "None",
        };
        let mut options = format!(
            "PageSize={page_size} ColorModel={color_model} CNGrayscale={grayscale} Duplex={duplex}"
        );
        // 原始 IPP 关键字也传给过滤器，方便非 Canon 过滤器直接按关键字处理。
        if let Some(m) = &self.media {
            options.push_str(&format!(" Media={m}"));
        }
        if let Some(c) = &self.color_mode {
            options.push_str(&format!(" ColorMode={c}"));
        }
        if let Some(s) = &self.sides {
            options.push_str(&format!(" Sides={s}"));
        }
        // media-type -> PPD MediaType（未知值回退为原始关键字）
        if let Some(mt) = &self.media_type {
            let ppd = media_type_to_ppd(mt).unwrap_or(mt.as_str());
            options.push_str(&format!(" MediaType={ppd} MediaTypeKeyword={mt}"));
        }
        Ok((copies, options))
    }
}

/// IPP `media-type` 关键字 → Canon PPD `MediaType` 选项值。
///
/// PPD 关键字取自 `g3800.ppd`：`*%CNPpdToOptKey MediaType --media`，
/// 选项名 `MediaType`；纸型选项值见 `*MediaType` 列表。
pub(crate) fn media_type_to_ppd(v: &str) -> Option<&'static str> {
    Some(match v {
        "stationery" => "plain",
        "photographic-glossy" => "glossygold",
        "luster" => "luster",
        "semigloss" => "semigloss",
        // 额外常见 IPP 纸型（直接对应 PPD 选项值）
        "photographic" => "photopaper",
        "photographic-matte" => "matte",
        "glossy-paper" => "glossypaper",
        "envelope" => "envelope",
        "high-resolution" => "highres",
        "other-photographic" => "photo",
        _ => return None,
    })
}

/// IPP `media-size`（`x-dimension`/`y-dimension`，单位 0.01mm）→ IPP media 关键字。
fn media_size_to_media(x: i32, y: i32) -> Option<String> {
    // 先转 i64 再比较：i32::MIN 参与 `a - b`/`.abs()` 会溢出 panic（debug）。
    let near = |a: i32, b: i32| (a as i64 - b as i64).abs() <= 150; // ±1.5mm 容差
    if near(x, 21000) && near(y, 29700) {
        Some("iso_a4_210x297mm".into())
    } else if near(x, 21590) && near(y, 27940) {
        Some("na_letter_8.5x11in".into())
    } else {
        None
    }
}

/// 默认过滤选项（A4 / 彩色 / 单面 / 普通纸）。
#[cfg(test)]
pub(crate) fn default_options() -> String {
    JobAttrs::default()
        .to_options()
        .map(|(_, o)| o)
        .unwrap_or_default()
}

/// 直接提交作业（Web 等没有 IPP 请求的场景）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_job_direct(
    cfg: &Config,
    jobs: &Mutex<JobStore>,
    p: &Printer,
    user: &str,
    title: &str,
    fmt: &str,
    raw: Vec<u8>,
    copies: u32,
    options: String,
) -> Result<u32, (u16, String)> {
    let target = p
        .filter_target
        .as_deref()
        .unwrap_or("application/vnd.cups-raster");
    // 没有任何过滤链说明文档无法被转换；绝不能把原始文档直接发给打印机。
    if crate::mime::resolve(&cfg.filter_convs, fmt, target).is_none() {
        return Err((
            STATUS_DOC_FORMAT_NOT_SUPPORTED,
            format!("no filter chain {fmt} -> {target}"),
        ));
    }
    // 空文档直接拒绝：否则会写入 0 字节 spool 文档，恢复后无法区分
    // 「空文档」与「文档丢失」。
    if raw.is_empty() {
        return Err((STATUS_BAD_REQUEST, "empty document".into()));
    }
    // 声明格式与内容魔数交叉校验：避免把任意字节谎报成 PDF/PNG/JPEG
    // 喂给过滤器（过滤器仍须健壮，但可挡掉明显的类型混淆）。
    let magic_ok = match fmt {
        "application/pdf" => raw.starts_with(b"%PDF"),
        "image/png" => raw.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => raw.starts_with(&[0xFF, 0xD8, 0xFF]),
        _ => true,
    };
    if !magic_ok {
        return Err((
            STATUS_DOC_FORMAT_NOT_SUPPORTED,
            format!("document-format {fmt} 与内容不符"),
        ));
    }
    // 重复提交防护：同一打印机 + 用户 + 相同文档，在窗口内再次提交直接拒绝，
    // 避免「以为没成功又点一次」造成重复出纸。
    let doc_hash = sha256_hex(&raw);
    // 锁内备料（分配 id、登记去重键），锁外写盘，再锁内入队：
    // 64MB 级文档写盘不再持有作业队列锁。
    let (job, key) =
        match jobs_guard(jobs).prepare_submit(
            p.name.clone(),
            user.to_string(),
            title.to_string(),
            fmt.to_string(),
            raw,
            options,
            copies,
            &doc_hash,
        ) {
            Ok(v) => v,
            Err(crate::jobs::SubmitError::Duplicate) => return Err((
                STATUS_CONFLICT,
                "duplicate submission：同一文档在短时间内已提交；如需多份请在打印选项里选择份数"
                    .into(),
            )),
            Err(crate::jobs::SubmitError::Rejected) => {
                return Err((STATUS_NOT_POSSIBLE, "作业 id 已耗尽，无法接收新作业".into()))
            }
        };
    let persist = match jobs_guard(jobs).store() {
        Some(s) => s.create_with_data(&job, &job.data),
        None => Ok(()),
    };
    match persist {
        Ok(()) => Ok(jobs_guard(jobs).commit_submit(job, key)),
        Err(e) => {
            jobs_guard(jobs).abort_submit(&key);
            eprintln!("paperline: 持久化作业 {} 失败: {e}", job.id);
            Err((STATUS_NOT_POSSIBLE, "持久化失败，无法接收新作业".into()))
        }
    }
}

/// 文档 sha256（仅用于重复提交去重，非安全用途）。
fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(data);
    let digest = h.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 提交作业：登记为 `Pending`，交给后台 worker 异步执行。返回作业 id。
///
/// IPP 的 Print-Job 与 Web 上传共用这条路径，避免两份逻辑漂移。
pub(crate) fn submit_job(
    cfg: &Config,
    jobs: &Mutex<JobStore>,
    p: &Printer,
    req: &Request,
    body: &[u8],
    prefs: &Arc<Mutex<crate::prefs::Prefs>>,
    auth_user: Option<&str>,
) -> Result<u32, u16> {
    let fmt = req
        .get_str("document-format")
        .unwrap_or_else(|| "application/octet-stream".into());
    // 认证启用时以 Basic 身份为准，忽略客户端自报的 requesting-user-name。
    let user = match auth_user {
        Some(u) => u.to_string(),
        None => req
            .get_str("requesting-user-name")
            .unwrap_or_else(|| "anonymous".into()),
    };
    let title = req
        .get_str("job-name")
        .unwrap_or_else(|| "paperline job".into());
    // IPP 规范：copies 超出支持范围应回 client-error-not-possible，
    // 而不是静默钳制到 99。
    if let Some(c) = req.get_i32("copies") {
        if !(1..=99).contains(&c) {
            eprintln!("paperline: 拒绝作业（0x{STATUS_NOT_POSSIBLE:04x}）：copies {c} 超出 1..=99");
            return Err(STATUS_NOT_POSSIBLE);
        }
    }
    let mut attrs = JobAttrs::from_req(req);
    attrs.duplex_supported = p.duplex;
    let (copies, options) = match attrs.to_options_for(p) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("paperline: 拒绝作业（0x{STATUS_ATTR_NOT_SUPPORTED:04x}）：{e}");
            return Err(STATUS_ATTR_NOT_SUPPORTED);
        }
    };
    let raw = document_data(body).to_vec();
    match submit_job_direct(cfg, jobs, p, &user, &title, &fmt, raw, copies, options) {
        Ok(id) => {
            // 记住该用户上次成功提交的选项，下次作为打印界面默认值。
            let pref = crate::prefs::UserPref {
                color_mode: attrs.color_mode.clone(),
                copies: attrs.copies,
                sides: attrs.sides.clone(),
                media: attrs.media.clone(),
                media_type: attrs.media_type.clone(),
            };
            // 先在锁内更新并克隆快照，再在锁外做磁盘 IO：
            // 持锁写盘会阻塞所有 Get-Printer-Attributes。
            let snapshot = {
                let mut ps = prefs.lock().unwrap_or_else(|e| e.into_inner());
                ps.update(&user, pref);
                ps.clone()
            };
            if let Err(e) = snapshot.save(&cfg.spool_dir) {
                eprintln!("paperline: 保存打印偏好失败: {e}");
            }
            Ok(id)
        }
        Err((status, e)) => {
            eprintln!("paperline: 拒绝作业（0x{status:04x}）：{e}");
            Err(status)
        }
    }
}

/// 执行中作业的取消标志与开始时间（看门狗用）。
type WatchMap = Arc<Mutex<HashMap<u32, (Arc<AtomicBool>, Instant)>>>;

/// 后台 worker：不断取 `Pending` 作业执行（过滤 → 后端），失败按配置重试。
pub(crate) fn spawn_worker(
    cfg: Config,
    jobs: Arc<Mutex<JobStore>>,
    watches: WatchMap,
    printer: String,
) {
    std::thread::spawn(move || loop {
        let job = { jobs_guard(&jobs).take_pending_for(&printer) };
        match job {
            Some(job) => {
                let job_id = job.id;
                let cancel = Arc::new(AtomicBool::new(false));
                watches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(job_id, (cancel.clone(), Instant::now()));
                // 注册到 JobStore：Web/IPP 的 cancel() 会置位该标志，
                // worker 在检查点退出（否则界面显示已取消、实际继续出纸）。
                jobs_guard(&jobs).register_cancel(job_id, cancel.clone());
                // 回查竞态：cancel() 可能恰在 take_pending_for（置 Processing）
                // 与 register_cancel 之间完成——那时 cancels 里还没有 flag，
                // cancel() 无法置位，worker 会读到 false 继续出纸。这里补置。
                if matches!(
                    jobs_guard(&jobs).get(job_id).map(|j| j.state),
                    Some(JobState::Canceled)
                ) {
                    cancel.store(true, Ordering::Relaxed);
                }
                run_job(&cfg, &jobs, job, cancel.clone());
                watches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job_id);
                jobs_guard(&jobs).clear_cancel(job_id);
            }
            None => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    });
}

/// 作业级看门狗：扫描执行中的作业，超时则置取消标志并标记 `aborted`。
///
/// 与传输层/过滤器层的看门狗配合：本层负责「整个作业」的时间上限，
/// 超时时通知执行线程停止（执行线程会在下一个检查点退出）。
pub(crate) fn spawn_watchdog(cfg: Config, jobs: Arc<Mutex<JobStore>>, watches: WatchMap) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        watchdog_tick(&cfg, &jobs, &watches);
    });
}

/// 看门狗单轮扫描：超时作业置取消标志并标记 `aborted`。
fn watchdog_tick(cfg: &Config, jobs: &Mutex<JobStore>, watches: &WatchMap) {
    // `job_timeout = 0` 表示禁用看门狗，不能退化成 1 秒（否则作业全被误杀）。
    if cfg.job_timeout == 0 {
        return;
    }
    let timeout = std::time::Duration::from_secs(cfg.job_timeout);
    let mut expired = Vec::new();
    {
        let w = watches.lock().unwrap_or_else(|e| e.into_inner());
        for (id, (flag, start)) in w.iter() {
            if start.elapsed() > timeout {
                flag.store(true, Ordering::Relaxed);
                expired.push(*id);
            }
        }
    }
    for id in expired {
        watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        // 只中止仍在执行的作业：刚完成/已取消的作业不能误报「已中止」。
        let state = jobs_guard(jobs).get(id).map(|j| j.state);
        if state == Some(JobState::Processing) {
            jobs_guard(jobs).set_state(
                id,
                JobState::Aborted,
                Some(format!("job timeout ({:?})", timeout)),
            );
            eprintln!("paperline: job {id} 超过 {:?}，已中止", timeout);
        }
    }
}

/// 过滤链临时输出文件的 RAII 守卫：`run_job` 退出时删除。
struct TempOutputGuard {
    path: Option<std::path::PathBuf>,
}

impl Drop for TempOutputGuard {
    fn drop(&mut self) {
        if let Some(p) = &self.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// 执行一个作业：过滤链 → 后端；后端失败重试，过滤失败直接中止。
pub(crate) fn run_job(
    cfg: &Config,
    jobs: &Mutex<JobStore>,
    mut job: crate::jobs::Job,
    cancel: Arc<AtomicBool>,
) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let p = match cfg.printers.iter().find(|p| p.name == job.printer) {
        Some(p) => p.clone(),
        None => {
            jobs_guard(jobs).set_state(job.id, JobState::Aborted, Some("unknown printer".into()));
            return;
        }
    };
    // 票上记录了文档大小却拿不到数据（spool 文档损坏/被清理）时，
    // 不能把空内容当合法作业发给打印机。
    if job.data.is_empty() && job.data_size > 0 {
        jobs_guard(jobs).set_state(
            job.id,
            JobState::Aborted,
            Some("spool 文档缺失或为空".into()),
        );
        eprintln!("paperline: job {} 文档为空，中止", job.id);
        return;
    }
    let target = p
        .filter_target
        .as_deref()
        .unwrap_or("application/vnd.cups-raster");
    let chain = crate::mime::resolve(&cfg.filter_convs, &job.document_format, target);
    let filtered = match chain {
        Some(chain) if !chain.is_empty() => {
            // 取出文档后立即清空 job.data：过滤期间不再同时驻留两份
            // 原始文档（最大 64MB），过滤完 block 结束即释放。
            let job_data = std::mem::take(&mut job.data);
            let jobinfo = crate::filter::JobInfo {
                id: job.id,
                user: job.user.clone(),
                title: job.name.clone(),
                copies: job.copies,
                options: job.options.clone(),
                file: None,
            };
            let specs: Vec<crate::filter::FilterSpec> = chain
                .into_iter()
                .map(|program| crate::filter::FilterSpec { program })
                .collect();
            let env = build_filter_env(cfg, &p, &job.document_format);
            eprintln!("paperline: job {} 过滤选项: {}", job.id, jobinfo.options);
            // 过滤链走临时文件流式：阶段之间和最终输出都不进内存，
            // 几十页 PDF 渲染后可达 GB 级，全量驻留会 OOM。
            match crate::filter::run_chain_streaming(
                &specs,
                &jobinfo,
                job_data,
                &env,
                &cfg.spool_dir,
                Some(&cancel),
            ) {
                Ok(res) => {
                    let size = match &res.out_file {
                        Some(p) => std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
                        None => res.data.len() as u64,
                    };
                    eprintln!(
                        "paperline: job {} filter {} -> {} bytes",
                        job.id, job.document_format, size
                    );
                    res
                }
                Err(e) => {
                    eprintln!("paperline: job {} 过滤链失败：{e}", job.id);
                    jobs_guard(jobs).set_state(
                        job.id,
                        JobState::Aborted,
                        Some(format!("filter: {e}")),
                    );
                    return;
                }
            }
        }
        _ => {
            eprintln!("paperline: job {} no filter chain, pass-through", job.id);
            crate::filter::FilterResult {
                data: std::mem::take(&mut job.data),
                ..Default::default()
            }
        }
    };
    // 临时输出文件守卫：成功/失败/取消时都会删除，避免 /tmp 泄漏。
    let _temp_guard = TempOutputGuard {
        path: filtered.out_file.clone(),
    };

    if cancel.load(Ordering::Relaxed) {
        return;
    }

    // 后端发送：按份数逐份打印；只对「发送前」的连接类失败重试，
    // 避免数据已部分发送后再重试导致重复出纸。
    let uri = p.device_uri.clone().unwrap_or_default();
    // BJNP 作业完成后留一点时间让打印机处理/吐纸（对齐上游 cups-bjnp）。
    let is_bjnp = matches!(
        crate::backend::Backend::from_uri(&uri),
        Some(crate::backend::Backend::Bjnp { .. })
    );
    let copies = job.copies.max(1);
    for copy in 1..=copies {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let mut attempt = 0u32;
        loop {
            match crate::backend::Backend::from_uri(&uri) {
                Some(b) => {
                    // 大文档输出在临时文件里：后端流式读取，不再整体进内存。
                    let write = match &filtered.out_file {
                        Some(p) => b.write_file_with_mime(
                            p,
                            &job.user,
                            &job.name,
                            target,
                            Some(cancel.clone()),
                        ),
                        None => b.write_with_mime(
                            &filtered.data,
                            &job.user,
                            &job.name,
                            target,
                            Some(cancel.clone()),
                        ),
                    };
                    match write {
                        Ok(()) => break,
                        Err(e) => {
                            let safe = crate::backend::is_pre_send_error(&e);
                            if !safe || attempt >= cfg.job_retries {
                                eprintln!(
                                    "paperline: job {} copy {copy} 后端失败，中止：{e}",
                                    job.id
                                );
                                jobs_guard(jobs).set_state(
                                    job.id,
                                    JobState::Aborted,
                                    Some(format!("backend copy {copy}: {e}")),
                                );
                                return;
                            }
                            attempt += 1;
                            jobs_guard(jobs).record_retry(job.id);
                            eprintln!(
                            "paperline: job {} copy {copy} backend failed ({e}), retry {attempt}/{}",
                            job.id, cfg.job_retries
                        );
                            std::thread::sleep(std::time::Duration::from_millis(1000));
                        }
                    }
                }
                None => {
                    jobs_guard(jobs).set_state(
                        job.id,
                        JobState::Aborted,
                        Some(format!("unsupported device-uri {uri}")),
                    );
                    return;
                }
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    jobs_guard(jobs).set_completed(job.id);
    eprintln!("paperline: job {} completed ({} 份)", job.id, copies);
    // 完成状态先落盘，再给打印机留出处理/吐纸时间；worker 在这段时间内
    // 不会取下一份作业，避免第二份作业立刻撞上“打印机忙”。
    if is_bjnp {
        let delay = cfg.bjnp_close_delay_secs.unwrap_or(15);
        if delay > 0 {
            std::thread::sleep(std::time::Duration::from_secs(delay));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn print_job(
    cfg: &Config,
    jobs: &Mutex<JobStore>,
    req: &Request,
    body: &[u8],
    p: &Printer,
    host: Option<&str>,
    prefs: &Arc<Mutex<crate::prefs::Prefs>>,
    auth_user: Option<&str>,
    scheme: &str,
) -> Vec<u8> {
    let fmt = req
        .get_str("document-format")
        .unwrap_or_else(|| "application/octet-stream".into());
    let user = auth_user
        .map(str::to_string)
        .or_else(|| req.get_str("requesting-user-name"))
        .unwrap_or_else(|| "anonymous".into());
    eprintln!(
        "  [ipp] Print-Job queue={} user={:?} job-name={:?} fmt={fmt} doc_bytes={}",
        p.name,
        user,
        req.get_str("job-name"),
        document_data(body).len()
    );
    let name = req
        .get_str("job-name")
        .unwrap_or_else(|| "paperline job".into());

    let id = match submit_job(cfg, jobs, p, req, body, prefs, auth_user) {
        Ok(id) => id,
        Err(status) => return err_resp(status, req),
    };

    // 异步执行：返回当前状态（刚提交通常是 Pending）。
    let (state, reason) = jobs
        .lock()
        .unwrap()
        .get(id)
        .map(|j| (j.state, j.state.reason()))
        .unwrap_or((JobState::Pending, JobState::Pending.reason()));

    // job-uri 用本地规范地址，不回显客户端的 printer-uri。
    let canonical_uri = canonical_printer_uri(p, host, scheme);
    op_group(req)
        .group(Group::Job)
        .integer("job-id", id as i32)
        .attr(
            TAG_URI,
            "job-uri",
            format!("{canonical_uri}/jobs/{id}").as_bytes(),
        )
        .enumv("job-state", state.as_enum())
        .text("job-state-reasons", reason)
        .text("job-name", &name)
        .finish()
}

fn get_printers(cfg: &Config, req: &Request) -> Vec<u8> {
    let mut r = op_group(req);
    for p in &cfg.printers {
        r = r
            .group(Group::Printer)
            .attr(TAG_NAME, "printer-name", p.name.as_bytes())
            .text("printer-info", p.info.as_deref().unwrap_or(""))
            .attr(
                TAG_URI,
                "device-uri",
                p.device_uri.as_deref().unwrap_or("").as_bytes(),
            )
            .enumv("printer-state", state_enum(&p.state))
            .boolean("printer-is-accepting-jobs", p.accepting);
    }
    r.finish()
}

fn get_jobs(
    jobs: &Mutex<JobStore>,
    req: &Request,
    p: Option<&Printer>,
    host: Option<&str>,
    auth_user: Option<&str>,
    scheme: &str,
) -> Vec<u8> {
    let which = match req.get_str("which-jobs").as_deref() {
        Some("completed") => WhichJobs::Completed,
        Some("not-completed") | Some("not_completed") => WhichJobs::NotCompleted,
        _ => WhichJobs::All,
    };
    // 请求带 requesting-user-name 时只列该用户的作业，避免同打印机下
    // 跨用户枚举 job-name / job-originating-user-name。
    let user = req.get_str("requesting-user-name").unwrap_or_default();
    // 用 list_meta：不克隆文档数据（队列里可能有 64MB 级文档）。
    let list = jobs_guard(jobs)
        .list_meta(which)
        .into_iter()
        .filter(|j| p.map(|p| j.printer == p.name).unwrap_or(true))
        .filter(|j| match auth_user {
            // 已认证：只看自己的作业，忽略客户端自报用户。
            Some(u) => j.user == u,
            None => user.is_empty() || j.user == user,
        })
        .collect::<Vec<_>>();
    let mut r = op_group(req);
    for j in list {
        let jp = Printer {
            name: j.printer.clone(),
            ..Default::default()
        };
        let base_uri = canonical_printer_uri(&jp, host, scheme);
        r = r
            .group(Group::Job)
            .integer("job-id", j.id as i32)
            .attr(
                TAG_URI,
                "job-uri",
                format!("{base_uri}/jobs/{}", j.id).as_bytes(),
            )
            .enumv("job-state", j.state.as_enum())
            .text("job-state-reasons", j.state.reason())
            .text("job-name", &j.name)
            .attr(TAG_MIME, "document-format", j.document_format.as_bytes());
    }
    r.finish()
}

fn job_attributes(
    req: &Request,
    j: &crate::jobs::Job,
    host: Option<&str>,
    scheme: &str,
) -> Vec<u8> {
    let p = Printer {
        name: j.printer.clone(),
        ..Default::default()
    };
    let base_uri = canonical_printer_uri(&p, host, scheme);
    op_group(req)
        .group(Group::Job)
        .integer("job-id", j.id as i32)
        .attr(
            TAG_URI,
            "job-uri",
            format!("{base_uri}/jobs/{}", j.id).as_bytes(),
        )
        .enumv("job-state", j.state.as_enum())
        .text("job-state-reasons", j.state.reason())
        .text("job-name", &j.name)
        .attr(TAG_NAME, "job-originating-user-name", j.user.as_bytes())
        .attr(TAG_MIME, "document-format", j.document_format.as_bytes())
        .finish()
}

/// 从 IPP 报文中截取属性组之后的文档数据（借用，不复制）。
fn document_data(body: &[u8]) -> &[u8] {
    let mut pos = 8usize;
    loop {
        if pos >= body.len() {
            break;
        }
        let tag = body[pos];
        pos += 1;
        if tag == 0x03 {
            break;
        }
        if tag < 0x10 {
            continue;
        }
        if pos + 2 > body.len() {
            break;
        }
        let name_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
        pos += 2 + name_len;
        if pos + 2 > body.len() {
            break;
        }
        let val_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
        pos += 2 + val_len;
    }
    &body[pos.min(body.len())..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Printer;

    #[test]
    fn parse_truncated_request_returns_none() {
        // 只有 tag，没有 name 长度
        let b = vec![2, 0, 0x00, 0x0b, 0, 0, 0, 1, 0x47];
        assert!(Request::parse(&b).is_none());
        // name 长度 5 但实际只剩 1 字节
        let c = vec![2, 0, 0x00, 0x0b, 0, 0, 0, 1, 0x42, 0x00, 0x05, b'a'];
        assert!(Request::parse(&c).is_none());
    }

    fn attr_i32(name: &str, v: i32) -> crate::ipp::Attr {
        crate::ipp::Attr::new(crate::ipp::TAG_INTEGER, name, v.to_be_bytes().to_vec())
    }

    fn attr_kw(name: &str, v: &str) -> crate::ipp::Attr {
        crate::ipp::Attr::new(TAG_KEYWORD, name, v.as_bytes().to_vec())
    }

    fn req_with(attrs: Vec<crate::ipp::Attr>) -> Request {
        Request {
            operation: OP_PRINT_JOB,
            request_id: 1,
            attrs,
            data_start: 0,
            data_len: 0,
        }
    }

    /// 构造「IPP 属性组 + 文档数据」的请求体（`Request::data` 的逆操作）。
    fn ipp_body_with_data(data: &[u8]) -> Vec<u8> {
        let mut b = vec![2, 0];
        b.extend_from_slice(&OP_PRINT_JOB.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        b.push(crate::ipp::GROUP_END);
        b.extend_from_slice(data);
        b
    }

    #[test]
    fn job_options_defaults() {
        let (copies, opts) = JobAttrs::from_req(&req_with(vec![])).to_options().unwrap();
        assert_eq!(copies, 1);
        assert!(opts.contains("PageSize=A4"), "{opts}");
        assert!(opts.contains("ColorModel=RGB"), "{opts}");
        assert!(opts.contains("CNGrayscale=False"), "{opts}");
        assert!(opts.contains("Duplex=None"), "{opts}");
        assert!(!opts.contains("MediaType"), "{opts}");
    }

    #[test]
    fn job_options_maps_media_color_sides_and_copies() {
        let req = req_with(vec![
            attr_i32("copies", 3),
            attr_kw("media", "na_letter_8.5x11in"),
            attr_kw("print-color-mode", "monochrome"),
            attr_kw("sides", "two-sided-long-edge"),
        ]);
        let (copies, opts) = JobAttrs::from_req(&req).to_options().unwrap();
        assert_eq!(copies, 3);
        assert!(opts.contains("PageSize=Letter"), "{opts}");
        assert!(opts.contains("ColorModel=Gray"), "{opts}");
        assert!(opts.contains("CNGrayscale=True"), "{opts}");
        assert!(opts.contains("Duplex=DuplexNoTumble"), "{opts}");
    }

    #[test]
    fn job_options_a4_and_color() {
        let req = req_with(vec![
            attr_kw("media", "iso_a4_210x297mm"),
            attr_kw("print-color-mode", "color"),
            attr_kw("sides", "one-sided"),
        ]);
        let (_, opts) = JobAttrs::from_req(&req).to_options().unwrap();
        assert!(opts.contains("PageSize=A4"), "{opts}");
        assert!(opts.contains("ColorModel=RGB"), "{opts}");
        assert!(opts.contains("Duplex=None"), "{opts}");
    }

    #[test]
    fn job_options_maps_media_type() {
        for (ipp, ppd) in [
            ("stationery", "plain"),
            ("photographic-glossy", "glossygold"),
            ("luster", "luster"),
            ("semigloss", "semigloss"),
        ] {
            let req = req_with(vec![attr_kw("media-type", ipp)]);
            let (_, opts) = JobAttrs::from_req(&req).to_options().unwrap();
            assert!(opts.contains(&format!("MediaType={ppd}")), "{ipp}: {opts}");
        }
    }

    fn coll(name: &str, members: Vec<crate::ipp::Attr>) -> crate::ipp::Attr {
        crate::ipp::Attr {
            tag: crate::ipp::TAG_BEGIN_COLLECTION,
            name: name.into(),
            value: Vec::new(),
            members,
        }
    }

    #[test]
    fn job_options_from_media_col() {
        let media_col = coll(
            "media-col",
            vec![
                coll(
                    "media-size",
                    vec![
                        attr_i32("x-dimension", 21000),
                        attr_i32("y-dimension", 29700),
                    ],
                ),
                attr_kw("media-type", "semigloss"),
            ],
        );
        let req = req_with(vec![media_col]);
        let attrs = JobAttrs::from_req(&req);
        assert_eq!(attrs.media.as_deref(), Some("iso_a4_210x297mm"));
        assert_eq!(attrs.media_type.as_deref(), Some("semigloss"));
        let (_, opts) = attrs.to_options().unwrap();
        assert!(opts.contains("PageSize=A4"), "{opts}");
        assert!(opts.contains("MediaType=semigloss"), "{opts}");
    }

    #[test]
    fn media_col_unsupported_size_is_rejected() {
        let media_col = coll(
            "media-col",
            vec![coll(
                "media-size",
                vec![
                    attr_i32("x-dimension", 14800),
                    attr_i32("y-dimension", 21000),
                ],
            )],
        );
        let req = req_with(vec![media_col]);
        let attrs = JobAttrs::from_req(&req);
        let err = attrs.to_options().unwrap_err();
        assert!(
            err.contains("不支持的 media") && err.contains("14800x21000"),
            "{err}"
        );
    }

    #[test]
    fn media_size_with_i32_min_does_not_panic() {
        // 远程可传 i32::MIN，旧实现 `(a-b).abs()` 会溢出 panic。
        assert_eq!(media_size_to_media(i32::MIN, i32::MIN), None);
        assert_eq!(media_size_to_media(i32::MIN, 21000), None);
        assert_eq!(
            media_size_to_media(21000, 29700),
            Some("iso_a4_210x297mm".into())
        );
    }

    #[test]
    fn job_options_reject_duplex_when_printer_has_no_duplexer() {
        let req = req_with(vec![attr_kw("sides", "two-sided-long-edge")]);
        let mut attrs = JobAttrs::from_req(&req);
        attrs.duplex_supported = false;
        let err = attrs.to_options().unwrap_err();
        assert!(err.contains("双面"), "{err}");
    }

    #[test]
    fn printer_attributes_conditional_duplex_support() {
        let jobs = Mutex::new(JobStore::new());
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let req = Request {
            operation: OP_GET_PRINTER_ATTRIBUTES,
            request_id: 1,
            attrs: vec![],
            data_start: 0,
            data_len: 0,
        };
        let sides_values = |bytes: &[u8]| -> Vec<String> {
            let parsed = Request::parse(bytes).expect("响应应可解析");
            parsed
                .attrs
                .iter()
                .filter(|a| a.name.eq_ignore_ascii_case("sides-supported"))
                .filter_map(|a| a.as_str())
                .collect()
        };

        // G3800 这类无自动双面器的机型：不得广播 two-sided-*。
        let g3800 = Printer {
            name: "g3800".into(),
            ..Default::default()
        };
        assert_eq!(
            sides_values(&printer_attributes(
                &jobs,
                &req,
                &g3800,
                None,
                &prefs,
                None,
                "ipp",
                "http",
                false,
                &[],
            )),
            vec!["one-sided".to_string()]
        );

        let duplex = Printer {
            name: "duplex".into(),
            duplex: true,
            ..Default::default()
        };
        let sides = sides_values(&printer_attributes(
            &jobs,
            &req,
            &duplex,
            None,
            &prefs,
            None,
            "ipp",
            "http",
            false,
            &[],
        ));
        assert_eq!(sides.len(), 3, "{sides:?}");
        assert!(sides.iter().any(|s| s == "two-sided-long-edge"));
    }

    #[test]
    fn printer_attributes_use_per_printer_capabilities() {
        let jobs = Mutex::new(JobStore::new());
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let req = Request {
            operation: OP_GET_PRINTER_ATTRIBUTES,
            request_id: 1,
            attrs: vec![],
            data_start: 0,
            data_len: 0,
        };
        let values = |bytes: &[u8], name: &str| -> Vec<String> {
            let parsed = Request::parse(bytes).expect("响应应可解析");
            parsed
                .attrs
                .iter()
                .filter(|a| a.name.eq_ignore_ascii_case(name))
                .filter_map(|a| a.as_str())
                .collect()
        };

        // 非 Canon 的单色 PostScript 打印机：只接受 PDF/PS，只支持 Letter。
        let generic = Printer {
            name: "generic".into(),
            document_formats: vec![
                "application/pdf".into(),
                "application/postscript".into(),
                // 过滤链没有 PWG 转换器，不能广播。
                "image/pwg-raster".into(),
            ],
            document_format_default: Some("application/postscript".into()),
            color_modes: vec!["monochrome".into()],
            media_sizes: vec!["na_letter_8.5x11in".into()],
            media_types: vec!["stationery".into()],
            urf_supported: vec!["V1.4".into(), "W8".into()],
            ..Default::default()
        };
        let convs = vec![
            crate::mime::Conv {
                src: "application/pdf".into(),
                dst: "application/vnd.cups-raster".into(),
                cost: 100,
                program: "pdf2raster".into(),
            },
            crate::mime::Conv {
                src: "application/postscript".into(),
                dst: "application/vnd.cups-raster".into(),
                cost: 100,
                program: "pstoraster".into(),
            },
        ];
        let bytes = printer_attributes(
            &jobs, &req, &generic, None, &prefs, None, "ipp", "http", false, &convs,
        );
        assert_eq!(
            values(&bytes, "document-format-supported"),
            vec!["application/pdf", "application/postscript"]
        );
        assert_eq!(
            values(&bytes, "document-format-default"),
            vec!["application/postscript"]
        );
        assert_eq!(
            values(&bytes, "print-color-mode-supported"),
            vec!["monochrome"]
        );
        assert_eq!(
            values(&bytes, "media-supported"),
            vec!["na_letter_8.5x11in"]
        );
        assert_eq!(values(&bytes, "media-type-supported"), vec!["stationery"]);
        // 这条链没有 image/urf 转换器，不能广播 URF 能力。
        assert!(values(&bytes, "urf-supported").is_empty());
        // 单色打印机只广播 sgray_8，不广播 srgb_8。
        assert_eq!(
            values(&bytes, "pwg-raster-document-type-supported"),
            vec!["sgray_8"]
        );
    }

    #[test]
    fn urf_supported_only_when_image_urf_has_a_filter() {
        let jobs = Mutex::new(JobStore::new());
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let req = Request {
            operation: OP_GET_PRINTER_ATTRIBUTES,
            request_id: 1,
            attrs: vec![],
            data_start: 0,
            data_len: 0,
        };
        let convs = vec![crate::mime::Conv {
            src: "image/urf".into(),
            dst: "application/vnd.cups-raster".into(),
            cost: 100,
            program: "urftoraster".into(),
        }];
        let values = |bytes: &[u8]| -> Vec<String> {
            let parsed = Request::parse(bytes).expect("响应应可解析");
            parsed
                .attrs
                .iter()
                .filter(|a| a.name == "urf-supported")
                .filter_map(|a| a.as_str())
                .collect()
        };

        let with_urf = Printer {
            name: "urf".into(),
            document_formats: vec!["image/urf".into()],
            urf_supported: vec!["W8".into(), "CP1".into()],
            ..Default::default()
        };
        let bytes = printer_attributes(
            &jobs, &req, &with_urf, None, &prefs, None, "ipp", "http", false, &convs,
        );
        assert_eq!(values(&bytes), vec!["W8".to_string(), "CP1".to_string()]);

        let without_urf = Printer {
            name: "pdf".into(),
            document_formats: vec!["application/pdf".into()],
            urf_supported: vec!["W8".into()],
            ..Default::default()
        };
        let bytes = printer_attributes(
            &jobs,
            &req,
            &without_urf,
            None,
            &prefs,
            None,
            "ipp",
            "http",
            false,
            &[],
        );
        assert!(values(&bytes).is_empty());
    }

    #[test]
    fn job_options_use_printer_capabilities() {
        let p = Printer {
            name: "generic".into(),
            media_sizes: vec!["na_letter_8.5x11in".into()],
            color_modes: vec!["monochrome".into()],
            media_types: vec!["stationery".into()],
            ..Default::default()
        };
        let req = req_with(vec![
            attr_kw("media", "na_letter_8.5x11in"),
            attr_kw("print-color-mode", "monochrome"),
            attr_kw("media-type", "stationery"),
        ]);
        let attrs = JobAttrs::from_req(&req);
        let (_, opts) = attrs.to_options_for(&p).unwrap();
        assert!(opts.contains("Media=na_letter_8.5x11in"), "{opts}");
        assert!(opts.contains("ColorMode=monochrome"), "{opts}");
        assert!(opts.contains("MediaTypeKeyword=stationery"), "{opts}");

        // 该打印机不支持的颜色模式应被拒绝。
        let req = req_with(vec![attr_kw("print-color-mode", "color")]);
        let attrs = JobAttrs::from_req(&req);
        assert!(attrs.to_options_for(&p).is_err());
    }

    #[test]
    fn printer_attributes_uses_user_pref_defaults() {
        let jobs = Mutex::new(JobStore::new());
        let mut stored = crate::prefs::Prefs::default();
        stored.update(
            "mobile",
            crate::prefs::UserPref {
                color_mode: Some("monochrome".into()),
                copies: Some(2),
                sides: Some("one-sided".into()),
                media: Some("na_letter_8.5x11in".into()),
                media_type: Some("semigloss".into()),
            },
        );
        let prefs = Arc::new(Mutex::new(stored));
        let p = Printer {
            name: "canon".into(),
            ..Default::default()
        };
        let mk_req = |user: &str| Request {
            operation: OP_GET_PRINTER_ATTRIBUTES,
            request_id: 1,
            attrs: vec![crate::ipp::Attr::new(
                TAG_NAME,
                "requesting-user-name",
                user.as_bytes().to_vec(),
            )],
            data_start: 0,
            data_len: 0,
        };
        let get = |bytes: &[u8], name: &str| -> Option<String> {
            let parsed = Request::parse(bytes).expect("响应应可解析");
            parsed
                .attrs
                .iter()
                .find(|a| a.name == name)
                .and_then(|a| a.as_str())
        };

        let bytes = printer_attributes(
            &jobs,
            &mk_req("mobile"),
            &p,
            None,
            &prefs,
            None,
            "ipp",
            "http",
            false,
            &[],
        );
        assert_eq!(
            get(&bytes, "print-color-mode-default").as_deref(),
            Some("monochrome")
        );
        let parsed = Request::parse(&bytes).expect("响应应可解析");
        let copies_default = parsed
            .attrs
            .iter()
            .find(|a| a.name == "copies-default")
            .and_then(|a| a.as_i32());
        assert_eq!(copies_default, Some(2));
        assert_eq!(
            get(&bytes, "media-default").as_deref(),
            Some("na_letter_8.5x11in")
        );
        assert_eq!(
            get(&bytes, "media-type-default").as_deref(),
            Some("semigloss")
        );

        // 没有偏好记录的用户仍使用出厂默认
        let bytes = printer_attributes(
            &jobs,
            &mk_req("nobody"),
            &p,
            None,
            &prefs,
            None,
            "ipp",
            "http",
            false,
            &[],
        );
        assert_eq!(
            get(&bytes, "print-color-mode-default").as_deref(),
            Some("auto")
        );
        let parsed = Request::parse(&bytes).expect("响应应可解析");
        let copies_default = parsed
            .attrs
            .iter()
            .find(|a| a.name == "copies-default")
            .and_then(|a| a.as_i32());
        assert_eq!(copies_default, Some(1));
        assert_eq!(
            get(&bytes, "media-default").as_deref(),
            Some("iso_a4_210x297mm")
        );
    }

    #[test]
    fn parse_media_col_wire_format() {
        fn enc(tag: u8, name: &str, value: &[u8]) -> Vec<u8> {
            let mut v = vec![tag];
            v.extend_from_slice(&(name.len() as u16).to_be_bytes());
            v.extend_from_slice(name.as_bytes());
            v.extend_from_slice(&(value.len() as u16).to_be_bytes());
            v.extend_from_slice(value);
            v
        }
        let mut body = vec![2, 0];
        body.extend_from_slice(&OP_PRINT_JOB.to_be_bytes());
        body.extend_from_slice(&1u32.to_be_bytes());
        body.push(crate::ipp::GROUP_OPERATION);
        body.extend(enc(crate::ipp::TAG_BEGIN_COLLECTION, "media-col", b""));
        body.extend(enc(crate::ipp::TAG_MEMBERNAME, "", b"media-type"));
        body.extend(enc(crate::ipp::TAG_KEYWORD, "", b"semigloss"));
        body.extend(enc(crate::ipp::TAG_MEMBERNAME, "", b"media-size"));
        body.extend(enc(crate::ipp::TAG_BEGIN_COLLECTION, "", b""));
        body.extend(enc(crate::ipp::TAG_MEMBERNAME, "", b"x-dimension"));
        body.extend(enc(crate::ipp::TAG_INTEGER, "", &21000i32.to_be_bytes()));
        body.extend(enc(crate::ipp::TAG_MEMBERNAME, "", b"y-dimension"));
        body.extend(enc(crate::ipp::TAG_INTEGER, "", &29700i32.to_be_bytes()));
        body.extend(enc(crate::ipp::TAG_END_COLLECTION, "", b""));
        body.extend(enc(crate::ipp::TAG_END_COLLECTION, "", b""));
        body.push(crate::ipp::GROUP_END);

        let req = Request::parse(&body).expect("应解析成功");
        let col = req.get("media-col").expect("media-col");
        assert_eq!(
            col.member("media-type").and_then(|m| m.as_str()).as_deref(),
            Some("semigloss")
        );
        let size = col.member("media-size").expect("media-size");
        assert_eq!(
            size.member("x-dimension").and_then(|m| m.as_i32()),
            Some(21000)
        );
        assert_eq!(
            size.member("y-dimension").and_then(|m| m.as_i32()),
            Some(29700)
        );
    }

    #[test]
    fn auto_color_mode_is_treated_as_color() {
        let req = req_with(vec![attr_kw("print-color-mode", "auto")]);
        let (_, opts) = JobAttrs::from_req(&req).to_options().unwrap();
        assert!(opts.contains("ColorModel=RGB"), "{opts}");
        assert!(opts.contains("CNGrayscale=False"), "{opts}");
    }

    #[test]
    fn multi_color_mode_prefers_monochrome() {
        // iOS 打印选项可能同时带 color 与 monochrome（两个都能勾），
        // 此时应以黑白为准。
        let req = req_with(vec![
            attr_kw("print-color-mode", "color"),
            attr_kw("print-color-mode", "auto-monochrome"),
        ]);
        let (_, opts) = JobAttrs::from_req(&req).to_options().unwrap();
        assert!(opts.contains("ColorModel=Gray"), "{opts}");
        assert!(opts.contains("CNGrayscale=True"), "{opts}");
    }

    #[test]
    fn auto_monochrome_is_treated_as_gray() {
        // iOS 选「黑白」时实际发送的值
        let req = req_with(vec![attr_kw("print-color-mode", "auto-monochrome")]);
        let (_, opts) = JobAttrs::from_req(&req).to_options().unwrap();
        assert!(opts.contains("ColorModel=Gray"), "{opts}");
        assert!(opts.contains("CNGrayscale=True"), "{opts}");
    }

    #[test]
    fn job_options_rejects_unsupported_values() {
        for (name, val) in [
            ("media", "iso_a3_297x420mm"),
            ("media-type", "photographic-satin"),
            ("print-color-mode", "sepia"),
            ("sides", "two-sided-vertical"),
        ] {
            let req = req_with(vec![attr_kw(name, val)]);
            let err = JobAttrs::from_req(&req).to_options().unwrap_err();
            assert!(err.contains(name), "{name}: {err}");
        }
    }

    fn mock_printer() -> (crate::bjnp::mock::MockPrinter, Printer) {
        let mock = crate::bjnp::mock::MockPrinter::start().expect("mock bjnp");
        let p = Printer {
            name: "canon".into(),
            device_uri: Some(format!("bjnp://{}", mock.addr())),
            ..Default::default()
        };
        (mock, p)
    }

    #[test]
    fn submit_job_rejects_unsupported_media() {
        let (_mock, p) = mock_printer();
        let cfg = Config {
            printers: vec![p.clone()],
            ..Default::default()
        };
        let jobs = std::sync::Mutex::new(JobStore::new());
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let req = req_with(vec![attr_kw("media", "iso_a3_297x420mm")]);
        let res = submit_job(&cfg, &jobs, &p, &req, b"data", &prefs, None);
        assert_eq!(res, Err(crate::ipp::STATUS_ATTR_NOT_SUPPORTED));
        assert!(
            jobs_guard(&jobs).list(WhichJobs::All).is_empty(),
            "被拒作业不应入队"
        );
    }

    #[test]
    fn submit_job_direct_rejects_duplicate_document() {
        let (_mock, mut p) = mock_printer();
        p.filter_target = Some("image/png".into());
        let cfg = Config {
            printers: vec![p.clone()],
            ..Default::default()
        };
        let jobs = std::sync::Mutex::new(JobStore::new());
        let first = submit_job_direct(
            &cfg,
            &jobs,
            &p,
            "mobile",
            "doc-a",
            "image/png",
            b"\x89PNG\r\n\x1a\nsame-document".to_vec(),
            1,
            default_options(),
        )
        .expect("首次提交应受理");

        // 同一用户 + 同一打印机 + 同一文档 → 拒绝（client-error-conflict）
        let err = submit_job_direct(
            &cfg,
            &jobs,
            &p,
            "mobile",
            "doc-b",
            "image/png",
            b"\x89PNG\r\n\x1a\nsame-document".to_vec(),
            1,
            default_options(),
        )
        .expect_err("窗口内重复提交应拒绝");
        assert_eq!(err.0, crate::ipp::STATUS_CONFLICT, "{}", err.1);
        assert!(err.1.contains("duplicate"), "{}", err.1);

        // 不同文档、不同用户都不算重复
        let other_doc = submit_job_direct(
            &cfg,
            &jobs,
            &p,
            "mobile",
            "doc-c",
            "image/png",
            b"\x89PNG\r\n\x1a\nother-document".to_vec(),
            1,
            default_options(),
        )
        .expect("不同文档应受理");
        let other_user = submit_job_direct(
            &cfg,
            &jobs,
            &p,
            "alice",
            "doc-d",
            "image/png",
            b"\x89PNG\r\n\x1a\nsame-document".to_vec(),
            1,
            default_options(),
        )
        .expect("不同用户应受理");
        assert_ne!(first, other_doc);
        assert_ne!(first, other_user);
    }

    #[test]
    fn submit_job_rejects_duplicate_document() {
        let (_mock, mut p) = mock_printer();
        p.filter_target = Some("application/octet-stream".into());
        let cfg = Config {
            printers: vec![p.clone()],
            ..Default::default()
        };
        let jobs = std::sync::Mutex::new(JobStore::new());
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let req = req_with(vec![]);
        let body = ipp_body_with_data(b"\x89PNG\r\n\x1a\nsame-document");
        submit_job(&cfg, &jobs, &p, &req, &body, &prefs, None).expect("首次提交应受理");
        let err =
            submit_job(&cfg, &jobs, &p, &req, &body, &prefs, None).expect_err("重复提交应拒绝");
        assert_eq!(err, crate::ipp::STATUS_CONFLICT);
    }

    #[test]
    fn submit_job_uses_authenticated_user_over_requesting_user() {
        let (_mock, mut p) = mock_printer();
        p.filter_target = Some("application/octet-stream".into());
        let cfg = Config {
            printers: vec![p.clone()],
            ..Default::default()
        };
        let jobs = std::sync::Mutex::new(JobStore::new());
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let req = req_with(vec![
            crate::ipp::Attr::new(TAG_NAME, "requesting-user-name", b"attacker".to_vec()),
            attr_kw("print-color-mode", "monochrome"),
        ]);
        let id = submit_job(
            &cfg,
            &jobs,
            &p,
            &req,
            &ipp_body_with_data(b"data"),
            &prefs,
            Some("alice"),
        )
        .expect("应受理");
        assert_eq!(jobs_guard(&jobs).get(id).unwrap().user, "alice");
        let ps = prefs.lock().unwrap_or_else(|e| e.into_inner());
        assert!(ps.get("alice").is_some(), "偏好应记在认证用户名下");
        assert!(ps.get("attacker").is_none(), "不应写入冒充用户的偏好");
    }

    #[test]
    fn submit_job_records_media_type_option() {
        let (_mock, mut p) = mock_printer();
        // 请求未带 document-format（默认 octet-stream）；让目标格式与源一致，
        // 走合法的空过滤链。
        p.filter_target = Some("application/octet-stream".into());
        let cfg = Config {
            printers: vec![p.clone()],
            ..Default::default()
        };
        let jobs = std::sync::Mutex::new(JobStore::new());
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let req = req_with(vec![
            attr_kw("media-type", "semigloss"),
            attr_kw("print-color-mode", "monochrome"),
        ]);
        let id = submit_job(
            &cfg,
            &jobs,
            &p,
            &req,
            &ipp_body_with_data(b"data"),
            &prefs,
            None,
        )
        .expect("应受理");
        let j = jobs_guard(&jobs).get(id).expect("job").clone();
        assert!(j.options.contains("MediaType=semigloss"), "{}", j.options);
        assert!(j.options.contains("ColorModel=Gray"), "{}", j.options);
    }

    #[test]
    fn submit_job_saves_user_pref() {
        let (_mock, mut p) = mock_printer();
        p.filter_target = Some("application/octet-stream".into());
        let spool = std::env::temp_dir().join(format!(
            "paperline-pref-save-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&spool);
        std::fs::create_dir_all(&spool).unwrap();
        let cfg = Config {
            printers: vec![p.clone()],
            spool_dir: spool.clone(),
            ..Default::default()
        };
        let jobs = std::sync::Mutex::new(JobStore::new());
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let req = req_with(vec![
            crate::ipp::Attr::new(TAG_NAME, "requesting-user-name", b"mobile".to_vec()),
            attr_kw("print-color-mode", "monochrome"),
            attr_i32("copies", 3),
            attr_kw("media", "na_letter_8.5x11in"),
        ]);
        submit_job(
            &cfg,
            &jobs,
            &p,
            &req,
            &ipp_body_with_data(b"data"),
            &prefs,
            None,
        )
        .expect("应受理");

        let saved = crate::prefs::Prefs::load(&spool);
        let pref = saved.get("mobile").expect("应保存 mobile 的偏好");
        assert_eq!(pref.color_mode.as_deref(), Some("monochrome"));
        assert_eq!(pref.copies, Some(3));
        assert_eq!(pref.media.as_deref(), Some("na_letter_8.5x11in"));
        let _ = std::fs::remove_dir_all(&spool);
    }

    #[test]
    fn run_job_aborts_after_backend_retries() {
        let p = Printer {
            name: "broken".into(),
            // 目录不存在，file 后端必然失败
            device_uri: Some("file:///nonexistent-paperline-dir/out.bin".into()),
            // 源格式 == 目标格式：合法的空过滤链
            filter_target: Some("image/png".into()),
            ..Default::default()
        };
        let cfg = Config {
            printers: vec![p.clone()],
            job_retries: 1,
            ..Default::default()
        };
        let jobs = std::sync::Mutex::new(JobStore::new());
        let id = submit_job_direct(
            &cfg,
            &jobs,
            &p,
            "tester",
            "retry-test",
            "image/png",
            b"\x89PNG\r\n\x1a\nx".to_vec(),
            1,
            default_options(),
        )
        .expect("应受理");
        let job = jobs_guard(&jobs).take_pending().expect("pending");
        assert_eq!(job.state, JobState::Processing);
        run_job(
            &cfg,
            &jobs,
            job,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let j = jobs_guard(&jobs).get(id).expect("job").clone();
        assert_eq!(j.state, JobState::Aborted);
        assert!(j.retries >= 1, "retries={}", j.retries);
        assert!(j.last_error.as_deref().unwrap_or("").starts_with("backend"));
    }

    #[test]
    fn run_job_prints_requested_copies() {
        let mock = crate::bjnp::mock::MockPrinter::start().expect("mock bjnp");
        let p = Printer {
            name: "canon".into(),
            device_uri: Some(format!("bjnp://{}", mock.addr())),
            filter_target: Some("image/png".into()),
            ..Default::default()
        };
        let cfg = Config {
            printers: vec![p.clone()],
            job_retries: 0,
            // 单元测试不等真实打印机的 15 秒冷却。
            bjnp_close_delay_secs: Some(0),
            ..Default::default()
        };
        let jobs = std::sync::Mutex::new(JobStore::new());
        let data = b"\x89PNG\r\n\x1a\nhello-copies".to_vec();
        let id = submit_job_direct(
            &cfg,
            &jobs,
            &p,
            "tester",
            "copies-test",
            "image/png",
            data.clone(),
            2,
            default_options(),
        )
        .expect("应受理");
        let job = jobs_guard(&jobs).take_pending().expect("pending");
        run_job(
            &cfg,
            &jobs,
            job,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        assert_eq!(
            jobs_guard(&jobs).get(id).map(|j| j.state),
            Some(JobState::Completed)
        );
        let mut expected = data.clone();
        expected.extend_from_slice(&data);
        assert_eq!(mock.received(), expected, "应打印 2 份");
    }

    #[test]
    fn watchdog_aborts_stale_job_and_sets_cancel() {
        let cfg = Config {
            job_timeout: 1,
            ..Default::default()
        };
        let jobs = Arc::new(Mutex::new(JobStore::new()));
        let id = jobs_guard(&jobs).submit(
            "p".into(),
            "u".into(),
            "t".into(),
            "image/png".into(),
            b"x".to_vec(),
            String::new(),
            1,
        );
        jobs_guard(&jobs).take_pending(); // -> processing
        let watches: WatchMap = Arc::new(Mutex::new(HashMap::new()));
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        watches.lock().unwrap_or_else(|e| e.into_inner()).insert(
            id,
            (
                flag.clone(),
                Instant::now() - std::time::Duration::from_secs(10),
            ),
        );
        watchdog_tick(&cfg, &jobs, &watches);
        assert_eq!(
            jobs_guard(&jobs).get(id).map(|j| j.state),
            Some(JobState::Aborted)
        );
        assert!(flag.load(Ordering::Relaxed), "应置取消标志");
        assert!(watches.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    }

    #[test]
    fn watchdog_disabled_by_zero_timeout() {
        let cfg = Config {
            job_timeout: 0,
            ..Default::default()
        };
        let jobs = Arc::new(Mutex::new(JobStore::new()));
        let id = jobs_guard(&jobs).submit(
            "p".into(),
            "u".into(),
            "t".into(),
            "image/png".into(),
            b"x".to_vec(),
            String::new(),
            1,
        );
        jobs_guard(&jobs).take_pending();
        let watches: WatchMap = Arc::new(Mutex::new(HashMap::new()));
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        watches.lock().unwrap_or_else(|e| e.into_inner()).insert(
            id,
            (
                flag.clone(),
                Instant::now() - std::time::Duration::from_secs(10),
            ),
        );
        watchdog_tick(&cfg, &jobs, &watches);
        assert_eq!(
            jobs_guard(&jobs).get(id).map(|j| j.state),
            Some(JobState::Processing),
            "job_timeout=0 应禁用看门狗"
        );
        assert!(!flag.load(Ordering::Relaxed));
        assert!(!watches.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    }

    #[test]
    fn read_chunked_body() {
        let data = b"5\r\nhello\r\n3;ext=1\r\nabc\r\n0\r\n\r\n";
        let mut cur = std::io::Cursor::new(data.to_vec());
        let body = read_chunked(&mut cur).unwrap();
        assert_eq!(body, b"helloabc");
    }

    #[test]
    fn read_chunked_single_small_chunk() {
        let data = b"c\r\nHello World!\r\n0\r\n\r\n";
        let mut cur = std::io::Cursor::new(data.to_vec());
        assert_eq!(read_chunked(&mut cur).unwrap(), b"Hello World!");
    }

    #[test]
    fn read_request_rejects_huge_content_length_without_alloc() {
        // Content-Length 直接来自头部，必须先检查上限再分配，否则
        // vec![0u8; 10^18] 会让进程 abort。
        let data =
            b"POST /printers/x HTTP/1.1\r\nHost: x\r\nContent-Length: 1000000000000000000\r\n\r\n";
        let mut cur = std::io::Cursor::new(data.to_vec());
        let mut reader = std::io::BufReader::new(&mut cur);
        let err = read_request(&mut reader).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    }

    #[test]
    fn read_request_rejects_bad_content_length() {
        let data = b"POST / HTTP/1.1\r\nContent-Length: abc\r\n\r\n";
        let mut cur = std::io::Cursor::new(data.to_vec());
        let mut reader = std::io::BufReader::new(&mut cur);
        let err = read_request(&mut reader).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn read_chunked_rejects_huge_chunk_size() {
        let mut cur = std::io::Cursor::new(b"0DE0B6B3A7640000\r\n".to_vec());
        let err = read_chunked(&mut cur).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    }

    #[test]
    fn keep_alive_defaults_by_http_version() {
        let h = |v: &str| vec![("connection".to_string(), v.to_string())];
        assert!(keep_alive_requested("HTTP/1.1", &[]));
        assert!(keep_alive_requested("HTTP/1.1", &h("keep-alive")));
        assert!(!keep_alive_requested("HTTP/1.1", &h("close")));
        assert!(!keep_alive_requested("HTTP/1.0", &[]));
        assert!(keep_alive_requested("HTTP/1.0", &h("keep-alive")));
        assert!(!keep_alive_requested("HTTP/1.0", &h("close")));
    }

    #[test]
    fn keep_alive_reuses_buffer_for_second_request() {
        struct Both<R: Read, W: Write> {
            r: R,
            w: W,
        }
        impl<R: Read, W: Write> Read for Both<R, W> {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                self.r.read(b)
            }
        }
        impl<R: Read, W: Write> Write for Both<R, W> {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.w.write(b)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.w.flush()
            }
        }

        let req = b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n\
                    GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n";
        let mut both = Both {
            r: std::io::Cursor::new(req.to_vec()),
            w: Vec::new(),
        };
        let cfg = Config::default();
        let jobs = Mutex::new(JobStore::new());
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let acl = crate::security::Acl::default();
        let auth = crate::security::Authenticator::disabled();
        let peer = "127.0.0.1:1234".parse().unwrap();
        serve_stream(&mut both, &peer, &cfg, &jobs, &prefs, &acl, &auth).unwrap();
        let out = String::from_utf8(both.w).unwrap();
        assert_eq!(
            out.matches("HTTP/1.1 200 OK").count(),
            2,
            "同连接第二个请求不应丢失: {out}"
        );
    }

    /// process_job 全链路：过滤链（用恒等「过滤器」）→ BJNP 后端。
    /// 不绑定具体过滤器与真实打印机，验证两段接线正确。
    #[cfg(unix)]
    #[test]
    fn process_job_to_bjnp_backend() {
        use std::os::unix::fs::PermissionsExt;

        // 造一个恒等过滤器：sh 忽略 job 参数，直接 exec cat。
        let mut script = std::env::temp_dir();
        script.push(format!("paperline-cat-{}.sh", std::process::id()));
        std::fs::write(&script, "#!/bin/sh\nexec cat\n").unwrap();
        let mut perm = std::fs::metadata(&script).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&script, perm).unwrap();

        let mock = crate::bjnp::mock::MockPrinter::start().expect("mock bjnp");
        let p = Printer {
            name: "canon".into(),
            device_uri: Some(format!("bjnp://{}", mock.addr())),
            state: "Idle".into(),
            accepting: true,
            ..Default::default()
        };
        let cfg = Config {
            printers: vec![p.clone()],
            filter_convs: vec![crate::mime::Conv {
                src: "application/pdf".into(),
                dst: "application/vnd.cups-raster".into(),
                cost: 100,
                program: script.display().to_string(),
            }],
            // 单元测试不等真实打印机的 15 秒冷却。
            bjnp_close_delay_secs: Some(0),
            ..Default::default()
        };
        let jobs = std::sync::Mutex::new(JobStore::new());
        let pdf = b"%PDF-1.4\n% e2e\n%%EOF\n".to_vec();
        let id = submit_job_direct(
            &cfg,
            &jobs,
            &p,
            "tester",
            "bjnp-e2e",
            "application/pdf",
            pdf.clone(),
            1,
            default_options(),
        )
        .expect("应受理");
        assert_eq!(id, 1);
        let job = jobs_guard(&jobs).take_pending().expect("pending job");
        run_job(
            &cfg,
            &jobs,
            job,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        assert_eq!(
            jobs_guard(&jobs).get(1).map(|j| j.state),
            Some(JobState::Completed)
        );
        assert_eq!(mock.received(), pdf, "mock 应收到过滤后的字节");
        let _ = std::fs::remove_file(&script);
    }

    fn ipp_request(op: u16, printer_uri: &str, extra: &[u8]) -> Vec<u8> {
        let mut b = vec![2, 0];
        b.extend_from_slice(&op.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        b.push(crate::ipp::GROUP_OPERATION);
        b.extend_from_slice(&crate::ipp::encode_attr(
            crate::ipp::TAG_CHARSET,
            "attributes-charset",
            b"utf-8",
        ));
        b.extend_from_slice(&crate::ipp::encode_attr(
            crate::ipp::TAG_NATURAL_LANG,
            "attributes-natural-language",
            b"en",
        ));
        b.extend_from_slice(&crate::ipp::encode_attr(
            crate::ipp::TAG_URI,
            "printer-uri",
            printer_uri.as_bytes(),
        ));
        b.extend_from_slice(extra);
        b.push(crate::ipp::GROUP_END);
        b
    }

    fn ipp_resp_status(resp: &[u8]) -> u16 {
        u16::from_be_bytes([resp[2], resp[3]])
    }

    #[test]
    fn cancel_job_requires_printer_ownership() {
        let cfg = Config {
            printers: vec![
                Printer {
                    name: "p1".into(),
                    ..Default::default()
                },
                Printer {
                    name: "p2".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let jobs = Mutex::new(JobStore::new());
        let id = jobs_guard(&jobs).submit(
            "p2".into(),
            "u".into(),
            "t".into(),
            "image/png".into(),
            b"x".to_vec(),
            String::new(),
            1,
        );
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let extra = crate::ipp::encode_attr(
            crate::ipp::TAG_INTEGER,
            "job-id",
            &(id as i32).to_be_bytes(),
        );
        // 用 p1 的 printer-uri 取消 p2 的作业 → 必须拒绝（0x0409）。
        let body = ipp_request(
            crate::ipp::OP_CANCEL_JOB,
            "ipp://127.0.0.1:1631/printers/p1",
            &extra,
        );
        let (_, resp) = dispatch_ipp(
            &cfg,
            &jobs,
            "/printers/p1",
            &body,
            Some("127.0.0.1:1631"),
            &prefs,
            None,
            false,
        );
        assert_eq!(ipp_resp_status(&resp), crate::ipp::STATUS_CONFLICT);
        assert_eq!(
            jobs_guard(&jobs).get(id).unwrap().state,
            JobState::Pending,
            "跨打印机取消不应生效"
        );
        // 正确打印机 → 成功。
        let body = ipp_request(
            crate::ipp::OP_CANCEL_JOB,
            "ipp://127.0.0.1:1631/printers/p2",
            &extra,
        );
        let (_, resp) = dispatch_ipp(
            &cfg,
            &jobs,
            "/printers/p2",
            &body,
            Some("127.0.0.1:1631"),
            &prefs,
            None,
            false,
        );
        assert_eq!(ipp_resp_status(&resp), crate::ipp::STATUS_OK);
        assert_eq!(jobs_guard(&jobs).get(id).unwrap().state, JobState::Canceled);
    }

    #[test]
    fn cancel_job_requires_authenticated_owner() {
        let cfg = Config {
            printers: vec![Printer {
                name: "p1".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let jobs = Mutex::new(JobStore::new());
        let id = jobs_guard(&jobs).submit(
            "p1".into(),
            "alice".into(),
            "t".into(),
            "image/png".into(),
            b"x".to_vec(),
            String::new(),
            1,
        );
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let extra = crate::ipp::encode_attr(
            crate::ipp::TAG_INTEGER,
            "job-id",
            &(id as i32).to_be_bytes(),
        );
        let body = ipp_request(
            crate::ipp::OP_CANCEL_JOB,
            "ipp://127.0.0.1:1631/printers/p1",
            &extra,
        );
        // 已认证但不是作业所有者 → 拒绝。
        let (_, resp) = dispatch_ipp(
            &cfg,
            &jobs,
            "/printers/p1",
            &body,
            Some("127.0.0.1:1631"),
            &prefs,
            Some("bob"),
            false,
        );
        assert_eq!(ipp_resp_status(&resp), crate::ipp::STATUS_CONFLICT);
        assert_eq!(jobs_guard(&jobs).get(id).unwrap().state, JobState::Pending);
        // 作业所有者 → 成功。
        let (_, resp) = dispatch_ipp(
            &cfg,
            &jobs,
            "/printers/p1",
            &body,
            Some("127.0.0.1:1631"),
            &prefs,
            Some("alice"),
            false,
        );
        assert_eq!(ipp_resp_status(&resp), crate::ipp::STATUS_OK);
        assert_eq!(jobs_guard(&jobs).get(id).unwrap().state, JobState::Canceled);
    }

    #[test]
    fn get_printers_includes_device_uri() {
        let cfg = Config {
            printers: vec![Printer {
                name: "p1".into(),
                device_uri: Some("bjnp://192.0.2.10:8611".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let req = Request {
            operation: OP_GET_PRINTERS,
            request_id: 1,
            attrs: vec![],
            data_start: 0,
            data_len: 0,
        };
        let bytes = get_printers(&cfg, &req);
        let parsed = Request::parse(&bytes).expect("响应应可解析");
        let device = parsed
            .attrs
            .iter()
            .find(|a| a.name == "device-uri")
            .and_then(|a| a.as_str());
        assert_eq!(device.as_deref(), Some("bjnp://192.0.2.10:8611"));
    }

    #[test]
    fn validate_job_rejects_unsupported_media() {
        let cfg = Config {
            printers: vec![Printer {
                name: "p1".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let jobs = Mutex::new(JobStore::new());
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let extra = crate::ipp::encode_attr(crate::ipp::TAG_KEYWORD, "media", b"iso_a3_297x420mm");
        let body = ipp_request(
            crate::ipp::OP_VALIDATE_JOB,
            "ipp://127.0.0.1:1631/printers/p1",
            &extra,
        );
        let (_, resp) = dispatch_ipp(
            &cfg,
            &jobs,
            "/printers/p1",
            &body,
            Some("127.0.0.1:1631"),
            &prefs,
            None,
            false,
        );
        assert_eq!(
            ipp_resp_status(&resp),
            crate::ipp::STATUS_ATTR_NOT_SUPPORTED
        );
    }

    #[test]
    fn get_jobs_wildcard_lists_all_printers() {
        let cfg = Config {
            printers: vec![
                Printer {
                    name: "p1".into(),
                    ..Default::default()
                },
                Printer {
                    name: "p2".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let jobs = Mutex::new(JobStore::new());
        jobs_guard(&jobs).submit(
            "p1".into(),
            "alice".into(),
            "job-a".into(),
            "application/pdf".into(),
            b"x".to_vec(),
            String::new(),
            1,
        );
        jobs_guard(&jobs).submit(
            "p2".into(),
            "bob".into(),
            "job-b".into(),
            "application/pdf".into(),
            b"x".to_vec(),
            String::new(),
            1,
        );
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let body = ipp_request(crate::ipp::OP_GET_JOBS, "ipp://127.0.0.1:1631/", &[]);
        let (_, resp) = dispatch_ipp(
            &cfg,
            &jobs,
            "/printers/_",
            &body,
            Some("127.0.0.1:1631"),
            &prefs,
            None,
            false,
        );
        let parsed = Request::parse(&resp).expect("响应应可解析");
        let names: Vec<String> = parsed
            .attrs
            .iter()
            .filter(|a| a.name == "job-name")
            .filter_map(|a| a.as_str())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[test]
    fn get_jobs_filters_by_requesting_user() {
        let cfg = Config {
            printers: vec![Printer {
                name: "p1".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let jobs = Mutex::new(JobStore::new());
        jobs_guard(&jobs).submit(
            "p1".into(),
            "alice".into(),
            "job-a".into(),
            "application/pdf".into(),
            b"x".to_vec(),
            String::new(),
            1,
        );
        jobs_guard(&jobs).submit(
            "p1".into(),
            "bob".into(),
            "job-b".into(),
            "application/pdf".into(),
            b"x".to_vec(),
            String::new(),
            1,
        );
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let extra = crate::ipp::encode_attr(crate::ipp::TAG_NAME, "requesting-user-name", b"alice");
        let body = ipp_request(
            crate::ipp::OP_GET_JOBS,
            "ipp://127.0.0.1:1631/printers/p1",
            &extra,
        );
        let (_, resp) = dispatch_ipp(
            &cfg,
            &jobs,
            "/printers/p1",
            &body,
            Some("127.0.0.1:1631"),
            &prefs,
            None,
            false,
        );
        let parsed = Request::parse(&resp).expect("响应应可解析");
        let names: Vec<String> = parsed
            .attrs
            .iter()
            .filter(|a| a.name == "job-name")
            .filter_map(|a| a.as_str())
            .collect();
        assert_eq!(names, vec!["job-a".to_string()]);
    }

    #[test]
    fn get_jobs_filters_by_printer() {
        let jobs = Mutex::new(JobStore::new());
        jobs_guard(&jobs).submit(
            "p1".into(),
            "alice".into(),
            "job-a".into(),
            "application/pdf".into(),
            b"x".to_vec(),
            String::new(),
            1,
        );
        jobs_guard(&jobs).submit(
            "p2".into(),
            "bob".into(),
            "job-b".into(),
            "application/pdf".into(),
            b"x".to_vec(),
            String::new(),
            1,
        );
        let req = Request {
            operation: OP_GET_JOBS,
            request_id: 1,
            attrs: vec![],
            data_start: 0,
            data_len: 0,
        };
        let p = Printer {
            name: "p1".into(),
            ..Default::default()
        };
        let bytes = get_jobs(&jobs, &req, Some(&p), None, None, "ipp");
        let parsed = Request::parse(&bytes).expect("响应应可解析");
        let names: Vec<String> = parsed
            .attrs
            .iter()
            .filter(|a| a.name == "job-name")
            .filter_map(|a| a.as_str())
            .collect();
        assert_eq!(names, vec!["job-a".to_string()], "不应列出其它打印机的作业");
    }

    #[test]
    fn printer_attributes_does_not_echo_client_uri() {
        let jobs = Mutex::new(JobStore::new());
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let p = Printer {
            name: "canon".into(),
            ..Default::default()
        };
        let req = Request {
            operation: OP_GET_PRINTER_ATTRIBUTES,
            request_id: 1,
            attrs: vec![crate::ipp::Attr::new(
                TAG_URI,
                "printer-uri",
                b"ipp://evil.example/printers/x".to_vec(),
            )],
            data_start: 0,
            data_len: 0,
        };
        let bytes = printer_attributes(
            &jobs,
            &req,
            &p,
            None,
            &prefs,
            None,
            "ipp",
            "http",
            false,
            &[],
        );
        let parsed = Request::parse(&bytes).expect("响应应可解析");
        let supported: Vec<String> = parsed
            .attrs
            .iter()
            .filter(|a| a.name == "printer-uri-supported")
            .filter_map(|a| a.as_str())
            .collect();
        assert_eq!(
            supported,
            vec!["ipp://localhost/printers/canon".to_string()],
            "不应回显客户端 URI"
        );
        assert!(
            !parsed
                .attrs
                .iter()
                .any(|a| a.as_str().is_some_and(|v| v.contains("evil"))),
            "响应里不应出现客户端的恶意 URI"
        );
    }

    #[test]
    fn printer_attributes_uses_request_host_for_canonical_uri() {
        let jobs = Mutex::new(JobStore::new());
        let p = Printer {
            name: "canon".into(),
            ..Default::default()
        };
        let req = Request {
            operation: OP_GET_PRINTER_ATTRIBUTES,
            request_id: 1,
            attrs: vec![],
            data_start: 0,
            data_len: 0,
        };
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let bytes = printer_attributes(
            &jobs,
            &req,
            &p,
            Some("192.0.2.98:1631"),
            &prefs,
            None,
            "ipp",
            "http",
            false,
            &[],
        );
        let parsed = Request::parse(&bytes).expect("响应应可解析");
        let supported: Vec<String> = parsed
            .attrs
            .iter()
            .filter(|a| a.name == "printer-uri-supported")
            .filter_map(|a| a.as_str())
            .collect();
        assert_eq!(
            supported,
            vec!["ipp://192.0.2.98:1631/printers/canon".to_string()],
            "用请求 Host 构造，客户端后续可达"
        );
    }

    #[test]
    fn printer_attributes_tls_uses_ipps_and_https() {
        let jobs = Mutex::new(JobStore::new());
        let p = Printer {
            name: "canon".into(),
            ..Default::default()
        };
        let req = Request {
            operation: OP_GET_PRINTER_ATTRIBUTES,
            request_id: 1,
            attrs: vec![],
            data_start: 0,
            data_len: 0,
        };
        let prefs = Arc::new(Mutex::new(crate::prefs::Prefs::default()));
        let bytes = printer_attributes(
            &jobs,
            &req,
            &p,
            Some("nas.local:1631"),
            &prefs,
            None,
            "ipps",
            "https",
            true,
            &[],
        );
        let parsed = Request::parse(&bytes).expect("响应应可解析");
        let value = |name: &str| -> Vec<String> {
            parsed
                .attrs
                .iter()
                .filter(|a| a.name == name)
                .filter_map(|a| a.as_str())
                .collect()
        };
        assert_eq!(
            value("printer-uri-supported"),
            vec!["ipps://nas.local:1631/printers/canon".to_string()]
        );
        assert_eq!(value("uri-security-supported"), vec!["tls".to_string()]);
        assert_eq!(
            value("uri-authentication-supported"),
            vec!["basic".to_string()]
        );
        assert_eq!(
            value("printer-more-info"),
            vec!["https://nas.local:1631/printers/canon".to_string()]
        );
        assert_eq!(
            value("printer-strings-uri"),
            vec!["https://nas.local:1631/strings/en.strings".to_string()]
        );
    }
}
