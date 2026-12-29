// SPDX-License-Identifier: GPL-2.0-or-later

//! 打印后端（M3）：把过滤后的数据送到设备。
//!
//! 支持 `file://`、`socket://`(JetDirect/9100)、`ipp://`、`usb`(usblp)，
//! Canon 私有的 `bjnp://`（复用同仓库的 `bjnp` crate），以及 LPD 客户端
//! `lpd://`（RFC 1179 发送，用于打印机只开放 515 的情况）。

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

pub const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// 网络打印机 IPP 响应读取上限（16 MiB）。响应只有 HTTP 头 + 小 IPP 体，
/// 异常大的响应说明对端异常，不能无限读入内存。
const MAX_IPP_RESPONSE: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    File {
        path: String,
    },
    Socket {
        host: String,
        port: u16,
    },
    Ipp {
        host: String,
        port: u16,
        path: String,
    },
    Usb {
        path: String,
    },
    /// Canon BJNP（UDP 8611 协商 + TCP 打印通道）；host 可含 `:port`。
    Bjnp {
        host: String,
    },
    /// LPD 客户端（RFC 1179 发送，端口 515）：`lpd://host[:port]/queue`。
    Lpd {
        host: String,
        port: u16,
        queue: String,
    },
}

impl Backend {
    /// 从 栅格格式的 device-uri 解析后端。
    pub fn from_uri(uri: &str) -> Option<Backend> {
        if let Some(path) = uri.strip_prefix("file://") {
            return Some(Backend::File {
                path: path.to_string(),
            });
        }
        if let Some(rest) = uri.strip_prefix("socket://") {
            let (host, port) = split_host_port(rest, 9100)?;
            return Some(Backend::Socket { host, port });
        }
        if let Some(rest) = uri.strip_prefix("ipp://") {
            let (hostport, path) = match rest.find('/') {
                Some(i) => (&rest[..i], rest[i..].to_string()),
                None => (rest, "/".to_string()),
            };
            let (host, port) = split_host_port(hostport, 631)?;
            return Some(Backend::Ipp { host, port, path });
        }
        if let Some(path) = uri.strip_prefix("usb://") {
            return Some(Backend::Usb {
                path: path.to_string(),
            });
        }
        if let Some(path) = uri.strip_prefix("usblp:") {
            return Some(Backend::Usb {
                path: path.to_string(),
            });
        }
        if let Some(rest) = uri.strip_prefix("bjnp://") {
            if rest.is_empty() {
                return None;
            }
            return Some(Backend::Bjnp {
                host: rest.to_string(),
            });
        }
        if let Some(rest) = uri.strip_prefix("lpd://") {
            let (hostport, queue) = match rest.find('/') {
                Some(i) => (&rest[..i], rest[i + 1..].to_string()),
                None => (rest, "lp".to_string()),
            };
            let (host, port) = split_host_port(hostport, 515)?;
            return Some(Backend::Lpd { host, port, queue });
        }
        None
    }

    /// 把数据写到后端。`user`/`title` 仅 BJNP 需要（作业详情），其余忽略。
    /// 默认按 `application/vnd.cups-raster` 告知 IPP 后端；需要其它格式时用
    /// [`write_with_mime`](Self::write_with_mime)。
    pub fn write(&self, data: &[u8], user: &str, title: &str) -> io::Result<()> {
        self.write_with_mime(data, user, title, "application/vnd.cups-raster", None)
    }

    /// 同 [`write`](Self::write)，但可传作业取消标志（BJNP 发送循环会检查）。
    pub fn write_cancelable(
        &self,
        data: &[u8],
        user: &str,
        title: &str,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> io::Result<()> {
        self.write_with_mime(data, user, title, "application/vnd.cups-raster", cancel)
    }

    /// 带文档 MIME 的写入。IPP 后端用它填 `document-format`；其它后端忽略。
    pub fn write_with_mime(
        &self,
        data: &[u8],
        user: &str,
        title: &str,
        doc_format: &str,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> io::Result<()> {
        match self {
            Backend::File { path } => write_file(path, data),
            // usblp 是字符设备：不能 create/truncate（会清空/破坏设备节点语义），
            // 只能以只写方式打开。
            Backend::Usb { path } => write_usblp(path, data),
            Backend::Socket { host, port } => {
                let addr = (host.as_str(), *port)
                    .to_socket_addrs()?
                    .next()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address"))?;
                let mut s = TcpStream::connect_timeout(&addr, IO_TIMEOUT)?;
                s.set_write_timeout(Some(IO_TIMEOUT))?;
                s.write_all(data)?;
                s.flush()
            }
            Backend::Ipp { host, port, path } => ipp_print(host, *port, path, data, doc_format),
            Backend::Bjnp { host } => bjnp_print(host, data, user, title, cancel),
            Backend::Lpd { host, port, queue } => lpd_send(host, *port, queue, data, user, title),
        }
    }

    /// 把**文件**里的数据写到后端（大文档流式，不读进内存）。
    /// 默认按 `application/vnd.cups-raster` 告知 IPP 后端。
    pub fn write_file(&self, path: &Path, user: &str, title: &str) -> io::Result<()> {
        self.write_file_with_mime(path, user, title, "application/vnd.cups-raster", None)
    }

    /// 同 [`write_file`](Self::write_file)，可传作业取消标志。
    pub fn write_file_cancelable(
        &self,
        path: &Path,
        user: &str,
        title: &str,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> io::Result<()> {
        self.write_file_with_mime(path, user, title, "application/vnd.cups-raster", cancel)
    }

    /// 带文档 MIME 的文件写入。IPP 后端用它填 `document-format`。
    pub fn write_file_with_mime(
        &self,
        path: &Path,
        user: &str,
        title: &str,
        doc_format: &str,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> io::Result<()> {
        match self {
            Backend::File { path: dest } => copy_file_cancelable(path, dest, cancel.as_ref()),
            Backend::Usb { path: dest } => copy_usb_cancelable(path, dest, cancel.as_ref()),
            Backend::Socket { host, port } => {
                let addr = (host.as_str(), *port)
                    .to_socket_addrs()?
                    .next()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address"))?;
                let mut s = TcpStream::connect_timeout(&addr, IO_TIMEOUT)?;
                s.set_write_timeout(Some(IO_TIMEOUT))?;
                let mut src = std::fs::File::open(path)?;
                copy_loop(&mut src, &mut s, cancel.as_ref())?;
                s.flush()
            }
            Backend::Ipp {
                host,
                port,
                path: ipp_path,
            } => ipp_print_file(host, *port, ipp_path, path, doc_format, cancel.as_ref()),
            Backend::Bjnp { host } => bjnp_print_file(host, path, user, title, cancel),
            Backend::Lpd { host, port, queue } => {
                lpd_send_file(host, *port, queue, path, user, title, cancel.as_ref())
            }
        }
    }
}

/// 复制文件到目标路径（可取消：分块传输，检查点退出）。
fn copy_file_cancelable(
    src: &Path,
    dest: &str,
    cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<()> {
    let mut s = std::fs::File::open(src)?;
    let mut d = std::fs::File::create(dest)?;
    copy_loop(&mut s, &mut d, cancel)
}

/// 复制到 usblp 设备（可取消）。
fn copy_usb_cancelable(
    src: &Path,
    dest: &str,
    cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<()> {
    let mut s = std::fs::File::open(src)?;
    let mut d = std::fs::OpenOptions::new().write(true).open(dest)?;
    copy_loop(&mut s, &mut d, cancel)
}

fn copy_loop<R: Read, W: Write>(
    src: &mut R,
    dest: &mut W,
    cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "job canceled"));
        }
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dest.write_all(&buf[..n])?;
    }
    dest.flush()
}

/// 极简 LPD（RFC 1179）客户端：把作业送到打印机的 515 端口。
fn lpd_send(
    host: &str,
    port: u16,
    queue: &str,
    data: &[u8],
    user: &str,
    title: &str,
) -> io::Result<()> {
    let addr = (host, port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address"))?;
    let mut s = TcpStream::connect_timeout(&addr, IO_TIMEOUT)?;
    s.set_write_timeout(Some(IO_TIMEOUT))?;
    s.set_read_timeout(Some(IO_TIMEOUT))?;

    // 1) 队列命令：<0x02><queue>\n → ACK
    s.write_all(&[2])?;
    s.write_all(queue.as_bytes())?;
    s.write_all(b"\n")?;
    s.flush()?;
    expect_ack(&mut s)?;

    // 2) 控制文件（Canon 一般忽略内容，仅按协议要求存在）。
    // user/title/host 都来自不可信输入，必须清洗 CR/LF/控制字符，
    // 否则可注入额外的 LPD 命令行。
    let safe_host = sanitize(host);
    let cf = format!(
        "H{}\nP{}\nJ{}\n",
        safe_host,
        sanitize(user),
        sanitize(title)
    );
    send_file(&mut s, 2, &format!("cfA000{}", safe_host), cf.as_bytes())?;

    // 3) 数据文件
    let name = format!("dfA000{}_{}", safe_host, sanitize(title));
    send_file(&mut s, 3, &name, data)?;
    s.flush()?;
    Ok(())
}

fn send_file<S: Read + Write>(s: &mut S, cmd: u8, name: &str, payload: &[u8]) -> io::Result<()> {
    s.write_all(&[cmd])?;
    s.write_all(format!("{} {}\n", payload.len(), name).as_bytes())?;
    s.flush()?;
    expect_ack(s)?;
    s.write_all(payload)?;
    s.flush()?;
    expect_ack(s)?;
    // RFC 1179：文件内容后发送终止 0x00（服务端会回 ACK，这里不阻塞等待）。
    s.write_all(&[0])?;
    s.flush()
}

/// 流式发送文件内容（LPD 数据文件），避免把整个文件读进内存。
fn send_file_stream<S: Read + Write, R: Read>(
    s: &mut S,
    cmd: u8,
    name: &str,
    src: &mut R,
    len: u64,
    cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<()> {
    s.write_all(&[cmd])?;
    s.write_all(format!("{len} {name}\n").as_bytes())?;
    s.flush()?;
    expect_ack(s)?;
    copy_loop(src, s, cancel)?;
    s.flush()?;
    expect_ack(s)?;
    s.write_all(&[0])?;
    s.flush()
}

/// LPD 客户端：数据文件从磁盘流式发送。
fn lpd_send_file(
    host: &str,
    port: u16,
    queue: &str,
    file: &Path,
    user: &str,
    title: &str,
    cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<()> {
    let addr = (host, port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address"))?;
    let mut s = TcpStream::connect_timeout(&addr, IO_TIMEOUT)?;
    s.set_write_timeout(Some(IO_TIMEOUT))?;
    s.set_read_timeout(Some(IO_TIMEOUT))?;

    s.write_all(&[2])?;
    s.write_all(queue.as_bytes())?;
    s.write_all(b"\n")?;
    s.flush()?;
    expect_ack(&mut s)?;

    let safe_host = sanitize(host);
    let cf = format!(
        "H{}\nP{}\nJ{}\n",
        safe_host,
        sanitize(user),
        sanitize(title)
    );
    send_file(&mut s, 2, &format!("cfA000{}", safe_host), cf.as_bytes())?;

    let len = std::fs::metadata(file)?.len();
    let mut f = std::fs::File::open(file)?;
    let name = format!("dfA000{}_{}", safe_host, sanitize(title));
    send_file_stream(&mut s, 3, &name, &mut f, len, cancel)?;
    s.flush()?;
    Ok(())
}

/// 读一个 ACK；非 0x00 时读取错误消息并返回 Err。
fn expect_ack<S: Read + Write>(s: &mut S) -> io::Result<()> {
    let mut b = [0u8; 1];
    s.read_exact(&mut b)?;
    if b[0] == 0 {
        return Ok(());
    }
    let mut msg = Vec::new();
    let mut one = [0u8; 1];
    while s.read(&mut one)? == 1 && one[0] != b'\n' {
        msg.push(one[0]);
    }
    Err(io::Error::other(format!(
        "LPD 拒绝: {}",
        String::from_utf8_lossy(&msg)
    )))
}

fn sanitize(title: &str) -> String {
    title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect()
}

/// 通过 Canon BJNP 协议发送：UDP 协商作业详情 → TCP 打印通道。
fn bjnp_print(
    host: &str,
    data: &[u8],
    user: &str,
    title: &str,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<()> {
    let addr = crate::bjnp::resolve(host).map_err(|e| {
        io::Error::new(io::ErrorKind::NotFound, format!("bjnp resolve {host}: {e}"))
    })?;
    // 会话建立失败 = 尚未发送任何数据，可安全重试。
    let mut session = crate::bjnp::PrintSession::start(addr, user, title).map_err(|e| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("bjnp 会话建立失败 {host}: {e}"),
        )
    })?;
    if let Some(flag) = cancel {
        session.set_cancel(flag);
    }
    // 发送/结束阶段失败 = 可能已发送部分数据，重试有重复出纸风险。
    if let Err(e) = session.send(data) {
        let (sent, packets) = session.progress();
        // 尽力通知打印机关闭会话：否则数据发到一半断开后，打印机可能一直
        // 停在 `canceling`，需要断电重启。
        let _ = session.close();
        return Err(io::Error::other(format!(
            "bjnp 发送失败 {host}: {e}（进度 {sent}/{} bytes，{packets} 包）",
            data.len()
        )));
    }
    session
        .finish()
        .map_err(|e| io::Error::other(format!("bjnp 结束失败 {host}: {e}")))
}

/// 通过 Canon BJNP 协议从文件流式发送：分块读取，避免整个光栅进内存。
fn bjnp_print_file(
    host: &str,
    file: &Path,
    user: &str,
    title: &str,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<()> {
    let addr = crate::bjnp::resolve(host).map_err(|e| {
        io::Error::new(io::ErrorKind::NotFound, format!("bjnp resolve {host}: {e}"))
    })?;
    let mut session = crate::bjnp::PrintSession::start(addr, user, title).map_err(|e| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("bjnp 会话建立失败 {host}: {e}"),
        )
    })?;
    if let Some(flag) = cancel {
        session.set_cancel(flag);
    }
    let file_len = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
    let mut f = std::fs::File::open(file)?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if let Err(e) = session.send(&buf[..n]) {
            let (sent, packets) = session.progress();
            // 尽力通知打印机关闭会话，避免它停在 `canceling`。
            let _ = session.close();
            return Err(io::Error::other(format!(
                "bjnp 发送失败 {host}: {e}（进度 {sent}/{file_len} bytes，{packets} 包）"
            )));
        }
    }
    session
        .finish()
        .map_err(|e| io::Error::other(format!("bjnp 结束失败 {host}: {e}")))
}

/// 该错误是否发生在「尚未向打印机发送数据」的阶段（可安全重试）。
pub fn is_pre_send_error(e: &io::Error) -> bool {
    // `ConnectionReset` 可能发生在已经发出部分数据之后，重试有重复出纸风险，
    // 因此不算「发送前」错误。
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::NotFound
            | io::ErrorKind::AddrNotAvailable
    )
}

fn write_file(path: &str, data: &[u8]) -> io::Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    f.write_all(data)
}

/// usblp 字符设备：只写打开，不 create / 不 truncate。
fn write_usblp(path: &str, data: &[u8]) -> io::Result<()> {
    let mut f = std::fs::OpenOptions::new().write(true).open(path)?;
    f.write_all(data)
}

fn split_host_port(s: &str, default_port: u16) -> Option<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        // IPv6 [::1]:port
        let end = rest.find(']')?;
        let host = rest[..end].to_string();
        let port = rest[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(default_port);
        return Some((host, port));
    }
    // 裸 IPv6（如 `::1` / `2001:db8::1`）含多个冒号但没有方括号：
    // 不能按 `host:port` 拆，否则会把地址片段当端口。
    if !s.starts_with('[') && s.matches(':').count() > 1 {
        return Some((s.to_string(), default_port));
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            Some((h.to_string(), p.parse().unwrap_or(default_port)))
        }
        _ => Some((s.to_string(), default_port)),
    }
}

/// 向网络打印机流式发一个 IPP Print-Job（文档从文件读取）。
fn ipp_print_file(
    host: &str,
    port: u16,
    path: &str,
    file: &Path,
    doc_format: &str,
    cancel: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<()> {
    let len = std::fs::metadata(file)?.len();
    let head = crate::ipp::build_print_job_head(
        &format!("ipp://{host}:{port}{path}"),
        "paperline",
        "paperline job",
        doc_format,
    );
    let mut s = TcpStream::connect_timeout(
        &(host, port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address"))?,
        IO_TIMEOUT,
    )?;
    s.set_read_timeout(Some(IO_TIMEOUT))?;
    s.set_write_timeout(Some(IO_TIMEOUT))?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/ipp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        head.len() as u64 + len
    );
    s.write_all(req.as_bytes())?;
    s.write_all(&head)?;
    let mut f = std::fs::File::open(file)?;
    copy_loop(&mut f, &mut s, cancel)?;
    s.flush()?;
    let mut resp = Vec::new();
    s.take(MAX_IPP_RESPONSE).read_to_end(&mut resp)?;
    let head = String::from_utf8_lossy(&resp);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ipp://{host}:{port}{path} returned HTTP {status}"
        )))
    }
}

/// 向网络打印机发一个 IPP Print-Job。
fn ipp_print(host: &str, port: u16, path: &str, data: &[u8], doc_format: &str) -> io::Result<()> {
    let body = crate::ipp::build_print_job(
        &format!("ipp://{host}:{port}{path}"),
        "paperline",
        "paperline job",
        doc_format,
        data,
    );
    let mut s = TcpStream::connect_timeout(
        &(host, port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address"))?,
        IO_TIMEOUT,
    )?;
    s.set_read_timeout(Some(IO_TIMEOUT))?;
    s.set_write_timeout(Some(IO_TIMEOUT))?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/ipp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(req.as_bytes())?;
    s.write_all(&body)?;
    s.flush()?;
    let mut resp = Vec::new();
    s.take(MAX_IPP_RESPONSE).read_to_end(&mut resp)?;
    let head = String::from_utf8_lossy(&resp);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ipp://{host}:{port}{path} returned HTTP {status}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_uris() {
        assert_eq!(
            Backend::from_uri("file:///tmp/out.printer"),
            Some(Backend::File {
                path: "/tmp/out.printer".into()
            })
        );
        assert_eq!(
            Backend::from_uri("socket://192.0.2.1:9100"),
            Some(Backend::Socket {
                host: "192.0.2.1".into(),
                port: 9100
            })
        );
        assert_eq!(
            Backend::from_uri("ipp://printer.local:631/printers/x"),
            Some(Backend::Ipp {
                host: "printer.local".into(),
                port: 631,
                path: "/printers/x".into()
            })
        );
        assert_eq!(
            Backend::from_uri("usb://dev/usb/lp0"),
            Some(Backend::Usb {
                path: "dev/usb/lp0".into()
            })
        );
        assert_eq!(
            Backend::from_uri("bjnp://192.0.2.10:8611"),
            Some(Backend::Bjnp {
                host: "192.0.2.10:8611".into()
            })
        );
        // 不含端口时交给 bjnp crate 补默认 8611
        assert_eq!(
            Backend::from_uri("bjnp://canon-g3800"),
            Some(Backend::Bjnp {
                host: "canon-g3800".into()
            })
        );
        assert_eq!(Backend::from_uri("bogus://x"), None);
    }

    #[test]
    fn connection_reset_is_not_pre_send_error() {
        // reset 可能发生在部分数据已发送之后，重试会重复出纸。
        assert!(!is_pre_send_error(&io::Error::from(
            io::ErrorKind::ConnectionReset
        )));
        assert!(is_pre_send_error(&io::Error::from(
            io::ErrorKind::ConnectionRefused
        )));
    }

    #[test]
    fn lpd_backend_roundtrip() {
        use std::io::{BufRead, BufReader};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let uri = format!("lpd://{addr}/canon");
        let b = Backend::from_uri(&uri).expect("parse lpd uri");

        let handle = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut c, _) = l.accept().unwrap();
            // 复用同一个 BufReader：每轮新建会预读，导致后续 read_exact 取不到
            // 终止符/文件数据。
            let mut reader = BufReader::new(c.try_clone().expect("clone lpd stream"));
            let mut buf: Vec<u8> = Vec::new();
            let mut first = true;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.is_empty() {
                    break;
                }
                let raw = line.trim_end().to_string();
                buf.extend_from_slice(raw.as_bytes());
                buf.push(b'\n');
                let _ = c.write_all(&[0]); // ACK
                if first {
                    first = false;
                    continue;
                }
                // 文件命令：rest = "<size> <name>"
                if let Some((size, _name)) = raw[1..].split_once(' ') {
                    let size: usize = size.parse().unwrap();
                    let mut payload = vec![0u8; size];
                    if reader.read_exact(&mut payload).is_err() {
                        break;
                    }
                    buf.extend_from_slice(&payload);
                    let _ = c.write_all(&[0]); // ACK
                                               // RFC 1179：客户端随后发送终止 0x00，服务端 ACK。
                    let mut term = [0u8; 1];
                    if reader.read_exact(&mut term).is_ok() && term[0] == 0 {
                        let _ = c.write_all(&[0]);
                        continue;
                    }
                    break;
                }
            }
            buf
        });

        let data = b"%PDF-1.4\nfrom paperline\n%%EOF\n";
        b.write(data, "tester", "job-title").expect("lpd send");
        let buf = handle.join().unwrap();

        // 对端收到的字节流应包含队列名与完整文档数据。
        assert!(buf.windows(5).any(|w| w == b"canon"));
        assert!(buf.ends_with(data));
    }

    #[test]
    fn socket_backend_roundtrip() {
        use std::io::Read;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let uri = format!("socket://{addr}");
        let b = Backend::from_uri(&uri).expect("parse socket uri");
        b.write(b"hello printer", "tester", "socket test").unwrap();
        let (mut c, _) = l.accept().unwrap();
        let mut buf = [0u8; 13];
        c.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello printer");
    }

    #[test]
    fn bjnp_backend_roundtrip() {
        // 用 bjnp crate 的 mock 打印机验证 BJNP 后端全链路（UDP 协商 + TCP 打印）。
        let mock = crate::bjnp::mock::MockPrinter::start().expect("start mock bjnp");
        let uri = format!("bjnp://{}", mock.addr());
        let b = Backend::from_uri(&uri).expect("parse bjnp uri");
        assert!(matches!(b, Backend::Bjnp { .. }));

        let payload = b"%PDF-1.4\n% filtered raster\n%%EOF\n";
        b.write(payload, "tester", "bjnp job").expect("bjnp write");
        assert_eq!(mock.received(), payload, "mock 应收到原始字节");
    }

    #[test]
    fn bjnp_backend_file_roundtrip() {
        // 大文档走文件流式路径（write_file），mock 应收到完整字节。
        let mock = crate::bjnp::mock::MockPrinter::start().expect("start mock bjnp");
        let uri = format!("bjnp://{}", mock.addr());
        let b = Backend::from_uri(&uri).expect("parse bjnp uri");
        let mut path = std::env::temp_dir();
        path.push(format!("paperline-backend-file-{}", std::process::id()));
        let data = b"%PDF-1.4\n% streamed from file\n%%EOF\n";
        std::fs::write(&path, data).unwrap();
        b.write_file(&path, "tester", "file job")
            .expect("bjnp write_file");
        let _ = std::fs::remove_file(&path);
        assert_eq!(mock.received(), data);
    }

    #[test]
    fn bjnp_backend_large_payload_roundtrip() {
        // 一页 300dpi 彩色 PDF 经 canonij 后约 12.4MB（实测值）。
        // 用 mock 打印机离线验证 paperline 能完整发送这么大流量。
        let mock = crate::bjnp::mock::MockPrinter::start().expect("start mock bjnp");
        let uri = format!("bjnp://{}", mock.addr());
        let b = Backend::from_uri(&uri).expect("parse bjnp uri");
        let data: Vec<u8> = (0..12_400_000u32).map(|i| (i % 251) as u8).collect();
        b.write(&data, "tester", "12MB job")
            .expect("bjnp write 12MB");
        assert_eq!(mock.received().len(), data.len());
        assert_eq!(mock.received(), data);
    }
}
