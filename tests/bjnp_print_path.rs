// SPDX-License-Identifier: GPL-2.0-or-later

//! End-to-end test of the print path against a local mock BJNP printer.
//!
//! No real printer is involved. MockPrinter 现在由 crate 的 `mock` feature
//! 提供（下游测试也用它回归 bjnp 后端）。

use paperline::bjnp::client::PrintSession;
use paperline::bjnp::mock::{MockMode, MockPrinter};

#[test]
fn print_session_roundtrip() {
    let mock = MockPrinter::start().expect("start mock");
    let data = b"\x1b[K\x02\x00\x00 hello from rust-bjnp \x1b@".to_vec();

    {
        let mut session =
            PrintSession::start(mock.addr(), "tester", "test job").expect("session should start");
        session.send(&data).expect("send should succeed");
        session.finish().expect("finish should succeed");
    }

    assert_eq!(
        mock.received(),
        data,
        "printer should receive the exact bytes"
    );
}

#[test]
fn partial_ack_retransmits_only_missing_bytes() {
    // 打印机对第一个包只 ack 一半；客户端必须从断点续传，最终数据完整。
    let mock = MockPrinter::start_mode(MockMode::PartialAckOnce).expect("start mock");
    let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    {
        let mut session = PrintSession::start(mock.addr(), "tester", "partial ack")
            .expect("session should start");
        session.send(&data).expect("send should recover");
        session.finish().expect("finish should succeed");
    }
    assert_eq!(mock.received(), data, "部分 ack 后应完整送达");
}

#[test]
fn ack_with_wrong_session_id_is_rejected() {
    let mock = MockPrinter::start_mode(MockMode::WrongSessionOnce).expect("start mock");
    let mut session =
        PrintSession::start(mock.addr(), "tester", "bad session").expect("session should start");
    // 数据要超过一包，send 才会立刻触发 ack 校验。
    let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    let err = session
        .send(&data)
        .expect_err("错误 session 的 ack 不能当成功");
    assert!(err.to_string().contains("session_id"), "{err}");
}

#[test]
fn ack_with_wrong_seq_is_rejected() {
    let mock = MockPrinter::start_mode(MockMode::WrongSeqOnce).expect("start mock");
    let mut session =
        PrintSession::start(mock.addr(), "tester", "bad seq").expect("session should start");
    let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    let err = session.send(&data).expect_err("错误 seq 的 ack 不能当成功");
    assert!(err.to_string().contains("seq_no"), "{err}");
}
