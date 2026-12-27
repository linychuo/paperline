// SPDX-License-Identifier: GPL-2.0-or-later

//! raster（RaS3）解析。
//!
//! 文件布局：`sync(4) + 页头(1796) + 行数据`。
//! RaS3 的页头是**小端**（`栅格页头`，1796 字节）。

/// sync 之后页头的字节长度。
pub const PAGE_HEADER_LEN: usize = 1796;
/// 整个文件头（含 4 字节 sync）的长度。
pub const FILE_HEADER_LEN: usize = 4 + PAGE_HEADER_LEN;
/// RaS3 的 sync（小端字节 `33 53 61 52`，即 "3SaR"）。
pub const SYNC_RA3: [u8; 4] = [0x33, 0x53, 0x61, 0x52];

pub const ORDER_CHUNKED: u32 = 0;
pub const ORDER_PLANAR: u32 = 1;

pub const COLORSPACE_W: u32 = 0;
pub const COLORSPACE_RGB: u32 = 1;
pub const COLORSPACE_K: u32 = 3;
pub const COLORSPACE_CMYK: u32 = 6;

/// 解析后的页头（只取我们需要的字段）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Header {
    pub width: u32,
    pub height: u32,
    pub bits_per_color: u32,
    pub bits_per_pixel: u32,
    pub bytes_per_line: u32,
    pub color_order: u32,
    pub color_space: u32,
    pub num_colors: u32,
    pub page_size: (u32, u32),
    pub media_color: String,
    pub media_type: String,
    pub output_type: String,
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
    pub tumble: u32,
    pub integer: [u32; 16],
    pub imaging_bbox_f: (f32, f32, f32, f32),
    pub rendering_intent: String,
    pub page_size_name: String,
}

fn u32le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn f32le(b: &[u8], off: usize) -> f32 {
    f32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn cstr(b: &[u8], off: usize, len: usize) -> String {
    let s = &b[off..off + len];
    let end = s.iter().position(|&c| c == 0).unwrap_or(len);
    String::from_utf8_lossy(&s[..end]).into_owned()
}

/// 解析文件头；非法返回 `None`。
pub fn parse_header(buf: &[u8]) -> Option<Header> {
    if buf.len() < FILE_HEADER_LEN || buf[0..4] != SYNC_RA3 {
        return None;
    }
    let h = &buf[4..FILE_HEADER_LEN];
    let mut integer = [0u32; 16];
    for (i, v) in integer.iter_mut().enumerate() {
        *v = u32le(h, 452 + i * 4);
    }
    Some(Header {
        media_color: cstr(h, 64, 64),
        media_type: cstr(h, 128, 64),
        output_type: cstr(h, 192, 64),
        cut_media: u32le(h, 268),
        duplex: u32le(h, 272),
        hw_resolution: (u32le(h, 276), u32le(h, 280)),
        imaging_bbox: (u32le(h, 284), u32le(h, 288), u32le(h, 292), u32le(h, 296)),
        insert_sheet: u32le(h, 300),
        jog: u32le(h, 304),
        leading_edge: u32le(h, 308),
        page_size: (u32le(h, 352), u32le(h, 356)),
        manual_feed: u32le(h, 320),
        media_position: u32le(h, 324),
        media_weight: u32le(h, 328),
        num_copies: u32le(h, 340),
        orientation: u32le(h, 344),
        tumble: u32le(h, 368),
        width: u32le(h, 372),
        height: u32le(h, 376),
        bits_per_color: u32le(h, 384),
        bits_per_pixel: u32le(h, 388),
        bytes_per_line: u32le(h, 392),
        color_order: u32le(h, 396),
        color_space: u32le(h, 400),
        num_colors: u32le(h, 420),
        integer,
        imaging_bbox_f: (f32le(h, 436), f32le(h, 440), f32le(h, 444), f32le(h, 448)),
        rendering_intent: cstr(h, 1668, 64),
        page_size_name: cstr(h, 1732, 64),
    })
}

/// 把整份 raster 切成每页的字节切片（`sync + 页头 + 行数据`）。
///
/// RaS3 每页都重复一次 sync + 1796 字节页头，页头里的
/// `height × bytes_per_line` 决定该页数据长度。任一侧长度不足 /
/// sync 不对都返回 `None`，避免把截断数据当合法页。
pub fn page_slices(buf: &[u8]) -> Option<Vec<&[u8]>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        if pos + FILE_HEADER_LEN > buf.len() || buf[pos..pos + 4] != SYNC_RA3 {
            return None;
        }
        let h = parse_header(&buf[pos..pos + FILE_HEADER_LEN])?;
        // width=0 会让上层 `out_w / in_w` 除以 0（inf）并产出空页。
        if h.width == 0 || h.height == 0 || h.bytes_per_line == 0 {
            return None;
        }
        let data_len = (h.height as usize).checked_mul(h.bytes_per_line as usize)?;
        let end = pos.checked_add(FILE_HEADER_LEN)?.checked_add(data_len)?;
        if end > buf.len() {
            return None;
        }
        out.push(&buf[pos..end]);
        pos = end;
    }
    if out.is_empty() {
        return None;
    }
    Some(out)
}

/// 取某一行的字节（按 `bytes_per_line`）。
pub fn row<'a>(buf: &'a [u8], header: &Header, y: u32) -> Option<&'a [u8]> {
    let start = FILE_HEADER_LEN + (y as usize) * (header.bytes_per_line as usize);
    let end = start + header.bytes_per_line as usize;
    buf.get(start..end)
}

/// 写出 raster 头（RaS3，小端）所需的字段。
#[derive(Debug, Clone)]
pub struct HeaderSpec {
    pub media_class: String,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub bits_per_color: u32,
    pub bits_per_pixel: u32,
    pub bytes_per_line: u32,
    pub color_order: u32,
    pub color_space: u32,
    pub num_colors: u32,
    pub page_size: (u32, u32),
    pub hw_resolution: (u32, u32),
    pub imaging_bbox: (u32, u32, u32, u32),
    pub rendering_intent: String,
    pub page_size_name: String,
}

/// 官方 `imagetoraster` 的 RGB→Gray 公式（实测反推，整数 floor）：
/// `gray = (31*R + 61*G + 8*B) / 100`。
pub fn rgb_to_gray(r: u8, g: u8, b: u8) -> u8 {
    ((31u32 * r as u32 + 61u32 * g as u32 + 8u32 * b as u32) / 100) as u8
}

/// 编码 1800 字节文件头（sync + 1796 小端页头）。
pub fn encode_header(spec: &HeaderSpec) -> Vec<u8> {
    let mut h = vec![0u8; PAGE_HEADER_LEN];
    let put_str = |h: &mut [u8], off: usize, len: usize, s: &str| {
        let b = s.as_bytes();
        let n = b.len().min(len);
        h[off..off + n].copy_from_slice(&b[..n]);
    };
    let put_u32 = |h: &mut [u8], off: usize, v: u32| {
        h[off..off + 4].copy_from_slice(&v.to_le_bytes());
    };
    put_str(&mut h, 0, 64, &spec.media_class);
    put_str(&mut h, 128, 64, &spec.media_type);
    put_u32(&mut h, 268, 0); // CutMedia
    put_u32(&mut h, 272, 0); // Duplex
    put_u32(&mut h, 276, spec.hw_resolution.0);
    put_u32(&mut h, 280, spec.hw_resolution.1);
    put_u32(&mut h, 284, spec.imaging_bbox.0);
    put_u32(&mut h, 288, spec.imaging_bbox.1);
    put_u32(&mut h, 292, spec.imaging_bbox.2);
    put_u32(&mut h, 296, spec.imaging_bbox.3);
    put_u32(&mut h, 340, 1); // NumCopies
    put_u32(&mut h, 344, 0); // Orientation
    put_u32(&mut h, 352, spec.page_size.0);
    put_u32(&mut h, 356, spec.page_size.1);
    put_u32(&mut h, 372, spec.width);
    put_u32(&mut h, 376, spec.height);
    put_u32(&mut h, 384, spec.bits_per_color);
    put_u32(&mut h, 388, spec.bits_per_pixel);
    put_u32(&mut h, 392, spec.bytes_per_line);
    put_u32(&mut h, 396, spec.color_order);
    put_u32(&mut h, 400, spec.color_space);
    put_u32(&mut h, 420, spec.num_colors);
    put_str(&mut h, 1668, 64, &spec.rendering_intent);
    put_str(&mut h, 1732, 64, &spec.page_size_name);

    let mut out = Vec::with_capacity(FILE_HEADER_LEN);
    out.extend_from_slice(&SYNC_RA3);
    out.extend_from_slice(&h);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_header_roundtrip_1bpp() {
        // 构造与参考实现 imagetoraster 输出一致的光栅头（706×1000、1bpp、K），
        // 再解析回来验证 encode/parse 一致。
        // 注：原测试读取本机金标准文件 /tmp/paperline-test/r9.out，CI 环境没有，
        // 故改为自包含（开发期已与官方真实光栅核对过这些字段）。
        let spec = HeaderSpec {
            media_class: "".into(),
            media_type: "".into(),
            width: 706,
            height: 1000,
            bits_per_color: 1,
            bits_per_pixel: 1,
            bytes_per_line: 89,
            color_order: ORDER_CHUNKED,
            color_space: COLORSPACE_K,
            num_colors: 1,
            page_size: (612, 792),
            hw_resolution: (300, 300),
            imaging_bbox: (0, 0, 706, 1000),
            rendering_intent: "".into(),
            page_size_name: "Letter".into(),
        };
        let mut buf = encode_header(&spec);
        buf.extend(std::iter::repeat_n(0u8, 89 * 1000));

        let h = parse_header(&buf).expect("应解析成功");
        assert_eq!(h.width, 706);
        assert_eq!(h.height, 1000);
        assert_eq!(h.bits_per_pixel, 1);
        assert_eq!(h.bytes_per_line, 89);
        assert_eq!(h.color_space, COLORSPACE_K);
        assert_eq!(h.color_order, ORDER_CHUNKED);
        assert_eq!(h.num_colors, 1);
        assert_eq!(h.page_size, (612, 792));
        assert_eq!(row(&buf, &h, 0).map(|r| r.len()), Some(89));
        assert!(row(&buf, &h, 1000).is_none());
    }

    #[test]
    fn page_slices_single_multi_and_truncated() {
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
        let mut one = encode_header(&spec);
        one.extend(std::iter::repeat_n(0u8, 8)); // 2 行 × 4 字节

        assert_eq!(page_slices(&one).unwrap().len(), 1);
        let mut two = one.clone();
        two.extend_from_slice(&one);
        assert_eq!(page_slices(&two).unwrap().len(), 2);
        assert!(page_slices(&one[..one.len() - 1]).is_none(), "截断应拒绝");
        assert!(page_slices(&[]).is_none());
    }

    #[test]
    fn rgb_to_gray_matches_official() {
        // 官方 imagetoraster ColorModel=Gray 的实测输出
        assert_eq!(rgb_to_gray(255, 0, 0), 79);
        assert_eq!(rgb_to_gray(0, 255, 0), 155);
        assert_eq!(rgb_to_gray(0, 0, 255), 20);
        assert_eq!(rgb_to_gray(255, 255, 255), 255);
        assert_eq!(rgb_to_gray(128, 128, 128), 128);
        assert_eq!(rgb_to_gray(255, 255, 0), 234);
        assert_eq!(rgb_to_gray(0, 255, 255), 175);
        assert_eq!(rgb_to_gray(255, 0, 255), 99);
        assert_eq!(rgb_to_gray(128, 64, 32), 81);
        assert_eq!(rgb_to_gray(16, 32, 64), 29);
    }
}
