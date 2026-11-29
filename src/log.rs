//! `Watch.log`: opt-in diagnostics, capped, never fatal.
//!
//! Off unless `"log": true` is in `Watch.config.json`, so the hot path does no
//! disk I/O at all by default. When it is on, the file answers "why did my
//! position change?" without a debugger and can never grow without bound.

use std::cell::Cell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::util;

const MAX_BYTES: u64 = 262_144;

pub struct Log {
    path: Option<PathBuf>,
    prefix: String,
    writes: Cell<u32>,
}

impl Log {
    pub fn new(root: &Path, enabled: bool, session: &str) -> Log {
        Log {
            path: if enabled {
                Some(root.join("Watch.log"))
            } else {
                None
            },
            prefix: session.chars().take(6).collect(),
            writes: Cell::new(0),
        }
    }

    #[cfg(test)]
    pub fn disabled() -> Log {
        Log {
            path: None,
            prefix: String::new(),
            writes: Cell::new(0),
        }
    }

    pub fn info(&self, message: &str) {
        self.write("info", message);
    }

    pub fn warn(&self, message: &str) {
        self.write("warn", message);
    }

    pub fn hold(&self, message: &str) {
        self.write("hold", message);
    }

    pub fn error(&self, message: &str) {
        self.write("error", message);
    }

    fn write(&self, level: &str, message: &str) {
        let path = match &self.path {
            Some(p) => p,
            None => return,
        };
        let count = self.writes.get() + 1;
        self.writes.set(count);
        // A size check every 64 lines instead of on every append.
        if count % 64 == 1 {
            if let Ok(meta) = fs::metadata(path) {
                if meta.len() > MAX_BYTES {
                    let _ = fs::remove_file(path);
                }
            }
        }
        let stamp = util::iso_from_secs(util::secs_now());
        let stamp = stamp.trim_end_matches('Z').replace('T', " ");
        let line = format!("{stamp} [{}] {level:<5} {message}\n", self.prefix);
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_writes_nothing() {
        let dir = crate::testutil::temp_dir("log");
        let log = Log::new(&dir, false, "abcdef123456");
        log.info("should not appear");
        assert!(!dir.join("Watch.log").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn enabled_appends_with_the_session_prefix() {
        let dir = crate::testutil::temp_dir("log");
        let log = Log::new(&dir, true, "abcdef123456");
        log.info("lock acquired");
        log.hold("ignoring read: player is stopped");
        let text = fs::read_to_string(dir.join("Watch.log")).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("[abcdef] info  lock acquired"), "{text}");
        assert!(text.contains("hold  ignoring read"), "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn caps_an_oversized_log() {
        let dir = crate::testutil::temp_dir("log");
        let path = dir.join("Watch.log");
        fs::write(&path, vec![b'x'; (MAX_BYTES + 1) as usize]).unwrap();
        let log = Log::new(&dir, true, "abcdef");
        log.info("first line of a fresh log");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.len() < 200, "log was not rotated");
        std::fs::remove_dir_all(&dir).ok();
    }
}
