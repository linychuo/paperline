// SPDX-License-Identifier: GPL-2.0-or-later

//! TLS 支持（M7）：用 rustls 提供 `ipps://`。
//!
//! 证书/私钥为 PEM。为不引入 `rustls-pemfile`，这里手写最小 PEM 解析
//! （base64 去掉头尾与空白），并按标签选择 DER 类型：
//! - `CERTIFICATE` → CertificateDer
//! - `PRIVATE KEY` → PKCS#8
//! - `RSA PRIVATE KEY` → PKCS#1
//! - `EC PRIVATE KEY` → SEC1

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::net::TcpStream;

pub struct TlsAcceptor {
    config: Arc<ServerConfig>,
}

impl TlsAcceptor {
    /// 加载证书与私钥；任一缺失/解析失败返回错误（调用方降级为明文并警告）。
    pub fn load(cert: &Path, key: &Path) -> std::io::Result<Self> {
        let cert_pem = std::fs::read_to_string(cert)
            .map_err(|e| std::io::Error::other(format!("读取证书失败: {e}")))?;
        let key_pem = std::fs::read_to_string(key)
            .map_err(|e| std::io::Error::other(format!("读取私钥失败: {e}")))?;

        let certs: Vec<CertificateDer<'static>> = parse_pem_blocks(&cert_pem, "CERTIFICATE")
            .into_iter()
            .map(CertificateDer::from)
            .collect();
        if certs.is_empty() {
            return Err(std::io::Error::other("证书里没有 CERTIFICATE 块"));
        }

        let key = if let Some(der) = parse_pem_blocks(&key_pem, "PRIVATE KEY").first() {
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der.clone()))
        } else if let Some(der) = parse_pem_blocks(&key_pem, "RSA PRIVATE KEY").first() {
            PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der.clone()))
        } else if let Some(der) = parse_pem_blocks(&key_pem, "EC PRIVATE KEY").first() {
            PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(der.clone()))
        } else {
            return Err(std::io::Error::other(
                "私钥不支持（需要 PKCS#8/PKCS#1/SEC1 PEM）",
            ));
        };

        #[allow(deprecated)]
        let config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(Self {
            config: Arc::new(config),
        })
    }

    /// 完成握手，返回可当读写流使用的 TLS 流。
    ///
    /// 设置读写超时并循环驱动握手：慢握手/只连不发数据的对端不能把
    /// 连接线程永久挂住。
    pub fn accept(
        &self,
        tcp: TcpStream,
    ) -> std::io::Result<StreamOwned<ServerConnection, TcpStream>> {
        const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
        tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let conn = ServerConnection::new(self.config.clone())
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let mut stream = StreamOwned::new(conn, tcp);
        let start = Instant::now();
        while stream.conn.is_handshaking() {
            if start.elapsed() > HANDSHAKE_TIMEOUT {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "TLS 握手超时",
                ));
            }
            match stream.conn.complete_io(&mut stream.sock) {
                Ok(_) => {}
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        // 握手超时只属于握手阶段。清空后由调用方按请求阶段重设，
        // 否则握手后的 keep-alive 空闲/慢速上传都会被 10s 掐断。
        let _ = stream.sock.set_read_timeout(None);
        let _ = stream.sock.set_write_timeout(None);
        Ok(stream)
    }
}

/// 提取所有 `-----BEGIN <label>----- ... -----END <label>-----` 的 DER 字节。
fn parse_pem_blocks(pem: &str, label: &str) -> Vec<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let mut out = Vec::new();
    let mut rest = pem;
    while let Some(b) = rest.find(&begin) {
        let after = &rest[b + begin.len()..];
        let Some(e) = after.find(&end) else { break };
        let b64: String = after[..e].chars().filter(|c| !c.is_whitespace()).collect();
        if let Ok(der) = base64::engine::general_purpose::STANDARD.decode(b64) {
            out.push(der);
        }
        rest = &after[e + end.len()..];
    }
    out
}

/// 确保进程内只安装一次默认 crypto provider。
#[allow(deprecated)]
pub fn install_provider_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// 供 CLI 客户端复用 PEM 解析。
pub fn pem_blocks_public(pem: &str, label: &str) -> Vec<Vec<u8>> {
    parse_pem_blocks(pem, label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pem_block_extracts_der() {
        use base64::Engine as _;
        let der = b"hello-tls";
        let b64 = base64::engine::general_purpose::STANDARD.encode(der);
        let pem =
            format!("junk\n-----BEGIN CERTIFICATE-----\n{b64}\n-----END CERTIFICATE-----\ntail\n");
        assert_eq!(parse_pem_blocks(&pem, "CERTIFICATE"), vec![der.to_vec()]);
        assert!(parse_pem_blocks(&pem, "PRIVATE KEY").is_empty());
    }

    #[test]
    fn pem_handles_multiple_blocks() {
        use base64::Engine as _;
        let a = base64::engine::general_purpose::STANDARD.encode(b"one");
        let b = base64::engine::general_purpose::STANDARD.encode(b"two");
        let pem = format!(
            "-----BEGIN X-----\n{a}\n-----END X-----\nmiddle\n-----BEGIN X-----\n{b}\n-----END X-----\n"
        );
        assert_eq!(parse_pem_blocks(&pem, "X").len(), 2);
    }
}
