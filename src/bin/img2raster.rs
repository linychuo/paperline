// SPDX-License-Identifier: GPL-2.0-or-later

//! 过滤器：图片（PNG/JPEG）→ raster（RaS3，8bpp RGB）。
//!
//! 自研替代系统过滤器 `imagetoraster`，不依赖外部 SDK。
//! 契约：stdin = 图片，stdout = raster，argv[5] = 选项（`PageSize=A4`）。
//!
//! 用法（过滤器链配置）：
//! `image/png application/vnd.cups-raster 100 /usr/local/bin/img2raster`
//! `image/jpeg application/vnd.cups-raster 100 /usr/local/bin/img2raster`

use std::io::{Read, Write};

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
                // 官方链用 ColorModel=Gray；也兼容 CNGrayscale=True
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
    // 解码前限制尺寸：PNG/JPEG 解压炸弹可以在很小的文件里声明超大尺寸，
    // 不设限时会先把过滤器进程的内存吃光。
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(20_000);
    limits.max_image_height = Some(20_000);
    let reader = match image::ImageReader::new(std::io::Cursor::new(&input)).with_guessed_format() {
        Ok(mut r) => {
            r.limits(limits);
            r
        }
        Err(e) => {
            eprintln!("img2raster: 无法识别图片格式：{e}");
            std::process::exit(1);
        }
    };
    let img = match reader.decode() {
        Ok(i) => i,
        Err(e) => {
            eprintln!("img2raster: 无法解码图片：{e}");
            std::process::exit(1);
        }
    };
    let rgb = img.to_rgb8();

    const RES: f32 = 300.0;
    let (l, b, r, t) = imageable_area(page);
    let area_w = ((r - l) / 72.0 * RES).round() as u32;
    let area_h = ((t - b) / 72.0 * RES).round() as u32;

    // 保持纵横比，缩放进可打印区
    let scale = (area_w as f32 / rgb.width() as f32).min(area_h as f32 / rgb.height() as f32);
    let new_w = ((rgb.width() as f32 * scale).round() as u32).max(1);
    let new_h = ((rgb.height() as f32 * scale).round() as u32).max(1);
    let resized = {
        use image::imageops::FilterType::*;
        let f = match std::env::var("IMG2RASTER_FILTER")
            .unwrap_or_default()
            .as_str()
        {
            "nearest" => Nearest,
            "triangle" => Triangle,
            "catmullrom" => CatmullRom,
            "gaussian" => Gaussian,
            // 官方 imagetoraster 实为类双线性（实测 datasize 最接近）
            _ => Triangle,
        };
        image::imageops::resize(&rgb, new_w, new_h, f)
    };

    // 居中贴到白底画布（灰度时 1 字节/像素，白=255）
    let ox = (area_w - new_w) / 2;
    let oy = (area_h - new_h) / 2;
    let canvas = if gray {
        let mut c = vec![255u8; (area_w * area_h) as usize];
        for y in 0..new_h {
            for x in 0..new_w {
                let p = resized.get_pixel(x, y);
                c[((oy + y) * area_w + ox + x) as usize] =
                    paperline::canon::raster::rgb_to_gray(p[0], p[1], p[2]);
            }
        }
        c
    } else {
        let mut c = vec![255u8; (area_w * area_h * 3) as usize];
        for y in 0..new_h {
            let src = (y * new_w * 3) as usize;
            let dst = (((oy + y) * area_w + ox) * 3) as usize;
            let n = (new_w * 3) as usize;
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
        color_space: if gray { 0 } else { 1 }, // 0=W(灰度) 1=RGB
        num_colors: if gray { 1 } else { 3 },
        page_size: if page == "Letter" {
            (612, 792)
        } else {
            (595, 842)
        },
        hw_resolution: (300, 300),
        imaging_bbox: ivea(page),
        rendering_intent: "".into(),
        page_size_name: page.into(),
    };
    let mut out = paperline::canon::raster::encode_header(&spec);
    out.extend_from_slice(&canvas);
    let mut so = std::io::stdout();
    // 后端提前关闭 / EPIPE / ENOSPC 时必须报错退出：否则半页输出也会被
    // 上层当成功，作业被标记 completed。
    if let Err(e) = so.write_all(&out) {
        eprintln!("img2raster: 写输出失败（后端可能已断开）：{e}");
        std::process::exit(1);
    }
    if let Err(e) = so.flush() {
        eprintln!("img2raster: 刷新输出失败：{e}");
        std::process::exit(1);
    }
}

fn ivea(page: &str) -> (u32, u32, u32, u32) {
    let (l, b, r, t) = imageable_area(page);
    (
        (l / 72.0 * 300.0).round() as u32,
        (b / 72.0 * 300.0).round() as u32,
        (r / 72.0 * 300.0).round() as u32,
        (t / 72.0 * 300.0).round() as u32,
    )
}
