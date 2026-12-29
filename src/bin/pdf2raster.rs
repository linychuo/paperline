// SPDX-License-Identifier: GPL-2.0-or-later

//! 过滤器：PDF → raster（RaS3，8bpp RGB）。
//!
//! 自研替代系统过滤器 `pdftoraster`，不依赖外部 SDK。
//! 契约：stdin = PDF，stdout = raster，argv[5] = 选项（`PageSize=A4`）。
//!
//! 用法（过滤器链配置）：
//! `application/pdf application/vnd.cups-raster 100 /usr/local/bin/pdf2raster`
//!
//! 运行前需能让 pdfium 找到 `libpdfium.so`（放在标准库路径或设 `LD_LIBRARY_PATH`）。

use std::io::{Read, Write};

/// 单份 PDF 最多渲染页数。A4 300dpi RGB 每页约 23.4MB，不限页数时
/// 几十页就能把进程内存撑爆（请求体上限 64MB，但渲染放大约 50 倍）。
const MAX_PDF_PAGES: usize = 100;

fn parse_page_size(s: &str) -> &'static str {
    match s {
        "Letter" | "letter" => "Letter",
        _ => "A4",
    }
}

/// （左 下 右 上）points，来自 g3800.ppd 的 *ImageableArea。
fn imageable_area(page: &str) -> (f32, f32, f32, f32) {
    match page {
        "Letter" => (18.14, 14.18, 594.14, 783.50),
        _ => (9.64, 14.38, 585.64, 833.50),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let options = args.get(5).map(|s| s.as_str()).unwrap_or("");
    let mut page = "A4".to_string();
    let mut gray = false;
    for part in options.split_whitespace() {
        if let Some((k, v)) = part.split_once('=') {
            match k {
                "PageSize" => page = v.to_string(),
                "ColorModel" => gray = v.eq_ignore_ascii_case("Gray"),
                "CNGrayscale" => gray = v.eq_ignore_ascii_case("true"),
                _ => {}
            }
        }
    }
    let page = parse_page_size(&page);

    let mut input = Vec::new();
    if std::io::stdin().read_to_end(&mut input).is_err() {
        std::process::exit(1);
    }

    const RES: f32 = 300.0;
    let (l, b, r, t) = imageable_area(page);
    let area_w = ((r - l) / 72.0 * RES).round() as u32;
    let area_h = ((t - b) / 72.0 * RES).round() as u32;

    let pdfium = pdfium_render::prelude::Pdfium::default();
    let doc = match pdfium.load_pdf_from_byte_slice(&input, None) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("pdf2raster: 无法解析 PDF：{e:?}");
            std::process::exit(1);
        }
    };
    let pages = doc.pages();
    let page_count = pages.len();
    if page_count == 0 {
        eprintln!("pdf2raster: PDF 没有页面");
        std::process::exit(1);
    }
    if usize::from(page_count) > MAX_PDF_PAGES {
        eprintln!(
            "pdf2raster: PDF 有 {page_count} 页，超过上限 {MAX_PDF_PAGES} 页（防止内存耗尽）"
        );
        std::process::exit(1);
    }

    // 逐页渲染并**流式**写出多页 raster：RaS3 每页都是
    // sync + 1796 字节页头 + 行数据，下游 canonij 按页转换。
    // 不先把所有页累积进内存：A4 300dpi RGB 每页约 23.4MB，100 页就是 2.3GB。
    let mut so = std::io::stdout();
    for i in 0..page_count {
        let p = match pages.get(i) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("pdf2raster: 无法取第 {}/{} 页：{e:?}", i + 1, page_count);
                std::process::exit(1);
            }
        };
        // 按目标宽度渲染（pdfium 保持纵横比），同时限制最大像素尺寸：
        // 恶意 PDF 可以声明极端长宽比，避免渲染出超大位图。
        let render_config = pdfium_render::prelude::PdfRenderConfig::new()
            .set_target_width(area_w as i32)
            .set_maximum_width(area_w as i32)
            .set_maximum_height(area_h as i32);
        let bmp = match p.render_with_config(&render_config) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("pdf2raster: 第 {} 页渲染失败：{e:?}", i + 1);
                std::process::exit(1);
            }
        };
        let rw = bmp.width() as u32;
        let rh = bmp.height() as u32;
        let raw = bmp.as_image().to_rgb8().into_raw();

        // 保持纵横比，居中贴到白底画布（与 img2raster 一致）
        let scale = (area_w as f32 / rw as f32).min(area_h as f32 / rh as f32);
        let nw = ((rw as f32 * scale).round() as u32).max(1).min(area_w);
        let nh = ((rh as f32 * scale).round() as u32).max(1).min(area_h);
        let resized = if nw != rw || nh != rh {
            image::imageops::resize(
                &image::RgbImage::from_raw(rw, rh, raw.clone()).unwrap(),
                nw,
                nh,
                image::imageops::FilterType::Triangle,
            )
        } else {
            image::RgbImage::from_raw(rw, rh, raw).unwrap()
        };

        // 保持纵横比，居中贴到白底画布（灰度时 1 字节/像素，白=255）
        let ox = (area_w - nw) / 2;
        let oy = (area_h - nh) / 2;
        let canvas = if gray {
            let mut c = vec![255u8; (area_w * area_h) as usize];
            for y in 0..nh {
                for x in 0..nw {
                    let px = resized.get_pixel(x, y);
                    c[((oy + y) * area_w + ox + x) as usize] =
                        paperline::canon::raster::rgb_to_gray(px[0], px[1], px[2]);
                }
            }
            c
        } else {
            let mut c = vec![255u8; (area_w * area_h * 3) as usize];
            for y in 0..nh {
                let src = (y * nw * 3) as usize;
                let dst = (((oy + y) * area_w + ox) * 3) as usize;
                let n = (nw * 3) as usize;
                c[dst..dst + n].copy_from_slice(&resized.as_raw()[src..src + n]);
            }
            c
        };

        let spec = paperline::canon::raster::HeaderSpec {
            media_class: "".into(),
            media_type: "".into(),
            width: area_w,
            height: area_h,
            bits_per_color: 8,
            bits_per_pixel: if gray { 8 } else { 24 },
            bytes_per_line: if gray { area_w } else { area_w * 3 },
            color_order: 0,
            color_space: if gray { 0 } else { 1 },
            num_colors: if gray { 1 } else { 3 },
            page_size: if page == "Letter" {
                (612, 792)
            } else {
                (595, 842)
            },
            hw_resolution: (300, 300),
            imaging_bbox: (
                (l / 72.0 * RES).round() as u32,
                (b / 72.0 * RES).round() as u32,
                (r / 72.0 * RES).round() as u32,
                (t / 72.0 * RES).round() as u32,
            ),
            rendering_intent: "".into(),
            page_size_name: page.into(),
        };
        // 后端提前关闭 / EPIPE / ENOSPC 时必须报错退出，不能把半截输出当成功。
        if let Err(e) = so.write_all(&paperline::canon::raster::encode_header(&spec)) {
            eprintln!("pdf2raster: 写页头失败（后端可能已断开）：{e}");
            std::process::exit(1);
        }
        if let Err(e) = so.write_all(&canvas) {
            eprintln!("pdf2raster: 写页数据失败（后端可能已断开）：{e}");
            std::process::exit(1);
        }
        eprintln!(
            "pdf2raster: 第 {}/{} 页渲染完成（{}x{}）",
            i + 1,
            page_count,
            rw,
            rh
        );
    }

    if let Err(e) = so.flush() {
        eprintln!("pdf2raster: 刷新输出失败：{e}");
        std::process::exit(1);
    }
}
