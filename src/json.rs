//! A small, strict-enough JSON reader.
//!
//! This replaces `ConvertFrom-Json`. It is used for exactly three shapes of
//! document, all of them small: `Watch.config.json`, `Watch.state.json` (which
//! may have been written by the old PowerShell version) and VLC's
//! `requests/status.json`. Parsing is iterative-bounded (depth 32), never
//! panics, and treats malformed input as "absent" so a torn file can never
//! abort a session.

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

static EMPTY: &[Json] = &[];

impl Json {
    pub fn parse(input: &str) -> Option<Json> {
        let mut p = Parser {
            b: input.as_bytes(),
            i: 0,
        };
        p.ws();
        p.value(0)
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(map) => map.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Strings, numbers and booleans as text -- tolerant, like PowerShell.
    pub fn as_text(&self) -> Option<String> {
        match self {
            Json::Str(s) => Some(s.clone()),
            Json::Num(n) => Some(crate::util::fmt_num(*n)),
            Json::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(n) if n.is_finite() => Some(*n),
            Json::Str(s) => s.trim().parse::<f64>().ok(),
            Json::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        self.as_f64().map(|f| f as i64)
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            Json::Num(n) => Some(*n != 0.0),
            Json::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" | "1" => Some(true),
                "false" | "no" | "off" | "0" | "" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn as_array(&self) -> &[Json] {
        match self {
            Json::Arr(a) => a,
            _ => EMPTY,
        }
    }
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn value(&mut self, depth: u8) -> Option<Json> {
        if depth > 32 {
            return None;
        }
        self.ws();
        match self.peek()? {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => self.string().map(Json::Str),
            b't' => self.literal(b"true").then_some(Json::Bool(true)),
            b'f' => self.literal(b"false").then_some(Json::Bool(false)),
            b'n' => self.literal(b"null").then_some(Json::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    fn literal(&mut self, word: &[u8]) -> bool {
        if self.b.len() >= self.i + word.len() && &self.b[self.i..self.i + word.len()] == word {
            self.i += word.len();
            true
        } else {
            false
        }
    }

    fn number(&mut self) -> Option<Json> {
        let start = self.i;
        while self.i < self.b.len()
            && matches!(
                self.b[self.i],
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
            )
        {
            self.i += 1;
        }
        if self.i == start {
            return None;
        }
        // SAFETY-free: the scanned window is pure ASCII by construction.
        std::str::from_utf8(&self.b[start..self.i])
            .ok()?
            .parse::<f64>()
            .ok()
            .map(Json::Num)
    }

    fn string(&mut self) -> Option<String> {
        if self.peek()? != b'"' {
            return None;
        }
        self.i += 1;
        let mut out = String::new();
        loop {
            let c = self.peek()?;
            self.i += 1;
            match c {
                b'"' => return Some(out),
                b'\\' => {
                    let esc = self.peek()?;
                    self.i += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&hi) {
                                // Surrogate pair: expect \uXXXX low half.
                                if self.literal(b"\\u") {
                                    let lo = self.hex4()?;
                                    if (0xDC00..0xE000).contains(&lo) {
                                        0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                                    } else {
                                        0xFFFD
                                    }
                                } else {
                                    0xFFFD
                                }
                            } else {
                                hi
                            };
                            out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                        }
                        _ => return None,
                    }
                }
                _ => {
                    // Copy the (possibly multi-byte) character verbatim.
                    let start = self.i - 1;
                    let len = utf8_len(c);
                    let end = (start + len).min(self.b.len());
                    out.push_str(std::str::from_utf8(&self.b[start..end]).ok()?);
                    self.i = end;
                }
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        if self.i + 4 > self.b.len() {
            return None;
        }
        let mut v = 0u32;
        for k in 0..4 {
            let c = self.b[self.i + k];
            let d = (c as char).to_digit(16)?;
            v = v * 16 + d;
        }
        self.i += 4;
        Some(v)
    }

    fn array(&mut self, depth: u8) -> Option<Json> {
        self.i += 1; // '['
        let mut out = Vec::new();
        self.ws();
        if self.peek()? == b']' {
            self.i += 1;
            return Some(Json::Arr(out));
        }
        loop {
            out.push(self.value(depth + 1)?);
            self.ws();
            match self.peek()? {
                b',' => {
                    self.i += 1;
                }
                b']' => {
                    self.i += 1;
                    return Some(Json::Arr(out));
                }
                _ => return None,
            }
        }
    }

    fn object(&mut self, depth: u8) -> Option<Json> {
        self.i += 1; // '{'
        let mut out = Vec::new();
        self.ws();
        if self.peek()? == b'}' {
            self.i += 1;
            return Some(Json::Obj(out));
        }
        loop {
            self.ws();
            let key = self.string()?;
            self.ws();
            if self.peek()? != b':' {
                return None;
            }
            self.i += 1;
            let value = self.value(depth + 1)?;
            out.push((key, value));
            self.ws();
            match self.peek()? {
                b',' => {
                    self.i += 1;
                }
                b'}' => {
                    self.i += 1;
                    return Some(Json::Obj(out));
                }
                _ => return None,
            }
        }
    }
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_scalars_and_nesting() {
        let j = Json::parse(
            r#"{"state":"playing","time":42,"length":3600.5,"volume":384,
                "information":{"category":{"meta":{"filename":"D:\\Shows\\E01.mkv"}}}}"#,
        )
        .unwrap();
        assert_eq!(j.get("state").unwrap().as_str(), Some("playing"));
        assert_eq!(j.get("time").unwrap().as_f64(), Some(42.0));
        assert_eq!(j.get("length").unwrap().as_f64(), Some(3600.5));
        let name = j
            .get("information")
            .and_then(|v| v.get("category"))
            .and_then(|v| v.get("meta"))
            .and_then(|v| v.get("filename"))
            .and_then(Json::as_str);
        assert_eq!(name, Some(r"D:\Shows\E01.mkv"));
    }

    #[test]
    fn tolerates_numeric_strings_and_escapes() {
        let j = Json::parse(r#"{"time":"123","s":"a\"b\/c\u00e9\ud83d\ude00","b":true,"n":null}"#)
            .unwrap();
        assert_eq!(j.get("time").unwrap().as_f64(), Some(123.0));
        assert_eq!(j.get("s").unwrap().as_str(), Some("a\"b/cé😀"));
        assert_eq!(j.get("b").unwrap().as_bool(), Some(true));
        assert_eq!(j.get("n").unwrap().as_text(), None);
    }

    #[test]
    fn rejects_garbage_without_panicking() {
        assert!(Json::parse("{ not json").is_none());
        assert!(Json::parse("").is_none());
        assert!(Json::parse(&"[".repeat(200)).is_none());
        assert_eq!(Json::parse("[]").unwrap().as_array().len(), 0);
        assert_eq!(Json::parse("{}").unwrap().get("x").is_some(), false);
    }

    #[test]
    fn arrays_of_objects() {
        let j = Json::parse(r#"{"skipRanges":[{"start":"*","end":0},{"start":-45,"end":"*"}]}"#)
            .unwrap();
        let ranges = j.get("skipRanges").unwrap().as_array();
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[1].get("start").unwrap().as_f64(), Some(-45.0));
        assert_eq!(ranges[1].get("end").unwrap().as_str(), Some("*"));
    }
}
