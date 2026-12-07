// SPDX-FileCopyrightText: 2026 Lorena Jiménez, Luis Liñán
// SPDX-License-Identifier: MIT

//! Browser tests: the real page in headless Chrome, driven over the DevTools protocol.
//!
//! Chrome is `google-chrome`, or the binary in `CHROME`.

mod common;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{Bt, status};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;

/// A headless Chrome with one page open, killed on drop.
struct Chrome {
    /// The Chrome process.
    child: Child,
    /// Its throwaway profile.
    _profile: TempDir,
    /// The DevTools connection to the browser.
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    /// The DevTools session of the page.
    session: String,
    /// The id of the last command sent.
    id: u64,
}

/// Kills Chrome.
impl Drop for Chrome {
    fn drop(&mut self) {
        _ = self.child.kill();
        _ = self.child.wait();
    }
}

/// Starts Chrome and drives its page.
impl Chrome {
    /// Starts Chrome and opens a blank page that runs `init` before every page's own scripts.
    ///
    /// # Panics
    ///
    /// Panics if Chrome can't be started.
    async fn start(init: &str) -> Self {
        let profile = tempfile::tempdir().unwrap();
        let bin = std::env::var("CHROME").unwrap_or_else(|_| "google-chrome".into());
        let mut child = Command::new(&bin)
            .args([
                "--headless=new",
                "--no-sandbox",
                "--no-first-run",
                "--mute-audio",
                "--autoplay-policy=no-user-gesture-required",
                "--remote-debugging-port=0",
            ])
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .arg("about:blank")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("starting {bin} ({e}); set CHROME to a Chrome binary"));
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let url = loop {
            let line = lines.next().expect("Chrome exited early").unwrap();
            if let Some((_, url)) = line.split_once("DevTools listening on ") {
                break url.trim().to_string();
            }
        };
        std::thread::spawn(move || lines.for_each(drop));
        let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let mut chrome = Chrome {
            child,
            _profile: profile,
            ws,
            session: String::new(),
            id: 0,
        };
        let target = chrome
            .call(false, "Target.createTarget", json!({"url": "about:blank"}))
            .await;
        let attached = chrome
            .call(
                false,
                "Target.attachToTarget",
                json!({"targetId": target["targetId"], "flatten": true}),
            )
            .await;
        chrome.session = attached["sessionId"].as_str().unwrap().to_string();
        chrome.call(true, "Page.enable", json!({})).await;
        chrome
            .call(
                true,
                "Page.addScriptToEvaluateOnNewDocument",
                json!({"source": init}),
            )
            .await;
        chrome
    }

    /// Sends a DevTools command, to the page if `page`, else to the browser; returns its result.
    ///
    /// # Panics
    ///
    /// Panics if the command fails.
    async fn call(&mut self, page: bool, method: &str, params: Value) -> Value {
        self.id += 1;
        let mut msg = json!({"id": self.id, "method": method, "params": params});
        if page {
            msg["sessionId"] = json!(self.session);
        }
        self.ws.send(Message::text(msg.to_string())).await.unwrap();
        loop {
            let Message::Text(text) = self.ws.next().await.unwrap().unwrap() else {
                continue;
            };
            let reply: Value = serde_json::from_str(&text).unwrap();
            if reply["id"] == self.id {
                assert!(reply["error"].is_null(), "{method}: {reply}");
                return reply["result"].clone();
            }
        }
    }

    /// Evaluates `js` in the page and returns its value.
    async fn eval(&mut self, js: &str) -> Value {
        let result = self
            .call(
                true,
                "Runtime.evaluate",
                json!({"expression": js, "returnByValue": true}),
            )
            .await;
        result["result"]["value"].clone()
    }

    /// Waits up to `timeout` for `js` to be true in the page.
    ///
    /// # Panics
    ///
    /// Panics with `what` if it isn't in time.
    async fn until(&mut self, what: &str, timeout: Duration, js: &str) {
        let start = Instant::now();
        while self.eval(js).await != json!(true) {
            assert!(start.elapsed() < timeout, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Starts `bt` playing the first of two long Songs, and a Listener in Chrome hearing it.
///
/// Chrome runs `init` before the page's scripts.
async fn listening(init: &str) -> (Bt, common::Ws, Chrome) {
    let bt = Bt::start(60);
    let mut ws = bt.ws().await;
    ws.add("https://youtu.be/aaaaaaaaaaa").await;
    ws.add("https://youtu.be/bbbbbbbbbbb").await;
    ws.until("both ready", |s| (0..2).all(|i| status(s, i) == "ready"))
        .await;
    let mut chrome = Chrome::start(init).await;
    chrome
        .call(
            true,
            "Page.navigate",
            json!({"url": format!("http://{}/", bt.addr)}),
        )
        .await;
    let wait = Duration::from_secs(15);
    chrome
        .until("the page", wait, "typeof connectBtn === 'object'")
        .await;
    chrome.eval("connectBtn.click()").await;
    chrome
        .until(
            "playing",
            wait,
            "audio.currentTime > 1 && !audio.muted && hearing() !== null",
        )
        .await;
    (bt, ws, chrome)
}

#[tokio::test]
async fn a_jump_is_heard_at_once_through_mse() {
    let (_bt, mut ws, mut chrome) = listening("").await;
    assert_eq!(
        chrome.eval("audio.src.startsWith('blob:')").await,
        json!(true)
    );
    ws.send(json!({"type": "next"})).await;
    let state = ws.until("the jump", |s| s["currentIndex"] == 1).await;
    let jump_at = state["jumpAt"].as_f64().unwrap();
    chrome
        .until(
            "the new Song to be heard",
            Duration::from_secs(1),
            &format!("!audio.muted && hearing() >= {jump_at}"),
        )
        .await;
}

#[tokio::test]
async fn choosing_a_song_from_the_queue_plays_it_for_every_listener() {
    let (_bt, mut ws, mut chrome) = listening("").await;
    ws.send(json!({"type": "pause"})).await;
    ws.until("paused", |s| s["playing"] == false).await;
    let wait = Duration::from_secs(5);
    chrome.until("the page to pause", wait, "!playing").await;
    chrome
        .eval(
            "const song = queueEl.children[1].querySelector('button.queue-song'); song.focus(); song.click()",
        )
        .await;
    let state = ws
        .until("the selected song", |s| s["currentIndex"] == 1)
        .await;
    assert_eq!(state["playing"], true);
    assert!(state["positionSec"].as_f64().unwrap() < 1.0);
    let jump_at = state["jumpAt"].as_f64().unwrap();
    chrome
        .until(
            "the selected song to be current and focused",
            wait,
            "queueEl.children[1].getAttribute('aria-current') === 'true' \
             && document.activeElement === queueEl.children[1].querySelector('button.queue-song')",
        )
        .await;
    chrome
        .until(
            "the selected song to be heard",
            Duration::from_secs(15),
            &format!("!audio.muted && hearing() >= {jump_at}"),
        )
        .await;
}

#[tokio::test]
async fn only_a_large_delay_is_skipped_and_the_speed_is_left_alone() {
    let (_bt, _ws, mut chrome) = listening("").await;
    // Playing slowly builds up delay, as late audio from the network would.
    chrome.eval("audio.playbackRate = 0.1").await;
    // At this speed only a skip can get this far in time.
    chrome
        .until(
            "the skip to live",
            Duration::from_secs(20),
            "audio.currentTime > 9 && audio.playbackRate === 0.1",
        )
        .await;
}

#[tokio::test]
async fn without_mse_a_jump_reconnects_the_stream() {
    let (_bt, mut ws, mut chrome) = listening("delete window.MediaSource;").await;
    assert_eq!(
        chrome.eval("audio.src.endsWith('/stream')").await,
        json!(true)
    );
    ws.send(json!({"type": "next"})).await;
    ws.until("the jump", |s| s["currentIndex"] == 1).await;
    chrome
        .until(
            "the reconnected stream to play",
            Duration::from_secs(15),
            "audio.src.includes('/stream?t=') && audio.currentTime > 0 && !audio.muted",
        )
        .await;
}

#[tokio::test]
async fn pause_mutes_at_once_and_resume_unmutes() {
    let (_bt, mut ws, mut chrome) = listening("").await;
    // Muted before the server has even heard of it.
    assert_eq!(
        chrome.eval("toggleBtn.click(); audio.muted").await,
        json!(true)
    );
    ws.until("paused", |s| s["playing"] == false).await;
    let wait = Duration::from_secs(5);
    chrome.until("the page to see it", wait, "!playing").await;
    // The stream goes on (silent), so a locked phone keeps its audio session.
    let t = chrome.eval("audio.currentTime").await.as_f64().unwrap();
    chrome
        .until(
            "the stream to go on",
            wait,
            &format!("!audio.paused && audio.currentTime > {t} + 0.5 && audio.muted"),
        )
        .await;
    chrome.eval("toggleBtn.click()").await;
    chrome
        .until("unmuted", wait, "playing && !audio.muted")
        .await;
}

#[tokio::test]
async fn the_page_reconnects_when_bt_restarts() {
    let (mut bt, _ws, mut chrome) = listening("").await;
    chrome
        .eval("window.oldWs = ws; window.oldFeed = feed")
        .await;
    bt.restart(|_| {});
    chrome
        .until(
            "the WebSocket and the audio to come back",
            Duration::from_secs(20),
            "ws !== oldWs && ws.readyState === WebSocket.OPEN && feed !== oldFeed \
             && audio.currentTime > 0.5 && audio.muted === !playing",
        )
        .await;
}

#[tokio::test]
async fn seeking_with_the_progress_bar_moves_playback() {
    let (_bt, mut ws, mut chrome) = listening("").await;
    let wait = Duration::from_secs(5);
    chrome
        .until(
            "the bar",
            wait,
            "!trackProgress.disabled && trackProgress.max == 60",
        )
        .await;
    chrome
        .eval("trackProgress.value = 30; trackProgress.dispatchEvent(new Event('change'))")
        .await;
    ws.until("the seek", |s| {
        s["positionSec"]
            .as_f64()
            .is_some_and(|p| (30.0..31.0).contains(&p))
    })
    .await;
    chrome
        .until(
            "the time to follow",
            wait,
            "playbackTime.textContent.startsWith('0:3') && playbackTime.textContent.endsWith('/ 1:00')",
        )
        .await;
}

#[tokio::test]
async fn the_loop_button_cycles_through_shared_modes() {
    let bt = Bt::start(2);
    let mut ws = bt.ws().await;
    let mut chrome = Chrome::start("").await;
    chrome
        .call(
            true,
            "Page.navigate",
            json!({"url": format!("http://{}/", bt.addr)}),
        )
        .await;
    let wait = Duration::from_secs(5);
    chrome
        .until(
            "loop available and released",
            wait,
            "typeof loopBtn === 'object' && !loopBtn.disabled && loopBtn.textContent === 'Loop off'",
        )
        .await;
    chrome.eval("loopBtn.click()").await;
    ws.until("queue loop", |s| s["loop"] == "queue").await;
    chrome
        .until(
            "queue loop shown",
            wait,
            "loopBtn.textContent === 'Loop queue'",
        )
        .await;

    chrome.eval("loopBtn.click()").await;
    ws.until("song loop", |s| s["loop"] == "song").await;
    chrome
        .until(
            "song loop shown",
            wait,
            "loopBtn.textContent === 'Loop song'",
        )
        .await;

    chrome.eval("loopBtn.click()").await;
    ws.until("loop off", |s| s["loop"] == "off").await;
    chrome
        .until("loop off shown", wait, "loopBtn.textContent === 'Loop off'")
        .await;

    chrome.eval("loopBtn.click(); loopBtn.click()").await;
    ws.until("two quick clicks reach song loop", |s| s["loop"] == "song")
        .await;
}

#[tokio::test]
async fn play_next_is_available_for_entries_that_can_move() {
    let bt = Bt::start(2);
    let mut ws = bt.ws().await;
    ws.send(json!({"type": "pause"})).await;
    for id in ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"] {
        ws.add(&format!("https://youtu.be/{id}")).await;
    }
    ws.until("all entries ready", |s| {
        (0..3).all(|i| status(s, i) == "ready")
    })
    .await;
    let mut chrome = Chrome::start("").await;
    chrome
        .call(
            true,
            "Page.navigate",
            json!({"url": format!("http://{}/", bt.addr)}),
        )
        .await;
    let wait = Duration::from_secs(5);
    chrome
        .until("the three entries", wait, "queueEl.children.length === 3")
        .await;
    assert_eq!(
        chrome
            .eval(
                "[...queueEl.children].map(row => row.querySelector('button.play-next')?.textContent ?? null)"
            )
            .await,
        json!([null, null, "Play next"]),
    );
    chrome
        .eval("queueEl.children[2].querySelector('button.play-next').click()")
        .await;
    chrome
        .until(
            "the moved entry next",
            wait,
            "queueEl.children[1].querySelector('.title').textContent === 'Song ccccccccccc' \
             && !queueEl.children[1].querySelector('button.play-next')",
        )
        .await;
}

#[tokio::test]
async fn entries_can_be_added_and_removed_from_the_page() {
    let (_bt, _ws, mut chrome) = listening("").await;
    let wait = Duration::from_secs(15);
    chrome
        .until(
            "credits on the current song and in the queue",
            wait,
            "nowCreditsEl.textContent === 'First Artist, Second Artist · An Album' \
             && !nowCreditsEl.hidden \
             && queueEl.children[0].querySelector('.credits').textContent === nowCreditsEl.textContent \
             && queueEl.children[1].querySelector('.credits').textContent === 'Example Channel'",
        )
        .await;
    // One upcoming Entry: nothing to shuffle.
    assert_eq!(chrome.eval("shuffleBtn.disabled").await, json!(true));
    chrome
        .eval("urlInput.value = 'https://youtu.be/ccccccccccc'; document.getElementById('add').requestSubmit()")
        .await;
    chrome
        .until(
            "the new Entry",
            wait,
            "queueEl.children.length === 3 && queueEl.lastChild.classList.contains('status-ready') \
             && queueEl.lastChild.textContent.includes('Song ccccccccccc') \
             && queueEl.lastChild.querySelector('.credits').hidden",
        )
        .await;
    assert_eq!(chrome.eval("shuffleBtn.disabled").await, json!(false));
    chrome
        .eval("urlInput.value = 'https://example.com/x'; document.getElementById('add').requestSubmit()")
        .await;
    chrome
        .until("the error", wait, "errorEl.textContent !== ''")
        .await;
    assert_eq!(chrome.eval("queueEl.children.length").await, json!(3));
    chrome
        .eval("const remove = queueEl.lastChild.querySelector('button.remove'); remove.focus(); remove.click()")
        .await;
    chrome
        .until(
            "the entry removed and focus on the previous entry",
            wait,
            "queueEl.children.length === 2 && document.activeElement === queueEl.lastChild.querySelector('button.remove')",
        )
        .await;
    assert_eq!(chrome.eval("shuffleBtn.disabled").await, json!(true));
}

/// Runs before the page: records the Media Session handlers the page sets in `handlers`, and
/// the last position it sets in `position`.
const CAPTURE_MEDIA_HANDLERS: &str = "window.handlers = {}; window.position = undefined; \
    const setHandler = MediaSession.prototype.setActionHandler; \
    MediaSession.prototype.setActionHandler = function (action, handler) { \
      handlers[action] = handler; return setHandler.call(this, action, handler); }; \
    const setPosition = MediaSession.prototype.setPositionState; \
    MediaSession.prototype.setPositionState = function (state) { \
      position = state; return setPosition.call(this, state); };";

#[tokio::test]
async fn lock_screen_controls_show_the_song_tune_out_and_control_the_radio() {
    let (_bt, mut ws, mut chrome) = listening(CAPTURE_MEDIA_HANDLERS).await;
    let wait = Duration::from_secs(5);
    chrome
        .until(
            "the current song on the lock screen",
            wait,
            "const m = navigator.mediaSession.metadata; \
             m.title === 'Song aaaaaaaaaaa' && m.artist === 'First Artist, Second Artist' \
             && m.album === 'An Album' \
             && m.artwork[0].src === 'https://i.ytimg.com/vi/aaaaaaaaaaa/hqdefault.jpg'",
        )
        .await;
    assert_eq!(
        chrome
            .eval("handlers.seekbackward === null && handlers.seekforward === null")
            .await,
        json!(true)
    );
    // Pause tunes this Listener out, for them only: the phone then shows play.
    assert_eq!(
        chrome
            .eval("handlers.pause(); audio.paused && !wantAudio && !connectBtn.hidden")
            .await,
        json!(true)
    );
    // Tuned out, the other controls still work for everyone, and the Radio never paused.
    chrome.eval("handlers.nexttrack()").await;
    let state = ws.until("the next song", |s| s["currentIndex"] == 1).await;
    assert_eq!(state["playing"], true);
    chrome
        .until(
            "the next song on the lock screen, still tuned out",
            wait,
            "navigator.mediaSession.metadata.title === 'Song bbbbbbbbbbb' && audio.paused",
        )
        .await;
    // Play tunes back in at the live moment.
    let jump_at = state["jumpAt"].as_f64().unwrap();
    chrome.eval("handlers.play()").await;
    chrome
        .until(
            "tuned in again, live",
            Duration::from_secs(15),
            &format!(
                "!audio.paused && connectBtn.hidden && !audio.muted && hearing() >= {jump_at}"
            ),
        )
        .await;
    chrome.eval("handlers.previoustrack()").await;
    ws.until("back to the first song", |s| s["currentIndex"] == 0)
        .await;
    // A command that never reaches bt says so.
    chrome
        .eval("window.fetch = () => Promise.reject(new TypeError()); handlers.nexttrack()")
        .await;
    chrome
        .until(
            "the error",
            wait,
            "errorEl.textContent === 'Could not reach bt'",
        )
        .await;
}

#[tokio::test]
async fn the_lock_screen_shows_the_position_and_seeks() {
    let (_bt, mut ws, mut chrome) = listening(CAPTURE_MEDIA_HANDLERS).await;
    let wait = Duration::from_secs(5);
    chrome
        .until(
            "the position on the lock screen",
            wait,
            "position?.duration === 60 && position.playbackRate === 1 && position.position >= 0",
        )
        .await;
    chrome
        .eval("handlers.seekto({ action: 'seekto', seekTime: 30 })")
        .await;
    ws.until("the seek", |s| {
        s["positionSec"].as_f64().is_some_and(|p| p >= 30.0)
    })
    .await;
    chrome
        .until(
            "the new position on the lock screen",
            wait,
            "position.position >= 30 && position.position < 40",
        )
        .await;
    // While the Radio is paused, a tuned-in phone plays silence: no position to move on.
    ws.send(json!({"type": "pause"})).await;
    chrome
        .until("no position", wait, "!playing && position === undefined")
        .await;
    ws.send(json!({"type": "play"})).await;
    chrome
        .until(
            "the position back",
            wait,
            "playing && position.position >= 30",
        )
        .await;
}

#[tokio::test]
async fn lock_screen_commands_pass_the_access_link_checks() {
    // A free port, so the public URL can match the page's origin, as it does in production.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let origin = format!("http://127.0.0.1:{port}");
    let token = "67e55044-10b1-426f-9247-bb680e5fe0c8";
    let _bt = Bt::start_with(
        60,
        vec![
            ("BT_ADDR", format!("127.0.0.1:{port}")),
            ("BT_ACCESS_TOKENS", format!("lorena:{token}")),
            ("BT_PUBLIC_URL", origin.clone()),
        ],
    );
    let mut chrome = Chrome::start(CAPTURE_MEDIA_HANDLERS).await;
    chrome
        .call(
            true,
            "Page.navigate",
            json!({"url": format!("{origin}/?token={token}")}),
        )
        .await;
    let wait = Duration::from_secs(15);
    chrome
        .until(
            "the page and its first State",
            wait,
            "typeof handlers === 'object' && ws?.readyState === WebSocket.OPEN && playing",
        )
        .await;
    chrome.eval("post({ type: 'pause' })").await;
    chrome
        .until(
            "the Radio to pause",
            wait,
            "!playing && errorEl.textContent === ''",
        )
        .await;
    // A revoked Access link: a readable error, not the refusal page's HTML.
    chrome
        .call(true, "Network.clearBrowserCookies", json!({}))
        .await;
    chrome.eval("post({ type: 'play' })").await;
    chrome
        .until(
            "the refusal",
            wait,
            "errorEl.textContent === 'bt refused that (401): try reloading'",
        )
        .await;
}
