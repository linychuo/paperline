// SPDX-License-Identifier: GPL-2.0-or-later

//! 内置 Web 管理界面（M6）：零模板、手写 HTML + 表单。
//!
//! - `GET  /`        概览页：打印机 + 作业列表 + 上传打印表单
//! - `POST /print`   multipart 上传并提交作业
//! - `POST /cancel`  取消作业（form: job-id）

use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::config::Config;
use crate::jobs::{JobState, JobStore};
use crate::prefs::{Prefs, UserPref};
use crate::util::{duration_label, epoch_to_string, escape_html, human_bytes};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Zh,
    En,
}

impl Lang {
    fn html_lang(self) -> &'static str {
        match self {
            Lang::Zh => "zh-CN",
            Lang::En => "en",
        }
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn server_locale() -> Option<String> {
    std::env::var("LC_ALL")
        .ok()
        .or_else(|| std::env::var("LC_MESSAGES").ok())
        .or_else(|| std::env::var("LANG").ok())
}

/// 语言优先级：cookie（用户手动选择） > Accept-Language > 服务器 locale > 英文。
fn detect_lang_with_locale(headers: &[(String, String)], locale: Option<&str>) -> Lang {
    if let Some(cookie) = header(headers, "cookie") {
        for part in cookie.split(';') {
            if let Some(v) = part.trim().strip_prefix("lang=") {
                match v.trim() {
                    "zh" => return Lang::Zh,
                    "en" => return Lang::En,
                    _ => {}
                }
            }
        }
    }
    if let Some(al) = header(headers, "accept-language") {
        let tag = al
            .split(',')
            .next()
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if tag.starts_with("zh") {
            return Lang::Zh;
        }
        if tag.starts_with("en") {
            return Lang::En;
        }
    }
    match locale {
        Some(l) if l.to_ascii_lowercase().contains("zh") => Lang::Zh,
        _ => Lang::En,
    }
}

fn detect_lang(headers: &[(String, String)]) -> Lang {
    detect_lang_with_locale(headers, server_locale().as_deref())
}

fn pick(lang: Lang, zh: &'static str, en: &'static str) -> &'static str {
    match lang {
        Lang::Zh => zh,
        Lang::En => en,
    }
}

fn state_label(s: JobState, lang: Lang) -> &'static str {
    match s {
        JobState::Pending => pick(lang, "排队中", "Pending"),
        JobState::Processing => pick(lang, "打印中", "Printing"),
        JobState::Completed => pick(lang, "完成", "Completed"),
        JobState::Canceled => pick(lang, "已取消", "Canceled"),
        JobState::Aborted => pick(lang, "失败", "Failed"),
    }
}

fn color_label(options: &str, lang: Lang) -> &'static str {
    let gray = options.contains("ColorModel=Gray") || options.contains("CNGrayscale=True");
    let color = options.contains("ColorModel=RGB") || options.contains("CNGrayscale=False");
    match (gray, color) {
        (true, _) => pick(lang, "黑白", "Mono"),
        (false, true) => pick(lang, "彩色", "Color"),
        _ => "-",
    }
}

fn accepting_label(v: bool, lang: Lang) -> &'static str {
    pick(
        lang,
        if v { "是" } else { "否" },
        if v { "Yes" } else { "No" },
    )
}

fn error_cell(err: Option<&str>, lang: Lang) -> String {
    match err {
        Some(e) if !e.trim().is_empty() => format!(
            "<details class=\"err\"><summary>{}</summary><code>{}</code></details>",
            pick(lang, "查看原因", "Show reason"),
            escape_html(e)
        ),
        _ => "-".to_string(),
    }
}

fn lang_select(lang: Lang) -> String {
    let zh = if lang == Lang::Zh { " selected" } else { "" };
    let en = if lang == Lang::En { " selected" } else { "" };
    format!(
        "<select class=\"lang\" onchange=\"document.cookie='lang='+this.value+'; path=/; max-age=31536000; SameSite=Lax';location.reload()\">\
         <option value=\"zh\"{zh}>中文</option>\
         <option value=\"en\"{en}>English</option>\
         </select>"
    )
}

/// 取 URL 的 `scheme://` 之后部分。
fn url_authority(v: &str) -> &str {
    v.split_once("://").map(|(_, rest)| rest).unwrap_or("")
}

/// 简单 CSRF 防护：POST 状态变更要求 Origin 或 Referer 与请求 Host 同源。
/// 缺失/跨源一律拒绝（现代浏览器表单都会带 Origin）。
fn csrf_ok(headers: &[(String, String)]) -> bool {
    let host = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    if host.is_empty() {
        return false;
    }
    if let Some(o) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("origin"))
        .map(|(_, v)| v.as_str())
    {
        return url_authority(o).split('/').next().unwrap_or("") == host;
    }
    if let Some(r) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
        .map(|(_, v)| v.as_str())
    {
        return url_authority(r).split('/').next().unwrap_or("") == host;
    }
    false
}

/// 处理一个 Web 请求；返回 None 表示「不是 Web 路径」，交给上层分发。
#[allow(clippy::too_many_arguments)]
pub fn handle(
    cfg: &Config,
    jobs: &Mutex<JobStore>,
    prefs: &Arc<Mutex<Prefs>>,
    spool_dir: &Path,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
    auth_user: Option<&str>,
) -> Option<(u16, &'static str, Vec<u8>)> {
    if method == "POST" && (path == "/print" || path == "/cancel") && !csrf_ok(headers) {
        return Some((403, "text/plain", b"forbidden: bad origin\n".to_vec()));
    }
    let lang = detect_lang(headers);
    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            let html = render_index(cfg, jobs, lang, auth_user);
            Some((200, "text/html; charset=utf-8", html.into_bytes()))
        }
        ("POST", "/print") => {
            // 已认证时用真实身份，避免所有 Web 提交都冒充 "web"。
            let web_user = auth_user.unwrap_or("web");
            let boundary = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .and_then(|(_, v)| v.split("boundary=").nth(1))
                .map(|s| {
                    s.trim()
                        .trim_matches('"')
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string()
                });
            let Some(boundary) = boundary else {
                return Some((400, "text/plain", b"missing multipart boundary".to_vec()));
            };
            let mut fields = parse_multipart(body, &boundary);
            let printer = fields
                .iter()
                .find(|f| f.name == "printer")
                .map(|f| String::from_utf8_lossy(&f.data).into_owned())
                .unwrap_or_default();
            let title = fields
                .iter()
                .find(|f| f.name == "title")
                .map(|f| String::from_utf8_lossy(&f.data).into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    fields
                        .iter()
                        .find(|f| f.name == "file")
                        .map(|f| f.filename.clone())
                        .unwrap_or_else(|| "web job".into())
                });
            let copies = fields
                .iter()
                .find(|f| f.name == "copies")
                .map(|f| String::from_utf8_lossy(&f.data).into_owned())
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(1);
            // 取出文件字段并 move 出数据，避免 64MB 上传再 clone 一份。
            let file = fields
                .iter()
                .position(|f| f.name == "file" && !f.data.is_empty())
                .map(|idx| fields.remove(idx));
            let result = match (cfg.printers.iter().find(|p| p.name == printer), file) {
                (Some(p), Some(f)) => {
                    let attrs = crate::server::JobAttrs {
                        media: field_value(&fields, "media"),
                        media_type: field_value(&fields, "media-type"),
                        color_mode: field_value(&fields, "color-mode"),
                        sides: field_value(&fields, "sides"),
                        copies: Some(copies),
                        duplex_supported: p.duplex,
                    };
                    let fmt = crate::util::guess_format(&f.filename);
                    let (copies, options) = match attrs.to_options_for(p) {
                        Ok(v) => v,
                        Err(e) => {
                            let msg = match lang {
                                Lang::Zh => format!("选项不支持：{e}"),
                                Lang::En => format!("Unsupported options: {e}"),
                            };
                            let html = render_index_with_flash(cfg, jobs, &msg, lang, auth_user);
                            return Some((200, "text/html; charset=utf-8", html.into_bytes()));
                        }
                    };
                    let copies_note = if copies > 1 {
                        format!(" (copies={copies})")
                    } else {
                        String::new()
                    };
                    let submit = crate::server::submit_job_direct(
                        cfg,
                        jobs,
                        p,
                        web_user,
                        &format!("{title}{copies_note}"),
                        &fmt,
                        f.data,
                        copies,
                        options,
                    );
                    match submit {
                        Ok(id) => {
                            // Web 上传也要记住用户偏好，与 IPP 路径一致。
                            let pref = UserPref {
                                color_mode: attrs.color_mode.clone(),
                                copies: attrs.copies,
                                sides: attrs.sides.clone(),
                                media: attrs.media.clone(),
                                media_type: attrs.media_type.clone(),
                            };
                            // 锁内 update+clone，锁外落盘（含 fsync）：避免慢盘阻塞
                            // 所有 Get-Printer-Attributes（与 IPP 路径一致）。
                            let snapshot = {
                                let mut ps = prefs.lock().unwrap_or_else(|e| e.into_inner());
                                ps.update(web_user, pref);
                                ps.clone()
                            };
                            if let Err(e) = snapshot.save(spool_dir) {
                                eprintln!("paperline: 保存打印偏好失败: {e}");
                            }
                            match lang {
                                Lang::Zh => format!("已提交作业 #{id}"),
                                Lang::En => format!("Job submitted #{id}"),
                            }
                        }
                        Err((_status, e)) => match lang {
                            Lang::Zh => format!("无法提交：{e}"),
                            Lang::En => format!("Submission failed: {e}"),
                        },
                    }
                }
                (None, _) => pick(lang, "未知打印机", "unknown printer").to_string(),
                (_, None) => pick(lang, "缺少文件", "missing file").to_string(),
            };
            // 结果提示 + 回首页
            let html = render_index_with_flash(cfg, jobs, &result, lang, auth_user);
            Some((200, "text/html; charset=utf-8", html.into_bytes()))
        }
        ("POST", "/cancel") => {
            let id = parse_form(body)
                .iter()
                .find(|(k, _)| k == "job-id")
                .and_then(|(_, v)| v.parse::<u32>().ok());
            let printer = parse_form(body)
                .iter()
                .find(|(k, _)| k == "printer")
                .map(|(_, v)| v.clone());
            let msg = match id {
                Some(id) => {
                    let mut store = jobs.lock().unwrap_or_else(|e| e.into_inner());
                    // 与 IPP 路径一致：表单带了 printer 时校验归属；认证启用时
                    // 再校验作业用户，避免误取消他人的作业。
                    let owner_ok = store
                        .get(id)
                        .map(|j| {
                            let printer_ok =
                                printer.as_ref().map(|p| j.printer == *p).unwrap_or(true);
                            let user_ok = auth_user.map(|u| j.user == u).unwrap_or(true);
                            printer_ok && user_ok
                        })
                        .unwrap_or(true);
                    if !owner_ok {
                        match lang {
                            Lang::Zh => format!("#{id} 无法取消（打印机不匹配）"),
                            Lang::En => format!("#{id} cannot be canceled (printer mismatch)"),
                        }
                    } else if store.cancel(id) {
                        match lang {
                            Lang::Zh => format!("已取消作业 #{id}"),
                            Lang::En => format!("Job canceled #{id}"),
                        }
                    } else {
                        match lang {
                            Lang::Zh => format!("#{id} 无法取消（不存在或已完成）"),
                            Lang::En => {
                                format!("#{id} cannot be canceled (missing or already finished)")
                            }
                        }
                    }
                }
                None => pick(lang, "缺少 job-id", "missing job-id").to_string(),
            };
            let html = render_index_with_flash(cfg, jobs, &msg, lang, auth_user);
            Some((200, "text/html; charset=utf-8", html.into_bytes()))
        }
        ("GET", _) if path.starts_with("/strings/") => {
            // AirPrint 1.8 §9.2.79：printer-strings-uri 必须指向打印机本地的
            // text/strings 目录，用于本地化 keyword 形式的 preset-name。
            let lang = path
                .strip_prefix("/strings/")
                .unwrap_or("en")
                .trim_end_matches('/')
                .trim_end_matches(".strings");
            let zh = lang.starts_with("zh") || lang.starts_with("cn");
            let body = if zh {
                "\"preset-name.document_color\" = \"彩色\";\n\
                 \"preset-name.document_grayscale\" = \"黑白\";\n"
            } else {
                "\"preset-name.document_color\" = \"Color\";\n\
                 \"preset-name.document_grayscale\" = \"Black & White\";\n"
            };
            Some((200, "text/strings; charset=utf-8", body.as_bytes().to_vec()))
        }
        ("GET", _) if path.starts_with("/printers/") => {
            let name = path
                .strip_prefix("/printers/")
                .unwrap_or("")
                .trim_end_matches('/');
            let html = render_printer(cfg, jobs, name, lang, auth_user);
            Some((200, "text/html; charset=utf-8", html.into_bytes()))
        }
        _ => None,
    }
}

/// 打印机详情页（AirPrint 的 adminurl 指向 `/printers/<name>`）。
fn render_printer(
    cfg: &Config,
    jobs: &Mutex<JobStore>,
    name: &str,
    lang: Lang,
    auth_user: Option<&str>,
) -> String {
    let head = format!(
        "<!DOCTYPE html><html lang=\"{}\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>paperline - {}</title><style>{}</style></head><body>\
         <div class=\"topbar\"><h1>{}</h1><span class=\"version\">v{}</span>{}</div>",
        lang.html_lang(),
        escape_html(name),
        INDEX_CSS,
        escape_html(name),
        env!("CARGO_PKG_VERSION"),
        lang_select(lang)
    );
    let p = match cfg.printers.iter().find(|p| p.name == name) {
        Some(p) => p,
        None => {
            return format!(
                "{head}<h1>{}：{}</h1><p><a href=\"/\">← {}</a></p></body></html>",
                pick(lang, "未找到打印机", "Printer not found"),
                escape_html(name),
                pick(lang, "返回首页", "Back")
            );
        }
    };
    let info = p.info.as_deref().unwrap_or("-");
    let location = p.location.as_deref().unwrap_or("-");
    let device = p.device_uri.as_deref().unwrap_or("-");
    let make_model = p.make_model.as_deref().unwrap_or("-");

    let t_info = pick(lang, "说明", "Info");
    let t_location = pick(lang, "位置", "Location");
    let t_device = pick(lang, "设备", "Device");
    let t_model = pick(lang, "型号", "Model");
    let t_state = pick(lang, "状态", "State");
    let t_accepting = pick(lang, "接受作业", "Accepting");
    let t_jobs = pick(lang, "作业", "Jobs");
    let t_name = pick(lang, "名称", "Name");
    let t_format = pick(lang, "格式", "Format");
    let t_color = pick(lang, "颜色", "Color");
    let t_size = pick(lang, "大小", "Size");
    let t_time = pick(lang, "时间", "Time");
    let t_duration = pick(lang, "耗时", "Duration");
    let t_reason = pick(lang, "原因", "Reason");
    let t_action = pick(lang, "操作", "Action");
    let t_cancel = pick(lang, "取消", "Cancel");
    let t_back = pick(lang, "返回首页", "Back");
    let t_no_jobs = pick(lang, "暂无作业", "No jobs");

    // 只取元数据：列表页不需要文档数据，避免把队列里的大文档整份克隆。
    let jobs_guard = jobs.lock().unwrap_or_else(|e| e.into_inner());
    let all: Vec<_> = jobs_guard
        .list_meta(crate::jobs::WhichJobs::All)
        .into_iter()
        .filter(|j| auth_user.map(|u| j.user == u).unwrap_or(true))
        .collect();
    let mut rows = String::new();
    for j in all.iter().rev().filter(|j| j.printer == name) {
        let secs = j
            .submitted
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let cancel = if matches!(
            j.state,
            crate::jobs::JobState::Pending | crate::jobs::JobState::Processing
        ) {
            format!(
                "<form class=\"inline\" method=\"post\" action=\"/cancel\">\
                 <input type=\"hidden\" name=\"job-id\" value=\"{}\">\
                 <input type=\"hidden\" name=\"printer\" value=\"{}\">\
                 <button type=\"submit\">{}</button></form>",
                j.id, j.printer, t_cancel
            )
        } else {
            String::new()
        };
        let err = error_cell(j.last_error.as_deref(), lang);
        let dur = j
            .duration()
            .map(duration_label)
            .unwrap_or_else(|| "-".into());
        let size = if j.data_size == 0 {
            "-".to_string()
        } else {
            human_bytes(j.data_size)
        };
        let color = color_label(&j.options, lang);
        rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            j.id,
            escape_html(&j.name),
            state_label(j.state, lang),
            escape_html(&j.document_format),
            color,
            size,
            time_tag(secs),
            dur,
            err,
            cancel
        ));
    }
    if rows.is_empty() {
        rows = format!("<tr><td colspan=\"10\">{}</td></tr>", t_no_jobs);
    }

    format!(
        "{head}<p><a href=\"/\">← {t_back}</a></p>\
         <table class=\"cards\"><tbody>\
         <tr><th>{t_info}</th><td>{}</td></tr>\
         <tr><th>{t_location}</th><td>{}</td></tr>\
         <tr><th>{t_device}</th><td><code>{}</code></td></tr>\
         <tr><th>{t_model}</th><td>{}</td></tr>\
         <tr><th>{t_state}</th><td>{}</td></tr>\
         <tr><th>{t_accepting}</th><td>{}</td></tr>\
         </tbody></table>\
         <h2>{t_jobs}</h2>\
         <table><thead><tr><th>#</th><th>{t_name}</th><th>{t_state}</th><th>{t_format}</th><th>{t_color}</th><th>{t_size}</th><th>{t_time}</th><th>{t_duration}</th><th>{t_reason}</th><th>{t_action}</th></tr></thead>\
         <tbody>{}</tbody></table>\
         {}</body></html>",
        escape_html(info),
        escape_html(location),
        escape_html(device),
        escape_html(make_model),
        escape_html(&p.state),
        accepting_label(p.accepting, lang),
        rows,
        TS_JS
    )
}

fn render_index(
    cfg: &Config,
    jobs: &Mutex<JobStore>,
    lang: Lang,
    auth_user: Option<&str>,
) -> String {
    render_index_with_flash(cfg, jobs, "", lang, auth_user)
}

/// 页面模板与样式（编译期嵌入，运行时零外部文件依赖）。
const INDEX_HTML_ZH: &str = include_str!("../assets/web/index_zh.html");
const INDEX_HTML_EN: &str = include_str!("../assets/web/index_en.html");
const INDEX_CSS: &str = include_str!("../assets/web/style.css");

/// 把 `<time data-epoch="...">` 渲染成**浏览器本地时区**。
/// 服务器不知道客户端时区，所以输出 Unix 时间戳，前端转换。
const TS_JS: &str = r#"<script>(function(){var e=document.querySelectorAll("time[data-epoch]");for(var i=0;i<e.length;i++){var el=e[i];var d=new Date(parseInt(el.getAttribute("data-epoch"),10)*1000);if(!isNaN(d.getTime()))el.textContent=d.toLocaleString();}})();</script>"#;

/// 带 `data-epoch` 的时间标签：无 JS 时回退显示 UTC 字符串。
fn time_tag(secs: u64) -> String {
    format!(
        "<time data-epoch=\"{secs}\">{}</time>",
        epoch_to_string(secs)
    )
}

fn render_index_with_flash(
    cfg: &Config,
    jobs: &Mutex<JobStore>,
    flash: &str,
    lang: Lang,
    auth_user: Option<&str>,
) -> String {
    // 只取元数据：列表页不需要文档数据，避免把队列里的大文档整份克隆。
    let jobs_guard = jobs.lock().unwrap_or_else(|e| e.into_inner());
    let all: Vec<_> = jobs_guard
        .list_meta(crate::jobs::WhichJobs::All)
        .into_iter()
        .filter(|j| auth_user.map(|u| j.user == u).unwrap_or(true))
        .collect();
    // 只有排队/打印中才算未完成；失败/取消是终态，不应计入 Pending。
    let pending = all
        .iter()
        .filter(|j| {
            matches!(
                j.state,
                crate::jobs::JobState::Pending | crate::jobs::JobState::Processing
            )
        })
        .count();

    // 提示条
    let flash_html = if flash.is_empty() {
        String::new()
    } else {
        format!("<p class=\"flash\">{}</p>", escape_html(flash))
    };

    // 打印机下拉选项
    let mut printers = String::new();
    for p in &cfg.printers {
        printers.push_str(&format!(
            "<option value=\"{}\">{}</option>",
            escape_html(&p.name),
            escape_html(&p.name)
        ));
    }

    // 打印机表格行
    let mut printer_rows = String::new();
    for p in &cfg.printers {
        let q = all
            .iter()
            .filter(|j| {
                j.printer == p.name
                    && matches!(
                        j.state,
                        crate::jobs::JobState::Pending | crate::jobs::JobState::Processing
                    )
            })
            .count();
        printer_rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape_html(&p.name),
            escape_html(p.info.as_deref().unwrap_or("")),
            escape_html(p.device_uri.as_deref().unwrap_or("-")),
            escape_html(&p.state),
            accepting_label(p.accepting, lang),
            q
        ));
    }

    // 作业表格行
    let mut job_rows = String::new();
    if all.is_empty() {
        job_rows.push_str(&format!(
            "<tr><td colspan=\"11\">{}</td></tr>",
            pick(lang, "暂无作业", "No jobs")
        ));
    }
    for j in all.iter().rev() {
        let secs = j
            .submitted
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // 只有未完成（排队/处理中）的作业才提供「取消」；已完成/已取消/已中止无意义
        let cancel = if matches!(j.state, JobState::Pending | JobState::Processing) {
            format!(
                "<form class=\"inline\" method=\"post\" action=\"/cancel\">\
                 <input type=\"hidden\" name=\"job-id\" value=\"{}\">\
                 <input type=\"hidden\" name=\"printer\" value=\"{}\">\
                 <button type=\"submit\">{}</button></form>",
                j.id,
                j.printer,
                pick(lang, "取消", "Cancel")
            )
        } else {
            String::new()
        };
        let err = error_cell(j.last_error.as_deref(), lang);
        let dur = j
            .duration()
            .map(duration_label)
            .unwrap_or_else(|| "-".into());
        let size = if j.data_size == 0 {
            "-".to_string()
        } else {
            human_bytes(j.data_size)
        };
        let color = color_label(&j.options, lang);
        job_rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            j.id,
            escape_html(&j.name),
            escape_html(&j.printer),
            state_label(j.state, lang),
            escape_html(&j.document_format),
            color,
            size,
            time_tag(secs),
            dur,
            err,
            cancel
        ));
    }

    let index_html = match lang {
        Lang::Zh => INDEX_HTML_ZH,
        Lang::En => INDEX_HTML_EN,
    };

    // flash 必须**最后**替换：先替换其它占位符时，flash 文本里若含
    // `{{job_rows}}` 之类会被二次替换，注入服务器生成的 HTML。
    index_html
        .replace("{{style}}", INDEX_CSS)
        .replace("{{printers}}", &printers)
        .replace("{{printer_rows}}", &printer_rows)
        .replace("{{job_rows}}", &job_rows)
        .replace("{{total}}", &all.len().to_string())
        .replace("{{pending}}", &pending.to_string())
        .replace("{{ts_js}}", TS_JS)
        .replace("{{version}}", env!("CARGO_PKG_VERSION"))
        .replace("{{lang_select}}", &lang_select(lang))
        .replace("{{flash}}", &flash_html)
}

pub struct Field {
    pub name: String,
    pub filename: String,
    pub data: Vec<u8>,
}

/// 读取文本字段；空串视为「未指定」（返回 None）。
fn field_value(fields: &[Field], name: &str) -> Option<String> {
    fields
        .iter()
        .find(|f| f.name == name)
        .map(|f| String::from_utf8_lossy(&f.data).into_owned())
        .filter(|s| !s.trim().is_empty())
}

/// boundary 基本合法性：非空、≤70、可打印 ASCII 且不含 CR/LF/NUL。
/// 不校验轻则解析错乱，重则被构造的 delim 注入。
fn valid_boundary(b: &str) -> bool {
    !b.is_empty() && b.len() <= 70 && b.bytes().all(|c| c.is_ascii_graphic() || c == b' ')
}

/// 解析 `multipart/form-data`（够用子集：文本字段 + 单个文件）。
///
/// 同时容忍 CRLF 与 LF 换行（不能固定 `+2` 跳过 CRLF，否则 LF-only 的
/// 客户端会多出一个换行字节混进字段值/文件名）。
pub fn parse_multipart(body: &[u8], boundary: &str) -> Vec<Field> {
    if !valid_boundary(boundary) {
        return Vec::new();
    }
    let delim = format!("--{boundary}");
    let db = delim.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while let Some(start) = find(body, db, i) {
        let after = start + db.len();
        // 结束标记 --boundary-- 或下一个分段
        if body.get(after..after + 2) == Some(b"--") {
            break;
        }
        // 跳过分隔符后的 CRLF 或 LF
        let seg_start = if body.get(after..after + 2) == Some(b"\r\n") {
            after + 2
        } else if body.get(after) == Some(&b'\n') {
            after + 1
        } else {
            after
        };
        let Some(end) = find(body, db, seg_start) else {
            break;
        };
        let mut seg = &body[seg_start..end];
        // 分段结尾到下一个分隔符之间的 CRLF/LF 不属于数据
        if seg.ends_with(b"\r\n") {
            seg = &seg[..seg.len() - 2];
        } else if seg.ends_with(b"\n") {
            seg = &seg[..seg.len() - 1];
        }
        let hdr_end = find(seg, b"\r\n\r\n", 0).or_else(|| find(seg, b"\n\n", 0));
        if let Some(hdr_end) = hdr_end {
            let sep_len = if seg[hdr_end..].starts_with(b"\r\n") {
                4
            } else {
                2
            };
            let head = String::from_utf8_lossy(&seg[..hdr_end]).into_owned();
            let data = seg[hdr_end + sep_len..].to_vec();
            let name = header_param(&head, "name").unwrap_or_default();
            let filename = header_param(&head, "filename").unwrap_or_default();
            out.push(Field {
                name,
                filename,
                data,
            });
        }
        i = end;
    }
    out
}

fn header_param(head: &str, key: &str) -> Option<String> {
    // name/filename 只来自 Content-Disposition 行；其它 header 行不能混入。
    for line in head.split(['\r', '\n']) {
        if !line.to_ascii_lowercase().contains("content-disposition") {
            continue;
        }
        for part in line.split(';') {
            let part = part.trim();
            if let Some((k, v)) = part.split_once('=') {
                if k.trim().eq_ignore_ascii_case(key) {
                    return Some(v.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    None
}

/// 解析 `application/x-www-form-urlencoded`。
pub fn parse_form(body: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(body);
    let mut out = Vec::new();
    for pair in text.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.push((urldecode(k), urldecode(v)));
    }
    out
}

fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                // 按**字节**解析，不能切 &str：`%` 后跟多字节 UTF-8 时
                // 切片可能落在非 char boundary 上导致 panic。
                let parsed = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                if let Some(v) = parsed {
                    out.push(v);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 在 `hay[from..]` 中查找 `needle` 首次出现（KMP，O(n+m)）。
/// 大 multipart body 下避免逐位置 O(m) 比较的 O(n·m) 最坏。
fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let n = needle.len();
    if n == 0 || from > hay.len() {
        return None;
    }
    // 部分匹配表（longest proper prefix which is also suffix）
    let mut lps = vec![0usize; n];
    let mut len = 0usize;
    let mut i = 1;
    while i < n {
        if needle[i] == needle[len] {
            len += 1;
            lps[i] = len;
            i += 1;
        } else if len != 0 {
            len = lps[len - 1];
        } else {
            i += 1;
        }
    }
    let mut i = from;
    let mut j = 0usize;
    while i < hay.len() {
        if hay[i] == needle[j] {
            i += 1;
            j += 1;
            if j == n {
                return Some(i - n);
            }
        } else if j != 0 {
            j = lps[j - 1];
        } else {
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_text_and_file() {
        let body = b"--bb\r\nContent-Disposition: form-data; name=\"printer\"\r\n\r\ntest\r\n\
                     --bb\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.pdf\"\r\n\
                     Content-Type: application/pdf\r\n\r\n%PDF-1.4\r\n--bb--\r\n";
        let fields = parse_multipart(body, "bb");
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "printer");
        assert_eq!(fields[0].data, b"test");
        assert_eq!(fields[1].filename, "a.pdf");
        assert_eq!(fields[1].data, b"%PDF-1.4");
    }

    #[test]
    fn form_urlencoded_basic() {
        let f = parse_form(b"job-id=12&x=a+b%26c");
        assert_eq!(f[0].1, "12");
        assert_eq!(f[1].1, "a b&c");
    }

    #[test]
    fn guess_format_by_ext() {
        assert_eq!(crate::util::guess_format("a.PDF"), "application/pdf");
    }

    #[test]
    fn index_renders_printer_name() {
        let cfg = Config {
            printers: vec![crate::config::Printer {
                name: "office".into(),
                info: Some("2F".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let jobs = Mutex::new(JobStore::new());
        let html = render_index(&cfg, &jobs, Lang::Zh, None);
        assert!(html.contains("office"));
        assert!(html.contains("暂无作业"));
        assert!(html.contains("multipart/form-data"));
    }

    #[test]
    fn index_shows_job_error_state_and_local_time() {
        let cfg = Config {
            printers: vec![crate::config::Printer {
                name: "office".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let jobs = Mutex::new(JobStore::new());
        let id = jobs.lock().unwrap_or_else(|e| e.into_inner()).submit(
            "office".into(),
            "mobile".into(),
            "新文档".into(),
            "application/pdf".into(),
            b"x".to_vec(),
            String::new(),
            1,
        );
        jobs.lock().unwrap_or_else(|e| e.into_inner()).set_state(
            id,
            crate::jobs::JobState::Aborted,
            Some("bjnp 发送失败：connection closed".into()),
        );
        let html = render_index(&cfg, &jobs, Lang::Zh, None);
        assert!(html.contains("<th>原因</th>"), "表头应有原因列");
        assert!(html.contains("<th>耗时</th>"), "表头应有耗时列");
        assert!(html.contains("<th>大小</th>"), "表头应有大小列");
        assert!(html.contains("<th>颜色</th>"), "表头应有颜色列");
        assert!(html.contains("1 B"), "应显示文档大小");
        assert!(html.contains("失败"), "状态应为中英");
        assert!(html.contains("bjnp 发送失败"));
        assert!(html.contains("<details"), "原因应默认折叠");
        assert!(html.contains("查看原因"));
        assert!(html.contains("data-epoch="), "时间应带 data-epoch");
        assert!(html.contains("toLocaleString"), "应有本地时区脚本");
    }

    #[test]
    fn index_filters_jobs_by_authenticated_user() {
        let cfg = Config {
            printers: vec![crate::config::Printer {
                name: "office".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let jobs = Mutex::new(JobStore::new());
        let mut store = jobs.lock().unwrap_or_else(|e| e.into_inner());
        store.submit(
            "office".into(),
            "alice".into(),
            "alice-job".into(),
            "application/pdf".into(),
            b"a".to_vec(),
            String::new(),
            1,
        );
        store.submit(
            "office".into(),
            "bob".into(),
            "bob-job".into(),
            "application/pdf".into(),
            b"b".to_vec(),
            String::new(),
            1,
        );
        drop(store);

        let html = render_index(&cfg, &jobs, Lang::Zh, Some("alice"));
        assert!(html.contains("alice-job"));
        assert!(!html.contains("bob-job"), "认证用户不应看到他人的作业名");

        let html = render_index(&cfg, &jobs, Lang::Zh, None);
        assert!(html.contains("alice-job") && html.contains("bob-job"));
    }

    #[test]
    fn color_labels_from_options() {
        assert_eq!(
            color_label(
                "PageSize=A4 ColorModel=Gray CNGrayscale=True Duplex=None",
                Lang::Zh
            ),
            "黑白"
        );
        assert_eq!(
            color_label(
                "PageSize=A4 ColorModel=RGB CNGrayscale=False Duplex=None",
                Lang::Zh
            ),
            "彩色"
        );
        assert_eq!(color_label("PageSize=A4", Lang::Zh), "-");
        assert_eq!(color_label("ColorModel=Gray", Lang::En), "Mono");
        assert_eq!(color_label("ColorModel=RGB", Lang::En), "Color");
    }

    #[test]
    fn multipart_accepts_lf_only_separators() {
        let body = b"--bb\nContent-Disposition: form-data; name=\"printer\"\n\n office \n\
                     --bb\nContent-Disposition: form-data; name=\"file\"; filename=\"a.pdf\"\n\n%PDF-1.4\n--bb--\n";
        let fields = parse_multipart(body, "bb");
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].data, b" office ");
        assert_eq!(fields[1].filename, "a.pdf");
        assert_eq!(fields[1].data, b"%PDF-1.4");
    }

    #[test]
    fn multipart_rejects_invalid_boundary() {
        assert!(parse_multipart(b"--x\r\n", "").is_empty());
        assert!(parse_multipart(b"--x\r\n", "bad\r\nboundary").is_empty());
    }

    #[test]
    fn flash_is_replaced_last_to_prevent_reinjection() {
        let cfg = Config {
            printers: vec![crate::config::Printer {
                name: "office".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let jobs = Mutex::new(JobStore::new());
        let html = render_index_with_flash(&cfg, &jobs, "{{job_rows}}", Lang::Zh, None);
        assert!(
            html.contains("{{job_rows}}"),
            "flash 里的占位符不应被二次替换: {}",
            html
        );
    }

    #[test]
    fn detail_page_escapes_printer_state() {
        let cfg = Config {
            printers: vec![crate::config::Printer {
                name: "office".into(),
                state: "<script>alert(1)</script>".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let jobs = Mutex::new(JobStore::new());
        let html = render_printer(&cfg, &jobs, "office", Lang::Zh, None);
        assert!(!html.contains("<script>alert"), "状态未转义: {html}");
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn csrf_rejects_missing_or_cross_origin() {
        let mk = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<Vec<_>>()
        };
        assert!(!csrf_ok(&mk(&[])), "无 Origin/Referer 应拒绝");
        assert!(
            !csrf_ok(&mk(&[("host", "nas:1631")])),
            "无 Origin/Referer 应拒绝"
        );
        assert!(
            csrf_ok(&mk(&[("host", "nas:1631"), ("origin", "http://nas:1631")])),
            "同源 Origin 应放行"
        );
        assert!(
            !csrf_ok(&mk(&[("host", "nas"), ("origin", "http://evil.example")])),
            "跨源应拒绝"
        );
    }

    #[test]
    fn urldecode_is_byte_safe_on_multibyte() {
        assert_eq!(urldecode("%E4%B8%AD"), "中");
        // `%` 后跟多字节 UTF-8 时不能 panic
        assert_eq!(urldecode("%中"), "%中");
        assert_eq!(urldecode("100%"), "100%");
        assert_eq!(urldecode("%zz"), "%zz");
    }

    #[test]
    fn detect_lang_priority() {
        let zh = vec![("accept-language".into(), "zh-CN,zh;q=0.9".into())];
        assert_eq!(detect_lang_with_locale(&zh, None), Lang::Zh);
        let en = vec![("accept-language".into(), "en-US,en;q=0.9".into())];
        assert_eq!(detect_lang_with_locale(&en, None), Lang::En);
        let cookie = vec![
            ("cookie".into(), "lang=en".into()),
            ("accept-language".into(), "zh-CN".into()),
        ];
        assert_eq!(detect_lang_with_locale(&cookie, None), Lang::En);
        assert_eq!(detect_lang_with_locale(&[], Some("zh_CN.UTF-8")), Lang::Zh);
        assert_eq!(detect_lang_with_locale(&[], Some("C.UTF-8")), Lang::En);
    }

    #[test]
    fn labels_are_language_specific() {
        assert_eq!(state_label(JobState::Completed, Lang::Zh), "完成");
        assert_eq!(state_label(JobState::Completed, Lang::En), "Completed");
        assert_eq!(state_label(JobState::Processing, Lang::Zh), "打印中");
        assert_eq!(state_label(JobState::Processing, Lang::En), "Printing");
        assert_eq!(color_label("ColorModel=RGB", Lang::Zh), "彩色");
        assert_eq!(color_label("ColorModel=Gray", Lang::En), "Mono");
        assert_eq!(accepting_label(true, Lang::Zh), "是");
        assert_eq!(accepting_label(false, Lang::En), "No");
    }
}
