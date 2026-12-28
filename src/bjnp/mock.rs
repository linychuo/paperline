// SPDX-License-Identifier: GPL-2.0-or-later

//! 测试用 mock BJNP 打印机（feature `mock`）。
//!
//! 只实现够用的协议子集：UDP 控制面响应 discover/id/status/job-details，
//! TCP 打印通道按包确认并记录收到的字节。供本 crate 与下游（paperline）做
//! 端到端回归，无需真实 Canon 设备。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::protocol::{
    encode_packet, Header, CMD_TCP_PRINT, CMD_UDP_CLOSE, CMD_UDP_DISCOVER, CMD_UDP_GET_ID,
    CMD_UDP_GET_STATUS, CMD_UDP_PRINT_JOB_DET, DEV_PRINT_RESPONSE, HEADER_LEN,
};

/// mock 的异常行为模式，用于覆盖真实打印机的 ack 边界路径。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockMode {
    /// 正常：accepted = 全量。
    Normal,
    /// 首个数据包只 ack 一半，之后正常（验证客户端只重发剩余部分）。
    PartialAckOnce,
    /// 首个 ack 回错误的 session_id（验证不被误当成功）。
    WrongSessionOnce,
    /// 首个 ack 回错误的 seq_no。
    WrongSeqOnce,
    /// 首个数据包返回“忙”（accepted=0），之后正常（验证客户端会重试）。
    BusyOnce,
    /// 每个数据包都返回“忙”（验证客户端有忙等待上限）。
    BusyAlways,
}

pub struct MockPrinter {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    received: Arc<Mutex<Vec<u8>>>,
    close_count: Arc<AtomicUsize>,
    udp_thread: Option<JoinHandle<()>>,
    tcp_thread: Option<JoinHandle<()>>,
}

impl MockPrinter {
    pub fn start() -> std::io::Result<Self> {
        Self::start_mode(MockMode::Normal)
    }

    pub fn start_mode(mode: MockMode) -> std::io::Result<Self> {
        let udp = UdpSocket::bind(("127.0.0.1", 0))?;
        udp.set_read_timeout(Some(Duration::from_millis(200)))?;
        let addr = udp.local_addr()?;
        let tcp = TcpListener::bind(addr)?;

        let stop = Arc::new(AtomicBool::new(false));
        let received = Arc::new(Mutex::new(Vec::new()));
        let close_count = Arc::new(AtomicUsize::new(0));

        // UDP 控制面
        let udp_stop = stop.clone();
        let udp_close_count = close_count.clone();
        let udp_thread = thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while !udp_stop.load(Ordering::Relaxed) {
                let (n, from) = match udp.recv_from(&mut buf) {
                    Ok(v) => v,
                    Err(_) => continue, // 超时后回到循环检查 stop
                };
                let hdr = match Header::decode(&buf[..n]) {
                    Ok(h) => h,
                    Err(_) => continue,
                };
                let (resp_cmd, session, payload): (u8, u16, Vec<u8>) = match hdr.cmd_code {
                    CMD_UDP_DISCOVER => (CMD_UDP_DISCOVER, 0, vec![0; 16]),
                    CMD_UDP_GET_ID => {
                        let id = b"MFG:Canon;MDL:MOCK;";
                        let mut p = Vec::new();
                        p.extend_from_slice(&((id.len() + 2) as u16).to_be_bytes());
                        p.extend_from_slice(id);
                        (CMD_UDP_GET_ID, 0, p)
                    }
                    CMD_UDP_GET_STATUS => (CMD_UDP_GET_STATUS, 0, b"<status>OK</status>".to_vec()),
                    CMD_UDP_PRINT_JOB_DET => (CMD_UDP_PRINT_JOB_DET, 7, vec![]),
                    CMD_UDP_CLOSE => {
                        udp_close_count.fetch_add(1, Ordering::Relaxed);
                        (CMD_UDP_CLOSE, 7, vec![])
                    }
                    other => (other, 0, vec![]),
                };
                let resp = encode_packet(
                    &Header::new(
                        DEV_PRINT_RESPONSE,
                        resp_cmd,
                        hdr.seq_no,
                        session,
                        payload.len() as u32,
                    ),
                    &payload,
                );
                let _ = udp.send_to(&resp, from);
            }
        });

        // TCP 打印通道（支持多次连接，例如多份打印）
        let tcp_received = received.clone();
        let tcp_stop = stop.clone();
        let tcp_thread = thread::spawn(move || {
            tcp.set_nonblocking(true).ok();
            let start = std::time::Instant::now();
            loop {
                if tcp_stop.load(Ordering::Relaxed) {
                    break;
                }
                match tcp.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                        let mut packet_index = 0u32;
                        loop {
                            let mut hdr_buf = [0u8; HEADER_LEN];
                            if read_exact(&mut stream, &mut hdr_buf).is_err() {
                                break;
                            }
                            let hdr = match Header::decode(&hdr_buf) {
                                Ok(h) => h,
                                Err(_) => break,
                            };
                            let mut payload = vec![0u8; hdr.payload_len as usize];
                            if read_exact(&mut stream, &mut payload).is_err() {
                                break;
                            }
                            let mut ack_session = hdr.session_id;
                            let mut ack_seq = hdr.seq_no;
                            let mut accepted = payload.len() as u32;
                            match mode {
                                MockMode::Normal => {}
                                MockMode::PartialAckOnce if packet_index == 0 => {
                                    accepted = (payload.len() / 2).max(1) as u32;
                                }
                                MockMode::WrongSessionOnce if packet_index == 0 => {
                                    ack_session = hdr.session_id.wrapping_add(1);
                                }
                                MockMode::WrongSeqOnce if packet_index == 0 => {
                                    ack_seq = hdr.seq_no.wrapping_add(1);
                                }
                                MockMode::BusyOnce if packet_index == 0 => {
                                    accepted = 0;
                                }
                                MockMode::BusyAlways => {
                                    accepted = 0;
                                }
                                _ => {}
                            }
                            packet_index += 1;
                            // 只记录打印机真正接收的字节（部分 ack 时重发的
                            // 部分不应被重复计入）。
                            let n = (accepted as usize).min(payload.len());
                            tcp_received
                                .lock()
                                .unwrap()
                                .extend_from_slice(&payload[..n]);
                            let ack_payload = accepted.to_be_bytes();
                            let ack = encode_packet(
                                &Header::new(
                                    DEV_PRINT_RESPONSE,
                                    CMD_TCP_PRINT,
                                    ack_seq,
                                    ack_session,
                                    ack_payload.len() as u32,
                                ),
                                &ack_payload,
                            );
                            if stream.write_all(&ack).is_err() {
                                break;
                            }
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if start.elapsed() > Duration::from_secs(30) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            addr,
            stop,
            received,
            close_count,
            udp_thread: Some(udp_thread),
            tcp_thread: Some(tcp_thread),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn received(&self) -> Vec<u8> {
        self.received.lock().unwrap().clone()
    }

    /// 收到的 `CMD_UDP_CLOSE` 次数（验证异常路径也会关闭会话）。
    pub fn close_count(&self) -> usize {
        self.close_count.load(Ordering::Relaxed)
    }
}

impl Drop for MockPrinter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // 唤醒 UDP recv 与 TCP read，让线程退出。
        let _ = UdpSocket::bind(("127.0.0.1", 0)).and_then(|s| {
            s.send_to(b"x", self.addr)?;
            Ok(())
        });
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(t) = self.udp_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.tcp_thread.take() {
            let _ = t.join();
        }
    }
}

fn read_exact(stream: &mut TcpStream, buf: &mut [u8]) -> std::io::Result<()> {
    let mut got = 0;
    while got < buf.len() {
        let n = stream.read(&mut buf[got..])?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "eof",
            ));
        }
        got += n;
    }
    Ok(())
}
