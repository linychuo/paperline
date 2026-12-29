// SPDX-License-Identifier: GPL-2.0-or-later

//! 作业 spool 持久化（M4）。
//!
//! 布局：
//! - `c<id>`     作业票（key/value 文本）
//! - `d<id>-001` 作业文档数据
//!
//! 启动时扫描 `c*` 重建作业表；处于 `Processing` 的作业视为上次崩溃残留，
//! 恢复为 `Aborted`（栅格格式的做法）。

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use crate::jobs::{Job, JobState};

/// 临时文件序号，避免并发写同一目标时互相覆盖。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 票文件上限（1 MiB）。票是纯文本，正常几十行；超过说明被篡改，跳过。
const MAX_TICKET_LEN: u64 = 1024 * 1024;

/// 孤立/崩溃残留临时文件的最小保留年龄。正在使用的过滤器临时文件可能被
/// 误删（多实例共享 spool 时尤其重要），只清理超过该时间的。
const ORPHAN_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// 原子写：先写同目录临时文件，再 `rename` 覆盖目标。
///
/// 票文件直接 `truncate` 重写时，崩溃会留下半截票，导致整份历史作业
/// 无法恢复；`rename` 在同一文件系统上是原子的。
fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), seq));
    let write_res = (|| -> io::Result<()> {
        let mut f = crate::util::create_private(&tmp)?;
        f.write_all(data)?;
        // 掉电时 rename 后也不能留下空/半截票；sync 后再 rename。
        f.sync_all()?;
        f.flush()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn ticket(&self, id: u32) -> PathBuf {
        self.dir.join(format!("c{id:05}"))
    }

    fn doc(&self, id: u32) -> PathBuf {
        self.dir.join(format!("d{id:05}-001"))
    }

    /// 扫描 spool，重建作业列表。
    pub fn load(&self) -> io::Result<Vec<Job>> {
        fs::create_dir_all(&self.dir)?;
        let mut jobs = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name.starts_with('c') && name.len() > 1) {
                continue;
            }
            let id: u32 = match name[1..].parse() {
                Ok(v) => v,
                Err(_) => continue,
            };
            // 票文件异常大（本地篡改）不读进内存，直接跳过。
            if let Ok(md) = entry.metadata() {
                if md.len() > MAX_TICKET_LEN {
                    eprintln!(
                        "paperline: 跳过过大的票 {} ({} bytes)",
                        entry.path().display(),
                        md.len()
                    );
                    continue;
                }
            }
            // 单个损坏/不可读的票只跳过它自己，不能让整份历史作业消失。
            let text = match fs::read_to_string(entry.path()) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!(
                        "paperline: 跳过无法读取的票 {}: {e}",
                        entry.path().display()
                    );
                    continue;
                }
            };
            if let Some(mut job) = parse_ticket(id, &text) {
                // 崩溃恢复：Processing → Aborted，并补 finished 以便保留期清理。
                if job.state == JobState::Processing {
                    job.state = JobState::Aborted;
                    if job.finished.is_none() {
                        job.finished = Some(SystemTime::now());
                    }
                }
                // 只有待处理作业需要文档数据；终态只载元数据，
                // 避免启动时把全部历史文档读进内存（spool 只增不减时尤甚）。
                if job.state != JobState::Pending {
                    job.data.clear();
                    jobs.push(job);
                    continue;
                }
                let doc = self.doc(id);
                match fs::read(&doc) {
                    Ok(data) => {
                        // 票上记录的长度与实际文档不一致 = 文档被截断/损坏，
                        // 不能把残缺数据当合法作业发给打印机。
                        if job.data_size > 0 && data.len() != job.data_size {
                            eprintln!(
                                "paperline: 票 {name} 的文档长度 {} != data_size {}，恢复为空数据",
                                data.len(),
                                job.data_size
                            );
                        } else {
                            job.data = data;
                        }
                    }
                    Err(e) => {
                        // 文档缺失/不可读时保留作业用于展示，但明确告警，
                        // 避免 worker 把空数据当合法作业 pass-through。
                        if job.data_size > 0 || e.kind() != io::ErrorKind::NotFound {
                            eprintln!("paperline: 票 {name} 的文档读取失败（恢复为空数据）: {e}");
                        }
                    }
                }
                jobs.push(job);
            }
        }
        jobs.sort_by_key(|j| j.id);
        Ok(jobs)
    }

    /// 只读票、不读文档（用于清理，避免把全部文档读进内存）。
    fn load_tickets_only(&self) -> io::Result<Vec<Job>> {
        fs::create_dir_all(&self.dir)?;
        let mut jobs = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name.starts_with('c') && name.len() > 1) {
                continue;
            }
            let id: u32 = match name[1..].parse() {
                Ok(v) => v,
                Err(_) => continue,
            };
            if let Ok(md) = entry.metadata() {
                if md.len() > MAX_TICKET_LEN {
                    continue;
                }
            }
            let text = match fs::read_to_string(entry.path()) {
                Ok(t) => t,
                Err(_) => continue,
            };
            if let Some(mut job) = parse_ticket(id, &text) {
                if job.state == JobState::Processing {
                    job.state = JobState::Aborted;
                }
                job.data.clear();
                jobs.push(job);
            }
        }
        jobs.sort_by_key(|j| j.id);
        Ok(jobs)
    }

    /// 只重写票文件（状态变更用；**不碰文档**）。
    pub fn write_ticket(&self, job: &Job) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let text = ticket_text(job);
        atomic_write(&self.ticket(job.id), text.as_bytes())
    }

    /// 新建作业：写票 + 文档。
    pub fn create(&self, job: &Job) -> io::Result<()> {
        self.create_with_data(job, &job.data)
    }

    /// 同 [`create`](Self::create)，但文档数据由调用方显式传入。
    ///
    /// 供「锁内备料、锁外写盘」使用：大文档写盘不持有作业队列锁。
    pub fn create_with_data(&self, job: &Job, data: &[u8]) -> io::Result<()> {
        self.write_ticket(job)?;
        // 空文档不写：否则终态清空内存 data 后重写票时会顺带把磁盘文档
        // 覆盖成 0 字节（原始文档永久丢失）。
        if !data.is_empty() {
            atomic_write(&self.doc(job.id), data)?;
        }
        Ok(())
    }

    /// 删除作业（取消/清理）。
    pub fn remove(&self, id: u32) -> io::Result<()> {
        let _ = fs::remove_file(self.ticket(id));
        let _ = fs::remove_file(self.doc(id));
        Ok(())
    }

    /// 清理终态作业：`finished` 早于 `now - older_than` 的作业删除票与文档。
    ///
    /// 只删终态（Completed/Aborted/Canceled），且必须有 `finished` 时间，
    /// 避免误删仍在排队/执行中的作业。返回删除的作业数。
    pub fn cleanup_terminal(&self, older_than: std::time::Duration) -> io::Result<usize> {
        let now = SystemTime::now();
        let mut removed = 0usize;
        // 只读票，不把全部文档读进内存（队列长/文档多时避免 OOM）。
        for job in self.load_tickets_only()? {
            if !matches!(
                job.state,
                JobState::Completed | JobState::Aborted | JobState::Canceled
            ) {
                continue;
            }
            let Some(finished) = job.finished else {
                continue;
            };
            let Ok(age) = now.duration_since(finished) else {
                continue;
            };
            if age >= older_than && self.remove(job.id).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// 删除没有对应票文件的孤立文档（`d<id>-001`）与崩溃残留的临时文件：
    /// 过滤链中间产物（`filter-*`）与 canonij 中间产物（`canonij-*`）。
    ///
    /// 票被清理/删除后文档可能残留；过滤器被看门狗 SIGKILL 或进程崩溃时
    /// 临时文件可能残留；启动时回收，避免 spool 只增不减。
    pub fn cleanup_orphan_docs(&self) -> io::Result<usize> {
        self.cleanup_orphan_docs_older_than(ORPHAN_MAX_AGE)
    }

    /// 同 [`cleanup_orphan_docs`]，但可指定临时文件的最小保留年龄。
    fn cleanup_orphan_docs_older_than(&self, older_than: std::time::Duration) -> io::Result<usize> {
        fs::create_dir_all(&self.dir)?;
        let mut ticket_ids: Vec<u32> = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if let Some(rest) = name.strip_prefix('c') {
                if let Ok(id) = rest.parse::<u32>() {
                    ticket_ids.push(id);
                }
            }
        }
        let mut removed = 0usize;
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            // 崩溃残留的过滤链临时文件（filter-*）与 canonij 中间产物
            // （canonij-*）。只清超龄文件：多实例共享 spool 时，正在被另一
            // 实例使用的临时文件 mtime 很新，不能删。
            let stale = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= older_than);
            if stale
                && (name.starts_with("filter-") || name.starts_with("canonij-"))
                && fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
                continue;
            }
            let Some(rest) = name.strip_prefix('d') else {
                continue;
            };
            let Some(id_str) = rest.split('-').next() else {
                continue;
            };
            let Ok(id) = id_str.parse::<u32>() else {
                continue;
            };
            if !ticket_ids.contains(&id) && fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// 票是行式 `Key Value` 文本：自由文本字段必须把控制字符（尤其是 CR/LF）
/// 替换成空格，否则 `job-name` 里的换行可以注入额外的票字段，重启后改变
/// 作业状态/所属打印机，甚至让已完成作业重新排队。
fn sanitize_ticket_value(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// 生成票文件文本（`create` / `write_ticket` 共用）。
fn ticket_text(job: &Job) -> String {
    let mut text = String::new();
    let _ = writeln!(text, "JobId {}", job.id);
    let _ = writeln!(text, "JobState {}", job.state.as_enum());
    let _ = writeln!(text, "JobName {}", sanitize_ticket_value(&job.name));
    let _ = writeln!(
        text,
        "JobOriginatingUserName {}",
        sanitize_ticket_value(&job.user)
    );
    let _ = writeln!(
        text,
        "JobDocumentFormat {}",
        sanitize_ticket_value(&job.document_format)
    );
    let _ = writeln!(
        text,
        "JobCreateTime {}",
        job.submitted
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    );
    if let Some(t) = job.started {
        let _ = writeln!(
            text,
            "JobStartTime {}",
            t.duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        );
    }
    if let Some(t) = job.finished {
        let _ = writeln!(
            text,
            "JobEndTime {}",
            t.duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        );
    }
    let _ = writeln!(text, "JobPrinter {}", sanitize_ticket_value(&job.printer));
    let _ = writeln!(text, "JobOptions {}", sanitize_ticket_value(&job.options));
    let _ = writeln!(text, "JobCopies {}", job.copies);
    let _ = writeln!(text, "JobDataSize {}", job.data_size);
    let _ = writeln!(text, "job_retries {}", job.retries);
    if let Some(err) = &job.last_error {
        let flat = sanitize_ticket_value(err);
        let _ = writeln!(text, "JobLastError {flat}");
    }
    text
}

/// `UNIX_EPOCH + secs`，溢出（超大 u64）返回 `None` 而不是 panic。
fn epoch_plus_secs(secs: u64) -> Option<SystemTime> {
    std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs))
}

fn parse_ticket(id: u32, text: &str) -> Option<Job> {
    let mut job = Job {
        id,
        name: String::new(),
        user: String::new(),
        printer: String::new(),
        state: JobState::Pending,
        document_format: "application/octet-stream".into(),
        submitted: std::time::UNIX_EPOCH,
        started: None,
        finished: None,
        data_size: 0,
        data: Vec::new(),
        options: String::new(),
        copies: 1,
        retries: 0,
        last_error: None,
    };
    let mut state_seen = false;
    let mut state_invalid = false;
    for line in text.lines() {
        // 空行 / 坏行只跳过它自己。旧实现用 `?` 把单行解析失败传播到
        // 整个 parse_ticket，票里插一个空行就会让全部历史作业消失。
        let Some((k, v)) = line.split_once(' ') else {
            continue;
        };
        let v = v.trim();
        match k {
            "JobState" => {
                state_seen = true;
                job.state = match v.parse::<i32>() {
                    Ok(3) => JobState::Pending,
                    Ok(5) => JobState::Processing,
                    Ok(7) => JobState::Canceled,
                    Ok(8) => JobState::Aborted,
                    Ok(9) => JobState::Completed,
                    _ => {
                        // 未知状态不能默认 Pending，否则损坏/被篡改的票可能
                        // 让已完成作业重新排队并再次出纸。
                        state_invalid = true;
                        job.last_error = Some(format!("unknown JobState {v}"));
                        JobState::Aborted
                    }
                }
            }
            "JobName" => job.name = v.to_string(),
            "JobOriginatingUserName" => job.user = v.to_string(),
            "JobDocumentFormat" => job.document_format = v.to_string(),
            "JobPrinter" => job.printer = v.to_string(),
            "JobOptions" => job.options = v.to_string(),
            // 钳制到 IPP 合法范围，避免损坏/篡改的票让 worker 死循环。
            "JobCopies" => job.copies = v.parse().unwrap_or(1).clamp(1, 99),
            "JobDataSize" => job.data_size = v.parse().unwrap_or(0),
            // 旧票用 `JobRetries`；新票写 `job_retries`，读时两者都认。
            "JobRetries" | "job_retries" => job.retries = v.parse().unwrap_or(0),
            "JobLastError" => job.last_error = Some(v.to_string()),
            "JobCreateTime" => {
                if let Ok(secs) = v.parse::<u64>() {
                    // 本地篡改 JobCreateTime=u64::MAX 不能导致启动 panic。
                    job.submitted = epoch_plus_secs(secs).unwrap_or(std::time::UNIX_EPOCH);
                }
            }
            "JobStartTime" => {
                if let Ok(secs) = v.parse::<u64>() {
                    job.started = epoch_plus_secs(secs);
                }
            }
            "JobEndTime" => {
                if let Ok(secs) = v.parse::<u64>() {
                    job.finished = epoch_plus_secs(secs);
                }
            }
            _ => {}
        }
    }
    if !state_seen || state_invalid {
        // 缺状态行 = 票被截断；未知状态 = 无法安全恢复。两者都按 Aborted
        // 处理，绝不重新排队。
        job.state = JobState::Aborted;
        if job.last_error.is_none() {
            job.last_error = Some("missing JobState".into());
        }
        if job.finished.is_none() {
            job.finished = Some(SystemTime::now());
        }
    }
    Some(job)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::JobStore;
    use std::time::{Duration, UNIX_EPOCH};

    fn tmpdir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "paperline-test-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&p);
        p
    }

    fn sample_job(id: u32, state: JobState) -> Job {
        Job {
            id,
            name: "persist-test".into(),
            user: "tester".into(),
            printer: "test".into(),
            state,
            document_format: "application/pdf".into(),
            submitted: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            started: Some(UNIX_EPOCH + Duration::from_secs(1_700_000_010)),
            finished: Some(UNIX_EPOCH + Duration::from_secs(1_700_000_075)),
            data_size: b"%PDF-1.4 hello".len(),
            data: b"%PDF-1.4 hello".to_vec(),
            options: "PageSize=A4".into(),
            copies: 1,
            retries: 0,
            last_error: None,
        }
    }

    #[test]
    fn create_then_load_roundtrip() {
        let dir = tmpdir("roundtrip");
        let store = Store::new(&dir);
        let job = sample_job(1, JobState::Completed);
        store.create(&job).unwrap();

        // 文件布局：c<id> / d<id>-001
        assert!(dir.join("c00001").exists());
        assert!(dir.join("d00001-001").exists());

        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, 1);
        assert_eq!(loaded[0].name, "persist-test");
        assert_eq!(loaded[0].user, "tester");
        assert_eq!(loaded[0].state, JobState::Completed);
        assert_eq!(loaded[0].document_format, "application/pdf");
        // 终态作业启动时只载元数据；磁盘文档仍保留。
        assert!(loaded[0].data.is_empty());
        assert_eq!(fs::read(dir.join("d00001-001")).unwrap(), b"%PDF-1.4 hello");
        assert_eq!(loaded[0].data_size, job.data_size);
        assert_eq!(loaded[0].started, job.started);
        assert_eq!(loaded[0].finished, job.finished);
        assert_eq!(
            loaded[0].duration(),
            Some(std::time::Duration::from_secs(65))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_ticket_without_end_has_no_duration() {
        let dir = tmpdir("oldticket");
        fs::create_dir_all(&dir).unwrap();
        let store = Store::new(&dir);
        // 旧版本票：没有 JobStartTime / JobEndTime
        fs::write(
            dir.join("c00001"),
            "JobState 9\nJobCreateTime 1700000000\nJobName old\n",
        )
        .unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].state, JobState::Completed);
        assert!(loaded[0].finished.is_none());
        assert!(loaded[0].duration().is_none(), "旧数据不应把「距今」当耗时");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ticket_sanitizes_newlines_in_free_text_fields() {
        let dir = tmpdir("sanitize");
        let store = Store::new(&dir);
        let mut job = sample_job(1, JobState::Pending);
        job.name = "hello\nJobState 9\nJobPrinter evil".into();
        job.user = "alice\r\nJobState 9".into();
        job.document_format = "application/pdf\nJobState 9".into();
        store.create(&job).unwrap();
        let text = fs::read_to_string(dir.join("c00001")).unwrap();
        assert!(!text.contains("\nJobState 9\nJobPrinter"), "{text}");
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].state, JobState::Pending, "注入的状态行不应生效");
        assert_eq!(loaded[0].name, "hello JobState 9 JobPrinter evil");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_or_missing_state_aborts_instead_of_pending() {
        let dir = tmpdir("badstate");
        fs::create_dir_all(&dir).unwrap();
        let store = Store::new(&dir);
        fs::write(
            dir.join("c00001"),
            "JobState 42\nJobPrinter p\nJobName unknown\n",
        )
        .unwrap();
        fs::write(dir.join("c00002"), "JobPrinter p\nJobName missing\n").unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 2);
        for job in loaded {
            assert_eq!(
                job.state,
                JobState::Aborted,
                "未知/缺失状态不得回退 Pending"
            );
            assert!(job.finished.is_some());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_ticket_job_retries_key_is_read() {
        let dir = tmpdir("oldretries");
        fs::create_dir_all(&dir).unwrap();
        let store = Store::new(&dir);
        // 旧票用 `JobRetries`；新票写 `job_retries`，读时两者都认。
        fs::write(
            dir.join("c00001"),
            "JobState 9\nJobCreateTime 1700000000\nJobName old\nJobRetries 3\n",
        )
        .unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].retries, 3, "旧键 JobRetries 应能读出重试次数");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ticket_writes_new_retries_key() {
        let dir = tmpdir("newretries");
        let store = Store::new(&dir);
        let mut job = sample_job(1, JobState::Processing);
        job.retries = 2;
        store.create(&job).unwrap();
        let text = fs::read_to_string(dir.join("c00001")).unwrap();
        assert!(
            text.contains("job_retries 2"),
            "新票应写 job_retries：{text}"
        );
        assert!(!text.contains("JobRetries"), "不应再写旧键：{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn processing_recovers_as_aborted() {
        let dir = tmpdir("recover");
        let store = Store::new(&dir);
        store.create(&sample_job(1, JobState::Processing)).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded[0].state, JobState::Aborted);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_ignores_non_ticket_files() {
        let dir = tmpdir("ignore");
        let store = Store::new(&dir);
        store.create(&sample_job(1, JobState::Pending)).unwrap();
        // 噪音文件不应让 load 失败或产生伪作业
        fs::write(dir.join("README"), b"x").unwrap();
        fs::write(dir.join("d00009-001"), b"orphan doc").unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_skips_corrupt_ticket_and_keeps_others() {
        let dir = tmpdir("corrupt");
        let store = Store::new(&dir);
        store.create(&sample_job(1, JobState::Completed)).unwrap();
        // 非 UTF-8 / 不可读的票不应让整次 load 失败。
        fs::write(dir.join("c00002"), [0xff, 0xfe, 0xfd]).unwrap();
        store.create(&sample_job(3, JobState::Completed)).unwrap();

        let loaded = store.load().expect("损坏票不应导致 load 失败");
        assert_eq!(loaded.len(), 2, "只应跳过损坏的那一张票");
        assert!(loaded.iter().all(|j| j.id != 2));
        assert!(loaded.iter().any(|j| j.id == 1));
        assert!(loaded.iter().any(|j| j.id == 3));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_writes_leave_no_temp_files() {
        let dir = tmpdir("atomic");
        let store = Store::new(&dir);
        let job = sample_job(1, JobState::Pending);
        store.create(&job).unwrap();
        let mut canceled = job.clone();
        canceled.state = JobState::Canceled;
        store.write_ticket(&canceled).unwrap();
        let leftovers: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件: {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn next_id_survives_restart() {
        let dir = tmpdir("nextid");
        {
            let store = Store::new(&dir);
            let js = JobStore::open(Some(store)).unwrap();
            assert_eq!(js.peek_next_id(), 1);
        }
        {
            let store = Store::new(&dir);
            let job = sample_job(1, JobState::Completed);
            store.create(&job).unwrap();
            let js = JobStore::open(Some(store)).unwrap();
            assert_eq!(js.peek_next_id(), 2);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn terminal_state_does_not_erase_spool_document() {
        let dir = tmpdir("terminal-doc");
        let store = Store::new(&dir);
        let mut js = JobStore::open(Some(store)).unwrap();
        let id = js.submit(
            "p".into(),
            "u".into(),
            "t".into(),
            "application/pdf".into(),
            b"%PDF-1.4 important".to_vec(),
            String::new(),
            1,
        );
        js.set_completed(id);
        // 内存里清空可以，但磁盘上的原始文档必须保留（否则无法重打/取证）。
        let disk = fs::read(dir.join(format!("d{id:05}-001"))).unwrap();
        assert_eq!(disk, b"%PDF-1.4 important");
        let store = Store::new(&dir);
        let js = JobStore::open(Some(store)).unwrap();
        // 终态作业启动时只载元数据；磁盘文档仍保留。
        assert!(js.get(id).unwrap().data.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn blank_or_bad_ticket_line_is_skipped() {
        let dir = tmpdir("blankline");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("c00001"),
            "JobState 9\n\nJobName ok\nnot-a-kv-line\nJobCreateTime 1700000000\n",
        )
        .unwrap();
        let store = Store::new(&dir);
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1, "坏行只应跳过该行");
        assert_eq!(loaded[0].name, "ok");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_document_recovers_empty() {
        let dir = tmpdir("truncdoc");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("c00001"),
            "JobState 3\nJobDataSize 100\nJobName t\n",
        )
        .unwrap();
        fs::write(dir.join("d00001-001"), b"short").unwrap();
        let store = Store::new(&dir);
        let loaded = store.load().unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(loaded[0].data.is_empty(), "长度不符应恢复为空数据");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn epoch_overflow_does_not_panic() {
        let dir = tmpdir("epoch");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("c00001"),
            "JobState 3\nJobCreateTime 18446744073709551615\nJobStartTime 18446744073709551615\nJobName t\n",
        )
        .unwrap();
        let store = Store::new(&dir);
        let loaded = store.load().expect("超大时间戳不应 panic");
        assert_eq!(loaded.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_orphan_docs_removes_doc_without_ticket() {
        let dir = tmpdir("orphan");
        let store = Store::new(&dir);
        store.create(&sample_job(1, JobState::Pending)).unwrap();
        fs::write(dir.join("d00009-001"), b"orphan").unwrap();
        fs::write(dir.join("filter-123-in-1"), b"leftover").unwrap();
        fs::write(dir.join("canonij-1-1-0.raster"), b"leftover").unwrap();
        // ZERO：测试里文件刚写，用零阈值立即清理。
        let removed = store
            .cleanup_orphan_docs_older_than(std::time::Duration::ZERO)
            .unwrap();
        assert_eq!(removed, 3);
        assert!(dir.join("d00001-001").exists(), "有票的文档不能删");
        assert!(!dir.join("d00009-001").exists());
        assert!(
            !dir.join("filter-123-in-1").exists(),
            "崩溃残留临时文件应清理"
        );
        assert!(
            !dir.join("canonij-1-1-0.raster").exists(),
            "canonij 崩溃残留应清理"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_orphan_docs_keeps_fresh_temp_files() {
        let dir = tmpdir("orphan-fresh");
        let store = Store::new(&dir);
        store.create(&sample_job(1, JobState::Pending)).unwrap();
        fs::write(dir.join("filter-1-in-1"), b"fresh").unwrap();
        fs::write(dir.join("canonij-1-1-0.raster"), b"fresh").unwrap();
        let removed = store.cleanup_orphan_docs().unwrap();
        assert_eq!(removed, 0, "新临时文件不能删（可能正被使用）");
        assert!(dir.join("filter-1-in-1").exists());
        assert!(dir.join("canonij-1-1-0.raster").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_terminal_removes_old_finished_jobs() {
        let dir = tmpdir("cleanup");
        let store = Store::new(&dir);
        let old = sample_job(1, JobState::Completed);
        store.create(&old).unwrap();
        let removed = store.cleanup_terminal(Duration::from_secs(60)).unwrap();
        assert_eq!(removed, 1);
        assert!(!dir.join("c00001").exists());
        assert!(!dir.join("d00001-001").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
