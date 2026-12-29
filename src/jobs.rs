// SPDX-License-Identifier: GPL-2.0-or-later

//! 作业模型与存储（M1 内存模型，M4 接入 spool 持久化）。

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::store::Store;

/// 重复提交防护窗口：同一 printer/user/文档，在该时间内再次提交视为重复。
/// 用于拦截「以为没成功又点了一次打印」导致的重复出纸。
pub const DEDUP_WINDOW: Duration = Duration::from_secs(120);

/// 提交作业失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    /// 窗口期内重复提交。
    Duplicate,
    /// id 耗尽或持久化失败。
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Pending = 3,
    Processing = 5,
    Completed = 9,
    Canceled = 7,
    Aborted = 8,
}

impl JobState {
    pub fn as_enum(self) -> i32 {
        self as i32
    }
    pub fn reason(self) -> &'static str {
        match self {
            JobState::Pending => "job-outgoing",
            JobState::Processing => "job-printing",
            JobState::Completed => "job-completed-successfully",
            JobState::Canceled => "job-canceled-by-user",
            JobState::Aborted => "job-aborted",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: u32,
    pub name: String,
    pub user: String,
    pub printer: String,
    pub state: JobState,
    pub document_format: String,
    pub submitted: SystemTime,
    /// 开始执行时间（worker 取出时）；未开始为 `None`。
    pub started: Option<SystemTime>,
    /// 结束时间（进入终态时）；未完成为 `None`。
    pub finished: Option<SystemTime>,
    /// 原始文档数据（worker 过滤用；完成后可清空以省内存）。
    pub data: Vec<u8>,
    /// 原始文档大小（字节）。`data` 完成后会清空，但大小要保留用于展示。
    pub data_size: usize,
    /// 传给过滤器的选项（argv[5]），如 `PageSize=A4 ColorModel=RGB`。
    pub options: String,
    /// 打印份数（argv[4]）。
    pub copies: u32,
    /// 已重试次数。
    pub retries: u32,
    /// 最后一次失败原因。
    pub last_error: Option<String>,
}

impl Job {
    /// 作业耗时。
    /// - 已结束（有 `finished`）：返回 `finished - started`；
    /// - 进行中（pending/processing）：返回到目前为止的时长；
    /// - 旧数据里已是终态但没有 `finished`：返回 `None`（避免把「距今」当耗时）。
    pub fn duration(&self) -> Option<std::time::Duration> {
        let start = self.started.unwrap_or(self.submitted);
        match self.finished {
            Some(end) => end.duration_since(start).ok(),
            None if matches!(self.state, JobState::Pending | JobState::Processing) => {
                SystemTime::now().duration_since(start).ok()
            }
            None => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhichJobs {
    All,
    Completed,
    NotCompleted,
}

/// 作业的**元数据**（不含文档数据）。
///
/// 列表 / 计数 / Web / Get-Jobs 只需要这些字段；直接克隆 `Job` 会把每个
/// 待打印文档（最大 64MB）整份复制一遍，队列一长就是数倍内存峰值。
#[derive(Debug, Clone)]
pub struct JobMeta {
    pub id: u32,
    pub name: String,
    pub user: String,
    pub printer: String,
    pub state: JobState,
    pub document_format: String,
    pub submitted: SystemTime,
    pub started: Option<SystemTime>,
    pub finished: Option<SystemTime>,
    pub data_size: usize,
    pub options: String,
    pub copies: u32,
    pub retries: u32,
    pub last_error: Option<String>,
}

impl JobMeta {
    pub fn duration(&self) -> Option<Duration> {
        let start = self.started.unwrap_or(self.submitted);
        match self.finished {
            Some(end) => end.duration_since(start).ok(),
            None if matches!(self.state, JobState::Pending | JobState::Processing) => {
                SystemTime::now().duration_since(start).ok()
            }
            None => None,
        }
    }
}

impl From<&Job> for JobMeta {
    fn from(j: &Job) -> Self {
        Self {
            id: j.id,
            name: j.name.clone(),
            user: j.user.clone(),
            printer: j.printer.clone(),
            state: j.state,
            document_format: j.document_format.clone(),
            submitted: j.submitted,
            started: j.started,
            finished: j.finished,
            data_size: j.data_size,
            options: j.options.clone(),
            copies: j.copies,
            retries: j.retries,
            last_error: j.last_error.clone(),
        }
    }
}

#[derive(Default)]
pub struct JobStore {
    jobs: Vec<Job>,
    next_id: u32,
    store: Option<Store>,
    /// 去重表：`printer\x1fuser\x1f文档sha256` → 最近一次提交时间。
    dedup: HashMap<String, Instant>,
    /// 执行中作业的取消标志（worker 注册，`cancel()` 置位）。
    cancels: HashMap<u32, Arc<AtomicBool>>,
}

impl JobStore {
    /// 纯内存存储（测试用）。
    pub fn new() -> Self {
        Self {
            jobs: Vec::new(),
            next_id: 1,
            store: None,
            dedup: HashMap::new(),
            cancels: HashMap::new(),
        }
    }

    /// 打开（或创建）spool 并从磁盘恢复作业。
    pub fn open(store: Option<Store>) -> std::io::Result<Self> {
        let mut jobs = Vec::new();
        if let Some(s) = &store {
            jobs = s.load()?;
        }
        // u32 溢出回绕会复用 id；这里饱和到最大值，避免环绕后与现有 id 冲突。
        let next_id = jobs
            .iter()
            .map(|j| j.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        Ok(Self {
            jobs,
            next_id,
            store,
            dedup: HashMap::new(),
            cancels: HashMap::new(),
        })
    }

    /// 判断是否为窗口期内的重复提交，并登记本次提交。
    ///
    /// key = 打印机 + 用户 + 文档 sha256；窗口内命中返回 `true`。
    /// 返回 `true` 时不刷新时间（窗口从首次提交算起）。
    pub fn check_duplicate(&mut self, printer: &str, user: &str, doc_hash: &str) -> bool {
        let key = format!("{printer}\x1f{user}\x1f{doc_hash}");
        let now = Instant::now();
        self.dedup
            .retain(|_, t| now.duration_since(*t) < DEDUP_WINDOW);
        if self.dedup.contains_key(&key) {
            return true;
        }
        self.dedup.insert(key, now);
        false
    }

    /// 只重写票文件（不动文档）。
    ///
    /// 状态变更（含终态清空内存中的 `data` 之后）必须走这里，否则会用空
    /// `data` 原子覆盖磁盘上的 `d<id>-001`，导致原始文档永久丢失。
    fn persist(&self, job: &Job) {
        if let Some(s) = &self.store {
            if let Err(e) = s.write_ticket(job) {
                eprintln!("paperline: persist job {}: {e}", job.id);
            }
        }
    }

    /// 新作业：写票 + 写文档。
    fn persist_new(&self, job: &Job) -> io::Result<()> {
        if let Some(s) = &self.store {
            s.create(job)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &mut self,
        printer: String,
        user: String,
        name: String,
        document_format: String,
        data: Vec<u8>,
        options: String,
        copies: u32,
    ) -> u32 {
        // 兼容入口：id 耗尽时返回 u32::MAX（仅测试/内部使用；生产用 try_submit）。
        self.try_submit(printer, user, name, document_format, data, options, copies)
            .unwrap_or(u32::MAX)
    }

    /// 同 [`submit`](Self::submit)，但作业 id 达到 `u32::MAX`（耗尽）时返回
    /// `None`，调用方应拒绝新作业，而不是复用一个已存在的 id。
    #[allow(clippy::too_many_arguments)]
    pub fn try_submit(
        &mut self,
        printer: String,
        user: String,
        name: String,
        document_format: String,
        data: Vec<u8>,
        options: String,
        copies: u32,
    ) -> Option<u32> {
        if self.next_id == u32::MAX {
            eprintln!("paperline: 作业 id 已耗尽（u32::MAX），拒绝新作业");
            return None;
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let job = Job {
            id,
            name,
            user,
            printer,
            state: JobState::Pending,
            document_format,
            submitted: SystemTime::now(),
            started: None,
            finished: None,
            data_size: data.len(),
            data,
            options,
            copies,
            retries: 0,
            last_error: None,
        };
        // 持久化失败：不把作业当成功入队（否则崩溃即丢，且 UI 与磁盘不一致）。
        if let Err(e) = self.persist_new(&job) {
            eprintln!("paperline: 持久化作业 {id} 失败，拒绝提交: {e}");
            return None;
        }
        self.jobs.push(job);
        Some(id)
    }

    /// 当前 spool store 的克隆（用于在锁外执行持久化写盘）。
    pub fn store(&self) -> Option<Store> {
        self.store.clone()
    }

    /// 准备提交：分配 id、生成作业、登记去重键；**不写盘、不入队**。
    ///
    /// 调用方应在锁外执行 `store.create_with_data(&job, &job.data)`，
    /// 成功后调用 [`commit_submit`](Self::commit_submit) 入队；失败则
    /// 调用 [`abort_submit`](Self::abort_submit) 撤销去重键。
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_submit(
        &mut self,
        printer: String,
        user: String,
        name: String,
        document_format: String,
        data: Vec<u8>,
        options: String,
        copies: u32,
        doc_hash: &str,
    ) -> Result<(Job, String), SubmitError> {
        if self.next_id == u32::MAX {
            return Err(SubmitError::Rejected);
        }
        let key = self
            .dedup_key(&printer, &user, doc_hash)
            .ok_or(SubmitError::Duplicate)?;
        self.dedup.insert(key.clone(), Instant::now());
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let job = Job {
            id,
            name,
            user,
            printer,
            state: JobState::Pending,
            document_format,
            submitted: SystemTime::now(),
            started: None,
            finished: None,
            data_size: data.len(),
            data,
            options,
            copies,
            retries: 0,
            last_error: None,
        };
        Ok((job, key))
    }

    /// 持久化成功后入队。
    pub fn commit_submit(&mut self, job: Job, _key: String) -> u32 {
        let id = job.id;
        self.jobs.push(job);
        id
    }

    /// 持久化失败：撤销去重键（作业尚未入队）。
    pub fn abort_submit(&mut self, key: &str) {
        self.dedup.remove(key);
    }

    /// 去重键是否在窗口内已存在；不存在时返回可登记的 key。
    fn dedup_key(&mut self, printer: &str, user: &str, doc_hash: &str) -> Option<String> {
        let key = format!("{printer}\x1f{user}\x1f{doc_hash}");
        let now = Instant::now();
        self.dedup
            .retain(|_, t| now.duration_since(*t) < DEDUP_WINDOW);
        if self.dedup.contains_key(&key) {
            None
        } else {
            Some(key)
        }
    }

    /// 去重检查与提交在**同一临界区**完成，避免 check-then-act 竞态导致
    /// 同一文档并发提交两份。成功提交后才登记去重键。
    #[allow(clippy::too_many_arguments)]
    pub fn submit_no_duplicate(
        &mut self,
        printer: String,
        user: String,
        name: String,
        document_format: String,
        data: Vec<u8>,
        options: String,
        copies: u32,
        doc_hash: &str,
    ) -> Result<u32, SubmitError> {
        let Some(key) = self.dedup_key(&printer, &user, doc_hash) else {
            return Err(SubmitError::Duplicate);
        };
        let id = self
            .try_submit(printer, user, name, document_format, data, options, copies)
            .ok_or(SubmitError::Rejected)?;
        self.dedup.insert(key, Instant::now());
        Ok(id)
    }

    pub fn get(&self, id: u32) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }

    /// 取出下一个待处理作业，并把它标记为 `Processing`（持久化，崩溃可恢复）。
    pub fn take_pending(&mut self) -> Option<Job> {
        let idx = self
            .jobs
            .iter()
            .position(|j| j.state == JobState::Pending)?;
        self.jobs[idx].state = JobState::Processing;
        self.jobs[idx].started = Some(SystemTime::now());
        let job = self.jobs[idx].clone();
        self.persist(&job);
        // 文档已落盘（submit 时 persist_new）：释放 JobStore 内存副本，
        // 避免过滤/打印期间与 worker clone 双份驻留；崩溃恢复从磁盘读。
        self.jobs[idx].data.clear();
        Some(job)
    }

    /// 只取出指定打印机的待处理作业（每打印机一个 worker，保证同一打印机
    /// 串行、不同打印机并行）。
    pub fn take_pending_for(&mut self, printer: &str) -> Option<Job> {
        let idx = self
            .jobs
            .iter()
            .position(|j| j.state == JobState::Pending && j.printer == printer)?;
        self.jobs[idx].state = JobState::Processing;
        self.jobs[idx].started = Some(SystemTime::now());
        let job = self.jobs[idx].clone();
        self.persist(&job);
        // 同 take_pending：文档已落盘，释放 JobStore 内存副本。
        self.jobs[idx].data.clear();
        Some(job)
    }

    pub fn peek_next_id(&self) -> u32 {
        self.next_id
    }

    pub fn list(&self, which: WhichJobs) -> Vec<Job> {
        self.jobs
            .iter()
            .filter(|j| match which {
                WhichJobs::All => true,
                // RFC 8011：completed 包含 completed/canceled/aborted。
                WhichJobs::Completed => matches!(
                    j.state,
                    JobState::Completed | JobState::Canceled | JobState::Aborted
                ),
                // not-completed 只包含 pending/processing/holding。
                WhichJobs::NotCompleted => {
                    matches!(j.state, JobState::Pending | JobState::Processing)
                }
            })
            .cloned()
            .collect()
    }

    /// 同 [`list`](Self::list)，但**不复制文档数据**（列表/计数/展示用）。
    pub fn list_meta(&self, which: WhichJobs) -> Vec<JobMeta> {
        self.jobs
            .iter()
            .filter(|j| match which {
                WhichJobs::All => true,
                // 与 list() 保持一致：completed 包含三种终态。
                WhichJobs::Completed => matches!(
                    j.state,
                    JobState::Completed | JobState::Canceled | JobState::Aborted
                ),
                WhichJobs::NotCompleted => {
                    matches!(j.state, JobState::Pending | JobState::Processing)
                }
            })
            .map(JobMeta::from)
            .collect()
    }

    /// 更新作业状态并持久化；`err` 会记入 `last_error`。
    pub fn set_state(&mut self, id: u32, state: JobState, err: Option<String>) {
        let Some(idx) = self.jobs.iter().position(|j| j.id == id) else {
            return;
        };
        // 终态不可覆盖：防止看门狗/超时把作业置为 aborted 后，
        // 仍在运行的旧执行线程又把它改回 completed。
        if matches!(
            self.jobs[idx].state,
            JobState::Completed | JobState::Aborted | JobState::Canceled
        ) {
            return;
        }
        let mut job = self.jobs[idx].clone();
        job.state = state;
        // `None` 表示「不改变错误」，不能把已有的失败原因清掉。
        if let Some(e) = err {
            job.last_error = Some(e);
        }
        if matches!(
            state,
            JobState::Completed | JobState::Aborted | JobState::Canceled
        ) && job.finished.is_none()
        {
            job.finished = Some(SystemTime::now());
        }
        if matches!(
            state,
            JobState::Completed | JobState::Aborted | JobState::Canceled
        ) {
            // 文档已处理完/不再需要，释放内存（磁盘上仍留有 spool 副本）。
            job.data.clear();
        }
        self.jobs[idx] = job.clone();
        self.persist(&job);
    }

    /// 标记完成。
    pub fn set_completed(&mut self, id: u32) {
        self.set_state(id, JobState::Completed, None);
    }

    /// 记录一次重试（状态回到 `Processing`）。
    pub fn record_retry(&mut self, id: u32) {
        let Some(idx) = self.jobs.iter().position(|j| j.id == id) else {
            return;
        };
        let mut job = self.jobs[idx].clone();
        job.retries += 1;
        self.jobs[idx] = job.clone();
        self.persist(&job);
    }

    pub fn retries(&self, id: u32) -> u32 {
        self.jobs
            .iter()
            .find(|j| j.id == id)
            .map(|j| j.retries)
            .unwrap_or(0)
    }

    /// 注册 worker 的取消标志：`cancel()` 会置位它，worker 在检查点退出。
    pub fn register_cancel(&mut self, id: u32, flag: Arc<AtomicBool>) {
        self.cancels.insert(id, flag);
    }

    pub fn clear_cancel(&mut self, id: u32) {
        self.cancels.remove(&id);
    }

    pub fn cancel(&mut self, id: u32) -> bool {
        if let Some(j) = self.jobs.iter_mut().find(|j| j.id == id) {
            // 终态不可取消：Completed/Aborted/Canceled 都保持原状，
            // 避免把 Aborted 覆盖成 Canceled、或重复取消。
            if !matches!(
                j.state,
                JobState::Completed | JobState::Aborted | JobState::Canceled
            ) {
                j.state = JobState::Canceled;
                if j.finished.is_none() {
                    j.finished = Some(SystemTime::now());
                }
                // 文档已落盘，取消后不再需要驻留内存。
                j.data.clear();
                let job = j.clone();
                if let Some(s) = &self.store {
                    // 写整张票（含 JobEndTime），否则取消的作业重启后没有
                    // finished，无法被保留期清理。
                    if let Err(e) = s.write_ticket(&job) {
                        eprintln!("paperline: persist cancel {id}: {e}");
                    }
                }
                // 关键：通知正在执行的 worker，否则界面显示已取消、实际继续出纸。
                if let Some(flag) = self.cancels.get(&id) {
                    flag.store(true, Ordering::Relaxed);
                }
                return true;
            }
        }
        false
    }

    /// 把没有匹配打印机的 Pending 作业置 Aborted。
    ///
    /// 每台打印机一个 worker，只能取自己打印机的作业；配置变更后旧打印机的
    /// Pending 作业没有 worker 会取走，将成为永不处理的孤儿。启动时清理。
    pub fn abort_orphan_pending(&mut self, printers: &[String]) {
        for idx in 0..self.jobs.len() {
            if self.jobs[idx].state == JobState::Pending
                && !printers.contains(&self.jobs[idx].printer)
            {
                self.jobs[idx].state = JobState::Aborted;
                self.jobs[idx].finished = Some(SystemTime::now());
                self.jobs[idx].last_error = Some("printer removed".into());
                // 不会再执行，释放内存中的文档副本。
                self.jobs[idx].data.clear();
                let job = self.jobs[idx].clone();
                self.persist(&job);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> JobStore {
        JobStore::new()
    }

    #[test]
    fn submit_is_pending_then_take_marks_processing() {
        let mut s = store();
        let id = s.submit(
            "p".into(),
            "u".into(),
            "t".into(),
            "image/png".into(),
            b"data".to_vec(),
            "PageSize=A4".into(),
            2,
        );
        assert_eq!(s.get(id).unwrap().state, JobState::Pending);
        let job = s.take_pending().expect("pending job");
        assert_eq!(job.id, id);
        assert_eq!(job.copies, 2);
        assert_eq!(job.options, "PageSize=A4");
        assert_eq!(s.get(id).unwrap().state, JobState::Processing);
        // 没有第二个待处理作业
        assert!(s.take_pending().is_none());
    }

    #[test]
    fn set_state_completed_clears_data_and_records_error() {
        let mut s = store();
        let id = s.submit(
            "p".into(),
            "u".into(),
            "t".into(),
            "image/png".into(),
            b"data".to_vec(),
            String::new(),
            1,
        );
        s.set_state(id, JobState::Aborted, Some("boom".into()));
        let j = s.get(id).unwrap();
        assert_eq!(j.state, JobState::Aborted);
        assert_eq!(j.last_error.as_deref(), Some("boom"));
        assert!(j.data.is_empty(), "结束后应释放文档内存");
    }

    #[test]
    fn duration_tracks_started_and_finished() {
        let mut s = store();
        let id = s.submit(
            "p".into(),
            "u".into(),
            "t".into(),
            "image/png".into(),
            b"data".to_vec(),
            String::new(),
            1,
        );
        // 未开始：从提交时间算起
        assert!(s.get(id).unwrap().duration().is_some());
        s.take_pending().expect("pending");
        s.set_completed(id);
        let j = s.get(id).unwrap();
        assert!(j.started.is_some());
        assert!(j.finished.is_some());
        assert!(j.duration().is_some());
    }

    #[test]
    fn dedup_blocks_same_printer_user_and_document() {
        let mut s = store();
        assert!(!s.check_duplicate("p", "u", "hash1"), "首次提交应放行");
        assert!(s.check_duplicate("p", "u", "hash1"), "窗口内同文档应拦截");
        // 不同文档 / 不同用户 / 不同打印机都不算重复
        assert!(!s.check_duplicate("p", "u", "hash2"));
        assert!(!s.check_duplicate("p", "someone-else", "hash1"));
        assert!(!s.check_duplicate("other-printer", "u", "hash1"));
    }

    #[test]
    fn dedup_expires_after_window() {
        let mut s = store();
        s.dedup.insert(
            "p\x1fu\x1fhash".to_string(),
            Instant::now() - DEDUP_WINDOW - Duration::from_secs(1),
        );
        assert!(!s.check_duplicate("p", "u", "hash"), "过期后应放行");
    }

    #[test]
    fn cancel_sets_worker_flag() {
        let mut s = store();
        let id = s.submit(
            "p".into(),
            "u".into(),
            "t".into(),
            "image/png".into(),
            b"data".to_vec(),
            String::new(),
            1,
        );
        s.take_pending();
        let flag = Arc::new(AtomicBool::new(false));
        s.register_cancel(id, flag.clone());
        assert!(s.cancel(id), "处理中的作业应可取消");
        assert!(flag.load(Ordering::Relaxed), "必须通知 worker 停止");
        assert_eq!(s.get(id).unwrap().state, JobState::Canceled);
        s.clear_cancel(id);
    }

    #[test]
    fn terminal_state_is_not_overwritten() {
        let mut s = store();
        let id = s.submit(
            "p".into(),
            "u".into(),
            "t".into(),
            "image/png".into(),
            b"data".to_vec(),
            String::new(),
            1,
        );
        s.set_state(id, JobState::Aborted, Some("timeout".into()));
        // 旧执行线程随后又报完成，不应覆盖终态
        s.set_completed(id);
        assert_eq!(s.get(id).unwrap().state, JobState::Aborted);
    }

    #[test]
    fn which_jobs_completed_includes_all_terminal_states() {
        let mut s = store();
        let completed = s.submit(
            "p".into(),
            "u".into(),
            "completed".into(),
            "image/png".into(),
            b"a".to_vec(),
            String::new(),
            1,
        );
        let aborted = s.submit(
            "p".into(),
            "u".into(),
            "aborted".into(),
            "image/png".into(),
            b"b".to_vec(),
            String::new(),
            1,
        );
        let canceled = s.submit(
            "p".into(),
            "u".into(),
            "canceled".into(),
            "image/png".into(),
            b"c".to_vec(),
            String::new(),
            1,
        );
        s.set_completed(completed);
        s.set_state(aborted, JobState::Aborted, Some("fail".into()));
        assert!(s.cancel(canceled));

        let done = s.list_meta(WhichJobs::Completed);
        assert_eq!(done.len(), 3, "completed 应包含 completed/canceled/aborted");
        assert!(s.list_meta(WhichJobs::NotCompleted).is_empty());

        let pending = s.submit(
            "p".into(),
            "u".into(),
            "pending".into(),
            "image/png".into(),
            b"d".to_vec(),
            String::new(),
            1,
        );
        assert_eq!(s.list_meta(WhichJobs::Completed).len(), 3);
        let not_done = s.list_meta(WhichJobs::NotCompleted);
        assert_eq!(not_done.len(), 1);
        assert_eq!(not_done[0].id, pending);
    }

    #[test]
    fn cancel_releases_document_data() {
        let mut s = store();
        let id = s.submit(
            "p".into(),
            "u".into(),
            "t".into(),
            "image/png".into(),
            vec![7u8; 4096],
            String::new(),
            1,
        );
        assert!(s.cancel(id));
        assert!(
            s.get(id).unwrap().data.is_empty(),
            "取消后应释放内存中的文档副本"
        );
    }

    #[test]
    fn abort_orphan_pending_releases_document_data() {
        let mut s = store();
        let id = s.submit(
            "removed".into(),
            "u".into(),
            "t".into(),
            "image/png".into(),
            vec![7u8; 4096],
            String::new(),
            1,
        );
        s.abort_orphan_pending(&["kept".into()]);
        let job = s.get(id).unwrap();
        assert_eq!(job.state, JobState::Aborted);
        assert!(job.data.is_empty(), "孤儿作业应释放内存中的文档副本");
    }
}
