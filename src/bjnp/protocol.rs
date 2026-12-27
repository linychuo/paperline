// SPDX-License-Identifier: GPL-2.0-or-later

//! BJNP wire protocol: constants and the 16-byte packet header.
//!
//! BJNP is Canon's proprietary "USB over IP" transport used by PIXMA
//! printers on TCP/UDP port **8611**. Every packet starts with the same
//! 16-byte header (all multi-byte integers are big endian / network order):
//!
//! ```text
//! offset  size  field
//! 0       4     magic, always b"BJNP"
//! 4       1     device type (1 = printer, 2 = scanner, 0x81 = printer response)
//! 5       1     command / response code
//! 6       2     unknown, always 0
//! 8       2     sequence number
//! 10      2     session id (assigned by the printer for a print job)
//! 12      4     payload length (bytes following the header)
//! ```

/// Magic bytes at the start of every BJNP packet.
pub const MAGIC: &[u8; 4] = b"BJNP";

/// Size of the packet header in bytes.
pub const HEADER_LEN: usize = 16;

/// Largest chunk of print data sent in a single `CMD_TCP_PRINT` packet.
pub const PRINT_BUF_MAX: usize = 4096;

/// UDP port used by BJNP for discovery, job control and status.
pub const BJNP_PORT: u16 = 8611;

/// Device-type byte for printer commands.
pub const DEV_PRINT: u8 = 0x01;
/// Device-type byte for scanner commands.
pub const DEV_SCAN: u8 = 0x02;
/// Device-type byte for printer responses.
pub const DEV_PRINT_RESPONSE: u8 = 0x81;

/// Ask a device whether it is listening (UDP broadcast).
pub const CMD_UDP_DISCOVER: u8 = 0x01;
/// Send job owner details, obtain a session id.
pub const CMD_UDP_PRINT_JOB_DET: u8 = 0x10;
/// Signal end of a print job.
pub const CMD_UDP_CLOSE: u8 = 0x11;
/// Carry print data (TCP).
pub const CMD_TCP_PRINT: u8 = 0x21;
/// Query printer status.
pub const CMD_UDP_GET_STATUS: u8 = 0x20;
/// Query the IEEE-1284 printer identity string.
pub const CMD_UDP_GET_ID: u8 = 0x30;

/// BJL 命令前缀，用于把打印数据切分成独立 TCP 包。
///
/// 完整命令是 7 字节 `ESC [ K 02 00 00 1F`，但 上游 bjnp 的
/// `bjnp_write()` 用**前 6 字节**作为切分标记：先发包到标记之前，标记
/// （含 0x1F）留给下一个包的开头。这里对齐该行为，避免把命令切开。
pub const BJL_START: &[u8] = &[0x1b, 0x5b, 0x4b, 0x02, 0x00, 0x00];

/// A parsed BJNP packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub dev_type: u8,
    pub cmd_code: u8,
    pub seq_no: u16,
    pub session_id: u16,
    pub payload_len: u32,
}

impl Header {
    /// Build a header for a packet with `payload_len` bytes of payload.
    pub fn new(dev_type: u8, cmd_code: u8, seq_no: u16, session_id: u16, payload_len: u32) -> Self {
        Self {
            dev_type,
            cmd_code,
            seq_no,
            session_id,
            payload_len,
        }
    }

    /// Serialize to the 16-byte wire representation.
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut buf = [0u8; HEADER_LEN];
        buf[0..4].copy_from_slice(MAGIC);
        buf[4] = self.dev_type;
        buf[5] = self.cmd_code;
        buf[6..8].copy_from_slice(&0u16.to_be_bytes());
        buf[8..10].copy_from_slice(&self.seq_no.to_be_bytes());
        buf[10..12].copy_from_slice(&self.session_id.to_be_bytes());
        buf[12..16].copy_from_slice(&self.payload_len.to_be_bytes());
        buf
    }

    /// Parse a header, requiring at least [`HEADER_LEN`] bytes.
    pub fn decode(buf: &[u8]) -> Result<Self, String> {
        if buf.len() < HEADER_LEN {
            return Err(format!(
                "short packet: got {} bytes, need at least {HEADER_LEN}",
                buf.len()
            ));
        }
        if &buf[0..4] != MAGIC {
            return Err(format!("bad magic: {:?} (expected b\"BJNP\")", &buf[0..4]));
        }
        Ok(Self {
            dev_type: buf[4],
            cmd_code: buf[5],
            seq_no: u16::from_be_bytes([buf[8], buf[9]]),
            session_id: u16::from_be_bytes([buf[10], buf[11]]),
            payload_len: u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]),
        })
    }
}

/// Encode a full packet (header + payload) into a `Vec<u8>`.
pub fn encode_packet(header: &Header, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&header.encode());
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let h = Header::new(DEV_PRINT, CMD_UDP_PRINT_JOB_DET, 0, 0, 392);
        let raw = h.encode();
        assert_eq!(&raw[0..4], b"BJNP");
        assert_eq!(Header::decode(&raw).unwrap(), h);
    }

    #[test]
    fn header_decode_real_job_details() {
        // Captured job-details packet (payload_len == 0x188 == 392).
        let raw = hex(b"424a4e50011000000000000000000188");
        let h = Header::decode(&raw).unwrap();
        assert_eq!(h.dev_type, DEV_PRINT);
        assert_eq!(h.cmd_code, CMD_UDP_PRINT_JOB_DET);
        assert_eq!(h.payload_len, 392);
    }

    /// Tiny hex helper (no external crates).
    fn hex(s: &[u8]) -> Vec<u8> {
        let s = std::str::from_utf8(s).unwrap();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
