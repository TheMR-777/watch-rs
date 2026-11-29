//! Folder scan, Explorer-native ordering, order file and query matching.
//!
//! Ordering is `StrCmpLogicalW` -- the exact comparator File Explorer uses for
//! its Name column -- so `E2` sorts before `E10`. Each sort key is converted to
//! UTF-16 once during the scan; the sort itself never allocates.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::config::Config;
use crate::util;
use crate::win;

const VIDEO_EXTS: [&str; 15] = [
    "mkv", "mp4", "avi", "mov", "m4v", "wmv", "webm", "ts", "m2ts", "mpg", "mpeg", "flv", "ogm",
    "ogv", "iso",
];

const MAX_DEPTH: usize = 64;

#[derive(Debug)]
pub struct Item {
    pub path: PathBuf,
    pub name: String,
    /// Path relative to the library root (display + secondary sort key).
    pub rel: String,
    pub length: u64,
    pub modified: SystemTime,
    pub created: SystemTime,
    pub order_key: u32,
    pub pretty: String,
    /// `rel` as a NUL-terminated UTF-16 buffer for StrCmpLogicalW.
    wide: Vec<u16>,
}

impl Item {
    fn new(
        root: &Path,
        path: PathBuf,
        name: String,
        length: u64,
        modified: SystemTime,
        created: SystemTime,
        order_key: u32,
    ) -> Item {
        let rel = match path.strip_prefix(root) {
            Ok(r) if r.as_os_str().is_empty() => name.clone(),
            Ok(r) => r.to_string_lossy().into_owned(),
            Err(_) => name.clone(),
        };
        let mut wide: Vec<u16> = rel.encode_utf16().collect();
        wide.push(0);
        let pretty = util::pretty_name(&name);
        Item {
            path,
            name,
            rel,
            length,
            modified,
            created,
            order_key,
            pretty,
            wide,
        }
    }

    pub fn is(&self, other: &str) -> bool {
        self.name == other
    }

    /// A pathless item for policy tests.
    #[cfg(test)]
    pub fn stub(name: &str) -> Item {
        Item::new(
            Path::new(""),
            PathBuf::from(name),
            name.to_string(),
            0,
            SystemTime::UNIX_EPOCH,
            SystemTime::UNIX_EPOCH,
            u32::MAX,
        )
    }
}

pub fn order_path(root: &Path) -> PathBuf {
    root.join("Watch.order.txt")
}

/// Leaf filename -> position from `Watch.order.txt` (first mention wins).
fn read_order_map(root: &Path) -> Vec<(String, u32)> {
    let raw = match util::read_text_file(&order_path(root)) {
        Some(text) => text,
        None => return Vec::new(),
    };
    let mut map: Vec<(String, u32)> = Vec::new();
    let mut next = 0u32;
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let leaf = util::basename(t);
        if leaf.is_empty() || map.iter().any(|(k, _)| k.eq_ignore_ascii_case(leaf)) {
            continue;
        }
        map.push((leaf.to_string(), next));
        next += 1;
    }
    map
}

fn is_video(name: &str) -> bool {
    let ext = match name.rfind('.') {
        Some(i) if i > 0 => &name[i + 1..],
        _ => return false,
    };
    VIDEO_EXTS.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

fn excluded(name: &str, cfg: &Config) -> bool {
    let b = name.as_bytes();
    if name.len() >= 6 && b[..6].eq_ignore_ascii_case(b"watch.") {
        return true;
    }
    cfg.ignore_patterns
        .iter()
        .any(|p| !p.is_empty() && util::glob_match(p, name))
}

fn walk(
    dir: &Path,
    root: &Path,
    cfg: &Config,
    out: &mut Vec<Item>,
    order: &[(String, u32)],
    depth: usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if file_type.is_dir() {
            if cfg.recursive {
                walk(&path, root, cfg, out, order, depth + 1);
            }
            continue;
        }
        // is_file() is false for symlinks/junctions: never traverse them.
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_video(&name) || excluded(&name, cfg) {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let order_key = order
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&name))
            .map(|(_, v)| *v)
            .unwrap_or(u32::MAX);
        out.push(Item::new(
            root,
            path,
            name,
            meta.len(),
            meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            meta.created().unwrap_or(SystemTime::UNIX_EPOCH),
            order_key,
        ));
    }
}

pub fn scan(root: &Path, cfg: &Config) -> Vec<Item> {
    let mut items = Vec::with_capacity(64);
    let order = read_order_map(root);
    walk(root, root, cfg, &mut items, &order, 0);

    let mut sort = cfg.sort.to_ascii_lowercase();
    // A present order file pins the order whenever the folder is sorted by name.
    if !order.is_empty() && sort == "name" {
        sort = "orderfile".to_string();
    }

    let natural = |a: &Item, b: &Item| win::natural_cmp(&a.wide, &b.wide);
    match sort.as_str() {
        "modified" => items.sort_by(|a, b| a.modified.cmp(&b.modified).then_with(|| natural(a, b))),
        "created" => items.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| natural(a, b))),
        "size" => items.sort_by(|a, b| a.length.cmp(&b.length).then_with(|| natural(a, b))),
        "orderfile" => {
            items.sort_by(|a, b| a.order_key.cmp(&b.order_key).then_with(|| natural(a, b)))
        }
        _ => items.sort_by(natural),
    }
    items
}

/// Case-insensitive Windows path equality, treating `/` and `\` alike, without
/// allocating: `to_string_lossy` borrows whenever the path is valid UTF-8.
fn same_path(a: &str, b: &str) -> bool {
    let mut left = a.bytes();
    let mut right = b.bytes();
    loop {
        let (la, rb) = (left.next(), right.next());
        match (la, rb) {
            (None, None) => return true,
            (Some(l), Some(r)) => {
                let l = if l == b'/' { b'\\' } else { l };
                let r = if r == b'/' { b'\\' } else { r };
                if !l.eq_ignore_ascii_case(&r) {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// Bind a VLC-reported path/filename to an item.
///
/// A reported absolute path is authoritative, because two seasons can hold two
/// files with the same leaf name. Only when VLC reports a path we do not know
/// (the file was moved or renamed mid-session) does this fall back to the leaf
/// name. Deliberately no fragment matching: a live read must never guess.
pub fn bind_read(items: &[Item], reported: &str, current: usize) -> Option<usize> {
    let leaf = util::basename(reported);
    if reported.len() > leaf.len() {
        if let Some(item) = items.get(current) {
            if same_path(&item.path.to_string_lossy(), reported) {
                return Some(current);
            }
        }
        if let Some(i) = items
            .iter()
            .position(|it| same_path(&it.path.to_string_lossy(), reported))
        {
            return Some(i);
        }
    }
    if items.get(current).is_some_and(|it| it.is(leaf)) {
        return Some(current);
    }
    items.iter().position(|it| it.is(leaf))
}

/// Resolve a user query: 1-based index, exact name, then case-insensitive
/// fragment over both the filename and the pretty name.
pub fn find_index(items: &[Item], query: &str) -> Result<Option<usize>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(None);
    }
    if q.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = q.parse::<usize>() {
            if n >= 1 && n <= items.len() {
                return Ok(Some(n - 1));
            }
        }
    }
    if let Some(i) = items.iter().position(|it| it.name == q) {
        return Ok(Some(i));
    }
    let needle = q.to_ascii_lowercase();
    let mut hits: Vec<usize> = Vec::new();
    for (i, it) in items.iter().enumerate() {
        if it.name.to_ascii_lowercase().contains(&needle)
            || it.pretty.to_ascii_lowercase().contains(&needle)
        {
            hits.push(i);
        }
    }
    match hits.len() {
        0 => Ok(None),
        1 => Ok(Some(hits[0])),
        n => Err(format!(
            "From '{query}' matched {n} files. Be more specific."
        )),
    }
}

/// Same, but for the saved pointer: exact, then a unique fragment so a renamed
/// episode can still be recovered instead of falling back to the first file.
pub fn find_saved(items: &[Item], name: &str) -> Option<usize> {
    if let Some(i) = items.iter().position(|it| it.name == name) {
        return Some(i);
    }
    let needle = name.to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    let mut hit = None;
    for (i, it) in items.iter().enumerate() {
        if it.name.to_ascii_lowercase().contains(&needle)
            || it.pretty.to_ascii_lowercase() == needle
        {
            if hit.is_some() {
                return None;
            }
            hit = Some(i);
        }
    }
    hit
}

pub fn write_order(root: &Path, items: &[Item]) -> Result<usize, String> {
    let path = order_path(root);
    let mut s = String::with_capacity(items.len() * 32 + 160);
    s.push_str("# Watch order. One filename per line. Lines starting with # are ignored.\n");
    s.push_str("# Files not listed still play, after these, in Explorer name order.\n");
    for it in items {
        s.push_str(&it.name);
        s.push('\n');
    }
    fs::write(&path, s).map_err(|e| format!("could not write {}: {e}", path.display()))?;
    Ok(items.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str, names: &[&str]) -> PathBuf {
        let dir = crate::testutil::temp_dir(tag);
        for n in names {
            fs::write(dir.join(n), b"x").unwrap();
        }
        dir
    }

    #[test]
    fn explorer_natural_order_and_filters() {
        let dir = fixture(
            "lib",
            &[
                "Show.S01E02.mkv",
                "Show.S01E01.mkv",
                "Show.S01E10.mkv",
                "Show.S01E03.mkv",
                "sample.mkv",
                "trailer.mp4",
                "notes.txt",
                "Watch.state.json",
            ],
        );
        let cfg = Config::default();
        let items = scan(&dir, &cfg);
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Show.S01E01.mkv",
                "Show.S01E02.mkv",
                "Show.S01E03.mkv",
                "Show.S01E10.mkv"
            ]
        );
        assert_eq!(items[0].pretty, "S01E01");

        let lax = Config {
            ignore_patterns: vec![],
            ..Config::default()
        };
        assert_eq!(scan(&dir, &lax).len(), 6);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn lookups() {
        let dir = fixture(
            "find",
            &["Show.S01E01.mkv", "Show.S01E02.mkv", "Show.S01E10.mkv"],
        );
        let items = scan(&dir, &Config::default());
        assert_eq!(find_index(&items, "2").unwrap(), Some(1));
        assert_eq!(find_index(&items, "S01E10").unwrap(), Some(2));
        assert_eq!(find_index(&items, "E02").unwrap(), Some(1));
        assert_eq!(find_index(&items, "ZZZ").unwrap(), None);
        assert_eq!(find_index(&items, "Show.S01E01.mkv").unwrap(), Some(0));
        assert!(find_index(&items, "Show").is_err());
        assert_eq!(find_saved(&items, "Show.S01E02.mkv"), Some(1));
        assert_eq!(find_saved(&items, "show.s01e02.mkv"), Some(1));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn order_file_pins_the_sequence() {
        let dir = fixture("order", &["a.mkv", "b.mkv", "c.mkv"]);
        fs::write(order_path(&dir), "# pinned\nc.mkv\n# skip\na.mkv\n").unwrap();
        let items = scan(&dir, &Config::default());
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["c.mkv", "a.mkv", "b.mkv"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn recursive_scan_and_binding() {
        let dir = crate::testutil::temp_dir("rec");
        fs::create_dir_all(dir.join("Season 1")).unwrap();
        fs::create_dir_all(dir.join("Season 2")).unwrap();
        fs::write(dir.join("Season 1/E01.mkv"), b"x").unwrap();
        fs::write(dir.join("Season 2/E01.mkv"), b"x").unwrap();
        let cfg = Config {
            recursive: true,
            ..Config::default()
        };
        let items = scan(&dir, &cfg);
        assert_eq!(items.len(), 2);
        let second = items[1].path.to_string_lossy().into_owned();
        assert_eq!(bind_read(&items, &second, 0), Some(1));
        // Same leaf name, bare report: keep the item we believe is playing.
        assert_eq!(bind_read(&items, "E01.mkv", 1), Some(1));
        assert_eq!(bind_read(&items, "nothing.mkv", 0), None);
        // Highlighted paths may use either separator and any case.
        let mixed = items[0]
            .path
            .to_string_lossy()
            .replace('\\', "/")
            .to_uppercase();
        assert_eq!(bind_read(&items, &mixed, 1), Some(0));
        std::fs::remove_dir_all(&dir).ok();
    }
}
