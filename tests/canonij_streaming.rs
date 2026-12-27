// SPDX-License-Identifier: GPL-2.0-or-later

//! canonij 过滤器的流式路径回归：二进制输出应与内存版逐字节一致。

use std::io::Write;
use std::process::{Command, Stdio};

use paperline::canon::ij::{self, IJOptions};
use paperline::canon::raster::{self, HeaderSpec, COLORSPACE_W, ORDER_CHUNKED};
use paperline::canon::tocnpwg::{self, Options};

/// BJL 块里的 `SetTime=` 是调用时刻的本地时间，两次调用可能差 1 秒；
/// 比较前统一置零。
fn normalize_settime(mut v: Vec<u8>) -> Vec<u8> {
    if let Some(pos) = v.windows(8).position(|w| w == b"SetTime=") {
        let start = pos + 8;
        if start + 14 <= v.len() {
            for b in &mut v[start..start + 14] {
                *b = b'0';
            }
        }
    }
    v
}

fn one_page_raster() -> Vec<u8> {
    let spec = HeaderSpec {
        media_class: String::new(),
        media_type: String::new(),
        width: 8,
        height: 4,
        bits_per_color: 8,
        bits_per_pixel: 8,
        bytes_per_line: 8,
        color_order: ORDER_CHUNKED,
        color_space: COLORSPACE_W,
        num_colors: 1,
        page_size: (595, 842),
        hw_resolution: (300, 300),
        imaging_bbox: (0, 0, 8, 4),
        rendering_intent: String::new(),
        page_size_name: "A4".into(),
    };
    let mut buf = raster::encode_header(&spec);
    buf.extend(std::iter::repeat_n(0u8, 8 * 4));
    buf
}

#[test]
fn canonij_binary_streaming_matches_buffered() {
    let mut input = one_page_raster();
    input.extend_from_slice(&one_page_raster());

    // canonij 的 parse_options 在 A4 缺省 printable 尺寸时用 4800x6826。
    let opts = Options {
        printable_width: 4800,
        printable_height: 6826,
    };
    let pwg = tocnpwg::build_pwg_pages(&input, &opts).expect("buffered pwg");
    let ij_opts = IJOptions {
        job_id: 1,
        papersize: "iso_a4_210x297mm".into(),
        papertype: "stationery".into(),
        color_mode: "color".into(),
        duplex: false,
    };
    let expected = ij::build(&ij_opts, &pwg);

    let mut child = Command::new(env!("CARGO_BIN_EXE_canonij"))
        .args(["1", "tester", "job", "1", "PageSize=A4"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn canonij");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&input)
        .expect("write stdin");
    let out = child.wait_with_output().expect("wait canonij");
    assert!(
        out.status.success(),
        "canonij 失败: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        normalize_settime(out.stdout),
        normalize_settime(expected),
        "流式输出应与内存版一致"
    );
}
