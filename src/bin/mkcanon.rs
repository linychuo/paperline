// SPDX-License-Identifier: GPL-2.0-or-later

//! 开发工具：raster -> 完整 Canon IJ（自研链：tocnpwg + IJ XML）。
//!
//! 用法： `mkcanon <input.raster> [printable_w printable_h] [papersize] [papertype] [color]`

use std::io::Write;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let input = std::fs::read(&a[1]).expect("读取输入光栅");
    let pw: u32 = a.get(2).map(|s| s.parse().unwrap()).unwrap_or(0);
    let ph: u32 = a.get(3).map(|s| s.parse().unwrap()).unwrap_or(0);
    let papersize = a.get(4).map(|s| s.as_str()).unwrap_or("iso_a4_210x297mm");
    let papertype = a.get(5).map(|s| s.as_str()).unwrap_or("stationery");
    let color = a.get(6).map(|s| s.as_str()).unwrap_or("color");

    let opts = paperline::canon::tocnpwg::Options {
        printable_width: pw,
        printable_height: ph,
    };
    let (pwg, _) = paperline::canon::tocnpwg::build_pwg(&input, &opts).expect("tocnpwg");
    let ij = paperline::canon::ij::IJOptions {
        job_id: 1,
        papersize: papersize.into(),
        papertype: papertype.into(),
        color_mode: color.into(),
        duplex: false,
    };
    let out = paperline::canon::ij::build(&ij, &pwg);
    std::io::stdout().write_all(&out).unwrap();
}
