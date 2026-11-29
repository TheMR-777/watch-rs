//! The reason a saved position is never lost.
//!
//! Only a read that *proves* playback may move the saved pointer:
//!
//! * **trusted read** -- state is playing/paused, the length is known, the
//!   clock is in range and the filename resolves. Anything else is ignored, so
//!   the stopped/zero payload VLC returns while shutting down can no longer
//!   overwrite a real position with zeros.
//! * **item change** -- the outgoing item is banked as watched from its own
//!   last accepted snapshot, then the new item starts fresh.
//! * **launch seek** -- until the playhead is seen at (or running past) the
//!   position we asked VLC to start at, the state holds that position.
//!   Deliberately on a read count, not a timer: a cold disk may take 30 s.
//! * **implausible rewind** -- a same-item jump back to ~0 that we never asked
//!   for is the classic teardown artifact, so it is refused.
//!
//! This is a direct port of the PowerShell policy, so existing state files and
//! existing expectations carry over unchanged.

use std::fmt::Write as _;

use crate::config::Config;
use crate::library::{self, Item};
use crate::log::Log;
use crate::state::State;
use crate::util;
use crate::vlc::StatusSnapshot;

/// How far a read may sit below the banked value and still count as landed.
const POSITION_TOLERANCE: f64 = 2.0;
/// A same-item jump below this is never banked as progress on its own.
const MIN_PLAUSIBLE_REWIND: f64 = 2.0;
/// Per item, to keep Watch.log readable.
const MAX_REJECT_LOG: u32 = 20;

#[derive(Debug, Clone)]
pub struct Read {
    pub index: usize,
    pub name: String,
    pub time: f64,
    pub length: f64,
    pub volume: Option<i64>,
    pub trusted: bool,
    pub reason: String,
}

/// What one poll told us, in the terms the play loop needs.
pub struct Poll {
    pub index: usize,
    pub trusted: bool,
    pub playing: bool,
}

impl Read {
    /// Interpret one VLC payload. `fallback` is the item we currently believe
    /// is playing, used when the filename cannot be resolved.
    pub fn from_snapshot(items: &[Item], snap: &StatusSnapshot, fallback: usize) -> Read {
        let fallback = fallback.min(items.len().saturating_sub(1));
        let reported = snap.filename.as_deref().unwrap_or("");
        let (index, resolved) = if reported.is_empty() {
            (fallback, false)
        } else {
            match library::bind_read(items, reported, fallback) {
                Some(i) => (i, true),
                None => (fallback, false),
            }
        };
        let name = items.get(index).map(|i| i.name.clone()).unwrap_or_default();

        let running = matches!(snap.state.as_str(), "playing" | "paused");
        let plausible = snap.length > 0.0 && snap.time >= 0.0 && snap.time <= snap.length + 1.0;
        let reason = if !resolved {
            "no filename in status".to_string()
        } else if !running {
            if snap.state.is_empty() {
                "player reports no state".to_string()
            } else {
                format!("player is {}", snap.state)
            }
        } else if !plausible {
            format!(
                "implausible clock ({:.1}s of {:.1}s)",
                snap.time, snap.length
            )
        } else {
            String::new()
        };

        Read {
            index,
            name,
            time: snap.time,
            length: snap.length,
            volume: snap.volume,
            trusted: reason.is_empty(),
            reason,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Accepted {
    pub name: String,
    pub position: f64,
    pub length: f64,
}

pub struct Session {
    pub current_index: usize,
    pub launch_position: f64,
    pub seek_confirmed: bool,
    pub allow_backward: bool,
    pub prev_trusted_at: f64,
    pub rejected: u32,
    pub accepted: Accepted,
}

impl Session {
    pub fn new(items: &[Item], state: &State, index: usize, position: f64) -> Session {
        let name = items.get(index).map(|i| i.name.clone()).unwrap_or_default();
        let length = if state.file.as_deref() == Some(name.as_str()) {
            state.length
        } else {
            0.0
        };
        Session {
            current_index: index,
            launch_position: position,
            seek_confirmed: position < MIN_PLAUSIBLE_REWIND,
            allow_backward: false,
            prev_trusted_at: -1.0,
            rejected: 0,
            accepted: Accepted {
                name,
                position,
                length,
            },
        }
    }

    /// The single writer of "where we are". Nothing else moves the pointer.
    fn accept(&mut self, state: &mut State, read: &Read) {
        state.set_point(&read.name, read.time, read.length, read.volume);
        self.accepted = Accepted {
            name: read.name.clone(),
            position: read.time,
            length: read.length,
        };
    }

    /// Returns true when the saved pointer advanced.
    pub fn update(&mut self, read: &Read, state: &mut State, cfg: &Config, log: &Log) -> bool {
        let same_item = read.index == self.current_index && read.name == self.accepted.name;

        if !same_item {
            // The tracked item is done: bank it from its own last snapshot.
            if self.accepted.length > 0.0
                && cfg.completed(self.accepted.position, self.accepted.length)
            {
                if state.add_watched(&self.accepted.name) {
                    log.info(&format!("watched: {}", self.accepted.name));
                }
            }
            log.info(&format!("now: {}", read.name));
            self.current_index = read.index;
            self.launch_position = 0.0;
            self.seek_confirmed = true;
            self.allow_backward = false;
            self.prev_trusted_at = -1.0;
            self.rejected = 0;
            self.accept(state, read);
            return true;
        }

        if !self.seek_confirmed {
            let landed = read.time >= self.launch_position - POSITION_TOLERANCE;
            let running = read.time >= MIN_PLAUSIBLE_REWIND
                && self.prev_trusted_at >= 0.0
                && read.time > self.prev_trusted_at + 0.5;
            self.prev_trusted_at = read.time;
            if !(landed || running) {
                let msg = format!(
                    "holding resume point {:.0}s (player reports {:.1}s)",
                    self.launch_position, read.time
                );
                self.reject(log, &msg);
                return false;
            }
            self.seek_confirmed = true;
        } else {
            self.prev_trusted_at = read.time;
            if read.time < MIN_PLAUSIBLE_REWIND
                && self.accepted.position > 30.0
                && !self.allow_backward
            {
                let msg = format!(
                    "ignoring jump to {:.1}s from {:.0}s",
                    read.time, self.accepted.position
                );
                self.reject(log, &msg);
                return false;
            }
        }

        self.allow_backward = false;
        self.accept(state, read);
        true
    }

    fn reject(&mut self, log: &Log, reason: &str) {
        self.rejected += 1;
        if self.rejected <= MAX_REJECT_LOG {
            log.hold(reason);
        }
    }

    pub fn reject_untrusted(&mut self, log: &Log, reason: &str) {
        self.reject(log, &format!("ignoring read: {reason}"));
    }
}

/// One poll of VLC folded into the session. The returned index is what the
/// skip-range monitor and the HUD follow.
pub fn sync(
    session: &mut Session,
    items: &[Item],
    state: &mut State,
    cfg: &Config,
    snap: &StatusSnapshot,
    fallback: usize,
    log: &Log,
) -> Poll {
    let read = Read::from_snapshot(items, snap, fallback);
    let playing = snap.state == "playing";
    if !read.trusted {
        session.reject_untrusted(log, &read.reason);
        return Poll {
            index: read.index,
            trusted: false,
            playing,
        };
    }
    session.update(&read, state, cfg, log);
    Poll {
        index: read.index,
        trusted: true,
        playing,
    }
}

/// One HUD line: position, percentage, filled bar, player state.
pub fn hud_line(
    index: usize,
    count: usize,
    pretty: &str,
    position: f64,
    length: f64,
    state: &str,
    hold: bool,
    saved_ago: u64,
) -> String {
    let pct = if length > 0.0 {
        (100.0 * position / length).floor() as i64
    } else {
        0
    };
    let pct = pct.clamp(0, 100);
    const WIDTH: usize = 24;
    let filled = ((WIDTH as f64 * pct as f64 / 100.0).round() as usize).min(WIDTH);
    let mut bar = String::with_capacity(WIDTH);
    for _ in 0..filled {
        bar.push('#');
    }
    for _ in filled..WIDTH {
        bar.push('-');
    }
    let st = if state.is_empty() { "..." } else { state };
    let st = if hold {
        format!("{st} hold")
    } else {
        st.to_string()
    };
    let mut line = String::with_capacity(160);
    let _ = write!(
        line,
        "[{}/{}] {}  {} / {}  {:>3}%  [{}]  {}   saved {}s ago",
        index + 1,
        count,
        pretty,
        util::format_ts(position),
        util::format_ts(length),
        pct,
        bar,
        st,
        saved_ago
    );
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fx {
        items: Vec<Item>,
        state: State,
        session: Session,
        cfg: Config,
        log: Log,
    }

    fn fx(
        names: &[&str],
        file: Option<&str>,
        position: f64,
        length: f64,
        volume: Option<i64>,
        launch: f64,
    ) -> Fx {
        let items: Vec<Item> = names.iter().map(|n| Item::stub(n)).collect();
        let mut state = State::default();
        state.set_point(file.unwrap_or(""), position, length, volume);
        if file.is_none() {
            state.file = None;
        }
        let session = Session::new(&items, &state, 0, launch);
        Fx {
            items,
            state,
            session,
            cfg: Config::default(),
            log: Log::disabled(),
        }
    }

    fn snap(
        state: &str,
        time: f64,
        length: f64,
        file: Option<&str>,
        volume: Option<i64>,
    ) -> StatusSnapshot {
        StatusSnapshot {
            state: state.to_string(),
            time,
            length,
            volume,
            filename: file.map(|f| f.to_string()),
        }
    }

    impl Fx {
        fn sync(&mut self, s: StatusSnapshot, fallback: usize) -> Poll {
            super::sync(
                &mut self.session,
                &self.items,
                &mut self.state,
                &self.cfg,
                &s,
                fallback,
                &self.log,
            )
        }
    }

    const ITEMS: [&str; 2] = ["Show.S01E04.mkv", "Show.S01E05.mkv"];

    #[test]
    fn ignores_the_stopped_payload_that_used_to_wipe_the_position() {
        let mut f = fx(&ITEMS, Some(ITEMS[0]), 1234.0, 2619.0, Some(384), 1234.0);
        f.sync(snap("stopped", 0.0, 0.0, None, None), 0);
        assert_eq!(f.state.position, 1234.0);
        assert_eq!(f.state.length, 2619.0);
        assert_eq!(f.state.file.as_deref(), Some(ITEMS[0]));
        assert_eq!(f.state.volume, Some(384));
        assert_eq!(f.session.rejected, 1);
    }

    #[test]
    fn ignores_a_stopped_read_after_tracking_has_started() {
        let mut f = fx(&ITEMS, Some(ITEMS[0]), 100.0, 2619.0, None, 0.0);
        f.sync(snap("playing", 100.0, 2619.0, Some(ITEMS[0]), None), 0);
        assert_eq!(f.state.position, 100.0);
        f.sync(snap("stopped", 0.0, 0.0, None, None), 0);
        assert_eq!(f.state.position, 100.0);
        assert_eq!(f.state.length, 2619.0);
    }

    #[test]
    fn holds_the_resume_point_while_the_seek_is_in_flight() {
        let mut f = fx(&ITEMS, Some(ITEMS[0]), 600.0, 2619.0, None, 600.0);
        f.sync(snap("playing", 0.0, 2619.0, Some(ITEMS[0]), None), 0);
        assert_eq!(f.state.position, 600.0);
        assert!(!f.session.seek_confirmed);
        f.sync(snap("playing", 601.0, 2619.0, Some(ITEMS[0]), None), 0);
        assert_eq!(f.state.position, 601.0);
        assert!(f.session.seek_confirmed);
    }

    #[test]
    fn holds_the_resume_point_however_long_the_seek_takes() {
        let mut f = fx(&ITEMS, Some(ITEMS[0]), 1500.0, 2619.0, None, 1500.0);
        for _ in 0..40 {
            f.sync(snap("playing", 0.0, 2619.0, Some(ITEMS[0]), None), 0);
        }
        assert_eq!(f.state.position, 1500.0);
        f.sync(snap("playing", 1503.0, 2619.0, Some(ITEMS[0]), None), 0);
        assert_eq!(f.state.position, 1503.0);
    }

    #[test]
    fn tracks_a_genuinely_fresh_start_from_zero() {
        let mut f = fx(&ITEMS, Some(ITEMS[0]), 0.0, 2619.0, None, 0.0);
        f.sync(snap("playing", 3.0, 2619.0, Some(ITEMS[0]), None), 0);
        assert_eq!(f.state.position, 3.0);
    }

    #[test]
    fn ignores_a_jump_back_to_zero_nobody_asked_for() {
        let mut f = fx(&ITEMS, Some(ITEMS[0]), 0.0, 2619.0, None, 0.0);
        f.sync(snap("playing", 1500.0, 2619.0, Some(ITEMS[0]), None), 0);
        assert_eq!(f.state.position, 1500.0);
        f.sync(snap("playing", 0.4, 2619.0, Some(ITEMS[0]), None), 0);
        assert_eq!(f.state.position, 1500.0);
    }

    #[test]
    fn banks_a_jump_back_that_the_user_asked_for() {
        let mut f = fx(&ITEMS, Some(ITEMS[0]), 0.0, 2619.0, None, 0.0);
        f.sync(snap("playing", 1500.0, 2619.0, Some(ITEMS[0]), None), 0);
        f.session.allow_backward = true;
        f.sync(snap("playing", 12.0, 2619.0, Some(ITEMS[0]), None), 0);
        assert_eq!(f.state.position, 12.0);
    }

    #[test]
    fn follows_the_playlist_to_the_next_item() {
        let mut f = fx(&ITEMS, Some(ITEMS[0]), 100.0, 2619.0, None, 0.0);
        f.sync(snap("playing", 40.0, 2619.0, Some(ITEMS[0]), None), 0);
        let idx = f
            .sync(snap("playing", 0.0, 2617.0, Some(ITEMS[1]), None), 0)
            .index;
        assert_eq!(idx, 1);
        assert_eq!(f.state.file.as_deref(), Some(ITEMS[1]));
        assert_eq!(f.state.position, 0.0);
        assert_eq!(f.state.length, 2617.0);
    }

    #[test]
    fn banks_a_finished_episode_as_watched() {
        let mut f = fx(&ITEMS, Some(ITEMS[0]), 0.0, 2619.0, None, 0.0);
        f.sync(snap("playing", 2615.0, 2619.0, Some(ITEMS[0]), None), 0);
        f.sync(snap("playing", 0.0, 2617.0, Some(ITEMS[1]), None), 0);
        assert!(f.state.is_watched(ITEMS[0]));
    }

    #[test]
    fn does_not_resurrect_a_zeroed_position_through_the_snapshot() {
        let mut f = fx(&ITEMS, Some(ITEMS[0]), 900.0, 2619.0, None, 900.0);
        f.sync(snap("stopped", 0.0, 0.0, None, None), 0);
        assert_eq!(f.session.accepted.position, 900.0);
        assert!(f.state.watched.is_empty());
        assert_eq!(f.state.file.as_deref(), Some(ITEMS[0]));
    }

    #[test]
    fn clears_the_rejected_counter_when_the_item_changes() {
        let mut f = fx(&ITEMS, Some(ITEMS[0]), 100.0, 2619.0, None, 0.0);
        f.sync(snap("stopped", 0.0, 0.0, None, None), 0);
        assert_eq!(f.session.rejected, 1);
        f.sync(snap("playing", 0.0, 2617.0, Some(ITEMS[1]), None), 1);
        assert_eq!(f.session.rejected, 0);
    }

    #[test]
    fn mirrors_volume_only_when_the_payload_reports_it() {
        let mut f = fx(&ITEMS, None, 0.0, 0.0, None, 0.0);
        f.sync(snap("playing", 42.0, 3600.0, Some(ITEMS[1]), Some(384)), 0);
        assert_eq!(f.state.volume, Some(384));
        assert_eq!(f.state.position, 42.0);

        let mut g = fx(&ITEMS, None, 0.0, 0.0, Some(256), 0.0);
        g.sync(snap("playing", 42.0, 3600.0, Some(ITEMS[1]), None), 0);
        assert_eq!(g.state.volume, Some(256));
    }

    #[test]
    fn trust_gate_table() {
        let items: Vec<Item> = ITEMS.iter().map(|n| Item::stub(n)).collect();
        let cases = [
            (
                snap("playing", 42.0, 3600.0, Some(ITEMS[0]), None),
                true,
                0usize,
            ),
            (snap("paused", 100.0, 3600.0, Some(ITEMS[0]), None), true, 0),
            (snap("stopped", 0.0, 0.0, None, None), false, 0),
            (snap("playing", 0.0, 0.0, Some(ITEMS[0]), None), false, 0),
            (
                snap("playing", 9000.0, 3600.0, Some(ITEMS[0]), None),
                false,
                0,
            ),
            (snap("playing", 42.0, 3600.0, None, None), false, 0),
            (snap("playing", 0.0, 2619.0, Some(ITEMS[0]), None), true, 0),
            (snap("playing", 5.0, 100.0, Some(ITEMS[1]), None), true, 1),
        ];
        for (snapshot, trusted, index) in cases {
            let read = Read::from_snapshot(&items, &snapshot, 0);
            assert_eq!(read.trusted, trusted, "{snapshot:?}");
            assert_eq!(read.index, index, "{snapshot:?}");
        }
        let read = Read::from_snapshot(&items, &snap("playing", 42.0, 3600.0, None, None), 0);
        assert_eq!(read.reason, "no filename in status");
    }

    #[test]
    fn hud_shows_progress() {
        let line = hud_line(0, 4, "S01E01", 0.0, 100.0, "playing", false, 2);
        assert!(line.starts_with("[1/4] S01E01  0:00 / 1:40    0%"));
        assert!(line.contains("saved 2s ago"));
        assert!(hud_line(0, 4, "x", 50.0, 100.0, "playing", true, 0).contains("hold"));
    }
}
