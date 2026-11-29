//! The only `unsafe` in the program: eight Win32 calls, hand-declared.
//!
//! `StrCmpLogicalW` gives Explorer's exact Name-column ordering. Process
//! creation times make the folder lock immune to pid reuse. The console calls
//! switch on UTF-8 + ANSI (for colour and one-line HUD erasing) and install a
//! Ctrl-C handler so a final save still happens.

use std::cmp::Ordering;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering as Atomic};

type Handle = *mut c_void;
type Bool = i32;

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const STD_OUTPUT_HANDLE: u32 = u32::MAX - 11; // (DWORD)-11
const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
const CP_UTF8: u32 = 65001;
const HKEY_LOCAL_MACHINE: usize = 0x8000_0002;
const KEY_READ: u32 = 0x2_0019;
const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FileTime {
    low: u32,
    high: u32,
}

#[link(name = "shlwapi")]
extern "system" {
    fn StrCmpLogicalW(a: *const u16, b: *const u16) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetConsoleMode(handle: Handle, mode: *mut u32) -> Bool;
    fn SetConsoleMode(handle: Handle, mode: u32) -> Bool;
    fn GetStdHandle(which: u32) -> Handle;
    fn SetConsoleOutputCP(code: u32) -> Bool;
    fn SetConsoleCP(code: u32) -> Bool;
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(u32) -> Bool>,
        add: Bool,
    ) -> Bool;
    fn OpenProcess(access: u32, inherit: Bool, pid: u32) -> Handle;
    fn GetProcessTimes(
        h: Handle,
        creation: *mut FileTime,
        exit: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> Bool;
    fn CloseHandle(h: Handle) -> Bool;
}

#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(key: Handle, sub: *const u16, options: u32, sam: u32, out: *mut Handle)
        -> i32;
    fn RegQueryValueExW(
        key: Handle,
        name: *const u16,
        reserved: *mut u32,
        kind: *mut u32,
        data: *mut u8,
        len: *mut u32,
    ) -> i32;
    fn RegCloseKey(key: Handle) -> i32;
}

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptGenRandom(algorithm: Handle, buffer: *mut u8, len: u32, flags: u32) -> i32;
}

/// Explorer's natural comparison over pre-encoded UTF-16 keys.
pub fn natural_cmp(a: &[u16], b: &[u16]) -> Ordering {
    let r = unsafe { StrCmpLogicalW(a.as_ptr(), b.as_ptr()) };
    match r.cmp(&0) {
        Ordering::Less => Ordering::Less,
        Ordering::Greater => Ordering::Greater,
        Ordering::Equal => Ordering::Equal,
    }
}

pub fn wide_z(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

static ANSI: AtomicBool = AtomicBool::new(false);
static TTY: AtomicBool = AtomicBool::new(false);
static QUIT: AtomicBool = AtomicBool::new(false);
static HEADLESS: AtomicBool = AtomicBool::new(false);

/// True inside the detached worker: no console, no HUD, no prompts.
pub fn headless() -> bool {
    HEADLESS.load(Atomic::Relaxed)
}

pub fn ansi() -> bool {
    ANSI.load(Atomic::Relaxed)
}

pub fn is_tty() -> bool {
    TTY.load(Atomic::Relaxed)
}

pub fn quit_requested() -> bool {
    QUIT.load(Atomic::Relaxed)
}

unsafe extern "system" fn ctrl_handler(kind: u32) -> Bool {
    match kind {
        // CTRL_C_EVENT, CTRL_BREAK_EVENT: let the loop save and bow out.
        0 | 1 => {
            QUIT.store(true, Atomic::SeqCst);
            1
        }
        _ => 0,
    }
}

/// UTF-8 console, ANSI sequences, Ctrl-C handled. Failure is never fatal.
pub fn init_console() {
    HEADLESS.store(
        std::env::var_os("WATCH_HEADLESS").is_some(),
        Atomic::Relaxed,
    );
    let tty = !headless() && std::io::IsTerminal::is_terminal(&std::io::stdout());
    TTY.store(tty, Atomic::Relaxed);
    unsafe {
        SetConsoleOutputCP(CP_UTF8);
        SetConsoleCP(CP_UTF8);
        if tty {
            let handle = GetStdHandle(STD_OUTPUT_HANDLE);
            let mut mode = 0u32;
            if !handle.is_null() && GetConsoleMode(handle, &mut mode) != 0 {
                if SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0 {
                    ANSI.store(true, Atomic::Relaxed);
                }
            }
        }
        SetConsoleCtrlHandler(Some(ctrl_handler), 1);
    }
}

/// Creation time of a live process, in Unix seconds. `None` means "not running
/// or not ours to see".
pub fn process_created_secs(pid: u32) -> Option<i64> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        CloseHandle(handle);
        if ok == 0 {
            return None;
        }
        let ticks = ((creation.high as u64) << 32) | creation.low as u64;
        // FILETIME is 100ns units since 1601-01-01.
        Some((ticks / 10_000_000) as i64 - 11_644_473_600)
    }
}

/// RFC4122-style hex token from the OS CSPRNG (no `rand` crate).
pub fn random_hex(len: usize) -> String {
    let mut bytes = vec![0u8; (len + 1) / 2];
    let ok = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        ) == 0
    };
    if !ok {
        // Degenerate fallback: still unique enough for a per-session id.
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ ((std::process::id() as u64) << 32);
        let mut x = seed | 1;
        for b in bytes.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
    }
    let mut out = String::with_capacity(len);
    for b in bytes {
        out.push(char::from_digit((b >> 4) as u32, 16).unwrap_or('0'));
        out.push(char::from_digit((b & 0xf) as u32, 16).unwrap_or('0'));
    }
    out.truncate(len);
    out
}

/// Password for VLC's local HTTP interface: 16 alphanumerics, always quotable.
pub fn random_password(len: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let raw = random_hex(len * 2);
    let mut out = String::with_capacity(len);
    for chunk in raw.as_bytes().chunks(2).take(len) {
        let hi = (chunk[0] as char).to_digit(16).unwrap_or(0) as usize;
        let lo = chunk
            .get(1)
            .and_then(|c| (*c as char).to_digit(16))
            .unwrap_or(0) as usize;
        out.push(ALPHABET[(hi * 16 + lo) % ALPHABET.len()] as char);
    }
    out
}

/// `InstallDir` from `HKLM\SOFTWARE\VideoLAN\VLC` (checked both views).
pub fn vlc_install_dirs() -> Vec<String> {
    let mut out = Vec::new();
    for sub in [
        "SOFTWARE\\VideoLAN\\VLC",
        "SOFTWARE\\WOW6432Node\\VideoLAN\\VLC",
    ] {
        if let Some(dir) = read_install_dir(sub) {
            out.push(dir);
        }
    }
    out
}

fn read_install_dir(sub: &str) -> Option<String> {
    let sub_w = wide_z(sub);
    let name_w = wide_z("InstallDir");
    let mut key: Handle = std::ptr::null_mut();
    unsafe {
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE as Handle,
            sub_w.as_ptr(),
            0,
            KEY_READ,
            &mut key,
        ) != 0
        {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len: u32 = (buf.len() * 2) as u32;
        let mut kind: u32 = 0;
        let rc = RegQueryValueExW(
            key,
            name_w.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            buf.as_mut_ptr() as *mut u8,
            &mut len,
        );
        RegCloseKey(key);
        if rc != 0 {
            return None;
        }
        let units = ((len as usize) / 2).min(buf.len());
        let text = String::from_utf16_lossy(&buf[..units]);
        let text = text.trim_end_matches('\0').trim().to_string();
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_ordering_matches_explorer() {
        let k = |s: &str| wide_z(s);
        assert_eq!(
            natural_cmp(&k("Show.S01E02.mkv"), &k("Show.S01E10.mkv")),
            Ordering::Less
        );
        assert_eq!(
            natural_cmp(&k("Show.S01E10.mkv"), &k("Show.S01E02.mkv")),
            Ordering::Greater
        );
        assert_eq!(natural_cmp(&k("a.mkv"), &k("a.mkv")), Ordering::Equal);
    }

    #[test]
    fn process_identity_of_self() {
        let created = process_created_secs(std::process::id()).expect("own creation time");
        let now = crate::util::secs_now();
        assert!(created <= now && now - created < 86_400);
        // A pid that cannot exist is indistinguishable from an exited process.
        assert_eq!(process_created_secs(u32::MAX - 1), None);
    }

    #[test]
    fn random_tokens_are_well_formed() {
        let a = random_hex(16);
        let b = random_hex(16);
        assert_eq!(a.len(), 16);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        let p = random_password(16);
        assert_eq!(p.len(), 16);
        assert!(p.bytes().all(|c| c.is_ascii_alphanumeric()));
    }
}
