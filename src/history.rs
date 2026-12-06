// SPDX-FileCopyrightText: 2026 Lorena Jiménez, Luis Liñán
// SPDX-License-Identifier: MIT

//! Each Listener's listening history.
//!
//! A [`Play`] is one Listener hearing one Entry. It starts when the Entry loads (or the Listener
//! connects to `/stream` during it) and ends with a [`Reason`]; it is appended as one JSON line, in
//! the field names of Spotify's extended streaming history, to `<dir>/<name>.jsonl`, which only
//! that Listener can download.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::radio::Clock;
use crate::state::Entry;

/// Plays shorter than this, in milliseconds, aren't recorded.
const MIN_MS: u64 = 1000;

/// Why a Play ended, with the names Spotify's extended streaming history uses.
#[derive(Clone, Copy, Debug)]
pub enum Reason {
    /// The Entry finished.
    TrackDone,
    /// A Listener moved to the next Entry.
    FwdBtn,
    /// A Listener moved to the previous Entry or restarted this one.
    BackBtn,
    /// A Listener jumped to another Entry or removed this one.
    EndPlay,
    /// The Listener disconnected.
    Logout,
}

/// What the history records of a Song.
#[derive(Clone, Debug)]
pub struct Track {
    /// The Song's video ID.
    video_id: String,
    /// The Song's title.
    title: String,
    /// The first Artist.
    artist: Option<String>,
    /// The Album.
    album: Option<String>,
    /// Who added the Entry.
    added_by: Option<String>,
}

/// Takes what the history records from an [`Entry`].
impl From<&Entry> for Track {
    fn from(e: &Entry) -> Self {
        Self {
            video_id: e.video_id.clone(),
            title: e.title.clone(),
            artist: e.artists.first().cloned(),
            album: e.album.clone(),
            added_by: e.added_by.clone(),
        }
    }
}

/// One Listener hearing the current Track so far.
struct Play {
    /// Seconds heard before `since`.
    secs: f64,
    /// Stream time since which the Radio has been playing; `None` while paused.
    since: Option<f64>,
}

/// Who is listening to what, and the files their Plays go to.
///
/// Times are stream times in seconds, passed in so tests don't need a running Radio.
struct Tracker {
    /// Where the history files are.
    dir: PathBuf,
    /// The Track being broadcast; `None` when idle.
    track: Option<Track>,
    /// Whether the Radio is not paused.
    playing: bool,
    /// How many `/stream` connections each Listener has.
    conns: HashMap<String, usize>,
    /// The open Play of each connected Listener.
    plays: HashMap<String, Play>,
}

/// Following the Plays.
impl Tracker {
    /// Starts a Play for `name` if there is a Track.
    fn open(&mut self, now: f64, name: &str) {
        if self.track.is_some() {
            let since = self.playing.then_some(now);
            self.plays.insert(name.into(), Play { secs: 0.0, since });
        }
    }

    /// Ends every open Play for `reason` and starts the next Track, with a Play per Listener.
    fn begin(&mut self, now: f64, track: Option<Track>, playing: bool, reason: Reason) {
        self.close(now, reason);
        self.track = track;
        self.playing = playing;
        let names: Vec<String> = self.conns.keys().cloned().collect();
        for name in names {
            self.open(now, &name);
        }
    }

    /// Ends every open Play for `reason`.
    fn close(&mut self, now: f64, reason: Reason) {
        let plays: Vec<_> = self.plays.drain().collect();
        for (name, play) in plays {
            self.write(&name, &play, now, reason);
        }
    }

    /// Pauses or resumes the time every Play counts.
    fn set_playing(&mut self, now: f64, playing: bool) {
        if playing == self.playing {
            return;
        }
        self.playing = playing;
        for play in self.plays.values_mut() {
            match play.since.take() {
                Some(since) => play.secs += now - since,
                None if playing => play.since = Some(now),
                None => {}
            }
        }
    }

    /// Counts a `/stream` connection of `name`; the first one starts their Play.
    fn connect(&mut self, now: f64, name: &str) {
        let conns = self.conns.entry(name.into()).or_default();
        *conns += 1;
        if *conns == 1 {
            self.open(now, name);
        }
    }

    /// Forgets a connection of `name`; the last one ends their Play.
    fn disconnect(&mut self, now: f64, name: &str) {
        let Some(conns) = self.conns.get_mut(name) else {
            return;
        };
        *conns -= 1;
        if *conns == 0 {
            self.conns.remove(name);
            if let Some(play) = self.plays.remove(name) {
                self.write(name, &play, now, Reason::Logout);
            }
        }
    }

    /// Appends `play` of `name`, ended now for `reason`, unless it was too short.
    ///
    /// A failure is logged and the Play lost; the Radio never waits on it.
    fn write(&self, name: &str, play: &Play, now: f64, reason: Reason) {
        let secs = play.secs + play.since.map_or(0.0, |since| now - since);
        let ms = (secs * 1000.0).round() as u64;
        let (Some(track), true) = (&self.track, ms >= MIN_MS) else {
            return;
        };
        let line = json!({
            "ts": rfc3339(SystemTime::now()),
            "ms_played": ms,
            "master_metadata_track_name": track.title,
            "master_metadata_album_artist_name": track.artist,
            "master_metadata_album_album_name": track.album,
            "reason_end": match reason {
                Reason::TrackDone => "trackdone",
                Reason::FwdBtn => "fwdbtn",
                Reason::BackBtn => "backbtn",
                Reason::EndPlay => "endplay",
                Reason::Logout => "logout",
            },
            "platform": "bt",
            "video_id": track.video_id,
            "added_by": track.added_by,
        });
        // ponytail: a blocking append under the lock; a writer task if a slow disk ever shows.
        let written = OpenOptions::new()
            .create(true)
            .append(true)
            .open(file(&self.dir, name))
            .and_then(|mut f| writeln!(f, "{line}"));
        if let Err(e) = written {
            tracing::warn!("saving {name}'s history: {e}");
        }
    }
}

/// Returns the file of `name`'s history in `dir`.
fn file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.jsonl"))
}

/// Formats `time` as an RFC 3339 UTC timestamp, to the second.
fn rfc3339(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rem) = ((secs / 86400) as i64, secs % 86400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The Listeners' history, or nothing when there are no Access links to tell Listeners apart.
#[derive(Clone)]
pub struct History(Option<(Arc<Mutex<Tracker>>, Clock)>);

/// Recording and reading.
impl History {
    /// A history that records and serves nothing.
    pub fn off() -> Self {
        Self(None)
    }

    /// A history kept in `dir`, timed by `clock`.
    pub fn new(dir: PathBuf, clock: Clock) -> Self {
        let tracker = Tracker {
            dir,
            track: None,
            playing: false,
            conns: HashMap::new(),
            plays: HashMap::new(),
        };
        Self(Some((Arc::new(Mutex::new(tracker)), clock)))
    }

    /// Runs `f` on the tracker with the stream time now, unless the history is off.
    fn with(&self, f: impl FnOnce(&mut Tracker, f64)) {
        if let Some((tracker, clock)) = &self.0 {
            f(&mut tracker.lock().unwrap(), clock.now());
        }
    }

    /// Ends every Play for `reason`; the next `track` starts, `playing` or not.
    pub fn begin(&self, track: Option<Track>, playing: bool, reason: Reason) {
        self.with(|t, now| t.begin(now, track, playing, reason));
    }

    /// Pauses or resumes the time the Plays count.
    pub fn set_playing(&self, playing: bool) {
        self.with(|t, now| t.set_playing(now, playing));
    }

    /// Ends every Play, for when bt stops.
    pub fn close(&self) {
        self.with(|t, now| t.close(now, Reason::Logout));
    }

    /// Registers a `/stream` connection of `name`, until the returned guard is dropped.
    pub fn connect(&self, name: Option<String>) -> Option<Connection> {
        let name = name?;
        self.0.as_ref()?;
        self.with(|t, now| t.connect(now, &name));
        Some(Connection(self.clone(), name))
    }

    /// Reads `name`'s Plays, or `None` if the history is off.
    pub fn read(&self, name: &str) -> Option<Vec<Value>> {
        let (tracker, _) = self.0.as_ref()?;
        let dir = tracker.lock().unwrap().dir.clone();
        Some(read(&dir, name))
    }
}

/// Reads `name`'s Plays in `dir`, oldest first.
///
/// A missing file is no Plays; lines that don't parse are skipped.
fn read(dir: &Path, name: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(file(dir, name)).unwrap_or_default();
    text.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// A Listener's open `/stream` connection.
pub struct Connection(History, String);

/// Ends the connection with the stream.
impl Drop for Connection {
    fn drop(&mut self) {
        self.0.with(|t, now| t.disconnect(now, &self.1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Tracker in a fresh directory.
    fn tracker() -> (Tracker, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let tracker = Tracker {
            dir: dir.path().into(),
            track: None,
            playing: false,
            conns: HashMap::new(),
            plays: HashMap::new(),
        };
        (tracker, dir)
    }

    /// A Track with this video ID.
    fn track(id: &str) -> Option<Track> {
        Some(Track {
            video_id: id.into(),
            title: format!("Song {id}"),
            artist: Some("An Artist".into()),
            album: None,
            added_by: Some("luis".into()),
        })
    }

    /// Returns the `(video_id, ms_played, reason_end)` of `name`'s Plays.
    fn plays(dir: &tempfile::TempDir, name: &str) -> Vec<(String, u64, String)> {
        read(dir.path(), name)
            .iter()
            .map(|p| {
                (
                    p["video_id"].as_str().unwrap().into(),
                    p["ms_played"].as_u64().unwrap(),
                    p["reason_end"].as_str().unwrap().into(),
                )
            })
            .collect()
    }

    #[test]
    fn pauses_are_not_counted() {
        let (mut t, dir) = tracker();
        t.connect(0.0, "ana");
        t.begin(0.0, track("a"), true, Reason::EndPlay);
        t.set_playing(10.0, false);
        t.set_playing(20.0, true);
        t.begin(25.5, track("b"), true, Reason::FwdBtn);
        assert_eq!(plays(&dir, "ana"), [("a".into(), 15_500, "fwdbtn".into())]);
    }

    #[test]
    fn a_disconnect_mid_song_ends_only_that_listeners_play() {
        let (mut t, dir) = tracker();
        t.begin(0.0, track("a"), true, Reason::EndPlay);
        t.connect(5.0, "ana");
        t.connect(6.0, "bob");
        t.disconnect(8.0, "ana");
        t.begin(10.0, None, true, Reason::TrackDone);
        assert_eq!(plays(&dir, "ana"), [("a".into(), 3000, "logout".into())]);
        assert_eq!(plays(&dir, "bob"), [("a".into(), 4000, "trackdone".into())]);
    }

    #[test]
    fn next_and_prev_end_one_play_and_start_another() {
        let (mut t, dir) = tracker();
        t.connect(0.0, "ana");
        t.begin(0.0, track("a"), true, Reason::EndPlay);
        t.begin(10.0, track("b"), true, Reason::FwdBtn);
        t.begin(12.0, track("a"), true, Reason::BackBtn);
        t.close(20.0, Reason::Logout);
        assert_eq!(
            plays(&dir, "ana"),
            [
                ("a".into(), 10_000, "fwdbtn".into()),
                ("b".into(), 2000, "backbtn".into()),
                ("a".into(), 8000, "logout".into()),
            ]
        );
    }

    #[test]
    fn two_connections_are_one_play_and_short_plays_are_dropped() {
        let (mut t, dir) = tracker();
        t.begin(0.0, track("a"), true, Reason::EndPlay);
        t.connect(0.0, "ana");
        t.connect(1.0, "ana");
        t.disconnect(5.0, "ana");
        t.begin(5.5, track("b"), true, Reason::FwdBtn);
        t.disconnect(6.0, "ana"); // 0.5 s of b
        assert_eq!(plays(&dir, "ana"), [("a".into(), 5500, "fwdbtn".into())]);
    }

    #[test]
    fn timestamps_are_rfc_3339_utc() {
        let at = |s| UNIX_EPOCH + std::time::Duration::from_secs(s);
        assert_eq!(rfc3339(at(0)), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(at(951_782_400 + 86_399)), "2000-02-29T23:59:59Z");
        assert_eq!(rfc3339(at(1_796_083_230)), "2026-12-01T00:00:30Z");
    }
}
