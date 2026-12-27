// SPDX-License-Identifier: GPL-2.0-or-later

//! 过滤器：raster → Canon IJ（自研，替代官方 `rastertocanonij`+`tocnpwg`+`tocanij`）。
//!
//! 契约与 过滤器一致：
//! `argv = [program, job-id, user, title, copies, options, (file)]`
//! stdin = raster，stdout = Canon IJ 数据。
//!
//! 用法（过滤器链配置）：
//! `application/vnd.cups-raster application/vnd.canon-ij 100 /usr/local/bin/canonij`

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// 临时 PWG 文件序号，保证并发/多页唯一。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 临时文件守卫：drop 时删除，覆盖 panic / 提前返回（正常路径也会显式删）。
struct TempGuard(Vec<PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// 大文档中间产物写临时文件。目录优先级：
/// 1. `PAPERLINE_TMP_DIR`：用户显式指定（例如指到磁盘，避免 tmpfs）；
/// 2. `PAPERLINE_SPOOL_DIR`：paperline 服务注入的 spool 目录（默认），
///    崩溃残留可被 `store::cleanup_orphan_docs` 在启动时回收；
/// 3. 系统临时目录（手动直接运行 canonij 时）。
fn temp_path(tag: &str, job_id: u32) -> PathBuf {
    let base = std::env::var_os("PAPERLINE_TMP_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("PAPERLINE_SPOOL_DIR").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    base.join(format!(
        "canonij-{}-{job_id}-{seq}.{tag}",
        std::process::id()
    ))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let job_id: u32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
    let options = args.get(5).map(|s| s.as_str()).unwrap_or("");

    let o = parse_options(options);
    let tocnpwg_opts = paperline::canon::tocnpwg::Options {
        printable_width: o.printable_width,
        printable_height: o.printable_height,
    };
    let ij = paperline::canon::ij::IJOptions {
        job_id,
        papersize: o.papersize,
        papertype: o.papertype,
        color_mode: o.color_mode,
        duplex: o.duplex,
    };

    let tmp_in = temp_path("raster", job_id);
    let tmp_pwg = temp_path("pwg", job_id);
    // panic / 提前返回时兜底删除；被 SIGKILL 时无效，残留由启动清理回收。
    let _tmp_guard = TempGuard(vec![tmp_in.clone(), tmp_pwg.clone()]);
    let result = (|| -> io::Result<u64> {
        // 1) stdin 先落临时文件（不驻留内存），再数页数，然后逐页流式转换。
        {
            let mut f = std::fs::File::create(&tmp_in)?;
            io::copy(&mut io::stdin(), &mut f)?;
            f.flush()?;
        }
        let total_pages = {
            let mut f = std::fs::File::open(&tmp_in)?;
            match paperline::canon::tocnpwg::count_pages(&mut f) {
                Some(v) => v,
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "输入不是有效的 raster",
                    ))
                }
            }
        };
        let mut pwg_file = std::fs::File::create(&tmp_pwg)?;
        let total = {
            let mut f = std::fs::File::open(&tmp_in)?;
            match paperline::canon::tocnpwg::build_pwg_pages_streaming(
                &mut f,
                &tocnpwg_opts,
                total_pages,
                &mut pwg_file,
            ) {
                Some(v) => v,
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "输入不是有效的 raster，或转换失败",
                    ))
                }
            }
        };
        pwg_file.flush()?;
        drop(pwg_file);

        // 2) 写 IJ 头（含 datasize）→ 流式拷贝 PWG → 写 EndJob。
        let write_err =
            |e: io::Error| io::Error::other(format!("写输出失败（后端可能已断开）：{e}"));
        let mut so = io::stdout();
        so.write_all(&paperline::canon::ij::build_head(&ij, total as usize))
            .map_err(write_err)?;
        let mut pf = std::fs::File::open(&tmp_pwg)?;
        io::copy(&mut pf, &mut so).map_err(write_err)?;
        so.write_all(&paperline::canon::ij::build_tail(job_id))
            .map_err(write_err)?;
        so.flush().map_err(write_err)?;
        Ok(total)
    })();
    let _ = std::fs::remove_file(&tmp_in);
    let _ = std::fs::remove_file(&tmp_pwg);
    // 后端提前关闭 / EPIPE / ENOSPC 时必须报错退出，不能把半截输出当成功。
    if let Err(e) = result {
        eprintln!("canonij: {e}");
        std::process::exit(1);
    }
}

struct Opts {
    papersize: String,
    papertype: String,
    color_mode: String,
    duplex: bool,
    printable_width: u32,
    printable_height: u32,
}

/// 解析 `PageSize=A4 ColorModel=RGB MediaType=plain CNGrayscale=False ...`。
fn parse_options(s: &str) -> Opts {
    let mut page_size = "A4".to_string();
    let mut media_type = "plain".to_string();
    let mut pw = 0u32;
    let mut ph = 0u32;
    let mut duplex = false;

    for part in s.split_whitespace() {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        match k {
            "PageSize" => page_size = v.to_string(),
            "MediaType" => media_type = v.to_string(),
            // 上游映射为 `Duplex=DuplexNoTumble|DuplexTumble|None`。
            "Duplex" => duplex = !v.is_empty() && v != "None",
            "printable_width" => pw = v.parse().unwrap_or(0),
            "printable_height" => ph = v.parse().unwrap_or(0),
            _ => {}
        }
    }

    let papersize = match page_size.as_str() {
        "Letter" => "na_letter_8.5x11in".to_string(),
        _ => "iso_a4_210x297mm".to_string(),
    };
    let papertype = paperline::canon::ij::ppd_media_to_ij(&media_type)
        .unwrap_or("stationery")
        .to_string();
    // 打印区（PPD *%CNSizeToPrintArea；这里内置 A4/Letter）
    if pw == 0 || ph == 0 {
        match page_size.as_str() {
            "Letter" => {
                pw = 4800;
                ph = 6411;
            }
            _ => {
                pw = 4800;
                ph = 6826;
            }
        }
    }
    Opts {
        papersize,
        papertype,
        // 官方 G3800 链的 printcolormode 恒为 color（实测 RGB/Gray 输入都是），
        // 黑白效果由光栅位深决定（8bpp Gray），而非此字段。
        color_mode: "color".into(),
        duplex,
        printable_width: pw,
        printable_height: ph,
    }
}
