//! `watch` -- folder media player with true resume.
//!
//! Supervises VLC over its local HTTP interface. The player is the player; this
//! process owns two things only: the saved pointer, and the decision of when a
//! read is allowed to move it.

mod config;
mod json;
mod library;
mod lock;
mod log;
mod session;
mod state;
mod util;
mod vlc;
mod win;

#[cfg(test)]
mod testutil;

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use config::Config;
use library::Item;
use log::Log;
use session::Session;
use state::State;

const RESET: &str = "\x1b[0m";
const CYAN: &str = "\x1b[36m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const GRAY: &str = "\x1b[37m";
const DGRAY: &str = "\x1b[90m";

/// Fast poll just after a seek we asked for, so the skip lands promptly.
const FAST_POLL_MS: u64 = 150;
/// Steady-state poll. Half the old 400 ms cadence with better seek response.
const SLOW_POLL_MS: u64 = 500;
/// A position is persisted at most this often, and only when it moved.
const SAVE_EVERY: Duration = Duration::from_secs(2);

fn main() {
    win::init_console();
    let code = run();
    std::process::exit(code);
}

fn run() -> i32 {
    let args = match parse_args() {
        Ok(Action::Help) => {
            print_help();
            return 0;
        }
        Ok(Action::Version) => {
            println!("watch {}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
        Ok(Action::Run(args)) => args,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };

    // `--headless`: re-exec detached, then let the caller's terminal go.
    if args.headless && !win::headless() && is_playback(&args.command) {
        return match spawn_background() {
            Ok(()) => 0,
            Err(message) => {
                eprintln!("{message}");
                1
            }
        };
    }

    match dispatch(&args) {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

struct Args {
    command: String,
    from: Option<String>,
    folder: Option<PathBuf>,
    recursive: bool,
    fullscreen: bool,
    force: bool,
    headless: bool,
}

enum Action {
    Help,
    Version,
    Run(Args),
}

const COMMANDS: [&str; 9] = [
    "play", "status", "reset", "next", "prev", "start", "from", "order", "help",
];

fn parse_args() -> Result<Action, String> {
    let mut positional: Vec<String> = Vec::new();
    let mut folder: Option<PathBuf> = None;
    let mut recursive = false;
    let mut fullscreen = false;
    let mut force = false;
    let mut headless = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        // Windows-style help switches, accepted so old habits keep working.
        if arg.eq_ignore_ascii_case("/?") || arg.eq_ignore_ascii_case("/help") {
            return Ok(Action::Help);
        }
        if arg.starts_with('-') && arg.len() > 1 {
            let body = arg.trim_start_matches('-');
            let (name, inline) = match body.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (body, None),
            };
            match name.to_ascii_lowercase().as_str() {
                "help" | "h" | "?" => return Ok(Action::Help),
                "version" | "v" => return Ok(Action::Version),
                "folder" | "dir" | "d" => {
                    let value = match inline {
                        Some(value) => value,
                        None => args
                            .next()
                            .ok_or_else(|| "--folder needs a path".to_string())?,
                    };
                    folder = Some(PathBuf::from(value));
                }
                "recursive" | "r" => recursive = true,
                "fullscreen" | "f" => fullscreen = true,
                "force" => force = true,
                "headless" | "detach" | "background" => headless = true,
                other => return Err(format!("Unknown option '-{other}'. Try `watch help`.")),
            }
            continue;
        }
        positional.push(arg);
    }

    let mut command = String::from("play");
    let mut from: Option<String> = None;
    let mut i = 0usize;

    if i < positional.len() {
        let first = positional[i].clone();
        let lower = first.to_ascii_lowercase();
        if COMMANDS.contains(&lower.as_str()) {
            command = lower;
            i += 1;
        } else if lower == "menu" {
            return Err(
                "`menu` was removed. Use `watch status` to see the numbered playlist, then `watch from N`."
                    .to_string(),
            );
        } else if looks_like_folder(&first) {
            // watch "D:\Movies\Some Series" menu
            if folder.is_none() {
                folder = Some(PathBuf::from(&first));
            }
            i += 1;
            if i < positional.len() {
                let next = positional[i].to_ascii_lowercase();
                if COMMANDS.contains(&next.as_str()) {
                    command = next;
                    i += 1;
                }
            }
        } else {
            // watch 5 / watch S04E12 / an unknown word, rejected below.
            command = lower;
            i += 1;
        }
    }
    if i < positional.len() {
        from = Some(positional[i].clone());
        i += 1;
    }
    if i < positional.len() {
        return Err(format!("Unexpected argument '{}'.", positional[i]));
    }

    // `watch 5` and `watch S04E12` are shorthand for `watch from ...`.
    if is_sxxexx(&command) || command.bytes().all(|b| b.is_ascii_digit()) {
        if from.is_none() {
            from = Some(command.clone());
        }
        command = "play".to_string();
    }
    if !COMMANDS.contains(&command.as_str()) {
        return Err(format!("Unknown command '{command}'. Try `watch help`."));
    }
    if command == "from" && from.as_deref().unwrap_or("").is_empty() {
        return Err("Usage: watch from <number | SxxExx | filename>".to_string());
    }

    Ok(Action::Run(Args {
        command,
        from,
        folder,
        recursive,
        fullscreen,
        force,
        headless,
    }))
}

fn is_playback(command: &str) -> bool {
    matches!(command, "play" | "next" | "prev" | "start" | "from")
}

fn quiet() -> bool {
    win::headless()
}

/// Start this same program again as a detached process with no console, so the
/// window that launched it can be closed without ending the session. VLC is a
/// separate process, so it is unaffected either way; this keeps the *tracker*
/// alive, which is the part that remembers where you are.
fn spawn_background() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

    let exe = std::env::current_exe().map_err(|e| format!("could not locate this program: {e}"))?;
    let mut last_error = String::new();

    // Prefer breakaway (some terminals put children in a job that dies with
    // them); fall back if the job does not permit it.
    for flags in [
        DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB,
        DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
    ] {
        let mut cmd = Command::new(&exe);
        cmd.args(std::env::args().skip(1))
            .env("WATCH_HEADLESS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags);
        match cmd.spawn() {
            Ok(mut child) => {
                // A refusal (lock held, nothing to play, no VLC) happens in
                // milliseconds; say so instead of reporting a false success.
                thread::sleep(Duration::from_millis(250));
                if let Ok(Some(_)) = child.try_wait() {
                    return Err(
                        "The background session ended immediately. Run `watch status` here, or see Watch.log."
                            .to_string(),
                    );
                }
                println!(
                    "  Running in the background (pid {}). This window can be closed.",
                    child.id()
                );
                println!("  Close VLC to end the session; progress is saved continuously.");
                return Ok(());
            }
            Err(e) => last_error = e.to_string(),
        }
    }
    Err(format!(
        "could not start the background session: {last_error}"
    ))
}

fn looks_like_folder(value: &str) -> bool {
    value.contains('\\') || value.contains('/') || value.contains(':') || Path::new(value).is_dir()
}

fn is_sxxexx(value: &str) -> bool {
    let b = value.as_bytes();
    if b.len() < 3 || (b[0] != b'S' && b[0] != b's') {
        return false;
    }
    let mut i = 1usize;
    let start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == start || i >= b.len() || (b[i] != b'E' && b[i] != b'e') {
        return false;
    }
    i += 1;
    let digits = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    i > digits
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

fn dispatch(args: &Args) -> Result<(), String> {
    if args.command == "help" {
        print_help();
        return Ok(());
    }
    let root = resolve_root(args.folder.as_deref())?;
    let mut cfg = Config::load(&root);
    if args.recursive {
        cfg.recursive = true;
    }
    if args.fullscreen {
        cfg.fullscreen = true;
    }
    // A headless session has no console, so its only trace is the log.
    if quiet() {
        cfg.log = true;
    }
    let session_id = win::random_hex(16);

    if args.command == "status" {
        let items = library::scan(&root, &cfg);
        let state = State::load(&root);
        show_status(&root, &items, &state, &cfg);
        return Ok(());
    }
    if args.command == "reset" {
        return cmd_reset(&root, &cfg, args.force, &session_id);
    }

    let items = library::scan(&root, &cfg);
    if items.is_empty() {
        return Err(format!(
            "No video files found in:\n  {}\nAdd videos, or set recursive=true in Watch.config.json for subfolders.",
            root.display()
        ));
    }
    if args.command == "order" {
        let written = library::write_order(&root, &items)?;
        println!(
            "  Wrote {written} entries to {}",
            library::order_path(&root).display()
        );
        return Ok(());
    }

    let mut state = State::load(&root);
    let start = resolve_start(&items, &state, &cfg, args.from.as_deref(), &args.command)?;
    play(&root, &items, &mut state, &cfg, start, &session_id)
}

fn resolve_root(folder: Option<&Path>) -> Result<PathBuf, String> {
    let base = match folder {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => current_dir()?.join(path),
        None => current_dir()?,
    };
    if !base.is_dir() {
        return Err(format!("Folder not found: {}", base.display()));
    }
    Ok(base)
}

fn current_dir() -> Result<PathBuf, String> {
    std::env::current_dir().map_err(|e| format!("could not read the current folder: {e}"))
}

// ---------------------------------------------------------------------------
// Where to start
// ---------------------------------------------------------------------------

struct Start {
    index: usize,
    position: f64,
    finished: bool,
}

fn saved_index(items: &[Item], state: &State) -> Option<usize> {
    state
        .file
        .as_deref()
        .and_then(|name| library::find_saved(items, name))
}

fn resolve_start(
    items: &[Item],
    state: &State,
    cfg: &Config,
    from: Option<&str>,
    mode: &str,
) -> Result<Start, String> {
    if let Some(query) = from {
        let index = library::find_index(items, query)?
            .ok_or_else(|| format!("Nothing in this folder matches '{query}'."))?;
        return Ok(Start {
            index,
            position: 0.0,
            finished: false,
        });
    }

    let last = items.len() - 1;
    match mode {
        "next" => {
            let current = saved_index(items, state).unwrap_or(0);
            Ok(Start {
                index: (current + 1).min(last),
                position: 0.0,
                finished: false,
            })
        }
        "prev" => {
            let current = saved_index(items, state).unwrap_or(0);
            Ok(Start {
                index: current.saturating_sub(1),
                position: 0.0,
                finished: false,
            })
        }
        "start" => Ok(Start {
            index: 0,
            position: 0.0,
            finished: false,
        }),
        _ => {
            if let Some(current) = saved_index(items, state) {
                if cfg.completed(state.position, state.length) {
                    if current < last {
                        return Ok(Start {
                            index: current + 1,
                            position: 0.0,
                            finished: false,
                        });
                    }
                    return Ok(Start {
                        index: current,
                        position: 0.0,
                        finished: true,
                    });
                }
                let position = (state.position - cfg.resume_rewind).max(0.0);
                return Ok(Start {
                    index: current,
                    position,
                    finished: false,
                });
            }
            Ok(Start {
                index: 0,
                position: 0.0,
                finished: false,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Play
// ---------------------------------------------------------------------------

fn play(
    root: &Path,
    items: &[Item],
    state: &mut State,
    cfg: &Config,
    mut start: Start,
    session_id: &str,
) -> Result<(), String> {
    let log = Log::new(root, cfg.log, session_id);

    if start.finished
        && start.index + 1 == items.len()
        && cfg.completed(state.position, state.length)
    {
        if quiet() {
            log.info("nothing to play: every video in this folder is finished");
            return Ok(());
        }
        println!();
        println!(
            "  {}",
            paint(CYAN, "You have finished every video in this folder.")
        );
        if !ask_yes_no("  Replay from the first one? [y/N]")? {
            return Ok(());
        }
        start = Start {
            index: 0,
            position: 0.0,
            finished: false,
        };
        state.file = Some(items[0].name.clone());
        state.position = 0.0;
        state.length = 0.0;
        let _ = state.save(root, session_id, true);
    }

    let lock = match lock::Lock::acquire(root, session_id, &log) {
        Ok(lock) => lock,
        Err(holder) => {
            log.warn(&format!(
                "another session holds this folder (pid {})",
                holder.pid
            ));
            if quiet() {
                return Ok(());
            }
            println!();
            println!(
                "  {}",
                paint(
                    YELLOW,
                    "Another watch session is already playing this folder."
                )
            );
            let since = if holder.acquired_at.is_empty() {
                "?"
            } else {
                holder.acquired_at.as_str()
            };
            println!("  Held by pid {} since {since}.", holder.pid);
            println!(
                "  Close that session first, or delete {} if it is gone.",
                lock::lock_path(root).display()
            );
            return Ok(());
        }
    };

    if let Err(e) = cfg.ensure_file(root) {
        eprintln!("  warning: {e}");
    }

    let vlc_path = match vlc::find_vlc(cfg) {
        Some(path) => path,
        None => {
            let message = "VLC was not found. Install it from https://www.videolan.org/vlc/ or set vlcPath in Watch.config.json.".to_string();
            log.error(&message);
            return Err(message);
        }
    };
    let port = vlc::free_port()
        .map_err(|e| format!("no free local port for VLC's status interface: {e}"))?;
    let password = win::random_password(16);

    if !quiet() {
        print_banner(root, items, &start, cfg);
    }

    let mut child = match vlc::spawn(
        items,
        start.index,
        start.position,
        cfg,
        port,
        &password,
        &vlc_path,
    ) {
        Ok(child) => child,
        Err(e) => {
            let message = format!("could not start VLC: {e}");
            log.error(&message);
            return Err(message);
        }
    };
    log.info(&format!("vlc pid {}", child.id()));
    let mut api = vlc::Vlc::new(port, &password);
    let mut sess = Session::new(items, state, start.index, start.position);
    log.info(&format!(
        "start: {} @ {:.0}s (length {:.0}s)",
        items[start.index].name, start.position, state.length
    ));

    // Without the status port there is no live tracking, but the intent (start /
    // next / prev / from) is still worth remembering.
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut ready = false;
    while Instant::now() < deadline {
        if exited(&mut child) || win::quit_requested() {
            break;
        }
        if api.status().is_ok() {
            ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(150));
    }

    if !ready {
        if !quiet() {
            println!();
            println!(
                "  {}",
                paint(YELLOW, "Could not reach VLC's status interface. Only the starting point will be saved.")
            );
        }
        log.warn("VLC HTTP interface never became ready");
        let name = items[start.index].name.clone();
        let length = state.length;
        state.set_point(&name, start.position, length, None);
        if let Err(e) = state.save(root, session_id, true) {
            eprintln!("  warning: {e}");
        }
        if !win::quit_requested() {
            wait_for_exit(&mut child, None);
        }
        return Ok(());
    }

    // Restore the saved audio level exactly once, guarded so a later change by
    // the user is never clobbered. VLC's `command=volume` accepts the same
    // canonical value that status reports (256 = 100%), so it round-trips.
    if let Some(volume) = state.volume {
        if (0..=512).contains(&volume) {
            let value = volume.to_string();
            let _ = api.command("volume", Some(&value));
        }
    }

    let mut current = start.index;
    let mut current_pretty = items[current].pretty.clone();
    let mut last_ok = Instant::now();
    let mut last_save = Instant::now();
    let mut saved: (Option<String>, f64) = (state.file.clone(), state.position);
    let mut skipping: Option<f64> = None;
    let mut last_seek: Option<Instant> = None;
    let mut ranges: (f64, Vec<(f64, f64)>) = (f64::NAN, Vec::new());
    let mut fast_until = Instant::now();
    let mut last_hud = Instant::now();

    while !win::quit_requested() && !exited(&mut child) {
        match api.status() {
            Ok(snapshot) => {
                last_ok = Instant::now();
                let poll = session::sync(&mut sess, items, state, cfg, &snapshot, current, &log);

                let previous = current;
                current = poll.index.min(items.len() - 1);
                if current != previous {
                    current_pretty = items[current].pretty.clone();
                    skipping = None;
                }

                // Item changes are banked immediately, not on the next tick.
                if state.file != saved.0 {
                    save_now(state, root, session_id, &log, &mut saved, &mut last_save);
                }

                if poll.playing {
                    // Only a length change can change the resolved ranges.
                    if ranges.0 != state.length {
                        ranges = (state.length, cfg.resolve_ranges(state.length));
                    }
                    let play_time = state.position;
                    let active = ranges
                        .1
                        .iter()
                        .copied()
                        .find(|(s, e)| play_time >= *s && play_time < *e);
                    match active {
                        Some((_, end)) => {
                            let cooldown = last_seek
                                .map_or(true, |t| t.elapsed() > Duration::from_millis(1000));
                            if skipping != Some(end) || cooldown {
                                let delta = ((end - play_time).ceil() as i64).max(1);
                                let value = format!("+{delta}s");
                                if api.command("seek", Some(&value)).is_ok() {
                                    skipping = Some(end);
                                    last_seek = Some(Instant::now());
                                    fast_until = Instant::now() + Duration::from_millis(1200);
                                }
                            }
                        }
                        None => {
                            if let Some(end) = skipping {
                                if play_time >= end {
                                    skipping = None;
                                }
                            }
                        }
                    }
                }

                if win::is_tty() && last_hud.elapsed() >= Duration::from_millis(1000) {
                    last_hud = Instant::now();
                    let line = session::hud_line(
                        current,
                        items.len(),
                        &current_pretty,
                        state.position,
                        state.length,
                        &snapshot.state,
                        !poll.trusted || !sess.seek_confirmed,
                        last_save.elapsed().as_secs(),
                    );
                    let mut out = io::stdout().lock();
                    if win::ansi() {
                        let _ = write!(out, "\r\x1b[K{line}");
                    } else {
                        let _ = write!(out, "\r{line}");
                    }
                    let _ = out.flush();
                }
            }
            Err(_) => {
                // A dying player answers with errors first and exit second.
                fast_until = Instant::now();
                if exited(&mut child) && last_ok.elapsed() > Duration::from_secs(15) {
                    break;
                }
            }
        }

        // Persist on a slow tick, and only when the accepted pointer moved.
        if last_save.elapsed() >= SAVE_EVERY {
            if state.file != saved.0 || (state.position - saved.1).abs() > 0.0005 {
                save_now(state, root, session_id, &log, &mut saved, &mut last_save);
            }
            last_save = Instant::now();
        }

        let interval = if Instant::now() < fast_until {
            FAST_POLL_MS
        } else {
            SLOW_POLL_MS
        };
        thread::sleep(Duration::from_millis(interval));
    }

    // Freeze first: nothing is read here. The last *accepted* snapshot is the
    // truth, so a player that is already dying cannot overwrite a real
    // position with zeros.
    if let Some(file) = state.file.clone() {
        if cfg.completed(state.position, state.length) && state.add_watched(&file) {
            log.info(&format!("watched: {file}"));
        }
    }
    if sess.rejected > 0 {
        log.info(&format!("{} read(s) rejected", sess.rejected));
    }

    if let Err(e) = state.save(root, session_id, true) {
        log.error(&format!("state save failed: {e}"));
        eprintln!("  warning: {e}");
    }

    if !quiet() {
        if win::is_tty() {
            println!();
        }
        println!();
        println!(
            "  {}",
            paint(
                GREEN,
                &format!(
                    "Saved  {}  @ {}",
                    state.file.as_deref().unwrap_or("-"),
                    util::format_ts(state.position)
                )
            )
        );
    }

    // Give a graceful close a moment so the folder lock is not handed over while
    // the old player is still on screen.
    if !win::quit_requested() {
        wait_for_exit(&mut child, Some(Duration::from_secs(4)));
    }
    log.info("quit");
    drop(lock);
    Ok(())
}

fn save_now(
    state: &mut State,
    root: &Path,
    session_id: &str,
    log: &Log,
    saved: &mut (Option<String>, f64),
    last_save: &mut Instant,
) {
    match state.save(root, session_id, false) {
        Ok(()) => {
            saved.0 = state.file.clone();
            saved.1 = state.position;
        }
        Err(e) => {
            log.error(&format!("state save failed: {e}"));
            eprintln!("  warning: {e}");
        }
    }
    *last_save = Instant::now();
}

fn exited(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(Some(_)))
}

fn wait_for_exit(child: &mut Child, timeout: Option<Duration>) -> bool {
    let started = Instant::now();
    loop {
        if exited(child) {
            return true;
        }
        if win::quit_requested() {
            return false;
        }
        if let Some(limit) = timeout {
            if started.elapsed() >= limit {
                return false;
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
}

// ---------------------------------------------------------------------------
// reset
// ---------------------------------------------------------------------------

fn cmd_reset(root: &Path, cfg: &Config, force: bool, session_id: &str) -> Result<(), String> {
    if !force && !ask_yes_no("  Clear saved progress for this folder? [y/N]")? {
        return Ok(());
    }
    if let Some(holder) = lock::read(root) {
        if lock::holder_alive(&holder) {
            println!(
                "  {}",
                paint(
                    YELLOW,
                    &format!(
                        "Note: a session is playing this folder (pid {}). It will save its own position when it exits.",
                        holder.pid
                    )
                )
            );
        }
    }
    let log = Log::new(root, cfg.log, session_id);
    let mut state = State::load(root);
    state.clear();
    state.save(root, session_id, true)?;
    log.info("progress cleared (reset)");
    println!("  Progress cleared. Next open starts at the first video.");
    Ok(())
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

fn paint(code: &str, text: &str) -> String {
    if win::ansi() {
        format!("{code}{text}{RESET}")
    } else {
        text.to_string()
    }
}

fn ask_yes_no(prompt: &str) -> Result<bool, String> {
    print!("{prompt} ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) => Ok(false),
        Ok(_) => Ok(is_yes(&line)),
        Err(e) => Err(format!("could not read input: {e}")),
    }
}

fn is_yes(line: &str) -> bool {
    let answer = line.trim().to_ascii_lowercase();
    answer == "y" || answer == "yes"
}

fn print_banner(root: &Path, items: &[Item], start: &Start, cfg: &Config) {
    let item = &items[start.index];
    println!();
    println!("  {}", paint(CYAN, "WATCH"));
    println!("  {}", paint(DGRAY, &root.display().to_string()));
    println!(
        "  {}",
        paint(
            DGRAY,
            &format!("{} video(s)  ·  sort: {}", items.len(), cfg.sort)
        )
    );
    println!();
    println!(
        "  Now   [{}/{}]  {}",
        start.index + 1,
        items.len(),
        paint(GREEN, &item.pretty)
    );
    println!("        {}", paint(GRAY, &item.name));
    if start.position >= 1.0 {
        println!(
            "  From  {}",
            paint(YELLOW, &util::format_ts(start.position))
        );
    } else {
        println!("  From  {}", paint(YELLOW, "start"));
    }
    if start.index + 1 < items.len() {
        println!(
            "  {}",
            paint(DGRAY, &format!("Next  {}", items[start.index + 1].pretty))
        );
    }
    println!();
    println!(
        "  {}",
        paint(
            DGRAY,
            "VLC is the player. This window saves your place every few seconds."
        )
    );
    println!(
        "  {}",
        paint(DGRAY, "Ctrl-C here saves and exits; VLC keeps playing.")
    );
    println!();
}

fn show_status(root: &Path, items: &[Item], state: &State, cfg: &Config) {
    println!();
    println!("  Library  {}", root.display());
    println!(
        "  Videos   {}   sort={}   recursive={}",
        items.len(),
        cfg.sort,
        cfg.recursive
    );
    if !cfg.skip_ranges.is_empty() {
        let labels: Vec<String> = cfg.skip_ranges.iter().map(config::skip_label).collect();
        println!("  Skip    {}", labels.join(", "));
    }
    let window = cfg.episode_end_window();
    if window > 0.0 {
        println!("  Ending  last {}s count as finished", window as i64);
    }
    if let Some(stamp) = &state.updated_at {
        println!("  Saved    {stamp}");
    }
    if items.is_empty() {
        println!();
        println!("  No video files found in this folder.");
        return;
    }
    println!();
    let current = saved_index(items, state);
    for (i, item) in items.iter().enumerate() {
        let watched = state.is_watched(&item.name);
        let mut mark = " ";
        let mut extra = String::new();
        if watched {
            mark = "v";
        }
        if Some(i) == current {
            mark = ">";
            extra = format!("  @ {}", util::format_ts(state.position));
            if state.length > 0.0 {
                extra.push_str(&format!(" / {}", util::format_ts(state.length)));
            }
        }
        let line = format!(
            "  {mark} {:>3}. {:<8}  {}{}",
            i + 1,
            item.pretty,
            item.rel,
            extra
        );
        if Some(i) == current {
            println!("{}", paint(GREEN, &line));
        } else if watched {
            println!("{}", paint(DGRAY, &line));
        } else {
            println!("{line}");
        }
    }
    println!();
}

const HELP: &str = r#"
  WATCH -- folder media player with true resume (VLC)

  Run `watch` in any folder of videos. Order follows File Explorer's Name
  column (natural sort: E2 before E10). An optional Watch.order.txt pins an
  exact watch order.

  Usage
    watch                     play / resume
    watch status              print the playlist and saved place
    watch reset [--force]     forget the saved place
    watch next                start the following episode
    watch prev                start the previous episode
    watch start               start the first video
    watch from 5              start episode #5
    watch from S04E12         start the matching file
    watch 5                   shorthand for `watch from 5`
    watch order               write Watch.order.txt from the current sort
    watch help

  Options
    --folder <path>, -Folder  operate on another folder
    --recursive, -Recursive   include subfolders
    --fullscreen              start VLC fullscreen
    --force                   do not ask for confirmation (reset)
    --headless                run detached, with no console window; the
                              window you launched from can be closed and the
                              session keeps tracking. Enables Watch.log.
    --version

  Files created in the video folder
    Watch.state.json          last file + timestamp (auto)
    Watch.config.json         settings (written on first play)
    Watch.order.txt           optional explicit order
    Watch.lock                held while a session plays this folder
    Watch.log                 diagnostics, only when "log": true

  Config keys (Watch.config.json)
    sort                  name | modified | created | size | orderfile
    recursive             true to include subfolders
    fullscreen            start VLC fullscreen
    resumeRewindSeconds   back up a few seconds on resume (default 3)
    completeRemainingSec  lower bound for "episode over" (default 45)
    completeRatio         secondary "episode over" ratio (default 0.97)
    audioLanguage         e.g. "eng" or "hin,eng"
    subtitleLanguage      e.g. "eng"
    extraVlcArgs          array of extra VLC switches
    ignorePatterns        glob list skipped in the folder
    skipRanges            array of {start,end} segments auto-skipped per video
    vlcPath               override if VLC is not in the usual place
    log                   true to write Watch.log diagnostics

  Skip ranges (Watch.config.json "skipRanges")
    Each entry { "start": S, "end": E } skips that part of every video.
    start is always written before end.
    *       anchor: start = 0s, end = end of file
    90      seconds from the start
    -45     seconds before the end (great for outros)
    Examples: { "start": "*", "end": 90 }   skips the first 90s of each file.
              { "start": -45, "end": "*" }  skips the last 45s of each file.
    A range that ends at "*" and starts negative is the *tail* of an episode:
    it is also what tells Watch when an episode counts as watched, so the skip
    convention and the "finished" rule are the same declaration. The defaults
    are a head slot (off) and a 45s tail; delete the tail entry for movies.

  Safety rules (why a position is never lost)
    Watch only saves a position read from a player that is actually running the
    file, never from a stopped, still-opening or shutting-down player, and it
    holds your resume point until the seek to it has landed. On exit it saves
    the last accepted position verbatim. One session per folder -- a second
    `watch` on the same folder refuses to start.

  Keys
    VLC's own hotkeys do everything while it is playing (space, arrows, n/p).
    Ctrl-C in this window saves your place and exits.
"#;

fn print_help() {
    println!("{HELP}");
}
