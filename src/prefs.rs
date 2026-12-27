// SPDX-License-Identifier: GPL-2.0-or-later

//! 用户打印偏好记忆。
//!
//! iPhone 的打印界面不会自动记住上次的选项，但 IPP 允许打印机通过
//! `*-default` 属性告诉客户端「默认值」。这里按 `requesting-user-name`
//! 记住该用户上次成功提交的选项（颜色 / 份数 / 单双面 / 介质 / 纸型），
//! 下次 `Get-Printer-Attributes` 时作为默认值返回，打印界面即预选上次选择。
//!
//! 持久化在 spool 目录的 `prefs.toml`；删除该文件即可恢复出厂默认。

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// prefs.toml 大小上限（1 MiB）。本地写权限可构造超大文件导致启动 OOM。
const MAX_PREFS_LEN: u64 = 1024 * 1024;

/// 临时文件序号，避免多实例/并发互相覆盖。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default)]
    pub users: HashMap<String, UserPref>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserPref {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copies: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sides: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
}

impl Prefs {
    pub fn path(spool_dir: &Path) -> PathBuf {
        spool_dir.join("prefs.toml")
    }

    /// 读取偏好；文件不存在、损坏或异常大时返回空。
    pub fn load(spool_dir: &Path) -> Self {
        if spool_dir.as_os_str().is_empty() {
            return Self::default();
        }
        let path = Self::path(spool_dir);
        if let Ok(md) = std::fs::metadata(&path) {
            if md.len() > MAX_PREFS_LEN {
                eprintln!(
                    "paperline: {} 过大 ({} bytes)，忽略打印偏好",
                    path.display(),
                    md.len()
                );
                return Self::default();
            }
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    /// 原子写入（唯一临时文件 + fsync + rename）。
    ///
    /// 固定 `prefs.toml.tmp` 时两个实例共享 spool 会互相覆盖；这里用
    /// pid + 原子序号保证唯一。`sync_all` 保证掉电后不会留下空/半截文件。
    pub fn save(&self, spool_dir: &Path) -> std::io::Result<()> {
        if spool_dir.as_os_str().is_empty() {
            return Ok(());
        }
        let text = toml::to_string_pretty(self)
            .map_err(|e| std::io::Error::other(format!("序列化偏好失败: {e}")))?;
        let path = Self::path(spool_dir);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("toml.tmp.{}.{}", std::process::id(), seq));
        let res = (|| -> std::io::Result<()> {
            let mut f = crate::util::create_private(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, &path)
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res
    }

    /// 校验并规范化用户偏好（用于广播 `*-default` 前的最后一道关）。
    /// `copies` 超出 1..=99 时返回 `None`（调用方回退出厂默认）。
    pub fn sanitized_copies(&self, user: &str) -> Option<u32> {
        let c = self.get(user)?.copies?;
        if (1..=99).contains(&c) {
            Some(c)
        } else {
            None
        }
    }

    pub fn get(&self, user: &str) -> Option<&UserPref> {
        self.users.get(user)
    }

    pub fn update(&mut self, user: &str, pref: UserPref) {
        if user.is_empty() {
            return;
        }
        self.users.insert(user.to_string(), pref);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("paperline-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut prefs = Prefs::default();
        prefs.update(
            "mobile",
            UserPref {
                color_mode: Some("monochrome".into()),
                copies: Some(2),
                sides: Some("one-sided".into()),
                media: Some("iso_a4_210x297mm".into()),
                media_type: Some("stationery".into()),
            },
        );
        prefs.save(&dir).unwrap();

        let loaded = Prefs::load(&dir);
        let p = loaded.get("mobile").expect("应有 mobile 的偏好");
        assert_eq!(p.color_mode.as_deref(), Some("monochrome"));
        assert_eq!(p.copies, Some(2));
        assert_eq!(p.sides.as_deref(), Some("one-sided"));
        assert_eq!(p.media.as_deref(), Some("iso_a4_210x297mm"));
        assert_eq!(p.media_type.as_deref(), Some("stationery"));
        assert!(loaded.get("nobody").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitized_copies_reject_out_of_range() {
        let mut prefs = Prefs::default();
        prefs.update(
            "a",
            UserPref {
                copies: Some(0),
                ..Default::default()
            },
        );
        prefs.update(
            "b",
            UserPref {
                copies: Some(100),
                ..Default::default()
            },
        );
        prefs.update(
            "c",
            UserPref {
                copies: Some(99),
                ..Default::default()
            },
        );
        prefs.update(
            "d",
            UserPref {
                copies: None,
                ..Default::default()
            },
        );
        assert_eq!(prefs.sanitized_copies("a"), None);
        assert_eq!(prefs.sanitized_copies("b"), None);
        assert_eq!(prefs.sanitized_copies("c"), Some(99));
        assert_eq!(prefs.sanitized_copies("d"), None);
        assert_eq!(prefs.sanitized_copies("nobody"), None);
    }

    #[test]
    fn oversized_prefs_file_is_ignored() {
        let dir = std::env::temp_dir().join(format!("paperline-prefs-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let big = "x".repeat((MAX_PREFS_LEN + 1) as usize);
        std::fs::write(dir.join("prefs.toml"), big).unwrap();
        let prefs = Prefs::load(&dir);
        assert!(prefs.users.is_empty(), "超大文件应被忽略而不是读入内存");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_file_is_empty() {
        let dir = std::env::temp_dir().join(format!("paperline-prefs-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let prefs = Prefs::load(&dir);
        assert!(prefs.users.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
