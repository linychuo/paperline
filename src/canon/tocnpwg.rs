// SPDX-License-Identifier: GPL-2.0-or-later

//! `tocnpwg` 等价实现：raster → CNIJ-PWG 分块。
//!
//! 对应官方 `tocnpwg/src/main.c` 的 `CreatePWGPageData` + `raster 写出`
//! + `OutputPWGPageData`。目前实现**单页、非旋转**路径（我们的用例）。

use std::io::{self, Read, Write};

use super::pwg::{packbits_row, PwgHeader, PWG_HEADER_LEN, PWG_SYNC};
use super::raster::{self};

/// 单页光栅数据上限（512MB）。正常 A4 300dpi RGB 约 25MB；超过说明头被
/// 篡改/异常，直接拒绝，避免按恶意头长度预分配。
const MAX_PAGE_RASTER: usize = 512 * 1024 * 1024;

/// 单页 raster 的宽/高上限（防伪造/损坏头触发巨量分配与超长循环）。
const MAX_RASTER_WIDTH: u32 = 100_000;
const MAX_RASTER_HEIGHT: u32 = 100_000;
/// `bitsPerPixel` 上限（v1 规范最大 32）。
const MAX_BITS_PER_PIXEL: u32 = 32;

/// 输出选项（对应官方命令行 `--printable_width/--printable_height`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    pub printable_width: u32,
    pub printable_height: u32,
}

/// 计算目标尺寸（官方 `ComputeDestinationSize`）。
fn compute_destination_size(in_w: u32, in_h: u32, out_w: u32, out_h: u32) -> (u32, u32, u32, u32) {
    let coef_w = out_w as f64 / in_w as f64;
    let coef_h = out_h as f64 / in_h as f64;
    if coef_w < coef_h {
        let dst_h = (in_h as f64 * coef_w + 0.5) as u32;
        let ofs_h = out_h.saturating_sub(dst_h) / 2;
        (out_w, dst_h, 0, ofs_h)
    } else {
        let dst_w = (in_w as f64 * coef_h + 0.5) as u32;
        let ofs_w = out_w.saturating_sub(dst_w) / 2;
        (dst_w, out_h, ofs_w, 0)
    }
}

/// 水平缩放（官方 `h_extend`）。`component` = 每像素字节数。
fn h_extend(in_row: &[u8], src_width: usize, dst_width: usize, component: usize) -> Vec<u8> {
    if src_width < 1 || dst_width == 0 || component == 0 {
        return Vec::new();
    }
    if dst_width == 1 {
        return in_row[..component.min(in_row.len())].to_vec();
    }
    let quotient = (src_width - 1) / (dst_width - 1);
    let rest = (src_width - 1) % (dst_width - 1);
    // 官方 C 里 total_rest 是有符号的（会走负值），这里同样用 isize。
    let mut total_rest: isize = 0;
    let mut prev_pos: isize = -1;
    let mut curr_pos = 0usize;
    let mut out = vec![0u8; dst_width * component];
    let mut cur_pixel = vec![0u8; component];

    for x in 0..dst_width {
        if total_rest * 2 >= (dst_width - 1) as isize {
            total_rest -= (dst_width - 1) as isize;
            curr_pos += 1;
        }
        if curr_pos as isize != prev_pos {
            prev_pos = curr_pos as isize;
            let s = component * curr_pos;
            let e = (s + component).min(in_row.len());
            if s < e {
                let n = e - s;
                cur_pixel[..n].copy_from_slice(&in_row[s..e]);
            }
        }
        out[x * component..(x + 1) * component].copy_from_slice(&cur_pixel);
        total_rest += rest as isize;
        curr_pos += quotient;
    }
    out
}

/// 行写入器：复刻官方 `pwgRasterWritePixels` + `raster 写出` 的
/// 「相同行合并 + Canon PackBits」。
struct RowWriter {
    out: Vec<u8>,
    prev: Vec<u8>,
    count: u32,
    remaining: u32,
    bpp: usize,
}

impl RowWriter {
    fn new(height: u32, bpp: usize) -> Self {
        Self {
            out: Vec::new(),
            prev: Vec::new(),
            count: 0,
            remaining: height,
            bpp,
        }
    }

    fn emit(&mut self, row: &[u8]) {
        let count = self.count;
        self.out.push((count - 1) as u8);
        self.out.extend_from_slice(&packbits_row(row, self.bpp));
    }

    fn write_row(&mut self, row: &[u8]) {
        if self.count > 0 {
            if row != self.prev.as_slice() {
                let prev = self.prev.clone();
                self.emit(&prev);
                self.count = 0;
            } else {
                self.count += 1;
                self.remaining = self.remaining.saturating_sub(1);
                if self.remaining == 0 || self.count == 256 {
                    let prev = self.prev.clone();
                    self.emit(&prev);
                    self.count = 0;
                }
                return;
            }
        }
        if self.count == 0 {
            self.prev = row.to_vec();
            self.count = 1;
            self.remaining = self.remaining.saturating_sub(1);
            if self.remaining == 0 {
                let prev = self.prev.clone();
                self.emit(&prev);
                self.count = 0;
            }
        }
    }

    fn finish(&mut self) {
        if self.count > 0 {
            let prev = self.prev.clone();
            self.emit(&prev);
            self.count = 0;
        }
    }
}

/// 白的字节值：W/RGB → 255，K/CMYK → 0。
fn white_for(color_space: u32) -> u8 {
    match color_space {
        raster::COLORSPACE_K | raster::COLORSPACE_CMYK => 0,
        _ => 255,
    }
}

/// 生成单页 PWG（TotalPageCount=1）。多页请用 [`build_pwg_with_total`]。
pub fn build_pwg(input: &[u8], opts: &Options) -> Option<(Vec<u8>, u64)> {
    build_pwg_with_total(input, opts, 1)
}

/// 生成 PWG 页（sync + 头 + 行数据），并写入整份作业的总页数。
pub fn build_pwg_with_total(
    input: &[u8],
    opts: &Options,
    total_pages: u32,
) -> Option<(Vec<u8>, u64)> {
    let inh = raster::parse_header(input)?;
    let in_w = inh.width;
    let in_h = inh.height;
    // 0 宽/高会触发除零与减法溢出（debug 下 panic）；超大宽/高/位深会触发
    // 巨量分配（伪造头可远程触发），一律拒绝。
    if in_w == 0
        || in_h == 0
        || in_w > MAX_RASTER_WIDTH
        || in_h > MAX_RASTER_HEIGHT
        || inh.bits_per_pixel == 0
        || inh.bits_per_pixel > MAX_BITS_PER_PIXEL
    {
        return None;
    }
    let out_w = if opts.printable_width != 0 {
        opts.printable_width
    } else {
        in_w
    };
    let out_h = if opts.printable_height != 0 {
        opts.printable_height
    } else {
        in_h
    };
    if out_w > MAX_RASTER_WIDTH || out_h > MAX_RASTER_HEIGHT {
        return None;
    }

    let (dst_w, dst_h, ofs_w, ofs_h) = compute_destination_size(in_w, in_h, out_w, out_h);
    let component = (inh.bits_per_pixel.div_ceil(8)).max(1) as usize;
    let bpp = component;
    // 行缓冲 = 整页宽 × 分量（官方 outheader.cupsBytesPerLine = cupsWidth * numColors）。
    // checked_mul + 上限，避免按恶意 width 巨量分配。
    let out_bpl = (out_w as usize).checked_mul(component)?;
    if out_bpl > MAX_PAGE_RASTER {
        return None;
    }
    // 行缓冲 × 行数也可能失控（例如伪造头把宽高都设成 100000）。在分配
    // 行缓冲和 RowWriter 之前拒绝，避免过滤器进程被巨量输出撑爆。
    let max_output = (out_h as usize).checked_mul(out_bpl)?;
    if max_output > MAX_PAGE_RASTER {
        return None;
    }

    let white = white_for(inh.color_space);
    let mut w = RowWriter::new(out_h, bpp);

    // 上边距
    let white_row = vec![white; out_bpl];
    for _ in 0..ofs_h {
        w.write_row(&white_row);
    }

    // 垂直重采样
    let in_bpl = inh.bytes_per_line as usize;
    let quotient = if dst_h > 1 {
        (in_h - 1) / (dst_h - 1)
    } else {
        0
    };
    let rest = if dst_h > 1 {
        (in_h - 1) % (dst_h - 1)
    } else {
        0
    };
    let mut total_rest: isize = 0;
    let mut curr_pos = 0usize;
    let mut prev_pos: isize = -1;
    let mut in_row = vec![white; in_bpl];

    for _y in 0..dst_h {
        if dst_h > 1 && total_rest * 2 >= (dst_h - 1) as isize {
            total_rest -= (dst_h - 1) as isize;
            curr_pos += 1;
        }
        if curr_pos as isize != prev_pos {
            let cnt = (curr_pos as isize - prev_pos).max(1) as usize;
            prev_pos = curr_pos as isize;
            for _ in 0..cnt {
                in_row = raster::row(input, &inh, curr_pos as u32)
                    .map(|r| r.to_vec())
                    .unwrap_or_else(|| vec![white; in_bpl]);
            }
        }
        let mut out_row = vec![white; out_bpl];
        let scaled = h_extend(&in_row, in_w as usize, dst_w as usize, component);
        let start = ofs_w as usize * component;
        let n = scaled.len().min(out_bpl.saturating_sub(start));
        out_row[start..start + n].copy_from_slice(&scaled[..n]);
        w.write_row(&out_row);
        total_rest += rest as isize;
        curr_pos += quotient as usize;
    }

    // 下边距
    let bottom = out_h.saturating_sub(dst_h + ofs_h);
    for _ in 0..bottom {
        w.write_row(&white_row);
    }
    w.finish();

    // PWG 页 = sync + 头 + 行数据
    let mut pwg = Vec::with_capacity(PWG_SYNC.len() + PWG_HEADER_LEN + w.out.len());
    pwg.extend_from_slice(&PWG_SYNC);
    let ph = PwgHeader::from_input_with_total(&inh, out_w, out_h, total_pages);
    pwg.extend_from_slice(&ph.encode());
    pwg.extend_from_slice(&w.out);

    Some((pwg.clone(), pwg.len() as u64))
}

/// 逐页构建**裸 PWG 流**（每页 sync + 头 + 数据），供 Canon IJ SendData 使用。
///
/// 与单页输出保持一致：多页即多页 PWG 的顺序拼接，IJ 的 `datasize`
/// 等于总长度。打印机按 PWG sync 分页。
pub fn build_pwg_pages(input: &[u8], opts: &Options) -> Option<Vec<u8>> {
    let pages = raster::page_slices(input)?;
    let total = pages.len() as u32;
    let mut out = Vec::new();
    for page in pages {
        let (pwg, _) = build_pwg_with_total(page, opts, total)?;
        out.extend_from_slice(&pwg);
    }
    Some(out)
}

/// 逐页从 `input` 读取 raster 并**流式**写出 PWG，返回 PWG 总字节数。
///
/// 与 [`build_pwg_pages`] 不同，这里一次只缓冲一页（约几十 MB），
/// 几十页的大文档不会整体驻留内存。任一侧长度不足 / sync 不对都返回 `None`。
pub fn build_pwg_pages_streaming<R: Read, W: Write>(
    input: &mut R,
    opts: &Options,
    total_pages: u32,
    out: &mut W,
) -> Option<u64> {
    let mut total = 0u64;
    loop {
        let mut sync = [0u8; 4];
        match input.read_exact(&mut sync) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break, // 正常结束
            Err(_) => return None,
        }
        if sync != raster::SYNC_RA3 {
            return None;
        }
        let mut hdr = vec![0u8; raster::PAGE_HEADER_LEN];
        input.read_exact(&mut hdr).ok()?;
        let mut header = Vec::with_capacity(raster::FILE_HEADER_LEN);
        header.extend_from_slice(&sync);
        header.extend_from_slice(&hdr);
        let h = raster::parse_header(&header)?;
        if h.width == 0 || h.height == 0 || h.bytes_per_line == 0 {
            return None;
        }
        let data_len = (h.height as usize).checked_mul(h.bytes_per_line as usize)?;
        if data_len > MAX_PAGE_RASTER {
            return None;
        }
        let mut page = header;
        page.resize(raster::FILE_HEADER_LEN + data_len, 0);
        input
            .read_exact(&mut page[raster::FILE_HEADER_LEN..])
            .ok()?;
        let (pwg, _) = build_pwg_with_total(&page, opts, total_pages)?;
        out.write_all(&pwg).ok()?;
        total += pwg.len() as u64;
    }
    if total == 0 {
        return None;
    }
    Some(total)
}

/// 只扫描页头、跳过页数据，统计 raster 的页数（用于先知道
/// `TotalPageCount` 再流式转换）。
pub fn count_pages<R: Read>(input: &mut R) -> Option<u32> {
    let mut count = 0u32;
    loop {
        let mut sync = [0u8; 4];
        match input.read_exact(&mut sync) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(_) => return None,
        }
        if sync != raster::SYNC_RA3 {
            return None;
        }
        let mut hdr = vec![0u8; raster::PAGE_HEADER_LEN];
        input.read_exact(&mut hdr).ok()?;
        let mut header = Vec::with_capacity(raster::FILE_HEADER_LEN);
        header.extend_from_slice(&sync);
        header.extend_from_slice(&hdr);
        let h = raster::parse_header(&header)?;
        if h.width == 0 || h.height == 0 || h.bytes_per_line == 0 {
            return None;
        }
        let data_len = (h.height as usize).checked_mul(h.bytes_per_line as usize)?;
        if data_len > MAX_PAGE_RASTER {
            return None;
        }
        io::copy(&mut input.take(data_len as u64), &mut io::sink()).ok()?;
        count += 1;
    }
    if count == 0 {
        None
    } else {
        Some(count)
    }
}

/// 解析整份 raster（可能多页），逐页转换并拼接为 CNDATA + PWG。
///
/// 每页一个 128 字节 CNDATA 头：`page_num` 从 2 起递增，`next_page`
/// 在非末页为 1、末页为 0。
pub fn convert(input: &[u8], opts: &Options) -> Option<Vec<u8>> {
    let pages = raster::page_slices(input)?;
    let total = pages.len();
    let mut out = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        let (pwg, image_size) = build_pwg_with_total(page, opts, total as u32)?;
        let mut cndata = vec![0u8; 128];
        cndata[0..8].copy_from_slice(&0x1234_0001u64.to_le_bytes());
        cndata[8..16].copy_from_slice(&image_size.to_le_bytes());
        let next_page = if i + 1 < total { 1u16 } else { 0u16 };
        cndata[16..18].copy_from_slice(&next_page.to_le_bytes());
        cndata[18..20].copy_from_slice(&((i + 2) as u16).to_le_bytes());
        out.extend_from_slice(&cndata);
        out.extend_from_slice(&pwg);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canon::raster::{HeaderSpec, COLORSPACE_W, ORDER_CHUNKED};

    fn one_page_raster() -> Vec<u8> {
        let spec = HeaderSpec {
            media_class: "".into(),
            media_type: "".into(),
            width: 4,
            height: 2,
            bits_per_color: 8,
            bits_per_pixel: 8,
            bytes_per_line: 4,
            color_order: ORDER_CHUNKED,
            color_space: COLORSPACE_W,
            num_colors: 1,
            page_size: (595, 842),
            hw_resolution: (300, 300),
            imaging_bbox: (0, 0, 4, 2),
            rendering_intent: "".into(),
            page_size_name: "A4".into(),
        };
        let mut buf = crate::canon::raster::encode_header(&spec);
        buf.extend(std::iter::repeat_n(0u8, 8));
        buf
    }

    #[test]
    fn rejects_absurd_header_dimensions() {
        // 伪造头：超宽 + 超大位深，应在行缓冲分配前被拒绝。
        let spec = HeaderSpec {
            media_class: "".into(),
            media_type: "".into(),
            width: 200_000,
            height: 1,
            bits_per_color: 8,
            bits_per_pixel: 255,
            bytes_per_line: 1,
            color_order: ORDER_CHUNKED,
            color_space: COLORSPACE_W,
            num_colors: 1,
            page_size: (595, 842),
            hw_resolution: (300, 300),
            imaging_bbox: (0, 0, 4, 2),
            rendering_intent: "".into(),
            page_size_name: "A4".into(),
        };
        let mut buf = crate::canon::raster::encode_header(&spec);
        buf.extend(std::iter::repeat_n(0u8, 4));
        assert!(
            build_pwg_with_total(&buf, &Options::default(), 1).is_none(),
            "超宽/超大位深头不得进入分配"
        );
    }

    #[test]
    fn rejects_absurd_output_size() {
        // 小输入 + 巨大的 printable 尺寸：行缓冲 × 行数超过上限时必须拒绝，
        // 不能先分配 10GB 再慢慢转换。
        let opts = Options {
            printable_width: 100_000,
            printable_height: 100_000,
        };
        assert!(build_pwg_with_total(&one_page_raster(), &opts, 1).is_none());
    }

    #[test]
    fn convert_multi_page_increments_page_num() {
        let mut input = one_page_raster();
        input.extend_from_slice(&one_page_raster());

        let out = convert(&input, &Options::default()).expect("转换");
        let magic = 0x1234_0001u64.to_le_bytes();
        assert_eq!(&out[0..8], &magic);
        assert_eq!(
            u16::from_le_bytes([out[16], out[17]]),
            1,
            "非末页 next_page=1"
        );
        assert_eq!(
            u16::from_le_bytes([out[18], out[19]]),
            2,
            "page_num 从 2 起"
        );

        // 第二页 CNDATA 的起点 = 第一页 128 + 第一页 PWG 长度
        let pwg_len = u64::from_le_bytes(out[8..16].try_into().unwrap()) as usize;
        let second = 128 + pwg_len;
        assert_eq!(&out[second..second + 8], &magic);
        assert_eq!(
            u16::from_le_bytes([out[second + 16], out[second + 17]]),
            0,
            "末页 next_page=0"
        );
        assert_eq!(
            u16::from_le_bytes([out[second + 18], out[second + 19]]),
            3,
            "page_num 递增"
        );
        assert_eq!(out.len(), second * 2, "两页结构对称");
    }

    #[test]
    fn multipage_total_page_count_is_written() {
        let (pwg, _) =
            build_pwg_with_total(&one_page_raster(), &Options::default(), 3).expect("转换");
        // PWG 头 @4+452 是 cupsInteger[0] = TotalPageCount。
        let off = 4 + 452;
        assert_eq!(u32::from_be_bytes(pwg[off..off + 4].try_into().unwrap()), 3);
        // 单页接口仍是 1。
        let (single, _) = build_pwg(&one_page_raster(), &Options::default()).expect("转换");
        assert_eq!(
            u32::from_be_bytes(single[off..off + 4].try_into().unwrap()),
            1
        );
    }

    #[test]
    fn streaming_pages_match_buffered_output() {
        let mut input = one_page_raster();
        input.extend_from_slice(&one_page_raster());
        let buffered = build_pwg_pages(&input, &Options::default()).unwrap();
        let mut out = Vec::new();
        let total = build_pwg_pages_streaming(
            &mut std::io::Cursor::new(input.clone()),
            &Options::default(),
            2,
            &mut out,
        )
        .expect("流式转换");
        assert_eq!(total as usize, out.len());
        assert_eq!(out, buffered);
        // 截断输入应拒绝，而不是产出半截数据。
        let mut truncated = input.clone();
        truncated.pop();
        assert!(build_pwg_pages_streaming(
            &mut std::io::Cursor::new(truncated),
            &Options::default(),
            2,
            &mut Vec::new()
        )
        .is_none());
    }

    #[test]
    fn build_pwg_pages_concatenates_pages() {
        let mut input = one_page_raster();
        input.extend_from_slice(&one_page_raster());
        // 多页流的每页 TotalPageCount=2，所以基准页也要写 2 才逐字节可比。
        let single = build_pwg_with_total(&one_page_raster(), &Options::default(), 2)
            .unwrap()
            .0;
        let multi = build_pwg_pages(&input, &Options::default()).unwrap();
        assert_eq!(multi.len(), single.len() * 2);
        assert_eq!(&multi[..single.len()], &single[..]);
        assert_eq!(&multi[single.len()..], &single[..]);
    }
}
