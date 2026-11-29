//! Talking to VLC.
//!
//! The player is driven over its local HTTP interface. Everything here is
//! hand-written on `std::net`: a one-request-per-poll HTTP/1.0 client with
//! hard 400/700 ms timeouts (the old version allowed 2 s per request, which a
//! hung player could stack up), and a status reader that keeps only the five
//! fields this program actually needs.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use crate::config::Config;
use crate::json::Json;
use crate::library::Item;
use crate::win;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(400);
const READ_TIMEOUT: Duration = Duration::from_millis(700);
const WRITE_TIMEOUT: Duration = Duration::from_millis(400);
const MAX_BODY: usize = 4 * 1024 * 1024;

#[derive(Debug, Default, Clone)]
pub struct StatusSnapshot {
    pub state: String,
    pub time: f64,
    pub length: f64,
    pub volume: Option<i64>,
    pub filename: Option<String>,
}

pub struct Vlc {
    port: u16,
    auth: String,
    buf: Vec<u8>,
    /// Only used for the rare de-chunked reply; keeps `request` borrow-friendly.
    body: Vec<u8>,
}

impl Vlc {
    pub fn new(port: u16, password: &str) -> Vlc {
        let token = crate::util::base64(format!(":{password}").as_bytes());
        Vlc {
            port,
            auth: format!("Authorization: Basic {token}"),
            buf: Vec::with_capacity(8192),
            body: Vec::new(),
        }
    }

    /// One status read. Errors are the caller's signal to keep carrying on:
    /// the previous accepted snapshot is still the truth.
    pub fn status(&mut self) -> io::Result<StatusSnapshot> {
        let body = self.request(&[])?;
        Ok(parse_status(body))
    }

    pub fn command(&mut self, command: &str, value: Option<&str>) -> io::Result<()> {
        let mut query: [(&str, &str); 2] = [("command", command), ("val", "")];
        let len = match value {
            Some(v) => {
                query[1].1 = v;
                2
            }
            None => 1,
        };
        self.request(&query[..len]).map(|_| ())
    }

    fn request(&mut self, query: &[(&str, &str)]) -> io::Result<&str> {
        self.buf.clear();
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(READ_TIMEOUT))?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;

        let mut req = String::with_capacity(192);
        req.push_str("GET /requests/status.json");
        if !query.is_empty() {
            req.push('?');
            for (i, (k, v)) in query.iter().enumerate() {
                if i > 0 {
                    req.push('&');
                }
                req.push_str(k);
                req.push('=');
                push_url_encoded(&mut req, v);
            }
        }
        req.push_str(" HTTP/1.0\r\nHost: 127.0.0.1\r\n");
        req.push_str(&self.auth);
        req.push_str("\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes())?;

        let mut chunk = [0u8; 4096];
        let mut header_end: Option<usize> = None;
        let mut content_len: Option<usize> = None;
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    if header_end.is_none() {
                        if let Some(p) = find_sub(&self.buf, b"\r\n\r\n") {
                            header_end = Some(p + 4);
                            content_len = parse_content_length(&self.buf[..p]);
                        }
                    }
                    if let (Some(he), Some(cl)) = (header_end, content_len) {
                        if self.buf.len() >= he + cl {
                            break;
                        }
                    }
                    if self.buf.len() > MAX_BODY {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    break
                }
                Err(e) => return Err(e),
            }
        }

        let he = header_end
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no HTTP headers"))?;
        let head = &self.buf[..he];
        if !head.starts_with(b"HTTP/1.") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not an HTTP response",
            ));
        }
        if head.get(9..12) != Some(b"200") {
            let line = String::from_utf8_lossy(head.split(|b| *b == b'\r').next().unwrap_or(b""));
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                line.trim().to_string(),
            ));
        }

        if contains_ignore_case(head, b"transfer-encoding: chunked") {
            let Vlc { buf, body, .. } = self;
            body.clear();
            dechunk(&buf[he..], body);
            return Ok(std::str::from_utf8(body).unwrap_or(""));
        }

        let end = match content_len {
            Some(cl) => (he + cl).min(self.buf.len()),
            None => self.buf.len(),
        };
        std::str::from_utf8(&self.buf[he..end])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "response was not UTF-8"))
    }
}

/// A loopback port that was free a moment ago. The kernel picks it, so there is
/// no 80-step scan and no dependence on a fixed base port.
pub fn free_port() -> io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

pub fn find_vlc(cfg: &Config) -> Option<PathBuf> {
    if !cfg.vlc_path.is_empty() {
        let p = PathBuf::from(&cfg.vlc_path);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(p) = from_path_env() {
        return Some(p);
    }
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(8);
    if let Some(v) = std::env::var_os("ProgramFiles") {
        candidates.push(
            PathBuf::from(v)
                .join("VideoLAN")
                .join("VLC")
                .join("vlc.exe"),
        );
    }
    if let Some(v) = std::env::var_os("ProgramFiles(x86)") {
        candidates.push(
            PathBuf::from(v)
                .join("VideoLAN")
                .join("VLC")
                .join("vlc.exe"),
        );
    }
    if let Some(v) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(v)
                .join("Programs")
                .join("VideoLAN")
                .join("VLC")
                .join("vlc.exe"),
        );
    }
    for dir in win::vlc_install_dirs() {
        candidates.push(PathBuf::from(dir).join("vlc.exe"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn from_path_env() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("vlc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Launch VLC with the remaining playlist queued, exactly as before, plus the
/// local status port and the resume seek for the first item.
pub fn spawn(
    items: &[Item],
    start_index: usize,
    start_position: f64,
    cfg: &Config,
    port: u16,
    password: &str,
    vlc_path: &PathBuf,
) -> io::Result<Child> {
    let mut cmd = Command::new(vlc_path);
    cmd.arg("--no-one-instance")
        .arg("--no-playlist-enqueue")
        .arg("--extraintf=http")
        .arg("--http-host=127.0.0.1")
        .arg(format!("--http-port={port}"))
        .arg(format!("--http-password={password}"))
        .arg("--play-and-exit")
        .arg("--no-qt-updates-notif")
        .arg("--no-qt-privacy-ask")
        .arg("--qt-continue=0");

    if cfg.fullscreen {
        cmd.arg("--fullscreen");
    }
    if !cfg.audio_language.is_empty() {
        cmd.arg(format!("--audio-language={}", cfg.audio_language));
    }
    if !cfg.subtitle_language.is_empty() {
        cmd.arg(format!("--sub-language={}", cfg.subtitle_language));
    }
    for extra in &cfg.extra_vlc_args {
        if !extra.is_empty() {
            cmd.arg(extra);
        }
    }

    if let Some(first) = items.get(start_index) {
        for (i, item) in items.iter().enumerate().skip(start_index) {
            cmd.arg(&item.path);
            if i == start_index && start_position >= 1.0 {
                cmd.arg(format!(":start-time={}", start_position.floor() as i64));
            }
        }
        if let Some(dir) = first.path.parent() {
            cmd.current_dir(dir);
        }
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()
}

fn parse_status(body: &str) -> StatusSnapshot {
    let mut snap = StatusSnapshot::default();
    let j = match Json::parse(body) {
        Some(j) => j,
        None => return snap,
    };
    if let Some(s) = j.get("state") {
        snap.state = s.as_text().unwrap_or_default().to_ascii_lowercase();
    }
    snap.time = j.get("time").and_then(Json::as_f64).unwrap_or(0.0);
    snap.length = j.get("length").and_then(Json::as_f64).unwrap_or(0.0);
    snap.volume = j
        .get("volume")
        .and_then(Json::as_i64)
        .filter(|v| (0..=512).contains(v));
    snap.filename = j
        .get("information")
        .and_then(|v| v.get("category"))
        .and_then(|v| v.get("meta"))
        .and_then(|v| v.get("filename"))
        .and_then(Json::as_text)
        .filter(|s| !s.is_empty());
    snap
}

fn find_sub(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn contains_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    if haystack.len() < needle.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn parse_content_length(head: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(head).ok()?;
    for line in text.split("\r\n") {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            return rest.trim().parse().ok();
        }
    }
    None
}

/// Decode `Transfer-Encoding: chunked` into a plain body.
fn dechunk(src: &[u8], dst: &mut Vec<u8>) {
    let mut i = 0usize;
    while i < src.len() {
        let line_end = match find_sub(&src[i..], b"\r\n") {
            Some(p) => i + p,
            None => break,
        };
        let size_text = std::str::from_utf8(&src[i..line_end]).unwrap_or("");
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        let size = match usize::from_str_radix(size_text, 16) {
            Ok(n) => n,
            Err(_) => break,
        };
        i = line_end + 2;
        if size == 0 {
            break;
        }
        let end = (i + size).min(src.len());
        dst.extend_from_slice(&src[i..end]);
        i = end + 2; // trailing CRLF
    }
}

fn push_url_encoded(out: &mut String, value: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0xf) as usize] as char);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(
        state: &str,
        time: f64,
        length: f64,
        file: Option<&str>,
        volume: Option<i64>,
    ) -> String {
        let mut s = String::from("{\"state\":\"");
        s.push_str(state);
        s.push_str("\",\"time\":");
        s.push_str(&crate::util::fmt_num(time));
        s.push_str(",\"length\":");
        s.push_str(&crate::util::fmt_num(length));
        if let Some(v) = volume {
            s.push_str(",\"volume\":");
            s.push_str(&v.to_string());
        }
        match file {
            Some(f) => {
                s.push_str(",\"information\":{\"category\":{\"meta\":{\"filename\":\"");
                s.push_str(&crate::util::json_escape(f));
                s.push_str("\"}}}}");
            }
            None => s.push_str(",\"information\":{\"category\":{\"meta\":{}}}"),
        }
        s.push('}');
        s
    }

    #[test]
    fn reads_the_fields_we_need() {
        let snap = parse_status(&status(
            "playing",
            42.0,
            3600.0,
            Some("Show.S01E04.mkv"),
            Some(384),
        ));
        assert_eq!(snap.state, "playing");
        assert_eq!(snap.time, 42.0);
        assert_eq!(snap.length, 3600.0);
        assert_eq!(snap.volume, Some(384));
        assert_eq!(snap.filename.as_deref(), Some("Show.S01E04.mkv"));
    }

    #[test]
    fn missing_fields_degrade_quietly() {
        let snap = parse_status(&status("stopped", 0.0, 0.0, None, None));
        assert_eq!(snap.state, "stopped");
        assert_eq!(snap.time, 0.0);
        assert_eq!(snap.length, 0.0);
        assert_eq!(snap.volume, None);
        assert_eq!(snap.filename, None);
        // Nonsense body: an empty snapshot, never a panic.
        let empty = parse_status("<html>");
        assert_eq!(empty.state, "");
        assert_eq!(empty.filename, None);
    }

    #[test]
    fn volume_outside_the_scale_is_dropped() {
        assert_eq!(
            parse_status(&status("playing", 0.0, 100.0, None, Some(9999))).volume,
            None
        );
        assert_eq!(
            parse_status(&status("playing", 0.0, 100.0, None, Some(0))).volume,
            Some(0)
        );
    }

    #[test]
    fn windows_paths_survive_the_round_trip() {
        let snap = parse_status(&status(
            "playing",
            1.0,
            2.0,
            Some(r"D:\Shows\S01\E01.mkv"),
            None,
        ));
        assert_eq!(snap.filename.as_deref(), Some(r"D:\Shows\S01\E01.mkv"));
        assert_eq!(
            crate::util::basename(snap.filename.as_deref().unwrap()),
            "E01.mkv"
        );
    }

    #[test]
    fn content_length_and_headers() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/json\r\nContent-Length: 123\r\n";
        assert_eq!(parse_content_length(head), Some(123));
        assert!(contains_ignore_case(head, b"content-type: text/json"));
    }

    #[test]
    fn chunked_bodies_are_reassembled() {
        // 0x1c == 28, the exact length of the body below.
        let raw = b"1c\r\n{\"state\":\"playing\",\"time\":1}\r\n0\r\n\r\n";
        let mut out = Vec::new();
        dechunk(raw, &mut out);
        assert_eq!(out, b"{\"state\":\"playing\",\"time\":1}");
        // A body cut short still yields what was there.
        let mut partial = Vec::new();
        dechunk(b"5\r\nhello\r\n", &mut partial);
        assert_eq!(partial, b"hello");
    }

    #[test]
    fn url_encoding_keeps_plus_literal() {
        let mut s = String::new();
        push_url_encoded(&mut s, "+10s");
        assert_eq!(s, "%2B10s");
        let mut t = String::new();
        push_url_encoded(&mut t, "-1m");
        assert_eq!(t, "-1m");
    }
}
