// SPDX-FileCopyrightText: 2026 Lorena Jiménez, Luis Liñán
// SPDX-License-Identifier: MIT

//! The state actor.
//!
//! One task owns the Queue, applies commands one at a time and publishes every new State. It
//! also tells the mixer what to play.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::{AbortHandle, Abortable};
use futures_util::{StreamExt, stream::FuturesUnordered};
use rand::RngExt;
use serde::{Deserialize, Deserializer, Serialize};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::cache::Cache;
use crate::history::{History, Reason, Track};
use crate::radio::{Clock, Deck, Decoder};
use crate::youtube;

/// What every Listener sees, sent in full on every change.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    /// The Entries, in order.
    pub queue: Vec<Entry>,
    /// Position of the Current entry in `queue`; `None` when idle.
    pub current_index: Option<usize>,
    /// Where to look for new work when idle, after the Entries that already played.
    #[serde(skip)]
    pub idle_from: usize,
    /// Whether the Radio is not paused; it can be true while idle.
    pub playing: bool,
    /// What repeats when the Current entry finishes.
    pub r#loop: LoopMode,
    /// Playback position in the Current entry, in seconds.
    pub position_sec: f64,
    /// Server stream time at which `position_sec` was sampled.
    pub at: f64,
    /// Stream time of the last Jump.
    ///
    /// Clients mute their buffered (old) audio until their
    /// playback reaches it, so the change is heard cleanly and in sync.
    pub jump_at: Option<f64>,
}

/// What repeats when the Current entry finishes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoopMode {
    /// Play the Queue in order and go idle at the end.
    #[default]
    Off,
    /// Start the Queue over at the end.
    Queue,
    /// Replay the Current entry.
    Song,
}

impl LoopMode {
    /// Reads a loop mode, including the original boolean setting.
    ///
    /// # Errors
    /// Fails if the input is neither a loop mode nor a boolean.
    pub fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// The current and original formats.
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Setting {
            /// A named loop mode.
            Mode(LoopMode),
            /// Whether Queue looping was enabled.
            Enabled(bool),
        }

        Ok(match Setting::deserialize(deserializer)? {
            Setting::Mode(mode) => mode,
            Setting::Enabled(true) => Self::Queue,
            Setting::Enabled(false) => Self::Off,
        })
    }

    /// Advances to the next mode on a press of the Loop button.
    fn cycle(self) -> Self {
        match self {
            Self::Off => Self::Queue,
            Self::Queue => Self::Song,
            Self::Song => Self::Off,
        }
    }
}

/// Changes to the [`State`] that don't need the Actor.
impl State {
    /// Moves an Entry immediately after the Current entry, keeping the same Entry current.
    fn play_next(&mut self, uid: Uuid) {
        let Some(current) = self.current_index else {
            return;
        };
        let Some(index) = self.queue.iter().position(|entry| entry.uid == uid) else {
            return;
        };
        if index == current || index == current + 1 {
            return;
        }

        let entry = self.queue.remove(index);
        let current = current - usize::from(index < current);
        self.queue.insert(current + 1, entry);
        self.current_index = Some(current);
    }

    /// Removes the Entry with `uid`, updating the Current entry's index.
    ///
    /// Returns whether the Current entry was removed and its decoder needs replacing.
    fn remove(&mut self, uid: Uuid) -> bool {
        let Some(index) = self.queue.iter().position(|entry| entry.uid == uid) else {
            return false;
        };
        let removed_current = self.current_index == Some(index);
        if removed_current {
            let target = after(
                &available(&self.queue),
                index,
                self.r#loop == LoopMode::Queue,
            );
            self.current_index = target.filter(|&i| i != index);
            self.idle_from = index + 1;
        }
        self.queue.remove(index);
        self.current_index = self.current_index.map(|i| i - usize::from(i > index));
        self.idle_from -= usize::from(index < self.idle_from);
        removed_current
    }

    /// Changes the order of the Entries after the Current entry when at least two remain.
    fn shuffle_upcoming(&mut self, rng: &mut impl rand::Rng) {
        let Some(current) = self.current_index else {
            return;
        };
        let upcoming = &mut self.queue[current + 1..];
        if upcoming.len() < 2 {
            return;
        }

        loop {
            // A Fisher–Yates pass changes the order as soon as a swap fixes an Entry
            // in a new position. Retry passes that leave every Entry in place.
            let mut changed = false;
            for index in (1..upcoming.len()).rev() {
                let other = rng.random_range(0..=index);
                if index != other {
                    upcoming.swap(index, other);
                    changed = true;
                }
            }
            if changed {
                return;
            }
        }
    }
}

/// One place in the Queue that refers to a Song.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    /// Identifies the Entry; the same Song can be in several.
    pub uid: Uuid,
    /// The Song.
    pub video_id: String,
    /// The Song's title, or its video ID until the metadata is fetched.
    pub title: String,
    /// Length in seconds; `None` until known.
    pub duration: Option<f64>,
    /// Artists credited for the Song.
    pub artists: Vec<String>,
    /// The Song's Album, if known.
    pub album: Option<String>,
    /// Whether the Song's metadata has been fetched, even if some fields were absent.
    #[serde(skip)]
    pub described: bool,
    /// How far it is from being playable.
    pub status: Status,
    /// The name of the Listener who added it; `None` without Access links or for Entries saved
    /// before it was recorded. Never sent to Listeners.
    #[serde(skip)]
    pub added_by: Option<String>,
    /// The audio to play, once ready; never sent to Listeners.
    #[serde(skip)]
    pub file: Option<PathBuf>,
}

impl Entry {
    /// Applies metadata as soon as it is available.
    fn describe(&mut self, metadata: &youtube::Metadata) {
        self.title.clone_from(&metadata.title);
        self.duration = metadata.duration;
        self.artists.clone_from(&metadata.artists);
        self.album.clone_from(&metadata.album);
        self.described = true;
    }
}

/// How far an Entry is from being playable.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Waiting for the worker, which a restored Entry without audio does again.
    Pending,
    /// The worker is fetching the Song.
    Downloading,
    /// The audio can be played.
    Ready,
    /// The metadata or audio couldn't be fetched; tried again after a restart.
    Error,
}

/// A Listener's change to the Radio.
#[derive(Debug)]
pub enum Command {
    /// Append a Song; the ID is already validated. Also the name of the Listener adding it.
    Add(String, Option<String>),
    /// Play the Entry with this uid from its start, fetching audio if needed.
    Jump(Uuid),
    /// Remove an Entry by its uid.
    Remove(Uuid),
    /// Resume the Current entry where it was.
    Play,
    /// Broadcast silence until `Play`.
    Pause,
    /// Move to the following available Entry, as in [`next`].
    Next,
    /// Restart the Current entry or move to the preceding available one, as in [`prev`].
    Prev,
    /// Shuffle the Entries after the Current entry.
    Shuffle,
    /// Move the Entry with this uid immediately after the Current entry.
    PlayNext(Uuid),
    /// Set the Loop mode.
    SetLoop(LoopMode),
    /// Advance to the next Loop mode.
    CycleLoop,
    /// Jump to a position in the Current entry, in seconds.
    Seek(f64),
}

/// The programs and the directory the actor uses.
pub struct Config {
    /// The ffmpeg binary.
    pub ffmpeg: String,
    /// How to run yt-dlp.
    pub ytdlp: youtube::YtDlp,
    /// Where audio is downloaded.
    pub cache_dir: PathBuf,
    /// Maximum bytes of cached audio outside the protection of the prefetch window.
    pub cache_max_bytes: u64,
    /// Maximum concurrent Song downloads.
    pub download_concurrency: NonZeroUsize,
}

/// Spawns the state actor and the downloads it schedules.
///
/// The actor starts from `state`, plays through `deck` and moves on when an Entry's uid arrives
/// on `ended`. Plays are recorded in `history`. Returns its command inbox and the published [`State`].
pub fn spawn(
    config: Config,
    state: State,
    deck: Arc<Mutex<Deck>>,
    clock: Clock,
    history: History,
    mut ended: mpsc::UnboundedReceiver<Uuid>,
) -> (mpsc::Sender<Command>, watch::Receiver<State>) {
    let (cmd_tx, mut commands) = mpsc::channel(64);
    let mut metadata = FuturesUnordered::new();
    let mut downloads = FuturesUnordered::new();
    let mut actor = Actor {
        state,
        ffmpeg: config.ffmpeg,
        deck,
        clock,
        history,
        cache: Cache::open(&config.cache_dir, config.cache_max_bytes),
        describing: HashSet::new(),
        fetching: HashMap::new(),
    };
    if actor.state.current_index.is_some() {
        actor.load(actor.state.current_index, Reason::EndPlay);
    }
    actor.state.position_sec = actor.played().as_secs_f64();
    actor.state.at = actor.clock.now();
    let (state_tx, state_rx) = watch::channel(actor.state.clone());
    tokio::spawn(async move {
        let mut entry_finished = false;
        loop {
            actor.activate_idle();
            actor.trim_cache();
            for id in actor.metadata_jobs() {
                actor.describing.insert(id.clone());
                let ytdlp = config.ytdlp.clone();
                let cache = config.cache_dir.clone();
                metadata.push(async move {
                    let result = youtube::metadata(&ytdlp, &cache, &id).await;
                    (id, result)
                });
            }
            for (id, cached) in actor.prefetch(config.download_concurrency.get()) {
                let (handle, registration) = AbortHandle::new_pair();
                actor.fetching.insert(id.clone(), handle);
                let ytdlp = config.ytdlp.clone();
                let cache = config.cache_dir.clone();
                downloads.push(async move {
                    let download = async {
                        match cached {
                            Some(file) if file.is_file() => Ok(file),
                            _ => youtube::download(&ytdlp, &cache, &id).await,
                        }
                    };
                    let result = Abortable::new(download, registration).await.ok();
                    (id, result)
                });
            }
            state_tx.send_if_modified(|published| {
                // Replaying the same Entry needs a fresh position sample.
                if !entry_finished && *published == actor.state {
                    return false;
                }
                actor.state.position_sec = actor.played().as_secs_f64();
                actor.state.at = actor.clock.now();
                published.clone_from(&actor.state);
                true
            });
            entry_finished = false;
            tokio::select! {
                Some(cmd) = commands.recv() => match cmd {
                    Command::Add(video_id, added_by) => actor.add(video_id, added_by),
                    Command::Jump(uid) => actor.jump(uid),
                    Command::Remove(uid) => {
                        if actor.state.remove(uid) {
                            actor.load(actor.state.current_index, Reason::EndPlay);
                            actor.state.jump_at = Some(actor.clock.now());
                        }
                    }
                    Command::Play => actor.set_playing(true),
                    Command::Pause => actor.set_playing(false),
                    Command::Next => {
                        let target = next(&available(&actor.state.queue), actor.state.current_index);
                        actor.load(target, Reason::FwdBtn);
                        actor.state.jump_at = Some(actor.clock.now());
                    }
                    Command::Prev => {
                        let target =
                            prev(&available(&actor.state.queue), actor.state.current_index, actor.played());
                        actor.load(target, Reason::BackBtn);
                        actor.state.jump_at = Some(actor.clock.now());
                    }
                    Command::Shuffle => actor.state.shuffle_upcoming(&mut rand::rng()),
                    Command::PlayNext(uid) => actor.state.play_next(uid),
                    Command::SetLoop(mode) => actor.state.r#loop = mode,
                    Command::CycleLoop => actor.state.r#loop = actor.state.r#loop.cycle(),
                    Command::Seek(position_sec) => actor.seek(position_sec),
                },
                Some((id, result)) = metadata.next(), if !metadata.is_empty() => actor.described(&id, result),
                Some((id, result)) = downloads.next(), if !downloads.is_empty() => actor.fetched(&id, result),
                Some(uid) = ended.recv() => entry_finished = actor.ended(uid),
                else => break,
            }
        }
    });
    (cmd_tx, state_rx)
}

/// The state actor's data: the [`State`] it owns and what it needs to play it.
struct Actor {
    /// The current State, published after every command or event.
    state: State,
    /// The ffmpeg binary.
    ffmpeg: String,
    /// What the mixer plays, shared with it.
    deck: Arc<Mutex<Deck>>,
    /// Stream time, to record jumps.
    clock: Clock,
    /// Where the Listeners' Plays are recorded.
    history: History,
    /// Indexed audio files and their eviction order.
    cache: Cache,
    /// Song IDs with in-flight metadata lookups.
    describing: HashSet<String>,
    /// Song IDs with in-flight downloads, so repeated Entries share a job.
    fetching: HashMap<String, AbortHandle>,
}

/// How commands, the worker and the mixer change the [`State`].
impl Actor {
    /// The Current entry and the two following available Entries, or the first three
    /// waiting to play when idle. Queue loop also prefetches across the end.
    fn window(&self) -> impl Iterator<Item = usize> + '_ {
        let start = self.state.current_index.unwrap_or(self.state.idle_from);
        let wrap = self.state.current_index.is_some() && self.state.r#loop == LoopMode::Queue;
        (start..self.state.queue.len())
            .chain((0..start).take(if wrap { start } else { 0 }))
            .filter(|&i| self.state.queue[i].status != Status::Error)
            .take(3)
    }

    /// Starts the first waiting Entry as soon as its audio is ready.
    fn activate_idle(&mut self) {
        if self.state.current_index.is_none() {
            let first = self.window().next();
            if let Some(first) = first
                && self.state.queue[first].status == Status::Ready
            {
                self.load(Some(first), Reason::EndPlay);
            }
        }
    }

    /// Evicts old audio and makes every Entry referencing it fetchable again.
    fn trim_cache(&mut self) {
        let protected = self
            .window()
            .map(|i| self.state.queue[i].video_id.as_str())
            .collect();
        let evicted = self.cache.trim(&protected);
        if !evicted.is_empty() {
            for entry in &mut self.state.queue {
                if entry
                    .file
                    .as_ref()
                    .is_some_and(|file| evicted.contains(file) || !file.is_file())
                {
                    entry.file = None;
                    entry.status = Status::Pending;
                }
            }
        }
    }

    /// Selects metadata lookups for the whole Queue, prioritizing upcoming Entries.
    fn metadata_jobs(&self) -> Vec<String> {
        const CONCURRENCY: usize = 4;
        let mut selected = HashSet::new();
        self.window()
            .map(|i| &self.state.queue[i])
            .chain(&self.state.queue)
            .filter(|entry| {
                !entry.described
                    && entry.status == Status::Pending
                    && !self.describing.contains(&entry.video_id)
                    && selected.insert(entry.video_id.as_str())
            })
            .take(CONCURRENCY.saturating_sub(self.describing.len()))
            .map(|entry| entry.video_id.clone())
            .collect()
    }

    /// Cancels audio downloads outside the window and selects new jobs in playback order.
    fn prefetch(&mut self, concurrency: usize) -> Vec<(String, Option<PathBuf>)> {
        let window: Vec<_> = self.window().map(|i| &self.state.queue[i]).collect();
        for (id, handle) in &self.fetching {
            if !window.iter().any(|entry| &entry.video_id == id) {
                handle.abort();
            }
        }

        let mut selected = HashSet::new();
        let jobs: Vec<_> = window
            .into_iter()
            .filter(|entry| {
                entry.status == Status::Pending && !self.fetching.contains_key(&entry.video_id)
            })
            .filter(|entry| selected.insert(entry.video_id.as_str()))
            .take(concurrency.saturating_sub(self.fetching.len()))
            // Reserve a slot for each earlier Song that is still waiting for metadata.
            .filter(|entry| entry.described)
            .map(|entry| (entry.video_id.clone(), self.cache.find(&entry.video_id)))
            .collect();

        for entry in &mut self.state.queue {
            if entry.described
                && entry.status == Status::Pending
                && jobs.iter().any(|(id, _)| id == &entry.video_id)
            {
                entry.status = Status::Downloading;
            }
        }
        jobs
    }

    /// Appends a pending Entry for `video_id`, added by `added_by`, to the Queue.
    fn add(&mut self, video_id: String, added_by: Option<String>) {
        let previous = self
            .state
            .queue
            .iter()
            .find(|entry| entry.video_id == video_id && entry.described);
        self.state.queue.push(Entry {
            uid: Uuid::new_v4(),
            title: previous.map_or_else(|| video_id.clone(), |entry| entry.title.clone()),
            video_id,
            duration: previous.and_then(|entry| entry.duration),
            artists: previous.map_or_else(Vec::new, |entry| entry.artists.clone()),
            album: previous.and_then(|entry| entry.album.clone()),
            described: previous.is_some(),
            status: Status::Pending,
            added_by,
            file: None,
        });
    }

    /// Publishes metadata for every Entry for the Song, including those outside the window.
    fn described(&mut self, id: &str, result: anyhow::Result<youtube::Metadata>) {
        self.describing.remove(id);
        if let Err(error) = &result {
            tracing::warn!("{id}: {error:#}");
        }
        for entry in &mut self.state.queue {
            if entry.video_id == id && !entry.described {
                match &result {
                    Ok(metadata) => entry.describe(metadata),
                    Err(_) => entry.status = Status::Error,
                }
            }
        }
        if self
            .state
            .current_index
            .is_some_and(|i| self.state.queue[i].status == Status::Error)
        {
            self.load(self.state.current_index, Reason::EndPlay);
        }
    }

    /// Applies a finished or cancelled audio download to the described Entries for this Song.
    fn fetched(&mut self, id: &str, result: Option<anyhow::Result<PathBuf>>) {
        self.fetching.remove(id);
        if let Some(result) = &result {
            match result {
                Ok(file) => self.cache.insert(file),
                Err(error) => tracing::warn!("{id}: {error:#}"),
            }
        }

        let mut current_fetched = false;
        for (i, entry) in self.state.queue.iter_mut().enumerate() {
            if entry.video_id != id || !entry.described || entry.status == Status::Ready {
                continue;
            }
            match &result {
                Some(Ok(file)) => {
                    entry.file = Some(file.clone());
                    entry.status = Status::Ready;
                }
                Some(Err(_)) => entry.status = Status::Error,
                None if entry.status == Status::Downloading => entry.status = Status::Pending,
                None => {}
            }
            current_fetched |= result.is_some() && self.state.current_index == Some(i);
        }

        if current_fetched {
            self.load(self.state.current_index, Reason::EndPlay);
        }
    }

    /// Plays or pauses the Radio.
    ///
    /// Pausing makes the mixer send silence; the decoder waits where it was.
    fn set_playing(&mut self, playing: bool) {
        self.state.playing = playing;
        self.deck.lock().unwrap().playing = playing;
        self.history.set_playing(playing);
    }

    /// Returns how much of the Current entry has been broadcast.
    fn played(&self) -> Duration {
        let deck = self.deck.lock().unwrap();
        deck.decoder.as_ref().map_or(Duration::ZERO, |d| d.played())
    }

    /// Replays or moves on when the mixer finishes `uid`, according to the Loop mode.
    ///
    /// Returns whether the end report was applied.
    fn ended(&mut self, uid: Uuid) -> bool {
        let Some(current) = self.state.current_index else {
            return false;
        };
        if self.state.queue[current].uid != uid || self.deck.lock().unwrap().decoder.is_some() {
            return false; // a stale report from an Entry already replaced
        }
        let target = match self.state.r#loop {
            LoopMode::Song => Some(current),
            mode => after(
                &available(&self.state.queue),
                current,
                mode == LoopMode::Queue,
            ),
        };
        self.load(target, Reason::TrackDone);
        true
    }

    /// Selects an Entry and starts its decoder if its audio is ready. A pending
    /// Current entry stays selected while its audio is fetched.
    fn load(&mut self, mut index: Option<usize>, reason: Reason) {
        let decoder = loop {
            let Some(i) = index else {
                break None;
            };
            let entry = &mut self.state.queue[i];
            if entry.status == Status::Ready {
                if let Some(file) = &entry.file
                    && file.is_file()
                {
                    if let Some(decoder) = self.open_decoder(i, Duration::ZERO) {
                        if let Some(file) = &self.state.queue[i].file {
                            self.cache.touch(file);
                        }
                        break Some(decoder);
                    }
                    self.state.queue[i].status = Status::Error;
                } else {
                    entry.status = Status::Pending;
                    entry.file = None;
                }
            }
            if self.state.queue[i].status != Status::Error {
                break None;
            }
            index = after(
                &available(&self.state.queue),
                i,
                self.state.r#loop == LoopMode::Queue,
            );
        };

        self.state.current_index = index;
        self.state.idle_from = index.map_or(self.state.queue.len(), |i| i + 1);
        let track = decoder
            .as_ref()
            .and(index)
            .map(|i| Track::from(&self.state.queue[i]));
        self.replace_decoder(decoder);
        self.history.begin(track, self.state.playing, reason);
    }

    /// Plays the requested available Entry from its start, including when paused.
    fn jump(&mut self, uid: Uuid) {
        if let Some(index) = self
            .state
            .queue
            .iter()
            .position(|entry| entry.uid == uid && entry.status != Status::Error)
        {
            self.state.playing = true;
            self.load(Some(index), Reason::EndPlay);
            self.state.jump_at = Some(self.clock.now());
        }
    }

    /// Changes the Current entry's position while preserving its play or pause state.
    fn seek(&mut self, position_sec: f64) {
        let Some(index) = self.state.current_index else {
            return;
        };
        let Some(position) = seek_position(position_sec, self.state.queue[index].duration) else {
            return;
        };
        if let Some(decoder) = self.open_decoder(index, position) {
            self.replace_decoder(Some(decoder));
            self.state.position_sec = position.as_secs_f64();
            self.state.jump_at = Some(self.clock.now());
        }
    }

    /// Starts a decoder at `position` for the Entry at `index`.
    fn open_decoder(&self, index: usize, position: Duration) -> Option<Decoder> {
        let entry = &self.state.queue[index];
        let file = entry.file.as_ref()?;
        Decoder::spawn(&self.ffmpeg, file, entry.uid, position)
            .inspect_err(|e| tracing::error!("{e:#}"))
            .ok()
    }

    /// Switches what the mixer plays without holding its lock while stopping the old decoder.
    fn replace_decoder(&self, decoder: Option<Decoder>) {
        let old = {
            let mut deck = self.deck.lock().unwrap();
            deck.playing = self.state.playing;
            std::mem::replace(&mut deck.decoder, decoder)
        };
        drop(old); // kill the old decoder outside the mixer's lock
    }
}

/// Clamps a seek to the known duration of the Song.
fn seek_position(position_sec: f64, duration: Option<f64>) -> Option<Duration> {
    let duration = duration.filter(|duration| duration.is_finite() && *duration > 0.0)?;
    Duration::try_from_secs_f64(position_sec.clamp(0.0, duration)).ok()
}

/// Returns whether each Entry can be played or fetched.
fn available(queue: &[Entry]) -> Vec<bool> {
    queue.iter().map(|e| e.status != Status::Error).collect()
}

/// Returns the next available Entry, optionally starting over at the end of the Queue.
fn after(ready: &[bool], current: usize, wrap: bool) -> Option<usize> {
    let following = (current + 1..ready.len()).find(|&i| ready[i]);
    if wrap && following.is_none() {
        return ready.iter().position(|&r| r);
    }
    following
}

/// Returns the Entry to play on `next`.
///
/// That is the following available Entry, wrapping to the first; from idle, the first available one.
/// With only the Current entry available, that one restarts.
fn next(ready: &[bool], current: Option<usize>) -> Option<usize> {
    match current {
        None => ready.iter().position(|&r| r),
        Some(i) => after(ready, i, true),
    }
}

/// How long the Current entry must have played before `prev` restarts it instead.
const RESTART_AFTER: Duration = Duration::from_secs(3);

/// Returns the Entry to play on `prev`.
///
/// If the Current entry has `played` for longer than [`RESTART_AFTER`], it restarts. Otherwise
/// it is the preceding available Entry, wrapping to the last; from idle, the last available one.
fn prev(ready: &[bool], current: Option<usize>, played: Duration) -> Option<usize> {
    let n = ready.len();
    match current {
        None => ready.iter().rposition(|&r| r),
        Some(i) if played > RESTART_AFTER => Some(i),
        Some(i) => (1..=n).map(|k| (i + n - k) % n).find(|&j| ready[j]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{SeedableRng, rngs::StdRng};

    const EARLY: Duration = Duration::from_secs(1);
    const LATE: Duration = Duration::from_secs(4);
    // Entries 1 and 3 aren't ready (pending, downloading or error).
    const R: [bool; 5] = [true, false, true, false, true];

    #[test]
    fn next_skips_unready_and_wraps() {
        assert_eq!(next(&R, Some(0)), Some(2));
        assert_eq!(next(&R, Some(2)), Some(4));
        assert_eq!(next(&R, Some(4)), Some(0));
        assert_eq!(next(&[true], Some(0)), Some(0));
        assert_eq!(next(&[false, true, false], Some(1)), Some(1));
    }

    #[test]
    fn next_from_idle_plays_the_first_ready() {
        assert_eq!(next(&R, None), Some(0));
        assert_eq!(next(&[false, true], None), Some(1));
        assert_eq!(next(&[false, false], None), None);
        assert_eq!(next(&[], None), None);
    }

    #[test]
    fn prev_early_goes_back_skipping_unready_and_wraps() {
        assert_eq!(prev(&R, Some(4), EARLY), Some(2));
        assert_eq!(prev(&R, Some(2), EARLY), Some(0));
        assert_eq!(prev(&R, Some(0), EARLY), Some(4));
        assert_eq!(prev(&[true], Some(0), EARLY), Some(0));
        assert_eq!(prev(&R, Some(2), RESTART_AFTER), Some(0));
    }

    #[test]
    fn prev_late_restarts_the_current() {
        assert_eq!(prev(&R, Some(2), LATE), Some(2));
        assert_eq!(prev(&R, Some(0), LATE), Some(0));
    }

    #[test]
    fn prev_from_idle_plays_the_last_ready() {
        assert_eq!(prev(&R, None, Duration::ZERO), Some(4));
        assert_eq!(prev(&[true, false], None, Duration::ZERO), Some(0));
        assert_eq!(prev(&[false], None, Duration::ZERO), None);
    }

    #[test]
    fn the_queue_ending_on_its_own_does_not_wrap() {
        assert_eq!(after(&R, 0, false), Some(2));
        assert_eq!(after(&R, 4, false), None);
        assert_eq!(after(&[true, false], 0, false), None);
    }

    #[test]
    fn loop_starts_over_at_the_first_ready_entry() {
        assert_eq!(after(&R, 0, true), Some(2));
        assert_eq!(after(&R, 4, true), Some(0));
        assert_eq!(after(&[false, true, true], 2, true), Some(1));
        assert_eq!(after(&[true], 0, true), Some(0));
        assert_eq!(after(&[false], 0, true), None);
    }

    fn queue_state(current_index: Option<usize>) -> State {
        let queue = (0..6)
            .map(|i| Entry {
                uid: Uuid::from_u128(i),
                video_id: "aaaaaaaaaaa".into(),
                title: "A Song".into(),
                duration: None,
                artists: Vec::new(),
                album: None,
                described: true,
                status: Status::Pending,
                added_by: None,
                file: None,
            })
            .collect();
        State {
            queue,
            current_index,
            playing: true,
            jump_at: Some(1.0),
            ..State::default()
        }
    }

    #[test]
    fn play_next_moves_an_entry_from_before_or_after_the_current_entry() {
        for (uid, current, expected_order) in
            [(0, 0, [1, 0, 2, 3, 4, 5]), (4, 1, [0, 1, 4, 2, 3, 5])]
        {
            let mut state = queue_state(Some(1));
            let expected = State {
                queue: expected_order
                    .map(|index| state.queue[index].clone())
                    .into(),
                current_index: Some(current),
                ..state.clone()
            };

            state.play_next(Uuid::from_u128(uid));

            assert_eq!(state, expected);
        }
    }

    #[test]
    fn removing_before_at_or_after_the_current_entry_updates_its_index() {
        for (removed, index, current) in [(0, 1, 2), (2, 2, 3), (4, 2, 2)] {
            let mut state = queue_state(Some(2));
            for i in [0, 2, 4] {
                state.queue[i].status = Status::Ready;
            }
            let uid = Uuid::from_u128(removed);
            assert_eq!(state.remove(uid), removed == 2);
            assert_eq!(state.queue.len(), 5);
            assert!(state.queue.iter().all(|entry| entry.uid != uid));
            assert_eq!(state.current_index, Some(index));
            assert_eq!(state.queue[index].uid, Uuid::from_u128(current));
        }
    }

    #[test]
    fn play_next_ignores_requests_that_cannot_reorder_the_queue() {
        for (current, uid) in [(None, 0), (Some(1), 1), (Some(1), 2), (Some(1), 6)] {
            let original = queue_state(current);
            let mut state = original.clone();
            state.play_next(Uuid::from_u128(uid));
            assert_eq!(state, original);
        }
    }

    #[test]
    fn removing_the_last_current_entry_only_wraps_in_queue_loop() {
        for (mode, expected) in [
            (LoopMode::Off, None),
            (LoopMode::Queue, Some(0)),
            (LoopMode::Song, None),
        ] {
            let mut state = queue_state(Some(5));
            state.queue[0].status = Status::Ready;
            state.queue[5].status = Status::Ready;
            state.r#loop = mode;
            assert!(state.remove(Uuid::from_u128(5)));
            assert_eq!(state.current_index, expected);
        }

        let mut state = queue_state(Some(0));
        state.queue.truncate(1);
        state.queue[0].status = Status::Ready;
        state.r#loop = LoopMode::Queue;
        let uid = state.queue[0].uid;
        assert!(state.remove(uid));
        assert!(state.queue.is_empty());
        assert_eq!(state.current_index, None);
        assert!(!state.remove(uid));
    }

    #[test]
    fn shuffle_preserves_the_prefix_and_keeps_all_entries() {
        let original = queue_state(Some(1));
        let mut shuffled = original.clone();
        shuffled.shuffle_upcoming(&mut StdRng::seed_from_u64(42));

        assert_eq!(shuffled.current_index, original.current_index);
        assert_eq!(shuffled.playing, original.playing);
        assert_eq!(shuffled.jump_at, original.jump_at);
        assert_eq!(shuffled.queue[..2], original.queue[..2]);
        assert_ne!(shuffled.queue[2..], original.queue[2..]);
        shuffled.queue[2..].sort_by_key(|entry| entry.uid);
        assert_eq!(shuffled.queue, original.queue);
    }

    #[test]
    fn each_shuffle_changes_the_upcoming_order() {
        let mut rng = StdRng::seed_from_u64(42);
        for current in 0..4 {
            let mut state = queue_state(Some(current));
            for _ in 0..32 {
                let before = state.queue.clone();
                state.shuffle_upcoming(&mut rng);
                assert_eq!(state.queue[..=current], before[..=current]);
                assert_ne!(state.queue[current + 1..], before[current + 1..]);
            }
        }
    }

    #[test]
    fn shuffle_leaves_the_queue_alone_when_fewer_than_two_entries_are_upcoming() {
        for current in [None, Some(4), Some(5)] {
            let original = queue_state(current);
            let mut shuffled = original.clone();
            shuffled.shuffle_upcoming(&mut StdRng::seed_from_u64(42));
            assert_eq!(shuffled, original);
        }
    }

    #[test]
    fn seek_stays_within_the_known_duration() {
        assert_eq!(seek_position(-2.0, Some(10.0)), Some(Duration::ZERO));
        assert_eq!(
            seek_position(4.25, Some(10.0)),
            Some(Duration::from_millis(4250))
        );
        assert_eq!(
            seek_position(12.0, Some(10.0)),
            Some(Duration::from_secs(10))
        );
        assert_eq!(seek_position(5.0, None), None);
        assert_eq!(seek_position(5.0, Some(0.0)), None);
        assert_eq!(seek_position(f64::NAN, Some(10.0)), None);
    }
}
