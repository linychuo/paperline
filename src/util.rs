// SPDX-License-Identifier: GPL-2.0-or-later

//! CLI / Web 共用的小工具。

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use crate::jobs::JobState;

/// 以 `0600` 创建文件（spool 文档/票/偏好/过滤中间产物等同机敏感内容）。
pub fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::File::create(path)
    }
}

/// 以 `0600` 写入整个文件。
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = create_private(path)?;
    f.write_all(data)?;
    f.flush()
}

/// HTML 转义，避免队列名/用户名里的 `<` 等破坏页面或造成 XSS。
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

pub fn state_label(s: JobState) -> &'static str {
    match s {
        JobState::Pending => "pending",
        JobState::Processing => "processing",
        JobState::Completed => "completed",
        JobState::Canceled => "canceled",
        JobState::Aborted => "aborted",
    }
}

/// Web 页面用的中英状态标签。
pub fn state_label_web(s: JobState) -> &'static str {
    match s {
        JobState::Pending => "排队中 / Pending",
        JobState::Processing => "打印中 / Printing",
        JobState::Completed => "完成 / Completed",
        JobState::Canceled => "已取消 / Canceled",
        JobState::Aborted => "失败 / Failed",
    }
}

/// 把 UNIX 秒格式化为可读 UTC 时间（`YYYY-MM-DD HH:MM:SS`）。
///
/// 手写公历换算，避免引入 `chrono`/`time` 依赖。
pub fn epoch_to_string(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}:{s:02}")
}

/// Howard Hinnant 的 days-from-civil 逆运算：自 1970-01-01 的天数 → (年,月,日)。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 字节数 → 人类可读（`N B` / `x.x KB` / `x.x MB` / `x.xx GB`）。
pub fn human_bytes(n: usize) -> String {
    const K: f64 = 1024.0;
    let f = n as f64;
    if f < K {
        format!("{n} B")
    } else if f < K * K {
        format!("{:.1} KB", f / K)
    } else if f < K * K * K {
        format!("{:.1} MB", f / (K * K))
    } else {
        format!("{:.2} GB", f / (K * K * K))
    }
}

/// 把时长格式化为 `12s` / `3m20s` / `1h05m`。
pub fn duration_label(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

/// 按扩展名猜 MIME（CLI / Web 共用）。
pub fn guess_format(filename: &str) -> String {
    // 没有 `.` 时 rsplit('.') 会把整个文件名当扩展名（例如名为 "pdf" 的
    // 无扩展名文件被误判成 application/pdf），这里必须显式要求有后缀。
    let ext = match filename.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => return "application/octet-stream".to_string(),
    };
    match ext.as_str() {
        "pdf" => "application/pdf",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "txt" | "log" => "text/plain",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// 按内容嗅探 MIME（上传/CLI 未指定 document-format 时只能靠内容）。
pub fn sniff_format(data: &[u8]) -> &'static str {
    if data.starts_with(b"%PDF") {
        return "application/pdf";
    }
    if data.starts_with(b"%!PS") || data.starts_with(b"%!Adobe") {
        return "application/postscript";
    }
    // 打印文本占比高 → text/plain
    let head = &data[..data.len().min(512)];
    if !head.is_empty()
        && head
            .iter()
            .all(|b| *b == b'\n' || *b == b'\r' || *b == b'\t' || *b >= 0x20)
    {
        return "text/plain";
    }
    "application/octet-stream"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_known_values() {
        assert_eq!(epoch_to_string(0), "1970-01-01 00:00:00");
        assert_eq!(epoch_to_string(1_700_000_000), "2023-11-14 22:13:20");
        assert_eq!(epoch_to_string(1_797_162_358).len(), 19);
    }

    #[test]
    fn html_escape_handles_meta() {
        assert_eq!(
            escape_html("<a href=\"x\">&'"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;"
        );
    }

    #[test]
    fn guess_format_by_ext() {
        assert_eq!(guess_format("a.PDF"), "application/pdf");
        assert_eq!(guess_format("b.jpeg"), "image/jpeg");
        assert_eq!(guess_format("c.bin"), "application/octet-stream");
        // 无扩展名不能被当成扩展名匹配
        assert_eq!(guess_format("pdf"), "application/octet-stream");
        assert_eq!(guess_format("noext"), "application/octet-stream");
        assert_eq!(guess_format("a."), "application/octet-stream");
    }

    #[test]
    fn human_byte_sizes() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KB");
        assert_eq!(human_bytes(12_400_000), "11.8 MB");
    }

    #[test]
    fn duration_labels() {
        assert_eq!(duration_label(Duration::from_secs(12)), "12s");
        assert_eq!(duration_label(Duration::from_secs(200)), "3m20s");
        assert_eq!(duration_label(Duration::from_secs(3_900)), "1h05m");
    }

    #[test]
    fn sniff_common_formats() {
        assert_eq!(sniff_format(b"%PDF-1.7\n"), "application/pdf");
        assert_eq!(sniff_format(b"%!PS-Adobe-3.0\n"), "application/postscript");
        assert_eq!(sniff_format(b"hello print me\n"), "text/plain");
        assert_eq!(
            sniff_format(&[0x1b, 0x45, 0x00, 0xff]),
            "application/octet-stream"
        );
    }
}
