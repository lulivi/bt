// SPDX-FileCopyrightText: 2026 Lorena Jiménez, Luis Liñán
// SPDX-License-Identifier: MIT

//! bt, a shared radio: the web server, its configuration and the Listeners' connections.

mod auth;
mod cache;
mod config;
mod history;
mod persist;
mod radio;
mod state;
mod youtube;

use std::collections::{HashMap, VecDeque};
use std::io::IsTerminal;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use axum::Extension;
use axum::Router;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::stream;
use rust_embed::Embed;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, watch};

/// The web page, embedded in the binary.
#[derive(Embed)]
#[folder = "web/"]
struct Web;

/// What every request handler shares.
#[derive(Clone)]
struct App {
    /// The MP3 broadcast, to subscribe to.
    mp3: broadcast::Sender<radio::Chunk>,
    /// The state actor's inbox.
    commands: mpsc::Sender<state::Command>,
    /// The Listeners' listening history.
    history: history::History,
    /// The published State.
    state: watch::Receiver<state::State>,
    /// Stream time, sent with every State.
    clock: radio::Clock,
    /// The Access links, or `None` to let anyone in.
    access: Option<Arc<auth::Access>>,
    /// Each Access link's recent adds, shared by all its connections.
    adds: Arc<Mutex<HashMap<uuid::Uuid, Arc<Mutex<AddLimit>>>>>,
}

/// How many Songs a Listener may add per [`ADD_WINDOW`].
///
/// It counts `add` messages, not Songs: a playlist link will count once.
const MAX_ADDS: usize = 10;

/// The rolling window [`MAX_ADDS`] applies to.
const ADD_WINDOW: Duration = Duration::from_secs(60);

/// One Listener's adds in the last [`ADD_WINDOW`], oldest first.
#[derive(Default)]
struct AddLimit(VecDeque<Instant>);

/// Allowing adds.
impl AddLimit {
    /// Records an add at `now` and returns `true`, or returns `false` if the Listener already
    /// added [`MAX_ADDS`] Songs in the [`ADD_WINDOW`] before `now`.
    fn allow(&mut self, now: Instant) -> bool {
        while self
            .0
            .front()
            .is_some_and(|t| now.duration_since(*t) >= ADD_WINDOW)
        {
            self.0.pop_front();
        }
        if self.0.len() >= MAX_ADDS {
            return false;
        }
        self.0.push_back(now);
        true
    }
}

/// Starts the Radio, the state actor and the web server, configured by the config file and the `BT_*` variables.
///
/// # Errors
///
/// Fails if the configuration is invalid, ffmpeg, yt-dlp or its JavaScript runtime can't be run,
/// the files can't be set up, or the address can't be bound.
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    let settings = config::load(|name| std::env::var(name).ok())?;
    match &settings.file {
        Some(file) => tracing::info!("settings from {}", file.display()),
        None => tracing::info!("no config file: settings from defaults and BT_* variables"),
    }
    let config = state::Config {
        ffmpeg: settings.ffmpeg,
        ytdlp: youtube::YtDlp {
            bin: settings.ytdlp,
            js_runtime: settings.js_runtime,
        },
        cache_dir: settings.cache_dir,
        cache_max_bytes: settings.cache_max_bytes,
        download_concurrency: settings.download_concurrency,
    };
    tokio::try_join!(radio::check(&config.ffmpeg), youtube::check(&config.ytdlp))?;
    tokio::spawn(youtube::keep_updated(config.ytdlp.clone()));
    std::fs::create_dir_all(&config.cache_dir)
        .with_context(|| format!("creating {}", config.cache_dir.display()))?;
    let state_file = settings.state_file;
    if let Some(dir) = state_file.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let restored = persist::load(&state_file)?;

    let (ended_tx, ended_rx) = mpsc::unbounded_channel();
    let (mp3, deck, clock) = radio::start(&config.ffmpeg, ended_tx)?;
    let access = settings.access.map(Arc::new);
    let history = if access.is_some() {
        std::fs::create_dir_all(&settings.history_dir)
            .with_context(|| format!("creating {}", settings.history_dir.display()))?;
        history::History::new(settings.history_dir, clock.clone())
    } else {
        tracing::warn!("no Access links: listening history is off");
        history::History::off()
    };
    let (commands, state) = state::spawn(
        config,
        restored,
        deck,
        clock.clone(),
        history.clone(),
        ended_rx,
    );
    tokio::spawn(persist::save_changes(state_file, state.clone()));

    let mut app = Router::new()
        .route("/stream", get(stream_mp3))
        .route("/ws", get(ws))
        .route("/api/history", get(api_history))
        .route(
            "/api/cmd",
            post(api_cmd).layer(DefaultBodyLimit::max(MAX_MESSAGE)),
        )
        .fallback(get(static_file))
        .with_state(App {
            mp3,
            history: history.clone(),
            commands,
            state,
            clock,
            access: access.clone(),
            adds: Arc::default(),
        });
    match access {
        Some(access) => {
            for (name, link) in access.links() {
                tracing::info!("access link for {name}: {link}");
            }
            app = app.layer(axum::middleware::from_fn_with_state(access, auth::check));
        }
        None => tracing::warn!("no Access links are configured: anyone can use bt"),
    }
    let app = app.layer(axum::middleware::map_response(security_headers));
    // Before bt announces it is ready: until then, a signal kills it without running the shutdown.
    let stop = stop_signal()?;
    let addr = settings.addr;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    tracing::info!("listening on {}", listener.local_addr()?);
    // Not a graceful shutdown: `/stream` and `/ws` never close, so it would wait forever, and the
    // Queue is already saved after every change.
    tokio::select! {
        served = axum::serve(listener, app) => served?,
        signal = stop => tracing::info!("{signal}, stopping"),
    }
    history.close();
    Ok(())
}

/// Starts catching SIGINT (Ctrl-C) and SIGTERM (`docker stop`, `systemctl stop`).
///
/// The returned future waits for either signal and returns its name; one that arrives before the
/// future is polled is not lost.
///
/// # Errors
///
/// Fails if the signal handlers can't be installed.
fn stop_signal() -> anyhow::Result<impl Future<Output = &'static str>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut int = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = int.recv() => "SIGINT",
            _ = term.recv() => "SIGTERM",
        }
    })
}

/// The Content Security Policy of every response.
///
/// Only bt's own files load, plus YouTube's thumbnails as the lock screen's artwork; `blob:`
/// media is the MediaSource the page plays on phones, and no other site may frame the page.
const CSP: &str = "default-src 'self'; img-src 'self' https://i.ytimg.com; media-src 'self' blob:; frame-ancestors 'none'";

/// Adds the security headers to `res`; the outermost layer, so even refusals get them.
async fn security_headers(mut res: Response) -> Response {
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    res
}

/// Serves the endless MP3 broadcast.
///
/// `Range` is ignored on purpose: there is no length to satisfy.
async fn stream_mp3(State(app): State<App>, token: Option<Extension<uuid::Uuid>>) -> Response {
    // The connection is dropped with the body, which ends the Listener's Play.
    let connection = app.history.connect(name_of(&app, token.as_ref()));
    // A listener that falls behind the broadcast (`Lagged`) is dropped; it reconnects on its own.
    let chunks = stream::unfold(
        (app.mp3.subscribe(), connection),
        |(mut rx, c)| async move {
            let chunk = rx.recv().await.ok()?;
            Some((Ok::<_, std::convert::Infallible>(chunk), (rx, c)))
        },
    );
    (
        [
            (header::CONTENT_TYPE, "audio/mpeg"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(chunks),
    )
        .into_response()
}

/// A message from a Listener.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ClientMsg {
    /// Append the Song in this link to the Queue.
    Add {
        /// The link as pasted, not yet validated.
        url: String,
    },
    /// Play a specific Entry from its start.
    Jump {
        /// The Entry to play.
        uid: uuid::Uuid,
    },
    /// Remove an Entry from the Queue.
    Remove {
        /// The Entry to remove.
        uid: uuid::Uuid,
    },
    /// Resume the Radio.
    Play,
    /// Silence the Radio.
    Pause,
    /// Move to the next Entry.
    Next,
    /// Restart the Current entry or move to the previous one.
    Prev,
    /// Shuffle the Entries after the Current entry.
    Shuffle,
    /// Move an Entry immediately after the Current entry.
    PlayNext {
        /// Identifies the Entry to move.
        uid: uuid::Uuid,
    },
    /// Set the Loop mode.
    SetLoop {
        /// The requested mode.
        #[serde(deserialize_with = "state::LoopMode::read")]
        r#loop: state::LoopMode,
    },
    /// Advance to the next Loop mode.
    CycleLoop,
    /// Jump to a position in the Current entry.
    #[serde(rename_all = "camelCase")]
    Seek {
        /// The position, in seconds.
        position_sec: f64,
    },
}

/// A message to a Listener.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ServerMsg<'a> {
    /// The full State, plus the stream time now so clients can follow the stream clock.
    State {
        /// Stream time now, in seconds.
        clock: f64,
        /// The State, its fields inlined in the message.
        #[serde(flatten)]
        state: &'a state::State,
    },
    /// Why the Listener's last message was rejected.
    Error {
        /// The text to show.
        message: &'a str,
    },
}

/// The largest message a Listener may send, in bytes.
const MAX_MESSAGE: usize = 4096;

/// What [`handle`] returns when the state actor is gone.
const SHUTTING_DOWN: &str = "Server is shutting down";

/// Returns the [`AddLimit`] of the Access link `token`.
///
/// Requests with the same `token` share it; without Access links, each call gets a new one.
fn adds_of(app: &App, token: Option<Extension<uuid::Uuid>>) -> Arc<Mutex<AddLimit>> {
    // ponytail: without Access links a Listener can't be told apart, so more tabs mean more adds.
    match token {
        Some(Extension(token)) => app.adds.lock().unwrap().entry(token).or_default().clone(),
        None => Arc::default(),
    }
}

/// Returns the name of the Listener whose Access link `token` is, if there are Access links.
fn name_of(app: &App, token: Option<&Extension<uuid::Uuid>>) -> Option<String> {
    let name = app.access.as_ref()?.name_of(token?.0)?;
    Some(name.to_owned())
}

/// Serves the caller's own listening history as a JSON file to download.
///
/// The caller is the owner of the cookie's Access link; there is no way to ask for another
/// Listener's. Answers 404 when there are no Access links.
async fn api_history(State(app): State<App>, token: Option<Extension<uuid::Uuid>>) -> Response {
    let Some(name) = name_of(&app, token.as_ref()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let history = app.history.clone();
    let plays = {
        let name = name.clone();
        tokio::task::spawn_blocking(move || history.read(&name)).await
    };
    let Ok(Some(plays)) = plays else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (header::CONTENT_TYPE, "application/json".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"bt-history-{name}.json\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        serde_json::to_vec(&plays).expect("serializable"),
    )
        .into_response()
}

/// Upgrades a request to a Listener's WebSocket.
///
/// Messages over [`MAX_MESSAGE`] bytes are refused. Adds count against the Access link's
/// [`AddLimit`].
async fn ws(
    upgrade: WebSocketUpgrade,
    State(app): State<App>,
    token: Option<Extension<uuid::Uuid>>,
) -> Response {
    let adds = adds_of(&app, token);
    let name = name_of(&app, token.as_ref());
    upgrade
        .max_message_size(MAX_MESSAGE)
        .on_upgrade(|socket| listener(socket, app, adds, name))
}

/// Handles one Listener message sent as the body of `POST /api/cmd`, for when the WebSocket
/// may be asleep (a locked phone).
///
/// The body is the same JSON as a WebSocket message, and adds count against the same
/// [`AddLimit`]. Answers 204 once the command is sent, 400 with the reason if it is rejected,
/// 503 if the server is shutting down.
async fn api_cmd(
    State(app): State<App>,
    token: Option<Extension<uuid::Uuid>>,
    body: String,
) -> Response {
    let name = name_of(&app, token.as_ref());
    match handle(&app, &adds_of(&app, token), name, &body).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(SHUTTING_DOWN) => (StatusCode::SERVICE_UNAVAILABLE, SHUTTING_DOWN).into_response(),
        Err(message) => (StatusCode::BAD_REQUEST, message).into_response(),
    }
}

/// Serves one Listener's WebSocket until it closes.
///
/// Sends the full State on connect and on every change, and handles the messages received, with
/// `adds` limiting this Listener's adds. `name` is who the Songs they add are credited to. Errors
/// go to this Listener only.
async fn listener(
    mut socket: WebSocket,
    mut app: App,
    adds: Arc<Mutex<AddLimit>>,
    name: Option<String>,
) {
    // `changed()` never fires for the value already there, so send it first.
    let mut out = state_msg(&mut app);
    loop {
        if socket.send(out).await.is_err() {
            return;
        }
        out = loop {
            tokio::select! {
                changed = app.state.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    break state_msg(&mut app);
                }
                msg = socket.recv() => {
                    let Some(Ok(msg)) = msg else { return };
                    let Message::Text(text) = msg else { continue };
                    if let Err(message) = handle(&app, &adds, name.clone(), &text).await {
                        break to_text(&ServerMsg::Error { message });
                    }
                }
            }
        };
    }
}

/// Handles one message from a Listener, sending its command to the state actor.
///
/// Valid adds count against the Listener's `adds` and are credited to `name`.
///
/// # Errors
///
/// Returns the text to show the Listener if the message is unknown, the link isn't a YouTube
/// video, the Listener is adding too fast or the server is shutting down.
async fn handle(
    app: &App,
    adds: &Mutex<AddLimit>,
    name: Option<String>,
    text: &str,
) -> Result<(), &'static str> {
    let cmd = match serde_json::from_str(text).map_err(|_| "Unknown command")? {
        ClientMsg::Add { url } => {
            let id = youtube::video_id(&url).ok_or("That is not a YouTube video link")?;
            if !adds.lock().unwrap().allow(Instant::now()) {
                return Err("Too many songs added; wait a minute");
            }
            state::Command::Add(id, name)
        }
        ClientMsg::Jump { uid } => state::Command::Jump(uid),
        ClientMsg::Remove { uid } => state::Command::Remove(uid),
        ClientMsg::Play => state::Command::Play,
        ClientMsg::Pause => state::Command::Pause,
        ClientMsg::Next => state::Command::Next,
        ClientMsg::Prev => state::Command::Prev,
        ClientMsg::Shuffle => state::Command::Shuffle,
        ClientMsg::PlayNext { uid } => state::Command::PlayNext(uid),
        ClientMsg::SetLoop { r#loop } => state::Command::SetLoop(r#loop),
        ClientMsg::CycleLoop => state::Command::CycleLoop,
        ClientMsg::Seek { position_sec } => state::Command::Seek(position_sec),
    };
    app.commands.send(cmd).await.map_err(|_| SHUTTING_DOWN)
}

/// Builds the message with the current State, marking it as seen.
fn state_msg(app: &mut App) -> Message {
    let state = app.state.borrow_and_update();
    to_text(&ServerMsg::State {
        clock: app.clock.now(),
        state: &state,
    })
}

/// Serializes `msg` as a WebSocket text message.
///
/// # Panics
///
/// Panics if `msg` can't be serialized, which none of its variants cause.
fn to_text(msg: &ServerMsg) -> Message {
    Message::text(serde_json::to_string(msg).expect("serializable"))
}

/// Serves a file of the embedded web page, or 404.
///
/// `no-cache` makes browsers check for a new version every time, so a deploy shows on the next
/// reload.
async fn static_file(uri: Uri) -> Response {
    let path = match uri.path().trim_start_matches('/') {
        "" => "index.html",
        p => p,
    };
    let Some(file) = Web::get(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        _ => "application/octet-stream",
    };
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        file.data,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_are_limited_per_rolling_window() {
        let mut adds = AddLimit::default();
        let start = Instant::now();
        for i in 0..MAX_ADDS {
            assert!(adds.allow(start + Duration::from_secs(i as u64)), "add {i}");
        }
        assert!(!adds.allow(start + Duration::from_secs(30)));
        // The first add leaves the window, making room for one more.
        assert!(adds.allow(start + ADD_WINDOW));
        assert!(!adds.allow(start + ADD_WINDOW));
    }
}
