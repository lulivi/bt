// SPDX-FileCopyrightText: 2026 Lorena Jiménez, Luis Liñán
// SPDX-License-Identifier: MIT

"use strict";

const audio = document.getElementById("radio");
const connectBtn = document.getElementById("connect");
const audioStatus = document.getElementById("audio-status");

// --- Audio: one endless stream; reconnect it when it breaks or stalls. ---
let wantAudio = false;
let backoff = 1000;
let retryTimer = null;
let lastTime = -1;
let lastProgress = Date.now();

// --- Stream time: the server counts how much audio it has broadcast. Each state message
// carries that clock, so we know which moment of the broadcast we are hearing. ---
// How far the first audio of a new connection is behind the moment we asked for it
// (encoder and network). Tune if the old Song bleeds after a jump (raise) or the new
// Song's start is cut (lower).
const STREAM_LATENCY = 0.15;
let clockOffset = null; // server stream time minus local time, in seconds
let streamRequestedAt = null; // local time the current stream was requested

/** The stream time this Listener is hearing now, or null while unknown. */
function hearing() {
  if (clockOffset === null || streamRequestedAt === null) return null;
  return streamRequestedAt + clockOffset - STREAM_LATENCY + audio.currentTime;
}

// Where the browser can play MP3 through Media Source Extensions, we feed it the stream
// ourselves. A plain <audio src> buffers seconds ahead and ignores seeks within that buffer
// (phones do), so a Jump would be heard late; with MSE we own the buffer and can seek in it.
const MSE = !!window.MediaSource && MediaSource.isTypeSupported("audio/mpeg");
const KEEP_PLAYED = 10; // seconds of already-played audio kept in the MSE buffer
let feed = null; // aborts the current MSE fetch

function startStream(fresh) {
  streamRequestedAt = performance.now() / 1000;
  lastProgress = Date.now();
  if (MSE) startFeed();
  else audio.src = fresh ? "/stream?t=" + Date.now() : "/stream";
  audio.play().catch(() => {});
}

/** Resolves when `sb` finishes its current update, rejects if it fails. */
function updated(sb) {
  return new Promise((resolve, reject) => {
    sb.onupdateend = resolve;
    sb.onerror = reject;
  });
}

/** Plays a fresh `/stream` connection through a new MediaSource. Any failure reconnects. */
function startFeed() {
  feed?.abort();
  const abort = (feed = new AbortController());
  const source = new MediaSource();
  if (audio.src.startsWith("blob:")) URL.revokeObjectURL(audio.src);
  audio.src = URL.createObjectURL(source);
  source.addEventListener(
    "sourceopen",
    async () => {
      try {
        const sb = source.addSourceBuffer("audio/mpeg");
        sb.mode = "sequence"; // the stream has no timestamps: play the bytes in order from 0
        const res = await fetch("/stream", { signal: abort.signal, cache: "no-store" });
        const reader = res.body.getReader();
        for (;;) {
          const { done, value } = await reader.read();
          if (done) throw new Error("stream ended");
          const b = sb.buffered;
          if (b.length > 0 && audio.currentTime - b.start(0) > 2 * KEEP_PLAYED) {
            sb.remove(0, audio.currentTime - KEEP_PLAYED);
            await updated(sb);
          }
          sb.appendBuffer(value);
          await updated(sb);
        }
      } catch {
        if (!abort.signal.aborted) scheduleReconnect();
      }
    },
    { once: true },
  );
}

function scheduleReconnect() {
  if (!wantAudio || retryTimer) return;
  audioStatus.textContent = "Reconnecting audio…";
  retryTimer = setTimeout(() => {
    retryTimer = null;
    startStream(true);
  }, backoff);
  backoff = Math.min(backoff * 2, 30000);
}

/** Tunes this Listener in: plays the Radio from the live moment. */
function tuneIn(fresh) {
  wantAudio = true;
  connectBtn.hidden = true;
  startStream(fresh);
}

/** Tunes this Listener out: stops playing and fetching the Radio, for this Listener only. */
function tuneOut() {
  wantAudio = false;
  clearTimeout(retryTimer);
  retryTimer = null;
  feed?.abort();
  audio.pause();
  audioStatus.textContent = "";
  connectBtn.hidden = false;
}

connectBtn.addEventListener("click", () => tuneIn(false));

audio.addEventListener("error", scheduleReconnect);
audio.addEventListener("playing", () => {
  audioStatus.textContent = "Connected";
});

// `stalled` fires spuriously in some browsers, so watch currentTime instead.
setInterval(() => {
  if (!wantAudio) return;
  if (audio.currentTime !== lastTime) {
    lastTime = audio.currentTime;
    lastProgress = Date.now();
    backoff = 1000;
  } else if (Date.now() - lastProgress > 10000) {
    scheduleReconnect();
  }
}, 1000);

// Stay near the live edge. The browser plays from its own buffer, so what is buffered ahead
// is how late this Listener hears the Radio (and its controls). Network hiccups grow that
// buffer for good unless we catch up: gently by playing faster, or by jumping ahead.
// Browsers append to `buffered` in ~1 s steps, so the real delay is the lowest reading
// over a few seconds, not the latest one.
// Tune these if phones stutter (raise LAG_FLOOR) or controls still feel slow (lower them).
const LAG_FLOOR = 0.3; // seconds: never play faster with less than this buffered
const LAG_CATCH_UP = 0.8; // seconds of delay above which we play faster
const LAG_JUMP = 4; // seconds of delay above which we jump to the live edge
const CATCH_UP_RATE = 1.1;
const LAG_WINDOW = 4000; // ms of readings the delay is taken over
let lagReadings = [];

setInterval(() => {
  if (!wantAudio || audio.paused || audio.buffered.length === 0) return;
  const edge = audio.buffered.end(audio.buffered.length - 1);
  const ahead = edge - audio.currentTime;
  const now = Date.now();
  lagReadings = lagReadings.filter((r) => now - r.at < LAG_WINDOW);
  lagReadings.push({ at: now, ahead });
  const delay = Math.min(...lagReadings.map((r) => r.ahead));

  if (delay > LAG_JUMP) {
    try {
      audio.currentTime = edge - 1;
      lagReadings = [];
    } catch {
      // Not seekable in this browser: playing faster still gets there.
    }
  }
  if (ahead < LAG_FLOOR) audio.playbackRate = 1;
  else if (delay > LAG_CATCH_UP) audio.playbackRate = CATCH_UP_RATE;
  else audio.playbackRate = 1;
}, 250);

// Drop whatever is buffered and play from the live edge, so a change on the Radio is heard
// now rather than a few seconds late. Every Listener does this, which also syncs them.
function goLive() {
  if (!wantAudio) return;
  // Without MSE the browser ignores seeks in its buffer: a fresh connection starts live.
  if (!MSE) return startStream(true);
  const b = audio.buffered;
  if (b.length === 0) return;
  const target = b.end(b.length - 1) - LAG_FLOOR;
  if (target - audio.currentTime < 0.2) return;
  try {
    audio.currentTime = target;
    lagReadings = [];
  } catch {
    // Not seekable in this browser: the catch-up above still gets there, just slower.
  }
}

// --- Shared state over a WebSocket; the server sends the full state on every change. ---
const nowEl = document.getElementById("now");
const nowCreditsEl = document.getElementById("now-credits");
const queueEl = document.getElementById("queue");
const errorEl = document.getElementById("error");
const wsStatus = document.getElementById("ws-status");
const urlInput = document.getElementById("url");
const toggleBtn = document.getElementById("toggle");
const loopBtn = document.getElementById("loop");
const shuffleBtn = document.getElementById("shuffle");
const progressEl = document.getElementById("playback-progress");
const trackProgress = document.getElementById("track-progress");
const playbackTime = document.getElementById("playback-time");
let playing = true;
let progressSample = null;
let progressDrag = null;
let lastJumpAt; // undefined until the first state
// After a Jump, the buffer can still hold old audio: stay muted until our playback
// reaches the stream time of the jump, so the change is heard cleanly and in sync.
let holdUntil = null;
let holdSince = 0;

function applyMute() {
  audio.muted = !playing || holdUntil !== null;
}

function jumpTo(at) {
  const now = hearing();
  // Already past it (a Jump missed while the WebSocket was down): nothing to skip.
  if (now !== null && now >= at) return;
  // Without MSE, reconnecting skips the old audio, so there is nothing to hold.
  if (!MSE) return goLive();
  // Hidden (locked phone): timers are throttled, so just skip ahead and accept the overlap.
  if (now === null || document.visibilityState !== "visible") return goLive();
  holdUntil = at;
  holdSince = Date.now();
  // Skip the old audio as far as it is already buffered.
  const b = audio.buffered;
  if (b.length === 0) return;
  const target = Math.min(audio.currentTime + (at - now), b.end(b.length - 1) - LAG_FLOOR);
  if (target > audio.currentTime + 0.2) {
    try {
      audio.currentTime = target;
      lagReadings = [];
    } catch {
      // Not seekable: the hold still keeps the old Song quiet.
    }
  }
}

setInterval(() => {
  if (holdUntil === null) return;
  const now = hearing();
  // Give up after 5 s so a wrong estimate can never leave us muted.
  if ((now !== null && now >= holdUntil) || Date.now() - holdSince > 5000) {
    holdUntil = null;
    applyMute();
  }
}, 50);

let ws = null;
let wsBackoff = 1000;
let wsTimer = null;

function connectWs() {
  clearTimeout(wsTimer);
  wsTimer = null;
  loopBtn.disabled = true;
  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  ws = new WebSocket(proto + "//" + location.host + "/ws");
  ws.onopen = () => {
    wsBackoff = 1000;
    wsStatus.textContent = "";
  };
  ws.onmessage = (event) => {
    const msg = JSON.parse(event.data);
    if (msg.type === "state") {
      clockOffset = msg.clock - performance.now() / 1000;
      render(msg);
    }
    else if (msg.type === "error") errorEl.textContent = msg.message;
  };
  ws.onclose = () => {
    loopBtn.disabled = true;
    shuffleBtn.disabled = true;
    wsStatus.textContent = "Reconnecting…";
    wsTimer = setTimeout(connectWs, wsBackoff);
    wsBackoff = Math.min(wsBackoff * 2, 30000);
  };
}

function send(msg) {
  if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(msg));
}

function formatDuration(seconds) {
  if (seconds == null) return "";
  const s = Math.round(seconds);
  return Math.floor(s / 60) + ":" + String(s % 60).padStart(2, "0");
}

function renderProgress(preview = null) {
  if (progressSample === null) return;
  const { uid, positionSec, at, duration } = progressSample;
  const serverNow = performance.now() / 1000 + clockOffset;
  const elapsed = playing ? Math.max(0, serverNow - at) : 0;
  const dragging = progressDrag?.uid === uid;
  let position = preview ?? (dragging ? trackProgress.valueAsNumber : positionSec + elapsed);
  if (duration !== null) {
    position = Math.min(position, duration);
    if (!dragging && preview === null) trackProgress.valueAsNumber = position;
  }
  const label = formatDuration(position) + (duration === null ? "" : " / " + formatDuration(duration));
  if (playbackTime.textContent !== label) playbackTime.textContent = label;
  if (trackProgress.getAttribute("aria-valuetext") !== label) {
    trackProgress.setAttribute("aria-valuetext", label);
  }
}

setInterval(renderProgress, 100);

trackProgress.addEventListener("pointerdown", (event) => {
  if (progressSample) progressDrag = { uid: progressSample.uid, pointerId: event.pointerId };
});
function endProgressDrag(event) {
  const drag = progressDrag;
  if (drag?.pointerId !== event.pointerId) return;
  // The range's native change event may run after pointerup.
  setTimeout(() => {
    if (progressDrag === drag) progressDrag = null;
  }, 0);
}
window.addEventListener("pointerup", endProgressDrag);
window.addEventListener("pointercancel", endProgressDrag);
trackProgress.addEventListener("input", () => {
  if (!progressDrag || progressDrag.uid === progressSample?.uid) {
    renderProgress(trackProgress.valueAsNumber);
  }
});
trackProgress.addEventListener("change", () => {
  const drag = progressDrag;
  progressDrag = null;
  if (progressSample?.duration && (!drag || drag.uid === progressSample.uid)) {
    send({ type: "seek", positionSec: trackProgress.valueAsNumber });
  }
});

function renderCredits(element, entry) {
  const credits = [entry?.artists?.join(", "), entry?.album].filter(Boolean).join(" · ");
  element.textContent = credits;
  element.hidden = !credits;
}

function render(state) {
  const current = state.currentIndex == null ? null : state.queue[state.currentIndex];
  currentEntry = current;
  nowEl.textContent = current ? current.title : "Nothing";
  renderCredits(nowCreditsEl, current);
  // Pause is heard instantly by muting (never pausing: a locked phone would drop the audio
  // session); resuming skips the buffered silence, a jump mutes until the new Song.
  const resumed = state.playing && !playing;
  const jumped = lastJumpAt !== undefined && state.jumpAt !== lastJumpAt;
  playing = state.playing;
  lastJumpAt = state.jumpAt;
  if (jumped && wantAudio) jumpTo(state.jumpAt);
  else if (resumed) goLive();
  applyMute();
  renderMedia();
  toggleBtn.textContent = playing ? "⏸" : "▶";
  toggleBtn.setAttribute("aria-label", playing ? "Pause" : "Play");
  loopBtn.dataset.mode = state.loop;
  loopBtn.textContent = "Loop " + state.loop;
  loopBtn.disabled = false;
  const upcomingCount = state.currentIndex == null ? 0 : state.queue.length - state.currentIndex - 1;
  shuffleBtn.disabled = upcomingCount < 2;
  const hasProgress = current && Number.isFinite(state.positionSec) && Number.isFinite(state.at);
  progressEl.hidden = !hasProgress;
  if (hasProgress) {
    const duration = current.duration > 0 ? current.duration : null;
    progressSample = { uid: current.uid, positionSec: state.positionSec, at: state.at, duration };
    trackProgress.hidden = duration === null;
    trackProgress.disabled = duration === null;
    if (duration !== null) trackProgress.max = duration;
    renderProgress();
  } else {
    progressSample = null;
    trackProgress.disabled = true;
  }
  renderMediaPosition();
  const focused = document.activeElement?.closest("#queue button");
  const focusedIndex = focused ? Array.from(queueEl.children).indexOf(focused.closest("li")) : -1;
  queueEl.replaceChildren(
    ...state.queue.map((entry, i) => {
      const li = document.createElement("li");
      li.className = "status-" + entry.status;
      if (i === state.currentIndex) {
        li.classList.add("current");
        li.setAttribute("aria-current", "true");
      }
      const title = document.createElement("span");
      title.className = "title";
      title.textContent = entry.title;
      const credits = document.createElement("span");
      credits.className = "credits";
      renderCredits(credits, entry);
      const meta = document.createElement("span");
      meta.className = "meta";
      meta.textContent = [formatDuration(entry.duration), entry.status].filter(Boolean).join(" · ");
      const song = document.createElement("button");
      song.type = "button";
      song.className = "queue-song";
      song.dataset.uid = entry.uid;
      song.disabled = entry.status === "error";
      song.addEventListener("click", () => send({ type: "jump", uid: entry.uid }));
      song.append(title, credits, meta);
      const actions = document.createElement("span");
      if (current && i !== state.currentIndex && i !== state.currentIndex + 1) {
        const playNextBtn = document.createElement("button");
        playNextBtn.type = "button";
        playNextBtn.className = "play-next";
        playNextBtn.dataset.uid = entry.uid;
        playNextBtn.textContent = "Play next";
        playNextBtn.setAttribute("aria-label", "Play next: " + entry.title);
        playNextBtn.addEventListener("click", () => send({ type: "playNext", uid: entry.uid }));
        actions.append(playNextBtn, " ");
      }
      const remove = document.createElement("button");
      remove.type = "button";
      remove.className = "remove";
      remove.dataset.uid = entry.uid;
      remove.setAttribute("aria-label", "Remove " + entry.title);
      remove.textContent = "✕";
      remove.addEventListener("click", () => send({ type: "remove", uid: entry.uid }));
      actions.append(remove);
      const row = document.createElement("div");
      row.className = "entry";
      row.append(song, actions);
      li.append(row);
      return li;
    }),
  );
  if (focusedIndex >= 0) {
    const remainingIndex = state.queue.findIndex((entry) => entry.uid === focused.dataset.uid);
    const index = remainingIndex >= 0 ? remainingIndex : Math.min(focusedIndex, state.queue.length - 1);
    const row = queueEl.children[index];
    const same = remainingIndex >= 0 ? row.querySelector("button." + focused.className) : null;
    const button = same ?? row?.querySelector("button.remove") ?? loopBtn;
    button.focus({ preventScroll: true });
  }
}

document.getElementById("add").addEventListener("submit", (event) => {
  event.preventDefault();
  errorEl.textContent = "";
  send({ type: "add", url: urlInput.value });
  urlInput.value = "";
});

// Controls change the shared Radio for everyone. They never touch the local <audio>:
// pausing it would desync this Listener and let a locked phone drop the audio session.
toggleBtn.addEventListener("click", () => {
  if (playing) audio.muted = true; // don't wait for the round trip to go quiet
  send({ type: playing ? "pause" : "play" });
});
document.getElementById("prev").addEventListener("click", () => send({ type: "prev" }));
document.getElementById("next").addEventListener("click", () => send({ type: "next" }));
loopBtn.addEventListener("click", () => send({ type: "cycleLoop" }));
shuffleBtn.addEventListener("click", () => send({ type: "shuffle" }));

// --- Lock screen: the phone's media controls (lock screen, notification, headset buttons) show
// the Current entry. Pause and play tune this Listener out and back in; the rest control the
// Radio for everyone, over HTTP, since a locked phone's WebSocket may be asleep. The phone shows
// play or pause from whether <audio> plays, so the page never sets playbackState. ---
const media = navigator.mediaSession; // only in a secure context (HTTPS or localhost)
let currentEntry = null;
let mediaKey = null;

/** Shows the Current entry on the phone's media controls. */
function renderMedia() {
  if (!media) return;
  const entry = currentEntry;
  const meta = entry
    ? {
        title: entry.title,
        artist: entry.artists?.join(", ") ?? "",
        album: entry.album ?? "",
        artwork: [
          {
            src: "https://i.ytimg.com/vi/" + entry.videoId + "/hqdefault.jpg",
            sizes: "480x360",
            type: "image/jpeg",
          },
        ],
      }
    : { title: "Nothing" };
  // Only on a change: the phone fetches the artwork again on every new MediaMetadata.
  const key = JSON.stringify(meta);
  if (key !== mediaKey) {
    mediaKey = key;
    media.metadata = new MediaMetadata(meta);
  }
}

/**
 * Shows the Current entry's position on the phone's media controls, or none if it is unknown or
 * the Radio is paused: a tuned-in phone plays the silence, so it would move the position on.
 */
function renderMediaPosition() {
  if (!media?.setPositionState) return;
  if (progressSample?.duration == null || !playing) return media.setPositionState();
  const { positionSec, at, duration } = progressSample;
  const elapsed = Math.max(0, performance.now() / 1000 + clockOffset - at);
  media.setPositionState({
    duration,
    playbackRate: 1,
    position: Math.min(positionSec + elapsed, duration),
  });
}

/** Sends `msg` over HTTP; if it fails, shows why. */
async function post(msg) {
  try {
    const res = await fetch("/api/cmd", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(msg),
    });
    if (res.ok) return;
    // 400 and 503 explain themselves; anything else (a revoked Access link) has no useful text.
    errorEl.textContent = [400, 503].includes(res.status)
      ? await res.text()
      : "bt refused that (" + res.status + "): try reloading";
  } catch {
    errorEl.textContent = "Could not reach bt";
  }
}

const mediaHandlers = {
  // Also after the phone paused <audio> itself (a call).
  play: () => {
    if (!wantAudio || audio.paused) {
      tuneIn(true);
      renderMediaPosition();
    }
  },
  pause: tuneOut,
  nexttrack: () => post({ type: "next" }),
  previoustrack: () => post({ type: "prev" }),
  seekto: (details) => post({ type: "seek", positionSec: details.seekTime }),
  // Without these, iPhones show ±15 s buttons instead of previous and next.
  seekbackward: null,
  seekforward: null,
};
for (const [action, handler] of Object.entries(media ? mediaHandlers : {})) {
  try {
    media.setActionHandler(action, handler);
  } catch {
    // This browser doesn't know the action.
  }
}

// A phone coming back from a locked screen: reconnect now instead of waiting for backoff.
document.addEventListener("visibilitychange", () => {
  // The old socket may report OPEN while actually dead, so always replace it.
  if (document.visibilityState !== "visible") return;
  if (ws) {
    ws.onclose = null;
    ws.close();
  }
  connectWs();
});

connectWs();

// The history only exists with access links: show its link when the server has one for us.
fetch("/api/history", { method: "HEAD" })
  .then((res) => {
    document.getElementById("history").hidden = !res.ok;
  })
  .catch(() => {});
