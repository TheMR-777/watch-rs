//! `Watch.config.json`: the same keys, the same defaults and the same
//! skip-range/anchor semantics as the PowerShell version, so an existing config
//! keeps working byte for byte.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use crate::json::Json;
use crate::util;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Anchor {
    /// `*`: 0s when used as a start, end-of-file when used as an end.
    Star,
    Secs(f64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SkipSpec {
    pub start: Anchor,
    pub end: Anchor,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub recursive: bool,
    pub sort: String,
    pub fullscreen: bool,
    pub resume_rewind: f64,
    pub complete_remaining: f64,
    pub complete_ratio: f64,
    pub audio_language: String,
    pub subtitle_language: String,
    pub extra_vlc_args: Vec<String>,
    pub ignore_patterns: Vec<String>,
    pub vlc_path: String,
    pub skip_ranges: Vec<SkipSpec>,
    /// Diagnostic log. Off by default: zero disk I/O in the hot path.
    pub log: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            recursive: false,
            sort: "name".to_string(),
            fullscreen: false,
            resume_rewind: 3.0,
            complete_remaining: 45.0,
            complete_ratio: 0.97,
            audio_language: String::new(),
            subtitle_language: String::new(),
            extra_vlc_args: Vec::new(),
            ignore_patterns: vec!["*sample*".to_string(), "*trailer*".to_string()],
            vlc_path: String::new(),
            // A head slot that is off, and the last 45s declared as the ending.
            // One declaration drives both auto-skip and "this episode is over".
            skip_ranges: vec![
                SkipSpec {
                    start: Anchor::Star,
                    end: Anchor::Secs(0.0),
                },
                SkipSpec {
                    start: Anchor::Secs(-45.0),
                    end: Anchor::Star,
                },
            ],
            log: false,
        }
    }
}

pub fn config_path(root: &Path) -> PathBuf {
    root.join("Watch.config.json")
}

fn anchor_of(value: Option<&Json>) -> Option<Anchor> {
    match value {
        None | Some(Json::Null) => Some(Anchor::Star),
        Some(other) => {
            if other.as_str().is_some_and(|text| text.trim() == "*") {
                return Some(Anchor::Star);
            }
            match other.as_f64() {
                Some(n) if n.is_finite() => Some(Anchor::Secs(n)),
                _ => None, // unparseable -> the whole range is dropped, as before
            }
        }
    }
}

fn strings_of(value: Option<&Json>) -> Vec<String> {
    match value {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::Str(s)) => {
            if s.is_empty() {
                Vec::new()
            } else {
                vec![s.clone()]
            }
        }
        Some(Json::Arr(a)) => a.iter().filter_map(Json::as_text).collect(),
        Some(_) => Vec::new(),
    }
}

impl Config {
    pub fn load(root: &Path) -> Config {
        let mut cfg = Config::default();
        let raw = match util::read_text_file(&config_path(root)) {
            Some(text) => text,
            None => return cfg,
        };
        if let Some(j) = Json::parse(&raw) {
            cfg.overlay(&j);
        }
        cfg
    }

    fn overlay(&mut self, j: &Json) {
        if let Some(v) = j.get("recursive").and_then(Json::as_bool) {
            self.recursive = v;
        }
        if let Some(v) = j.get("sort").and_then(Json::as_text) {
            self.sort = v;
        }
        if let Some(v) = j.get("fullscreen").and_then(Json::as_bool) {
            self.fullscreen = v;
        }
        if let Some(v) = j.get("resumeRewindSeconds").and_then(Json::as_f64) {
            self.resume_rewind = v.max(0.0);
        }
        if let Some(v) = j.get("completeRemainingSec").and_then(Json::as_f64) {
            self.complete_remaining = v;
        }
        if let Some(v) = j.get("completeRatio").and_then(Json::as_f64) {
            self.complete_ratio = v;
        }
        if let Some(v) = j.get("audioLanguage").and_then(Json::as_text) {
            self.audio_language = v;
        }
        if let Some(v) = j.get("subtitleLanguage").and_then(Json::as_text) {
            self.subtitle_language = v;
        }
        if j.get("extraVlcArgs").is_some() {
            self.extra_vlc_args = strings_of(j.get("extraVlcArgs"));
        }
        if j.get("ignorePatterns").is_some() {
            self.ignore_patterns = strings_of(j.get("ignorePatterns"));
        }
        if let Some(v) = j.get("vlcPath").and_then(Json::as_text) {
            self.vlc_path = v;
        }
        if let Some(v) = j.get("log").and_then(Json::as_bool) {
            self.log = v;
        }
        if let Some(arr) = j.get("skipRanges").map(Json::as_array) {
            let mut ranges = Vec::with_capacity(arr.len());
            for spec in arr {
                let start = anchor_of(spec.get("start"));
                let end = anchor_of(spec.get("end"));
                if let (Some(start), Some(end)) = (start, end) {
                    ranges.push(SkipSpec { start, end });
                }
            }
            self.skip_ranges = ranges;
        }
    }

    /// Seconds of the declared tail range (`{ start: -45, end: "*" }` -> 45).
    pub fn tail_trim_seconds(&self) -> f64 {
        for spec in &self.skip_ranges {
            if spec.end != Anchor::Star {
                continue;
            }
            if let Anchor::Secs(n) = spec.start {
                if n < 0.0 {
                    return -n;
                }
            }
        }
        0.0
    }

    /// How much of the end counts as "this episode is over".
    pub fn episode_end_window(&self) -> f64 {
        self.tail_trim_seconds().max(self.complete_remaining)
    }

    pub fn completed(&self, position: f64, length: f64) -> bool {
        if !(length > 0.0) {
            return false;
        }
        let window = self.episode_end_window();
        if window > 0.0 && (length - position) <= window {
            return true;
        }
        let ratio = if self.complete_ratio > 0.0 {
            self.complete_ratio
        } else {
            0.97
        };
        (position / length) >= ratio
    }

    /// Concrete `[start, end)` ranges for a file of `length` seconds, sorted.
    pub fn resolve_ranges(&self, length: f64) -> Vec<(f64, f64)> {
        let mut out = Vec::with_capacity(self.skip_ranges.len());
        for spec in &self.skip_ranges {
            let start = resolve_anchor(spec.start, length, true);
            let end = resolve_anchor(spec.end, length, false);
            let (start, end) = match (start, end) {
                (Some(s), Some(e)) => (s, e),
                _ => continue,
            };
            if !(end > start) {
                continue;
            }
            if length > 0.0 && start >= length {
                continue;
            }
            out.push((start, end));
        }
        out.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        out
    }

    /// The config as it is written on first play. Key order is deliberate and
    /// matches the PowerShell version, with `start` always before `end`.
    pub fn to_json(&self) -> String {
        let mut s = String::with_capacity(768);
        s.push_str("{\n");
        s.push_str("  \"version\": 1,\n");
        let _ = writeln!(s, "  \"recursive\": {},", self.recursive);
        let _ = writeln!(s, "  \"sort\": \"{}\",", util::json_escape(&self.sort));
        let _ = writeln!(s, "  \"fullscreen\": {},", self.fullscreen);
        let _ = writeln!(
            s,
            "  \"resumeRewindSeconds\": {},",
            util::fmt_num(self.resume_rewind)
        );
        let _ = writeln!(
            s,
            "  \"completeRemainingSec\": {},",
            util::fmt_num(self.complete_remaining)
        );
        let _ = writeln!(
            s,
            "  \"completeRatio\": {},",
            util::fmt_num(self.complete_ratio)
        );
        let _ = writeln!(
            s,
            "  \"audioLanguage\": \"{}\",",
            util::json_escape(&self.audio_language)
        );
        let _ = writeln!(
            s,
            "  \"subtitleLanguage\": \"{}\",",
            util::json_escape(&self.subtitle_language)
        );
        write_string_array(&mut s, "extraVlcArgs", &self.extra_vlc_args);
        write_string_array(&mut s, "ignorePatterns", &self.ignore_patterns);
        let _ = writeln!(
            s,
            "  \"vlcPath\": \"{}\",",
            util::json_escape(&self.vlc_path)
        );
        s.push_str("  \"skipRanges\": [\n");
        for (i, spec) in self.skip_ranges.iter().enumerate() {
            s.push_str("    { \"start\": ");
            push_anchor(&mut s, spec.start);
            s.push_str(", \"end\": ");
            push_anchor(&mut s, spec.end);
            s.push_str(" }");
            if i + 1 < self.skip_ranges.len() {
                s.push(',');
            }
            s.push('\n');
        }
        s.push_str("  ],\n");
        let _ = writeln!(s, "  \"log\": {}", self.log);
        s.push_str("}\n");
        s
    }

    /// Write the file only when it does not exist yet (as before).
    pub fn ensure_file(&self, root: &Path) -> Result<(), String> {
        let path = config_path(root);
        if path.exists() {
            return Ok(());
        }
        fs::write(&path, self.to_json())
            .map_err(|e| format!("could not write {}: {e}", path.display()))
    }
}

fn resolve_anchor(anchor: Anchor, length: f64, is_start: bool) -> Option<f64> {
    match anchor {
        Anchor::Star => Some(if is_start { 0.0 } else { length }),
        Anchor::Secs(n) if n < 0.0 => {
            if length <= 0.0 {
                None
            } else {
                Some(length + n)
            }
        }
        Anchor::Secs(n) => Some(n),
    }
}

fn push_anchor(s: &mut String, anchor: Anchor) {
    match anchor {
        Anchor::Star => s.push_str("\"*\""),
        Anchor::Secs(n) => s.push_str(&util::fmt_num(n)),
    }
}

fn write_string_array(s: &mut String, key: &str, values: &[String]) {
    if values.is_empty() {
        let _ = writeln!(s, "  \"{key}\": [],");
        return;
    }
    let _ = writeln!(s, "  \"{key}\": [");
    for (i, v) in values.iter().enumerate() {
        let _ = write!(s, "    \"{}\"", util::json_escape(v));
        if i + 1 < values.len() {
            s.push(',');
        }
        s.push('\n');
    }
    s.push_str("  ],\n");
}

/// Human-readable skip label, identical to `Format-SkipRangeLabel`.
pub fn skip_label(spec: &SkipSpec) -> String {
    let side = |a: Anchor, is_start: bool| -> String {
        match a {
            Anchor::Star => {
                if is_start {
                    "start".to_string()
                } else {
                    "end".to_string()
                }
            }
            Anchor::Secs(n) if n < 0.0 => format!("end{}s", n as i64),
            Anchor::Secs(n) => format!("{}s", n as i64),
        }
    };
    format!("{} -> {}", side(spec.start, true), side(spec.end, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_declares_a_45s_tail() {
        let cfg = Config::default();
        assert_eq!(cfg.tail_trim_seconds(), 45.0);
        assert_eq!(cfg.episode_end_window(), 45.0);
        // start is written before end, in every range
        let json = cfg.to_json();
        assert!(json.find("\"start\"").unwrap() < json.find("\"end\"").unwrap());
    }

    #[test]
    fn tail_detection_rules() {
        let mut cfg = Config {
            skip_ranges: vec![SkipSpec {
                start: Anchor::Star,
                end: Anchor::Secs(90.0),
            }],
            ..Config::default()
        };
        assert_eq!(cfg.tail_trim_seconds(), 0.0);
        cfg.skip_ranges = vec![SkipSpec {
            start: Anchor::Star,
            end: Anchor::Star,
        }];
        assert_eq!(cfg.tail_trim_seconds(), 0.0);
        cfg.skip_ranges = vec![SkipSpec {
            start: Anchor::Secs(-90.0),
            end: Anchor::Star,
        }];
        cfg.complete_remaining = 10.0;
        assert_eq!(cfg.episode_end_window(), 90.0);
        cfg.complete_remaining = 45.0;
        assert_eq!(cfg.episode_end_window(), 90.0);
    }

    #[test]
    fn epilogue_window_still_uses_the_ratio_fallback() {
        let cfg = Config {
            complete_remaining: 5.0,
            complete_ratio: 0.97,
            skip_ranges: vec![],
            ..Config::default()
        };
        assert_eq!(cfg.episode_end_window(), 5.0);
        assert!(cfg.completed(3500.0, 3600.0));
        assert!(!cfg.completed(100.0, 3600.0));
        assert!(!cfg.completed(100.0, 0.0));
    }

    #[test]
    fn default_tail_marks_the_episode_end() {
        let cfg = Config::default();
        assert!(cfg.completed(2575.0, 2619.0));
        assert!(!cfg.completed(2500.0, 2619.0));
    }

    #[test]
    fn skip_ranges_are_resolved_and_sorted() {
        let cfg = Config {
            skip_ranges: vec![
                SkipSpec {
                    start: Anchor::Secs(600.0),
                    end: Anchor::Secs(660.0),
                },
                SkipSpec {
                    start: Anchor::Star,
                    end: Anchor::Secs(90.0),
                },
                SkipSpec {
                    start: Anchor::Star,
                    end: Anchor::Secs(0.0),
                }, // no-op, dropped
                SkipSpec {
                    start: Anchor::Secs(600.0),
                    end: Anchor::Secs(500.0),
                }, // inverted, dropped
            ],
            ..Config::default()
        };
        let r = cfg.resolve_ranges(1000.0);
        assert_eq!(r, vec![(0.0, 90.0), (600.0, 660.0)]);
        assert!(cfg.resolve_ranges(0.0).iter().all(|(s, e)| e > s));
    }

    #[test]
    fn negative_anchor_needs_a_known_length() {
        let cfg = Config {
            skip_ranges: vec![SkipSpec {
                start: Anchor::Secs(-30.0),
                end: Anchor::Star,
            }],
            ..Config::default()
        };
        assert_eq!(cfg.resolve_ranges(1000.0), vec![(970.0, 1000.0)]);
        assert!(cfg.resolve_ranges(0.0).is_empty());
    }

    #[test]
    fn reads_an_existing_powershell_config() {
        let dir = crate::testutil::temp_dir("cfg");
        std::fs::write(
            dir.join("Watch.config.json"),
            r#"{ "version":1, "recursive":true, "sort":"name", "completeRemainingSec":12,
                 "skipRanges":[{"start":-45,"end":"*"}], "extraVlcArgs":"--no-osd" }"#,
        )
        .unwrap();
        let cfg = Config::load(&dir);
        assert!(cfg.recursive);
        assert_eq!(cfg.complete_remaining, 12.0);
        assert_eq!(cfg.extra_vlc_args, vec!["--no-osd".to_string()]);
        assert_eq!(cfg.episode_end_window(), 45.0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn labels_match_the_original() {
        assert_eq!(
            skip_label(&SkipSpec {
                start: Anchor::Star,
                end: Anchor::Secs(0.0)
            }),
            "start -> 0s"
        );
        assert_eq!(
            skip_label(&SkipSpec {
                start: Anchor::Star,
                end: Anchor::Secs(90.0)
            }),
            "start -> 90s"
        );
        assert_eq!(
            skip_label(&SkipSpec {
                start: Anchor::Secs(-30.0),
                end: Anchor::Star
            }),
            "end-30s -> end"
        );
    }
}
