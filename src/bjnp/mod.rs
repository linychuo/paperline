// SPDX-License-Identifier: GPL-2.0-or-later

//! bjnp-rs — a from-scratch Rust implementation of Canon's BJNP network
//! printing protocol (UDP/TCP port 8611).
//!
//! ```ignore
//! use bjnp::client::{discover, get_id, get_status};
//!
//! for p in discover(std::time::Duration::from_secs(3)).unwrap() {
//!     println!("{} {:?}", p.addr, p.model);
//! }
//! ```
//!
//! (Marked `ignore`: the local NixOS toolchain needs
//! `RUSTFLAGS="-C linker-features=-lld"` to link doctests.)

pub mod client;
pub mod protocol;

/// 测试用 mock BJNP 打印机（无条件编译；仅测试/示例用途）。
pub mod mock;

pub use client::{discover, get_id, get_status, resolve, Discovered, Error, PrintSession, Result};
pub use protocol::Header;
