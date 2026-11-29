//! Small, allocation-conscious helpers: timestamps, display names, glob, base64.
//!
//! Nothing here pulls in a crate. Every routine is on a hot path somewhere
//! (per file, per poll, or per save), so the shapes are deliberately cheap.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Read a small text file the way a Windows tool might have written it.
/// `Set-Content -Encoding UTF8` writes a BOM under Windows PowerShell, and
/// Notepad's "Unicode" is UTF-16; neither may cost us a saved position.
pub fn read_text_file(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(decode_text(&bytes))
}

/// Never fails: undecodable bytes become replacement characters.
pub fn decode_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16_text(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16_text(rest, false);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn utf16_text(bytes: &[u8], little_endian: bool) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    String::from_utf16_lossy(&units)
}

/// Seconds since the Unix epoch, floor for display.
pub fn secs_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `m:ss`, or `h:mm:ss` past an hour. Negative/invalid clamps to zero.
pub fn format_ts(seconds: f64) -> String {
    let total = if seconds.is_finite() && seconds > 0.0 {
        seconds.floor() as i64
    } else {
        0
    };
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h >= 1 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Shortest faithful JSON/blob number: integral values print without `.0`.
pub fn fmt_num(v: f64) -> String {
    if !v.is_finite() {
        return "0".to_string();
    }
    let rounded = (v * 1000.0).round() / 1000.0;
    let mut s = format!("{rounded}");
    if s.contains('.') {
        s = s.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    if s == "-0" {
        s = "0".to_string();
    }
    s
}

/// `S01E05` / `Episode 3` / the stem, truncated past 56 chars.
pub fn pretty_name(file_name: &str) -> String {
    let stem = match file_name.rfind('.') {
        Some(i) if i > 0 => &file_name[..i],
        _ => file_name,
    };
    if let Some((season, ep)) = find_sxxexx(stem) {
        return format!("S{season:02}E{ep:02}");
    }
    if let Some(n) = find_episode(stem) {
        return format!("Episode {n}");
    }
    if stem.chars().count() > 56 {
        let head: String = stem.chars().take(53).collect();
        return format!("{head}...");
    }
    stem.to_string()
}

/// Case-insensitive `S<1-2 digits>E<1-3 digits>` anywhere in the stem.
fn find_sxxexx(s: &str) -> Option<(u32, u32)> {
    let b = s.as_bytes();
    for i in 0..b.len() {
        if b[i] != b'S' && b[i] != b's' {
            continue;
        }
        let ds = i + 1;
        let mut j = ds;
        while j < b.len() && b[j].is_ascii_digit() && j - ds < 2 {
            j += 1;
        }
        if j == ds || j >= b.len() || (b[j] != b'E' && b[j] != b'e') {
            continue;
        }
        let de = j + 1;
        let mut k = de;
        while k < b.len() && b[k].is_ascii_digit() && k - de < 3 {
            k += 1;
        }
        if k == de {
            continue;
        }
        if let (Ok(season), Ok(ep)) = (s[ds..j].parse::<u32>(), s[de..k].parse::<u32>()) {
            return Some((season, ep));
        }
    }
    None
}

/// `(^|separator) E [p [isode]] [separator*] (digits 1-3) ($|separator)`.
fn find_episode(s: &str) -> Option<u32> {
    let b = s.as_bytes();
    for i in 0..b.len() {
        if b[i] != b'E' && b[i] != b'e' {
            continue;
        }
        if i > 0 && !is_separator(b[i - 1]) {
            continue;
        }
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'P' || b[j] == b'p') {
            j += 1;
            if j + 5 <= b.len() && b[j..j + 5].eq_ignore_ascii_case(b"isode") {
                j += 5;
            }
        }
        while j < b.len() && is_separator(b[j]) {
            j += 1;
        }
        let ds = j;
        while j < b.len() && b[j].is_ascii_digit() && j - ds < 3 {
            j += 1;
        }
        if j == ds {
            continue;
        }
        if j < b.len() && !is_separator(b[j]) {
            continue;
        }
        if let Ok(n) = s[ds..j].parse::<u32>() {
            return Some(n);
        }
    }
    None
}

fn is_separator(b: u8) -> bool {
    matches!(
        b,
        b'.' | b'_' | b'-' | b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c
    )
}

/// Case-insensitive PowerShell `-like` glob: `*`, `?`, `[abc]`, `[a-z]`, `[!x]`.
/// Backtracking on `*` is the classic linear-memory algorithm, not recursion.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    let t: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;

    while ti < t.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star = Some((pi, ti));
                    pi += 1;
                    continue;
                }
                '?' => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                '[' => {
                    if let Some((next, matched)) = class_match(&p, pi, t[ti]) {
                        if matched {
                            pi = next;
                            ti += 1;
                            continue;
                        }
                    }
                }
                c if c == t[ti] => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star {
            Some((sp, si)) => {
                pi = sp + 1;
                ti = si + 1;
                star = Some((sp, si + 1));
            }
            None => return false,
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Match one character against a `[...]` class starting at `p[at] == '['`.
/// Returns the index just past `]` plus whether it matched.
fn class_match(p: &[char], at: usize, ch: char) -> Option<(usize, bool)> {
    let mut i = at + 1;
    let negate = i < p.len() && (p[i] == '!' || p[i] == '^');
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            return Some((i + 1, matched != negate));
        }
        first = false;
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            if ch >= p[i] && ch <= p[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if ch == p[i] {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding. Used only for the VLC Basic auth header.
pub fn base64(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// `yyyy-mm-ddThh:mm:ssZ` in UTC, from a Unix timestamp.
pub fn iso_from_secs(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

pub fn now_iso() -> String {
    iso_from_secs(secs_now())
}

/// Parse the `yyyy-mm-ddThh:mm:ss` head of an ISO-8601 stamp as UTC seconds.
/// Fractional seconds and any trailing offset are ignored; the only producers
/// are this program and the previous PowerShell version, both of which wrote UTC.
pub fn iso_to_secs(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |from: usize, to: usize| -> Option<i64> {
        let mut v = 0i64;
        for &c in &b[from..to] {
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10 + (c - b'0') as i64;
        }
        Some(v)
    };
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, se) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    Some(days_from_civil(y, mo as u32, d as u32) * 86_400 + h * 3600 + mi * 60 + se)
}

/// Howard Hinnant's days<->civil algorithms (public domain, no chrono needed).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as i64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// JSON string literal body (no surrounding quotes).
pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Trailing path component of a VLC-reported filename or URL.
pub fn basename(path: &str) -> &str {
    match path.rfind(['\\', '/']) {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        assert_eq!(format_ts(125.0), "2:05");
        assert_eq!(format_ts(3661.0), "1:01:01");
        assert_eq!(format_ts(-10.0), "0:00");
        assert_eq!(format_ts(0.0), "0:00");
    }

    #[test]
    fn pretty_names() {
        assert_eq!(pretty_name("Show.S01E05.mkv"), "S01E05");
        assert_eq!(pretty_name("show.s1e5.mkv"), "S01E05");
        assert_eq!(pretty_name("Show.Episode.03.mkv"), "Episode 3");
        assert_eq!(pretty_name("Show.E03.mkv"), "Episode 3");
        let long = "A".repeat(60);
        assert_eq!(
            pretty_name(&format!("{long}.mkv")),
            format!("{}...", "A".repeat(53))
        );
    }

    #[test]
    fn numbers() {
        assert_eq!(fmt_num(3600.0), "3600");
        assert_eq!(fmt_num(123.456), "123.456");
        assert_eq!(fmt_num(-0.0001), "0");
        assert_eq!(fmt_num(f64::NAN), "0");
    }

    #[test]
    fn globbing() {
        assert!(glob_match("*sample*", "Show.S01E01.sample.mkv"));
        assert!(glob_match("*.TXT", "notes.txt"));
        assert!(!glob_match("*sample*", "Show.S01E01.mkv"));
        assert!(glob_match("S0?E*.mkv", "S01E02.mkv"));
        assert!(glob_match("[st]how*.mkv", "Show.S01E01.mkv"));
        assert!(glob_match("*[0-9].mkv", "x1.mkv"));
        assert!(!glob_match("*[!0-9].mkv", "x1.mkv"));
        assert!(glob_match("*", "anything"));
    }

    #[test]
    fn base64_encoding() {
        assert_eq!(base64(b":secret"), "OnNlY3JldA==");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
    }

    #[test]
    fn iso_roundtrip() {
        let t = 1_700_000_000i64;
        let iso = iso_from_secs(t);
        assert_eq!(iso, "2023-11-14T22:13:20Z");
        assert_eq!(iso_to_secs(&iso), Some(t));
        assert_eq!(iso_to_secs("2023-11-14T22:13:20.1234567Z"), Some(t));
        assert_eq!(iso_to_secs("garbage"), None);
        assert_eq!(
            iso_to_secs(&now_iso()).map(|v| (v - secs_now()).abs() < 5),
            Some(true)
        );
    }

    #[test]
    fn text_decoding_survives_every_bom() {
        assert_eq!(decode_text(b"{\"a\":1}"), "{\"a\":1}");
        // UTF-8 BOM, as Windows PowerShell writes it.
        assert_eq!(decode_text(b"\xEF\xBB\xBF{\"a\":1}"), "{\"a\":1}");
        // Notepad's "Unicode": UTF-16LE with BOM.
        let mut le = vec![0xFF, 0xFE];
        for unit in "{\"a\":1}".encode_utf16() {
            le.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_text(&le), "{\"a\":1}");
        // Invalid UTF-8 must not lose the rest of the file.
        assert!(decode_text(b"{\"a\":\xff}").starts_with("{\"a\":"));
    }

    #[test]
    fn basenames() {
        assert_eq!(basename(r"D:\Movies\Show\E01.mkv"), "E01.mkv");
        assert_eq!(basename("E01.mkv"), "E01.mkv");
        assert_eq!(basename("file:///D:/a/b.mkv"), "b.mkv");
    }
}
