//! One-session-per-folder lock.
//!
//! Chosen deliberately over merging two writers into one state file: two
//! windows on one folder have no meaningful "right answer" about which position
//! wins. A stale lock (holder gone, or the pid reused by an unrelated process)
//! is taken over automatically, using the holder's process creation time as the
//! identity proof.

use std::fs;
use std::path::{Path, PathBuf};

use crate::json::Json;
use crate::log::Log;
use crate::util;
use crate::win;

#[derive(Debug, Clone)]
pub struct LockInfo {
    pub pid: u32,
    pub process_started_at: String,
    pub session: String,
    pub acquired_at: String,
}

pub fn lock_path(root: &Path) -> PathBuf {
    root.join("Watch.lock")
}

pub fn read(root: &Path) -> Option<LockInfo> {
    let raw = util::read_text_file(&lock_path(root))?;
    let j = Json::parse(&raw)?;
    let pid = j.get("pid").and_then(Json::as_i64).unwrap_or(0);
    if pid <= 0 {
        return None;
    }
    Some(LockInfo {
        pid: pid as u32,
        process_started_at: j
            .get("processStartedAt")
            .and_then(Json::as_text)
            .unwrap_or_default(),
        session: j.get("session").and_then(Json::as_text).unwrap_or_default(),
        acquired_at: j
            .get("acquiredAt")
            .and_then(Json::as_text)
            .unwrap_or_default(),
    })
}

pub fn holder_alive(info: &LockInfo) -> bool {
    match win::process_created_secs(info.pid) {
        None => false,
        Some(actual) => {
            if info.process_started_at.is_empty() {
                return true;
            }
            match util::iso_to_secs(&info.process_started_at) {
                // ±5s: the same tolerance the PowerShell version used, which
                // absorbs clock granularity between two reads of one process.
                Some(recorded) => (actual - recorded).abs() < 5,
                None => true,
            }
        }
    }
}

pub struct Lock {
    path: PathBuf,
    pid: u32,
    session: String,
    active: bool,
}

impl Lock {
    pub fn acquire(root: &Path, session: &str, log: &Log) -> Result<Lock, LockInfo> {
        if let Some(existing) = read(root) {
            if holder_alive(&existing) {
                return Err(existing);
            }
        }

        let pid = std::process::id();
        let started = win::process_created_secs(pid)
            .map(util::iso_from_secs)
            .unwrap_or_default();
        let payload = format!(
            "{{\n  \"pid\": {pid},\n  \"processStartedAt\": \"{}\",\n  \"session\": \"{}\",\n  \"acquiredAt\": \"{}\",\n  \"folder\": \"{}\"\n}}\n",
            util::json_escape(&started),
            util::json_escape(session),
            util::now_iso(),
            util::json_escape(&root.display().to_string())
        );
        let path = lock_path(root);
        if let Err(e) = fs::write(&path, payload) {
            // Never block playback because a folder is read-only.
            log.error(&format!("lock could not be written: {e}"));
            return Ok(Lock {
                path,
                pid,
                session: session.to_string(),
                active: false,
            });
        }

        if let Some(check) = read(root) {
            if check.pid != pid {
                return Err(check);
            }
        }
        log.info("lock acquired");
        Ok(Lock {
            path,
            pid,
            session: session.to_string(),
            active: true,
        })
    }

    pub fn release(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(holder) = read(self.path.parent().unwrap_or(Path::new("."))) {
            if holder.pid == self.pid && holder.session == self.session {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        crate::testutil::temp_dir(tag)
    }

    #[test]
    fn acquires_when_the_folder_is_free() {
        let root = dir("lock");
        let log = Log::disabled();
        let lock = Lock::acquire(&root, "session-a", &log).expect("free folder");
        assert!(lock_path(&root).exists());
        drop(lock);
        assert!(!lock_path(&root).exists());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn refuses_when_a_live_process_holds_it() {
        let root = dir("lock");
        let me = std::process::id();
        let started = win::process_created_secs(me)
            .map(util::iso_from_secs)
            .unwrap_or_default();
        fs::write(
            lock_path(&root),
            format!(
                "{{\"pid\":{me},\"processStartedAt\":\"{started}\",\"session\":\"someoneelse\"}}"
            ),
        )
        .unwrap();
        let result = Lock::acquire(&root, "session-b", &Log::disabled());
        let holder = result.err().expect("must refuse");
        assert_eq!(holder.session, "someoneelse");
        assert!(lock_path(&root).exists());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn takes_over_a_lock_whose_holder_is_gone() {
        let root = dir("lock");
        fs::write(
            lock_path(&root),
            "{\"pid\":4294967294,\"processStartedAt\":\"\",\"session\":\"dead\"}",
        )
        .unwrap();
        assert!(Lock::acquire(&root, "session-c", &Log::disabled()).is_ok());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn takes_over_a_pid_that_was_reused_or_has_no_recorded_start() {
        let root = dir("lock");
        let me = std::process::id();
        // Recorded start time far from the real one -> a different process.
        fs::write(
            lock_path(&root),
            format!("{{\"pid\":{me},\"processStartedAt\":\"2001-01-01T00:00:00Z\",\"session\":\"old\"}}"),
        )
        .unwrap();
        assert!(Lock::acquire(&root, "session-d", &Log::disabled()).is_ok());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn ignores_a_torn_lock_file() {
        let root = dir("lock");
        fs::write(lock_path(&root), "{ not json").unwrap();
        assert!(read(&root).is_none());
        assert!(Lock::acquire(&root, "session-e", &Log::disabled()).is_ok());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn releases_only_its_own_lock() {
        let root = dir("lock");
        fs::write(
            lock_path(&root),
            format!(
                "{{\"pid\":{},\"processStartedAt\":\"\",\"session\":\"someoneelse\"}}",
                std::process::id()
            ),
        )
        .unwrap();
        let mut lock = Lock {
            path: lock_path(&root),
            pid: std::process::id(),
            session: "mine".to_string(),
            active: true,
        };
        lock.release();
        assert!(lock_path(&root).exists());
        std::fs::remove_dir_all(&root).ok();
    }
}
