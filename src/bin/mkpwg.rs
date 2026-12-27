// SPDX-License-Identifier: GPL-2.0-or-later

//! 开发工具：raster -> CNIJ-PWG（自研 `tocnpwg` 等价实现）。
//!
//! 用法： `mkpwg <input.raster> [printable_width printable_height] > out.pwg`

use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let input = std::fs::read(&args[1]).expect("读取输入光栅");
    let pw: u32 = args.get(2).map(|s| s.parse().unwrap()).unwrap_or(0);
    let ph: u32 = args.get(3).map(|s| s.parse().unwrap()).unwrap_or(0);
    let out = paperline::canon::tocnpwg::convert(
        &input,
        &paperline::canon::tocnpwg::Options {
            printable_width: pw,
            printable_height: ph,
        },
    )
    .expect("转换失败");
    std::io::stdout().write_all(&out).unwrap();
}
