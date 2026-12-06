// SPDX-FileCopyrightText: 2026 Lorena Jiménez, Luis Liñán
// SPDX-License-Identifier: MIT

//! Helpers shared by the test binaries: run the real `bt` with real ffmpeg and
//! `tests/fake-yt-dlp.sh`, and talk to it.

// Each test binary uses only some of these.
#![allow(dead_code)]

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;

/// A running `bt` and its files, killed on drop.
pub struct Bt {
    /// The `bt` process.
    child: Child,
    /// The address it listens on.
    pub addr: String,
    /// Its cache, state file and logs.
    dir: TempDir,
    /// How long each fake Song lasts.
    seconds: u32,
    /// Extra environment variables `bt` runs with.
    env: Vec<(&'static str, String)>,
    /// Extra lines for a config file that replaces the `BT_*` variables, if any.
    config: Option<String>,
}

/// Kills `bt`, and prints its stderr if the test is failing.
impl Drop for Bt {
    fn drop(&mut self) {
        _ = self.child.kill();
        _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!("bt's stderr:\n{}", stderr(&self.dir));
        }
    }
}

/// Starts, stops and inspects `bt`.
impl Bt {
    /// Starts `bt` on a free port, with a fresh cache and state file.
    ///
    /// Each fake Song lasts `seconds`.
    pub fn start(seconds: u32) -> Self {
        Self::start_with(seconds, Vec::new())
    }

    /// Starts `bt` like [`Bt::start`], with the extra environment variables `env`.
    pub fn start_with(seconds: u32, env: Vec<(&'static str, String)>) -> Self {
        Self::start_from(seconds, env, None)
    }

    /// Starts `bt` like [`Bt::start`], configured by a config file alone, with no `BT_*`
    /// variables.
    ///
    /// The file sets the address, files and yt-dlp, followed by the TOML in `extra`.
    pub fn start_with_config(seconds: u32, extra: &str) -> Self {
        Self::start_from(seconds, Vec::new(), Some(extra.into()))
    }

    /// Starts `bt` with the extra variables `env` and, if `config` is set, a config file with
    /// those extra lines instead of the `BT_*` variables.
    fn start_from(seconds: u32, env: Vec<(&'static str, String)>, config: Option<String>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (child, addr) = Self::spawn(&dir, seconds, "127.0.0.1:0", &env, config.as_deref());
        Bt {
            child,
            addr,
            dir,
            seconds,
            env,
            config,
        }
    }

    /// Kills `bt` and starts it again with the same files, on the same address.
    ///
    /// `between` gets their directory and runs while `bt` is down.
    pub fn restart(&mut self, between: impl FnOnce(&Path)) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        between(self.dir.path());
        (self.child, self.addr) = Self::spawn(
            &self.dir,
            self.seconds,
            &self.addr,
            &self.env,
            self.config.as_deref(),
        );
    }

    /// Spawns `bt` with its files in `dir` and the extra variables `env`, and waits until it
    /// listens on `addr`.
    ///
    /// With `config`, the address, files and yt-dlp go in `$XDG_CONFIG_HOME/bt/config.toml`,
    /// followed by `config`, instead of in `BT_*` variables. Either way, the developer's own
    /// config file is never read.
    ///
    /// Its stderr (and its ffmpegs') goes to a file, as ffmpeg always complains when `bt` is
    /// killed. Returns the process and the address it listens on.
    ///
    /// # Panics
    ///
    /// Panics with that stderr if `bt` exits before listening.
    fn spawn(
        dir: &TempDir,
        seconds: u32,
        addr: &str,
        env: &[(&str, String)],
        config: Option<&str>,
    ) -> (Child, String) {
        let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-yt-dlp.sh");
        let settings = [
            ("BT_ADDR", "addr", addr.to_string()),
            ("BT_CACHE_DIR", "cache_dir", path(dir, "cache")),
            ("BT_STATE_FILE", "state_file", path(dir, "data/state.json")),
            ("BT_HISTORY_DIR", "history_dir", path(dir, "data/history")),
            ("BT_YTDLP", "ytdlp", fake.into()),
        ];
        let xdg = dir.path().join("config");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_bt"));
        cmd.env("XDG_CONFIG_HOME", &xdg).env_remove("BT_CONFIG");
        if let Some(extra) = config {
            let mut toml = String::new();
            for (_, key, value) in &settings {
                toml += &format!("{key} = {value:?}\n");
            }
            std::fs::create_dir_all(xdg.join("bt")).unwrap();
            std::fs::write(xdg.join("bt/config.toml"), toml + extra).unwrap();
        } else {
            cmd.envs(settings.iter().map(|(var, _, value)| (var, value)));
        }
        let log = File::options()
            .create(true)
            .append(true)
            .open(dir.path().join("stderr.log"))
            .unwrap();
        let mut child = cmd
            .env("FAKE_YTDLP_LOG", dir.path().join("yt-dlp.log"))
            .env("FAKE_YTDLP_SECONDS", seconds.to_string())
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .expect("spawn bt");
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let addr = loop {
            let line = lines
                .next()
                .unwrap_or_else(|| panic!("bt exited before listening:\n{}", stderr(dir)))
                .unwrap();
            if let Some((_, addr)) = line.split_once("listening on ") {
                break addr.trim().to_string();
            }
        };
        // Keep draining the log so bt never blocks on a full pipe.
        std::thread::spawn(move || lines.for_each(drop));
        (child, addr)
    }

    /// Sends `bt` the signal `sig` (as `kill` names it, e.g. `TERM`) and waits (up to 5 s) for it
    /// to exit.
    ///
    /// # Panics
    ///
    /// Panics if `bt` is still running after 5 s.
    pub fn stop(&mut self, sig: &str) -> std::process::ExitStatus {
        let pid = self.child.id().to_string();
        let sent = Command::new("kill").args(["-s", sig, &pid]).status();
        assert!(sent.unwrap().success(), "kill -s {sig} {pid}");
        for _ in 0..100 {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("bt still running 5 s after SIG{sig}");
    }

    /// Returns the directory with its cache, state file and logs.
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// Returns the file where the fake yt-dlp logs its calls.
    pub fn ytdlp_log(&self) -> PathBuf {
        self.dir.path().join("yt-dlp.log")
    }

    /// Waits (up to 15 s) for the state file to match `want`.
    ///
    /// The file is written in the background, so it can lag behind the published State.
    ///
    /// # Panics
    ///
    /// Panics with `what` if it doesn't match in time.
    pub async fn saved(&self, what: &str, want: impl Fn(&Value) -> bool) {
        let path = self.dir.path().join("data/state.json");
        for _ in 0..300 {
            let json = std::fs::read(&path).unwrap_or_default();
            if serde_json::from_slice(&json).is_ok_and(|saved| want(&saved)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting for {what} to be saved");
    }

    /// Connects a new Listener.
    pub async fn ws(&self) -> Ws {
        self.ws_with(&[]).await
    }

    /// Connects a new Listener whose handshake has the extra headers `headers` (name and value).
    pub async fn ws_with(&self, headers: &[(&'static str, &str)]) -> Ws {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = format!("ws://{}/ws", self.addr)
            .into_client_request()
            .unwrap();
        for (k, v) in headers {
            req.headers_mut().insert(*k, v.parse().unwrap());
        }
        let (ws, _) = tokio_tungstenite::connect_async(req)
            .await
            .expect("connect /ws");
        Ws(ws)
    }
}

/// A Listener's WebSocket.
pub struct Ws(
    /// The connection.
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
);

/// Sends commands and waits for messages.
impl Ws {
    /// Sends `msg` as JSON.
    pub async fn send(&mut self, msg: Value) {
        self.0.send(Message::text(msg.to_string())).await.unwrap();
    }

    /// Waits for the next message.
    pub async fn recv(&mut self) -> Value {
        loop {
            let msg = self.0.next().await.expect("ws closed").expect("ws error");
            if let Message::Text(text) = msg {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    /// Waits (up to 15 s) for a message matching `want` and returns it.
    ///
    /// # Panics
    ///
    /// Panics with `what` if none arrives in time.
    pub async fn until(&mut self, what: &str, want: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let msg = self.recv().await;
                if want(&msg) {
                    return msg;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    /// Adds the link `url` to the Queue.
    pub async fn add(&mut self, url: &str) {
        self.send(json!({"type": "add", "url": url})).await;
    }
}

/// Returns the path `rel` in `dir`, as a string.
fn path(dir: &TempDir, rel: &str) -> String {
    dir.path().join(rel).to_str().unwrap().into()
}

/// Returns what the `bt` with its files in `dir` has written to stderr, across restarts.
pub fn stderr(dir: &TempDir) -> String {
    let log = std::fs::read(dir.path().join("stderr.log")).unwrap_or_default();
    String::from_utf8_lossy(&log).into_owned()
}

/// Returns the status of the Entry `i`, or an empty string if there is none.
pub fn status(state: &Value, i: usize) -> &str {
    state["queue"][i]["status"].as_str().unwrap_or_default()
}

/// Requests `path` and reads at least `body_bytes` of the response's body.
///
/// Returns the lower-cased header block and the body bytes read so far.
pub fn get(addr: &str, path: &str, body_bytes: usize) -> (String, Vec<u8>) {
    get_with(addr, path, "", body_bytes)
}

/// Requests `path` like [`get`], with extra headers.
///
/// `headers` are raw header lines, each ending in `\r\n`.
pub fn get_with(addr: &str, path: &str, headers: &str, body_bytes: usize) -> (String, Vec<u8>) {
    let mut tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        tcp,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nRange: bytes=0-1\r\n{headers}\r\n"
    )
    .unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = tcp.read(&mut chunk).expect("read response");
        assert!(n > 0, "connection closed early");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            && buf.len() >= end + 4 + body_bytes
        {
            let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
            return (head, buf[end + 4..].to_vec());
        }
    }
}

/// Sends `body` to `POST /api/cmd`, with extra raw header lines `headers` (each ending in `\r\n`).
///
/// Returns the status code and the response body.
pub fn post_cmd(addr: &str, headers: &str, body: &str) -> (u16, String) {
    let mut tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        tcp,
        "POST /api/cmd HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut res = String::new();
    tcp.read_to_string(&mut res).expect("read response");
    let (head, body) = res.split_once("\r\n\r\n").expect("a full response");
    let status = head.split(' ').nth(1).and_then(|s| s.parse().ok());
    (status.expect("a status line"), body.into())
}
