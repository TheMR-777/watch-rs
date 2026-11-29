//! `Watch.state.json`: the single saved pointer ("where we are").
//!
//! Only one writer exists -- [`crate::session`] -- which is why a rejected read
//! can never reach the file. Saves are atomic (write a pid-unique temp file,
//! then rename over the target) and never fatal: a read-only, locked or
//! sync-backed folder must not abort a session.

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::json::Json;
use crate::util;

#[derive(Debug, Clone, Default)]
pub struct State {
    pub file: Option<String>,
    pub position: f64,
    pub length: f64,
    /// VLC's canonical scale (256 = 100%, 128 = 50%, 384 = 150%).
    pub volume: Option<i64>,
    pub watched: Vec<String>,
    pub updated_at: Option<String>,
    pub session_id: Option<String>,
    pub pid: Option<u32>,
}

pub fn state_path(root: &Path) -> PathBuf {
    root.join("Watch.state.json")
}

impl State {
    pub fn load(root: &Path) -> State {
        let mut state = State::default();
        let raw = match util::read_text_file(&state_path(root)) {
            Some(text) => text,
            None => return state,
        };
        let j = match Json::parse(&raw) {
            Some(j) => j,
            None => {
                eprintln!("  warning: saved progress could not be read and will be rebuilt.");
                return state;
            }
        };
        if let Some(v) = j.get("file").and_then(Json::as_text) {
            if !v.is_empty() {
                state.file = Some(v);
            }
        }
        state.position = j
            .get("positionSeconds")
            .and_then(Json::as_f64)
            .unwrap_or(0.0)
            .max(0.0);
        state.length = j
            .get("lengthSeconds")
            .and_then(Json::as_f64)
            .unwrap_or(0.0)
            .max(0.0);
        state.volume = j.get("volume").and_then(Json::as_i64);
        state.watched = j
            .get("watched")
            .map(Json::as_array)
            .unwrap_or_default()
            .iter()
            .filter_map(Json::as_text)
            .filter(|s| !s.is_empty())
            .collect();
        state.updated_at = j.get("updatedAt").and_then(Json::as_text);
        state.session_id = j.get("sessionId").and_then(Json::as_text);
        state.pid = j.get("pid").and_then(Json::as_i64).map(|n| n as u32);
        state
    }

    pub fn clear(&mut self) {
        self.file = None;
        self.position = 0.0;
        self.length = 0.0;
        self.volume = None;
        self.watched.clear();
    }

    pub fn is_watched(&self, name: &str) -> bool {
        self.watched.iter().any(|w| w == name)
    }

    /// Returns true when the name was newly added.
    pub fn add_watched(&mut self, name: &str) -> bool {
        if name.is_empty() || self.is_watched(name) {
            return false;
        }
        self.watched.push(name.to_string());
        true
    }

    /// The single write path for "where we are", used by the session only.
    pub fn set_point(&mut self, name: &str, position: f64, length: f64, volume: Option<i64>) {
        self.file = Some(name.to_string());
        self.position = position.max(0.0);
        self.length = length.max(0.0);
        if let Some(v) = volume {
            self.volume = Some(v);
        }
    }

    pub fn render(&mut self, session_id: &str) -> String {
        self.updated_at = Some(util::now_iso());
        self.session_id = Some(session_id.to_string());
        self.pid = Some(std::process::id());

        let mut s = String::with_capacity(384 + self.watched.len() * 32);
        s.push_str("{\n");
        s.push_str("  \"version\": 1,\n");
        match &self.file {
            Some(f) => {
                let _ = writeln!(s, "  \"file\": \"{}\",", util::json_escape(f));
            }
            None => s.push_str("  \"file\": null,\n"),
        }
        let _ = writeln!(
            s,
            "  \"positionSeconds\": {},",
            util::fmt_num(self.position)
        );
        let _ = writeln!(s, "  \"lengthSeconds\": {},", util::fmt_num(self.length));
        match self.volume {
            Some(v) => {
                let _ = writeln!(s, "  \"volume\": {v},");
            }
            None => s.push_str("  \"volume\": null,\n"),
        }
        if self.watched.is_empty() {
            s.push_str("  \"watched\": [],\n");
        } else {
            s.push_str("  \"watched\": [\n");
            for (i, w) in self.watched.iter().enumerate() {
                let _ = write!(s, "    \"{}\"", util::json_escape(w));
                if i + 1 < self.watched.len() {
                    s.push(',');
                }
                s.push('\n');
            }
            s.push_str("  ],\n");
        }
        let _ = writeln!(
            s,
            "  \"updatedAt\": \"{}\",",
            self.updated_at.as_deref().unwrap_or("")
        );
        let _ = writeln!(s, "  \"sessionId\": \"{}\",", util::json_escape(session_id));
        let _ = writeln!(s, "  \"pid\": {}", self.pid.unwrap_or(0));
        s.push_str("}\n");
        s
    }

    /// Atomic replace. `sync` is used for the final save only: it costs a
    /// flush, so it is not worth doing twice a minute on a network share.
    pub fn save(&mut self, root: &Path, session_id: &str, sync: bool) -> Result<(), String> {
        let payload = self.render(session_id);
        let target = state_path(root);
        let tmp = root.join(format!("Watch.state.json.{}.tmp", std::process::id()));
        let write = || -> std::io::Result<()> {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(payload.as_bytes())?;
            if sync {
                let _ = f.sync_data();
            }
            Ok(())
        };
        if let Err(e) = write() {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "progress could not be saved to {}: {e}",
                target.display()
            ));
        }
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "progress could not be saved to {}: {e}",
                target.display()
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_state_is_empty() {
        let dir = crate::testutil::temp_dir("state");
        let s = State::load(&dir);
        assert_eq!(s.file, None);
        assert_eq!(s.position, 0.0);
        assert_eq!(s.volume, None);
        assert!(s.watched.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn round_trip_and_no_temp_left_behind() {
        let dir = crate::testutil::temp_dir("state");
        let mut s = State::default();
        s.set_point("Show.S01E01.mkv", 123.5, 3600.0, Some(384));
        s.add_watched("Show.S01E01.mkv");
        s.save(&dir, "session-xyz", true).unwrap();

        let loaded = State::load(&dir);
        assert_eq!(loaded.file.as_deref(), Some("Show.S01E01.mkv"));
        assert_eq!(loaded.position, 123.5);
        assert_eq!(loaded.length, 3600.0);
        assert_eq!(loaded.volume, Some(384));
        assert_eq!(loaded.watched.len(), 1);
        assert_eq!(loaded.session_id.as_deref(), Some("session-xyz"));
        assert_eq!(loaded.pid, Some(std::process::id()));

        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn migrates_a_legacy_state_without_volume() {
        let dir = crate::testutil::temp_dir("state");
        std::fs::write(
            dir.join("Watch.state.json"),
            r#"{"version":1,"file":"Show.S01E01.mkv","positionSeconds":100.0,"lengthSeconds":3600.0,"watched":[],"updatedAt":null}"#,
        )
        .unwrap();
        let s = State::load(&dir);
        assert_eq!(s.file.as_deref(), Some("Show.S01E01.mkv"));
        assert_eq!(s.volume, None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn torn_state_is_ignored_not_fatal() {
        let dir = crate::testutil::temp_dir("state");
        std::fs::write(dir.join("Watch.state.json"), "{ not json").unwrap();
        let s = State::load(&dir);
        assert_eq!(s.file, None);
        std::fs::remove_dir_all(&dir).ok();
    }
}
