// SPDX-License-Identifier: GPL-2.0-or-later

//! PWG 光栅头构造 + Canon 版 PackBits。
//!
//! 官方 `tocnpwg` 的 `pwgRasterWriteHeader()` / `raster 写出()` 的等价实现。

use crate::canon::raster::Header;

/// PWG 页头长度（不含 4 字节 sync）。
pub const PWG_HEADER_LEN: usize = 1796;
/// PWG 页头 sync（`RaS2`）。
pub const PWG_SYNC: [u8; 4] = [0x52, 0x61, 0x53, 0x32];

/// Canon 版 PackBits（与标准 PackBits 语义相反）。
///
/// - `0`      → 字面量 1 个像素
/// - `1..=127`→ 重复下一像素 `n+1` 次
/// - `128`    → 无操作
/// - `129..=255` → 字面量 `257-n` 个像素
///
/// `bpp` = 每像素字节数（chunked 时 `(bits_per_pixel+7)/8`）。
pub fn packbits_row(pixels: &[u8], bpp: usize) -> Vec<u8> {
    if bpp == 0 || pixels.is_empty() {
        return Vec::new();
    }
    // 非 bpp 整数倍的输入无法被解码器按像素还原；直接返回空而不是
    // 越界切片 panic 或产出不可解码的流。
    if !pixels.len().is_multiple_of(bpp) {
        return Vec::new();
    }
    let pend = pixels.len();
    let plast = pend.saturating_sub(bpp);
    let mut out = Vec::with_capacity(pend * 2);
    let mut ptr = 0usize;

    while ptr < pend {
        let start = ptr;
        ptr += bpp;
        if ptr >= pend {
            // 末尾单个像素
            out.push(0);
            out.extend_from_slice(&pixels[start..start + bpp]);
            continue;
        }
        if pixels[start..start + bpp] == pixels[ptr..ptr + bpp] {
            // 重复序列
            let mut count = 2usize;
            while count < 128
                && ptr < plast
                && pixels.get(ptr..ptr + bpp) == pixels.get(ptr + bpp..ptr + 2 * bpp)
            {
                count += 1;
                ptr += bpp;
            }
            out.push((count - 1) as u8);
            out.extend_from_slice(&pixels[ptr..ptr + bpp]);
            ptr += bpp;
        } else {
            // 非重复序列
            let mut count = 1usize;
            while count < 128
                && ptr < plast
                && pixels.get(ptr..ptr + bpp) != pixels.get(ptr + bpp..ptr + 2 * bpp)
            {
                count += 1;
                ptr += bpp;
            }
            if ptr >= plast && count < 128 {
                count += 1;
                ptr += bpp;
            }
            out.push((257 - count) as u8);
            let n = (count * bpp).min(pend - start);
            out.extend_from_slice(&pixels[start..start + n]);
        }
    }
    out
}

/// PackBits 解码（用于自测 roundtrip）。
pub fn packbits_decode(data: &[u8], bpp: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < data.len() {
        let n = data[i] as usize;
        i += 1;
        if n == 0 {
            out.extend_from_slice(data.get(i..i + bpp)?);
            i += bpp;
        } else if (1..=127).contains(&n) {
            let px = data.get(i..i + bpp)?;
            for _ in 0..=n {
                out.extend_from_slice(px);
            }
            i += bpp;
        } else if n == 128 {
            // noop
        } else {
            let cnt = 257 - n;
            out.extend_from_slice(data.get(i..i + cnt * bpp)?);
            i += cnt * bpp;
        }
    }
    Some(out)
}

/// PWG 页头（1796 字节，大端），对应官方 `pwgRasterWriteHeader()`。
#[derive(Debug, Clone)]
pub struct PwgHeader {
    pub media_color: String,
    pub media_type: String,
    pub output_type: String,
    pub rendering_intent: String,
    pub page_size_name: String,
    pub cut_media: u32,
    pub duplex: u32,
    pub hw_resolution: (u32, u32),
    pub imaging_bbox: (u32, u32, u32, u32),
    pub insert_sheet: u32,
    pub jog: u32,
    pub leading_edge: u32,
    pub manual_feed: u32,
    pub media_position: u32,
    pub media_weight: u32,
    pub num_copies: u32,
    pub orientation: u32,
    pub page_size: (u32, u32),
    pub tumble: u32,
    pub width: u32,
    pub height: u32,
    pub bits_per_color: u32,
    pub bits_per_pixel: u32,
    pub bytes_per_line: u32,
    pub color_order: u32,
    pub num_colors: u32,
    /// `cupsColorSpace`（PWG 头 @400）。彩色 = 19(sRGB)，灰度 = 18(sGray)。
    pub color_space: u32,
    pub integer: [u32; 16],
    /// `cupsImagingBBox`（浮点，来自输入头）。
    pub imaging_bbox_f: (f32, f32, f32, f32),
}

impl PwgHeader {
    /// 从输入 PWG 头 + 输出尺寸构造（单页，TotalPageCount=1）。
    pub fn from_input(inh: &Header, out_w: u32, out_h: u32) -> Self {
        Self::from_input_with_total(inh, out_w, out_h, 1)
    }

    /// 同 [`from_input`](Self::from_input)，但指定整份作业的 `TotalPageCount`。
    ///
    /// 多页时每页头里的 TotalPageCount 都应是总页数；固定写 1 会让部分
    /// 打印机把多页作业误判成单页。
    pub fn from_input_with_total(inh: &Header, out_w: u32, out_h: u32, total_pages: u32) -> Self {
        let num_colors = inh.num_colors.max(1);
        let mut integer = [0u32; 16];
        integer[0] = total_pages.max(1); // TotalPageCount
        integer[1] = inh.integer[1];
        integer[2] = inh.integer[2];
        let res = inh.hw_resolution;
        integer[3] = (inh.imaging_bbox_f.0 * res.0 as f32) as u32;
        integer[4] = (inh.imaging_bbox_f.1 * res.1 as f32) as u32;
        integer[5] = (inh.imaging_bbox_f.2 * res.0 as f32) as u32;
        integer[6] = (inh.imaging_bbox_f.3 * res.1 as f32) as u32;
        integer[7] = 0x00ff_ffff;
        Self {
            media_color: inh.media_color.clone(),
            media_type: inh.media_type.clone(),
            output_type: inh.output_type.clone(),
            rendering_intent: inh.rendering_intent.clone(),
            page_size_name: inh.page_size_name.clone(),
            cut_media: inh.cut_media,
            duplex: inh.duplex,
            hw_resolution: inh.hw_resolution,
            imaging_bbox: inh.imaging_bbox,
            insert_sheet: inh.insert_sheet,
            jog: inh.jog,
            leading_edge: inh.leading_edge,
            manual_feed: inh.manual_feed,
            media_position: inh.media_position,
            media_weight: inh.media_weight,
            num_copies: inh.num_copies,
            orientation: inh.orientation,
            page_size: inh.page_size,
            tumble: inh.tumble,
            width: out_w,
            height: out_h,
            bits_per_color: inh.bits_per_color,
            bits_per_pixel: inh.bits_per_pixel,
            // PWG BytesPerLine 必须与行编码宽度一致。官方 tocnpwg:
            //   outheader.cupsBytesPerLine = outheader.cupsWidth * outheader.cupsNumColors
            //   h_extend(..., outheader.cupsNumColors)
            // 即 header 与每行都按 `width * numColors` 计。1bpp 灰度 numColors=1
            // → 每行 width 字节（不是 ceil(width/8)）。曾用 ceil(width*bpp/8)
            // 导致 header 与实际行宽 8 倍不符，1bpp 会花屏/截断。
            bytes_per_line: out_w.saturating_mul(num_colors),
            color_order: inh.color_order,
            num_colors,
            // 官方 tocnpwg 硬编码 cupsColorSpace=19（sRGB），不透传输入值；
            // 灰度也写 19，否则与官方输出不再逐字节一致。
            color_space: 19,
            integer,
            imaging_bbox_f: inh.imaging_bbox_f,
        }
    }

    /// 序列化成 1796 字节（大端）。
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; PWG_HEADER_LEN];
        let put_str = |b: &mut [u8], off: usize, len: usize, s: &str| {
            let bytes = s.as_bytes();
            let n = bytes.len().min(len);
            b[off..off + n].copy_from_slice(&bytes[..n]);
        };
        let put_u32 = |b: &mut [u8], off: usize, v: u32| {
            b[off..off + 4].copy_from_slice(&v.to_be_bytes());
        };
        put_str(&mut b, 0, 64, "PwgRaster"); // MediaClass
        put_str(&mut b, 64, 64, &self.media_color);
        put_str(&mut b, 128, 64, &self.media_type);
        put_str(&mut b, 192, 64, &self.output_type);
        put_u32(&mut b, 268, self.cut_media);
        put_u32(&mut b, 272, self.duplex);
        put_u32(&mut b, 276, self.hw_resolution.0);
        put_u32(&mut b, 280, self.hw_resolution.1);
        put_u32(&mut b, 284, self.imaging_bbox.0);
        put_u32(&mut b, 288, self.imaging_bbox.1);
        put_u32(&mut b, 292, self.imaging_bbox.2);
        put_u32(&mut b, 296, self.imaging_bbox.3);
        put_u32(&mut b, 300, self.insert_sheet);
        put_u32(&mut b, 304, self.jog);
        put_u32(&mut b, 308, self.leading_edge);
        put_u32(&mut b, 312, 0);
        put_u32(&mut b, 316, 0);
        put_u32(&mut b, 320, self.manual_feed);
        put_u32(&mut b, 324, self.media_position);
        put_u32(&mut b, 328, self.media_weight);
        put_u32(&mut b, 340, self.num_copies);
        put_u32(&mut b, 344, self.orientation);
        put_u32(&mut b, 352, self.page_size.0);
        put_u32(&mut b, 356, self.page_size.1);
        put_u32(&mut b, 368, self.tumble);
        put_u32(&mut b, 372, self.width);
        put_u32(&mut b, 376, self.height);
        put_u32(&mut b, 384, self.bits_per_color);
        put_u32(&mut b, 388, self.bits_per_pixel);
        put_u32(&mut b, 392, self.bytes_per_line);
        put_u32(&mut b, 396, self.color_order);
        put_u32(&mut b, 400, self.color_space);
        put_u32(&mut b, 420, self.num_colors);
        // 注意：官方 memset 后**不写** cupsBorderlessScalingFactor / cupsPageSize /
        // cupsImagingBBox 这些浮点字段（保持 0），只写 cupsInteger。
        // cupsInteger[16] @452
        for (i, v) in self.integer.iter().enumerate() {
            put_u32(&mut b, 452 + i * 4, *v);
        }
        put_str(&mut b, 1668, 64, &self.rendering_intent);
        put_str(&mut b, 1732, 64, &self.page_size_name);
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packbits_roundtrip() {
        for bpp in [1usize, 3] {
            for row in [
                vec![0u8; 16],
                vec![255u8; 16],
                (0..16).collect::<Vec<u8>>(),
                vec![1, 1, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14],
            ] {
                let px: Vec<u8> = row.iter().flat_map(|&v| vec![v; bpp]).collect();
                let enc = packbits_row(&px, bpp);
                let dec = packbits_decode(&enc, bpp).expect("解码");
                assert_eq!(dec, px, "bpp={bpp}");
            }
        }
    }

    #[test]
    fn packbits_rejects_non_pixel_multiple_input() {
        // 非 bpp 整数倍：不得 panic，也不得产出不可解码的流。
        assert!(packbits_row(&[1, 2, 3, 4, 5], 3).is_empty());
        assert!(packbits_row(&[], 1).is_empty());
        assert!(packbits_row(&[1, 2, 3], 0).is_empty());
    }

    #[test]
    fn header_length_and_sync() {
        let inh = Header {
            width: 706,
            height: 1000,
            bits_per_color: 1,
            bits_per_pixel: 1,
            bytes_per_line: 89,
            color_order: 0,
            color_space: 3,
            num_colors: 1,
            page_size: (612, 792),
            media_type: "plain".into(),
            ..Default::default()
        };
        let h = PwgHeader::from_input(&inh, 4800, 6826);
        assert_eq!(h.width, 4800);
        // 官方公式 width * numColors：1bpp 灰度 numColors=1 → 4800（与行编码一致）。
        assert_eq!(h.bytes_per_line, 4800);
        assert_eq!(h.color_space, 19, "官方硬编码 sRGB");
        let enc = h.encode();
        assert_eq!(enc.len(), PWG_HEADER_LEN);
        assert_eq!(&enc[0..9], b"PwgRaster"); // MediaClass
    }

    #[test]
    fn header_bytes_per_line_matches_row_encoding() {
        use crate::canon::raster::{
            encode_header, HeaderSpec, COLORSPACE_RGB, COLORSPACE_W, ORDER_CHUNKED,
        };
        use crate::canon::tocnpwg::{build_pwg_with_total, Options};

        // (bits_per_pixel, num_colors, color_space)：1/2/4/8bpp 灰度 + 24bpp 彩色。
        for (bpp, ncol, cspace) in [
            (1u32, 1u32, COLORSPACE_W),
            (2, 1, COLORSPACE_W),
            (4, 1, COLORSPACE_W),
            (8, 1, COLORSPACE_W),
            (24, 3, COLORSPACE_RGB),
        ] {
            let w = 16u32;
            let h = 2u32;
            let spec = HeaderSpec {
                media_class: "".into(),
                media_type: "".into(),
                width: w,
                height: h,
                bits_per_color: if bpp == 24 { 8 } else { bpp },
                bits_per_pixel: bpp,
                bytes_per_line: (w * bpp).div_ceil(8),
                color_order: ORDER_CHUNKED,
                color_space: cspace,
                num_colors: ncol,
                page_size: (595, 842),
                hw_resolution: (300, 300),
                imaging_bbox: (0, 0, w, h),
                rendering_intent: "".into(),
                page_size_name: "A4".into(),
            };
            let mut input = encode_header(&spec);
            input.extend(std::iter::repeat_n(0u8, (spec.bytes_per_line * h) as usize));
            let (pwg, _) = build_pwg_with_total(&input, &Options::default(), 1).expect("转换");
            // PWG 头 @4+392 = cupsBytesPerLine（大端）。
            let bpl = u32::from_be_bytes(pwg[4 + 392..4 + 396].try_into().unwrap());
            // tocnpwg 行编码每行 = out_w * ceil(bpp/8)（component）。
            let row_bytes = (w as usize) * ((bpp as usize).div_ceil(8)).max(1);
            assert_eq!(bpl as usize, row_bytes, "bpp={bpp} header/行编码不一致");
        }
    }
}
