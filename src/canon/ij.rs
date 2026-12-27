// SPDX-License-Identifier: GPL-2.0-or-later

//! Canon IJ XML 命令生成（替代闭源 `libcnbpcnclapicom2.so` 的 `CNCL_*`）。
//!
//! 只覆盖我们支持的选项子集（纸型/纸张/颜色/单面），XML 结构与官方逐字节对齐。

const XML_DECL: &str = "<?xml version=\"1.0\" encoding=\"utf-8\" ?>";
const NS_IVEC: &str = "xmlns:ivec=\"http://www.canon.com/ns/cmd/2008/07/common/\"";
const NS_VCN: &str = "xmlns:vcn=\"http://www.canon.com/ns/cmd/2008/07/canon/\"";

/// 生成选项（已由上层从 IPP 属性映射好）。
#[derive(Debug, Clone)]
pub struct IJOptions {
    pub job_id: u32,
    /// 如 `iso_a4_210x297mm` / `na_letter_8.5x11in`
    pub papersize: String,
    /// 如 `stationery` / `custom-media-type-canon-6` / `photographic`
    pub papertype: String,
    /// `color` / `monochrome`
    pub color_mode: String,
    /// 是否双面（对应 XML `<ivec:duplexprint>ON/OFF`）。
    pub duplex: bool,
}

fn cmd(body: &str) -> String {
    format!("{XML_DECL}<cmd {NS_IVEC}>{body}</cmd>")
}

fn cmd_vcn(body: &str) -> String {
    format!("{XML_DECL}<cmd {NS_IVEC} {NS_VCN}>{body}</cmd>")
}

/// Canon IJ XML 的 `ivec:jobID`：8 位零填充十进制（官方示例 `00000001`）。
/// 超过 8 位时 `{:08}` 会输出完整数字（不截断），保持唯一性；截断反而会让
/// 不同作业同名。
fn job_id(id: u32) -> String {
    format!("{id:08}")
}

fn start_job(id: u32) -> String {
    cmd_vcn(&format!(
        "<ivec:contents><ivec:operation>StartJob</ivec:operation><ivec:param_set servicetype=\"print\"><ivec:jobID>{}</ivec:jobID><ivec:bidi>0</ivec:bidi><vcn:forcepmdetection>OFF</vcn:forcepmdetection></ivec:param_set></ivec:contents>",
        job_id(id)
    ))
}

fn end_job(id: u32) -> String {
    cmd(&format!(
        "<ivec:contents><ivec:operation>EndJob</ivec:operation><ivec:param_set servicetype=\"print\"><ivec:jobID>{}</ivec:jobID></ivec:param_set></ivec:contents>",
        job_id(id)
    ))
}

fn vendor_mode_shift(id: u32) -> String {
    cmd_vcn(&format!(
        "<ivec:contents><ivec:operation>VendorCmd</ivec:operation><ivec:param_set servicetype=\"print\"><ivec:jobID>{}</ivec:jobID><vcn:ijoperation>ModeShift</vcn:ijoperation><vcn:ijmode>1</vcn:ijmode></ivec:param_set></ivec:contents>",
        job_id(id)
    ))
}

fn set_configuration(o: &IJOptions) -> String {
    cmd(&format!(
        "<ivec:contents><ivec:operation>SetConfiguration</ivec:operation><ivec:param_set servicetype=\"print\"><ivec:jobID>{}</ivec:jobID><ivec:papersize>{}</ivec:papersize><ivec:papertype>{}</ivec:papertype><ivec:borderlessprint>OFF</ivec:borderlessprint><ivec:printcolormode>{}</ivec:printcolormode><ivec:duplexprint>{}</ivec:duplexprint></ivec:param_set></ivec:contents>",
        job_id(o.job_id),
        o.papersize,
        o.papertype,
        o.color_mode,
        if o.duplex { "ON" } else { "OFF" }
    ))
}

fn set_page_configuration(id: u32) -> String {
    cmd_vcn(&format!(
        "<ivec:contents><ivec:operation>VendorCmd</ivec:operation><ivec:param_set servicetype=\"print\"><ivec:jobID>{}</ivec:jobID><vcn:ijoperation>SetPageConfiguration</vcn:ijoperation><vcn:nextpage>OFF</vcn:nextpage></ivec:param_set></ivec:contents>",
        job_id(id)
    ))
}

fn send_data(id: u32, datasize: usize) -> String {
    cmd(&format!(
        "<ivec:contents><ivec:operation>SendData</ivec:operation><ivec:param_set servicetype=\"print\"><ivec:jobID>{}</ivec:jobID><ivec:format>PWGRaster</ivec:format><ivec:datasize>{datasize}</ivec:datasize></ivec:param_set></ivec:contents>",
        job_id(id)
    ))
}

/// 用 C 库 `localtime_r` 取本地时区时间，避免依赖外部 `date` 命令。
fn local_timestamp_local() -> Option<String> {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        if now < 0 {
            return None;
        }
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return None;
        }
        Some(format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        ))
    }
}

/// 本地时间 `YYYYMMDDHHMMSS`（官方 BJL 块里的 SetTime）。
fn local_timestamp() -> String {
    // 优先用 C 库 localtime：不依赖外部 `date`（PATH 不可控），且一定是本地时区。
    if let Some(s) = local_timestamp_local() {
        return s;
    }
    // 回退：UTC（民用日期换算）
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}{m:02}{d:02}{:02}{:02}{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// 简化版 civil-from-days（Howard Hinnant 算法）。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 官方在 ModeShift 与 EndJob 之间插入的 BJL 块。
fn bjl_block() -> String {
    format!(
        "\x1b[K\x02\x00\x00\x1fBJLSTART\nControlMode=Common\nSetTime={}\nBJLEND\n",
        local_timestamp()
    )
}

/// IJ 流的前半部分（`SendData` 及之前，`datasize` 为 PWG 总长度）。
pub fn build_head(o: &IJOptions, pwg_len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(start_job(o.job_id).as_bytes());
    out.extend_from_slice(vendor_mode_shift(o.job_id).as_bytes());
    out.extend_from_slice(bjl_block().as_bytes());
    out.extend_from_slice(end_job(o.job_id).as_bytes());
    out.extend_from_slice(start_job(o.job_id).as_bytes());
    out.extend_from_slice(set_configuration(o).as_bytes());
    out.extend_from_slice(set_page_configuration(o.job_id).as_bytes());
    out.extend_from_slice(send_data(o.job_id, pwg_len).as_bytes());
    out
}

/// IJ 流的后半部分（最后一个 `EndJob`）。
pub fn build_tail(job_id: u32) -> Vec<u8> {
    end_job(job_id).into_bytes()
}

/// 生成完整 Canon IJ 流：8 个命令块，`SendData` 之后紧跟 PWG 光栅数据。
pub fn build(o: &IJOptions, pwg: &[u8]) -> Vec<u8> {
    let mut out = build_head(o, pwg.len());
    out.extend_from_slice(pwg);
    out.extend_from_slice(&build_tail(o.job_id));
    out
}

/// IPP `media-type` → Canon IJ `papertype`（官方实测映射）。
#[cfg(test)]
pub fn media_type_to_ij(ipp: &str) -> Option<&'static str> {
    Some(match ipp {
        "stationery" => "stationery",
        "photographic-glossy" => "custom-media-type-canon-3",
        "luster" => "custom-media-type-canon-17",
        "semigloss" => "custom-media-type-canon-6",
        "photographic" => "photographic",
        "photographic-matte" => "custom-media-type-canon-15",
        "glossy-paper" => "custom-media-type-canon-14",
        "envelope" => "custom-media-type-canon-18",
        "high-resolution" => "custom-media-type-canon-9",
        "other-photographic" => "custom-media-type-canon-19",
        _ => return None,
    })
}

/// PPD `MediaType` → Canon IJ `papertype`。
pub fn ppd_media_to_ij(ppd: &str) -> Option<&'static str> {
    Some(match ppd {
        "plain" => "stationery",
        "glossygold" => "custom-media-type-canon-3",
        "luster" => "custom-media-type-canon-17",
        "semigloss" => "custom-media-type-canon-6",
        "glossypaper" => "custom-media-type-canon-14",
        "matte" => "custom-media-type-canon-15",
        "photopaper" => "photographic",
        "envelope" => "custom-media-type-canon-18",
        "highres" => "custom-media-type-canon-9",
        "photo" => "custom-media-type-canon-19",
        _ => return None,
    })
}

/// IPP `media` → Canon IJ `papersize`。
#[cfg(test)]
pub fn media_to_papersize(media: &str) -> Option<&'static str> {
    Some(match media {
        "iso_a4_210x297mm" => "iso_a4_210x297mm",
        "na_letter_8.5x11in" => "na_letter_8.5x11in",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_templates_match_official_shape() {
        let o = IJOptions {
            job_id: 1,
            papersize: "iso_a4_210x297mm".into(),
            papertype: "stationery".into(),
            color_mode: "color".into(),
            duplex: false,
        };
        let out = build(&o, b"DATA");
        let s = String::from_utf8(out).unwrap();
        // 8 个命令块
        assert_eq!(s.matches("<cmd ").count(), 8);
        assert!(s.contains("<ivec:jobID>00000001</ivec:jobID>"));
        assert!(s.contains("<ivec:papersize>iso_a4_210x297mm</ivec:papersize>"));
        assert!(s.contains("<ivec:papertype>stationery</ivec:papertype>"));
        assert!(s.contains("<ivec:printcolormode>color</ivec:printcolormode>"));
        assert!(s.contains("<ivec:format>PWGRaster</ivec:format>"));
        assert!(s.contains("<ivec:datasize>4</ivec:datasize>"));
        // 数据夹在 SendData 与最后一个 EndJob 之间
        let sd = s.find("<ivec:operation>SendData</ivec:operation>").unwrap();
        let last_end = s.rfind("<ivec:operation>EndJob</ivec:operation>").unwrap();
        assert!(s[sd..last_end].contains("DATA"));
    }

    #[test]
    fn duplex_flag_reaches_set_configuration() {
        let mk = |duplex: bool| IJOptions {
            job_id: 1,
            papersize: "iso_a4_210x297mm".into(),
            papertype: "stationery".into(),
            color_mode: "color".into(),
            duplex,
        };
        let off = String::from_utf8(build(&mk(false), b"x")).unwrap();
        assert!(off.contains("<ivec:duplexprint>OFF</ivec:duplexprint>"));
        let on = String::from_utf8(build(&mk(true), b"x")).unwrap();
        assert!(on.contains("<ivec:duplexprint>ON</ivec:duplexprint>"));
    }

    #[test]
    fn job_id_zero_pads_to_8_and_extends_beyond() {
        assert_eq!(job_id(1), "00000001");
        assert_eq!(job_id(123_456_789), "123456789");
        assert_eq!(job_id(u32::MAX), "4294967295");
        // 超过 8 位不截断，保持唯一。
        assert_eq!(job_id(123_456_789), "123456789");
        assert_eq!(job_id(u32::MAX), "4294967295");
    }

    #[test]
    fn head_plus_data_plus_tail_equals_build() {
        let o = IJOptions {
            job_id: 9,
            papersize: "iso_a4_210x297mm".into(),
            papertype: "stationery".into(),
            color_mode: "color".into(),
            duplex: false,
        };
        let pwg = b"DATA";
        let mut expected = build_head(&o, pwg.len());
        expected.extend_from_slice(pwg);
        expected.extend_from_slice(&build_tail(o.job_id));
        assert_eq!(expected, build(&o, pwg));
        // datasize 用的是传入长度。
        assert!(String::from_utf8_lossy(&build_head(&o, 4))
            .contains("<ivec:datasize>4</ivec:datasize>"));
    }

    #[test]
    fn local_timestamp_is_14_digits() {
        let s = local_timestamp();
        assert_eq!(s.len(), 14, "{s}");
        assert!(s.chars().all(|c| c.is_ascii_digit()), "{s}");
    }

    #[test]
    fn media_type_mapping() {
        assert_eq!(
            media_type_to_ij("semigloss"),
            Some("custom-media-type-canon-6")
        );
        assert_eq!(
            media_type_to_ij("luster"),
            Some("custom-media-type-canon-17")
        );
        assert_eq!(media_type_to_ij("stationery"), Some("stationery"));
        assert_eq!(ppd_media_to_ij("plain"), Some("stationery"));
        assert_eq!(
            ppd_media_to_ij("glossygold"),
            Some("custom-media-type-canon-3")
        );
    }
}
