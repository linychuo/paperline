// SPDX-License-Identifier: GPL-2.0-or-later

//! 过滤器进程契约（M2）。
//!
//! 每个过滤器是独立进程，契约如下：
//! - `argv = [program, job-id, user, title, copies, options, (file)]`
//!   （`file` 只传给链路里的第一个过滤器）
//! - `stdin` 输入、`stdout` 输出
//! - `stderr` 形如 `STATE:` / `PAGE:` / `ATTR:` / `INFO:` 的状态消息
//! - fd 3 为反向通道（raster 过滤器用）

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// 过滤器 stdout（光栅数据）读取上限。正常一页约 12MB，给到 1GiB。
const MAX_FILTER_OUTPUT: u64 = 1024 * 1024 * 1024;
/// 过滤器 stderr（状态消息）读取上限：1 MiB 足够，且防止恶意过滤器刷爆内存。
const MAX_FILTER_ERR: u64 = 1024 * 1024;

/// 单个过滤器进程的最长运行时间（看门狗）。超时就杀掉它并报错，
/// 避免某个过滤器卡死把作业 worker 永久挂住。
/// 可用环境变量 `PAPERLINE_FILTER_TIMEOUT`（秒）覆盖，便于慢机器/大文档调大。
pub fn filter_timeout() -> Duration {
    if let Ok(s) = std::env::var("PAPERLINE_FILTER_TIMEOUT") {
        if let Ok(secs) = s.trim().parse::<u64>() {
            if secs > 0 {
                return Duration::from_secs(secs);
            }
        }
    }
    Duration::from_secs(300)
}

#[derive(Debug, Default)]
pub struct FilterResult {
    pub data: Vec<u8>,
    pub pages: u32,
    pub messages: Vec<String>,
    /// 流式过滤时输出落在临时文件里（`data` 为空），调用方用完负责删除。
    pub out_file: Option<PathBuf>,
}

/// 临时文件序号，保证并发作业/多阶段文件名唯一。
static FILTER_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_path(base: &Path, tag: &str) -> PathBuf {
    let seq = FILTER_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    base.join(format!("filter-{}-{tag}-{seq}", std::process::id()))
}

/// 运行单个过滤器：**输入、输出都用文件**，stdout 落到 `out_path`，
/// 不在内存里积累（大文档过滤链的关键路径）。
///
/// stdout 有 [`MAX_FILTER_OUTPUT`] 上限（防止写满 spool）；stderr 持续 drain
/// （只保留前 [`MAX_FILTER_ERR`] 供状态解析），避免子进程写满管道后被误判卡死。
pub fn run_file_to_file(
    program: &str,
    argv: &[String],
    input_path: &Path,
    env: &[(String, String)],
    out_path: &Path,
    cancel: Option<&std::sync::Arc<AtomicBool>>,
) -> std::io::Result<FilterResult> {
    let mut cmd = Command::new(program);
    cmd.args(argv)
        .stdin(Stdio::from(File::open(input_path)?))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("filter stdout 未接管（应为 piped）"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("filter stderr 未接管（应为 piped）"))?;
    let timeout = filter_timeout();
    let started = Instant::now();
    let (err, written, status) = thread::scope(
        |scope| -> std::io::Result<(
            Vec<u8>,
            std::io::Result<u64>,
            Option<std::process::ExitStatus>,
        )> {
            let err_reader = scope.spawn(move || {
                let mut keep = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    match stderr.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            if keep.len() < MAX_FILTER_ERR as usize {
                                keep.extend_from_slice(&tmp[..n]);
                            }
                        }
                        Err(_) => break,
                    }
                }
                keep
            });
            let out_reader = scope.spawn(move || -> std::io::Result<u64> {
                let mut f = crate::util::create_private(out_path)?;
                let mut tmp = [0u8; 64 * 1024];
                let mut total = 0u64;
                loop {
                    let n = stdout.read(&mut tmp)?;
                    if n == 0 {
                        break;
                    }
                    total += n as u64;
                    if total > MAX_FILTER_OUTPUT {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Unsupported,
                            format!("filter {program} 输出超过上限 {MAX_FILTER_OUTPUT}"),
                        ));
                    }
                    f.write_all(&tmp[..n])?;
                }
                f.flush()?;
                Ok(total)
            });
            let mut status = None;
            while status.is_none() {
                // 作业取消/看门狗超时：立即杀掉过滤器，不再跑完整条链。
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                match child.try_wait()? {
                    Some(s) => status = Some(s),
                    None => {
                        if started.elapsed() > timeout {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
            let err = err_reader.join().unwrap_or_default();
            let written = out_reader
                .join()
                .unwrap_or_else(|e| Err(std::io::Error::other(format!("join: {e:?}"))));
            Ok((err, written, status))
        },
    )?;
    if let Err(e) = written {
        let _ = std::fs::remove_file(out_path);
        return Err(e);
    }
    let Some(status) = status else {
        let _ = std::fs::remove_file(out_path);
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("filter {program} 卡死，超过 {timeout:?} 被看门狗终止"),
        ));
    };
    let (pages, messages) = parse_status(&err);
    if !status.success() {
        let _ = std::fs::remove_file(out_path);
        return Err(std::io::Error::other(format!(
            "filter {program} exited with {status}: {}",
            String::from_utf8_lossy(&err).trim()
        )));
    }
    Ok(FilterResult {
        data: Vec::new(),
        pages,
        messages,
        out_file: Some(out_path.to_path_buf()),
    })
}

/// 依次运行过滤器链，阶段之间用临时文件传递，最终输出也留在临时文件里。
///
/// 返回的 `out_file` 由调用方在写入后端后删除；中间文件在这里即时清理。
pub fn run_chain_streaming(
    filters: &[FilterSpec],
    job: &JobInfo,
    input: Vec<u8>,
    env: &[(String, String)],
    base_dir: &Path,
    cancel: Option<&std::sync::Arc<AtomicBool>>,
) -> std::io::Result<FilterResult> {
    std::fs::create_dir_all(base_dir)?;
    let first_in = temp_path(base_dir, "in");
    if let Err(e) = crate::util::write_private(&first_in, &input) {
        let _ = std::fs::remove_file(&first_in);
        return Err(e);
    }
    let mut cur = first_in;
    let mut total_pages = 0;
    let mut all_messages = Vec::new();
    for (idx, spec) in filters.iter().enumerate() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = std::fs::remove_file(&cur);
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "job canceled",
            ));
        }
        let out = temp_path(base_dir, "out");
        let mut args = vec![
            job.id.to_string(),
            job.user.clone(),
            job.title.clone(),
            job.copies.to_string(),
            job.options.clone(),
        ];
        if idx == 0 {
            if let Some(f) = &job.file {
                args.push(f.clone());
            }
        }
        let res = match run_file_to_file(&spec.program, &args, &cur, env, &out, cancel) {
            Ok(r) => r,
            Err(e) => {
                let _ = std::fs::remove_file(&cur);
                let _ = std::fs::remove_file(&out);
                return Err(e);
            }
        };
        // cur 一定是本阶段的输入（中间产物），用完即删。
        let _ = std::fs::remove_file(&cur);
        total_pages = total_pages.max(res.pages);
        all_messages.extend(res.messages);
        cur = out;
    }
    Ok(FilterResult {
        data: Vec::new(),
        pages: total_pages,
        messages: all_messages,
        out_file: Some(cur),
    })
}

/// 解析 stderr 里的 `PAGE:` / `STATE:` / `ATTR:` / `INFO:` 行。
fn parse_status(err: &[u8]) -> (u32, Vec<String>) {
    let mut pages = 0;
    let mut messages = Vec::new();
    for line in String::from_utf8_lossy(err).lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("PAGE:") {
            // 栅格格式：`PAGE: <pages> <copies>`。取第一个数作页数，
            // 不能取 `.last()`（那会把 copies 当页数）。
            pages = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(pages);
        } else if line.starts_with("STATE:")
            || line.starts_with("ATTR:")
            || line.starts_with("INFO:")
        {
            messages.push(line.to_string());
        }
    }
    (pages, messages)
}

/// 一个过滤器程序。
#[derive(Debug, Clone)]
pub struct FilterSpec {
    pub program: String,
}

/// 作业信息（传给过滤器的参数）。
#[derive(Debug, Clone)]
pub struct JobInfo {
    pub id: u32,
    pub user: String,
    pub title: String,
    pub copies: u32,
    pub options: String,
    pub file: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_parse_takes_first_number_not_copies() {
        // 栅格格式：`PAGE: <pages> <copies>`
        let (pages, _) = parse_status(b"PAGE: 3 2\n");
        assert_eq!(pages, 3, "不能把 copies 当页数");
        let (pages, _) = parse_status(b"PAGE: 12\n");
        assert_eq!(pages, 12);
    }

    #[test]
    fn filter_timeout_is_configurable() {
        // 默认 300s；环境变量覆盖（测试里只验证解析不 panic）。
        let _ = filter_timeout();
    }

    /// 流式链：阶段之间用临时文件，最终输出也在文件里，字节保持一致。
    #[cfg(unix)]
    #[test]
    fn streaming_chain_passes_bytes_through_files() {
        use std::os::unix::fs::PermissionsExt;
        let mut script = std::env::temp_dir();
        script.push(format!("paperline-cat-filter-{}.sh", std::process::id()));
        std::fs::write(&script, "#!/bin/sh\nexec cat\n").unwrap();
        let mut perm = std::fs::metadata(&script).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&script, perm).unwrap();

        let job = JobInfo {
            id: 7,
            user: "u".into(),
            title: "t".into(),
            copies: 1,
            options: String::new(),
            file: None,
        };
        let specs = vec![
            FilterSpec {
                program: script.display().to_string(),
            },
            FilterSpec {
                program: script.display().to_string(),
            },
        ];
        let input = b"hello-stream".to_vec();
        let res = run_chain_streaming(
            &specs,
            &job,
            input.clone(),
            &[],
            &std::env::temp_dir(),
            None,
        )
        .expect("streaming chain");
        let out = res.out_file.expect("应返回输出文件");
        assert_eq!(std::fs::read(&out).unwrap(), input);
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(&script);
    }
}
