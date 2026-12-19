// SPDX-FileCopyrightText: 2026 Lorena Jiménez, Luis Liñán
// SPDX-License-Identifier: MIT

//! Everything YouTube: turning pasted links into video IDs, and running yt-dlp on those IDs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Deserialize;
use tokio::process::Command;
use url::Url;

use crate::cache::DOWNLOAD_PREFIX;

/// The hosts of YouTube video pages, besides `youtu.be`.
const HOSTS: [&str; 4] = [
    "youtube.com",
    "www.youtube.com",
    "m.youtube.com",
    "music.youtube.com",
];

/// Extracts the video ID of a YouTube video link.
///
/// Returns `None` for anything else.
///
/// Only an ID passing [`is_video_id`] ever leaves this function, so it is safe to pass to
/// yt-dlp as an argument (after `--`, since real IDs may start with `-`).
pub fn video_id(input: &str) -> Option<String> {
    let url = Url::parse(input.trim()).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.port().is_some() {
        return None;
    }
    let host = url.host_str()?;
    let segments: Vec<&str> = url.path_segments()?.collect();
    let id = match (host, segments.as_slice()) {
        ("youtu.be", [id]) => (*id).to_string(),
        (h, ["watch"]) if HOSTS.contains(&h) => url
            .query_pairs()
            .find(|(k, _)| k == "v")
            .map(|(_, v)| v.into_owned())?,
        (h, ["shorts", id]) if HOSTS.contains(&h) => (*id).to_string(),
        _ => return None,
    };
    is_video_id(&id).then_some(id)
}

/// Returns whether `id` is a well-formed video ID: `^[A-Za-z0-9_-]{11}$`.
///
/// Such an ID is safe in file names, and as a yt-dlp argument after `--`.
pub fn is_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// What yt-dlp knows about a Song.
pub struct Metadata {
    /// The video's title.
    pub title: String,
    /// Length in seconds, if yt-dlp reports it.
    pub duration: Option<f64>,
    /// The Song's credited Artists, or the publishing channel when none are named.
    pub artists: Vec<String>,
    /// The Album, if yt-dlp reports it.
    pub album: Option<String>,
}

/// How to run yt-dlp.
#[derive(Clone)]
pub struct YtDlp {
    /// The yt-dlp binary.
    pub bin: String,
    /// The JavaScript runtime yt-dlp solves YouTube's challenges with, as `name[:path]`.
    pub js_runtime: String,
}

/// Building yt-dlp commands.
impl YtDlp {
    /// Returns a yt-dlp command that uses only [`YtDlp::js_runtime`].
    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.args(["--no-js-runtimes", "--js-runtimes", &self.js_runtime]);
        cmd
    }
}

/// How often [`keep_updated`] updates yt-dlp.
const UPDATE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// Runs `yt-dlp -U` now and every [`UPDATE_EVERY`], logging the result: YouTube's changes break
/// older yt-dlp releases.
pub async fn keep_updated(ytdlp: YtDlp) {
    let mut every = tokio::time::interval(UPDATE_EVERY);
    loop {
        every.tick().await;
        match run(ytdlp.command().arg("-U")).await {
            Ok(out) => tracing::info!(
                "yt-dlp -U: {}",
                String::from_utf8_lossy(&out)
                    .lines()
                    .last()
                    .unwrap_or_default()
            ),
            Err(error) => tracing::warn!("updating yt-dlp: {error:#}"),
        }
    }
}

/// Checks that yt-dlp runs and finds [`YtDlp::js_runtime`], from the `JS runtimes:` line of
/// `yt-dlp -v`. Without that line, it warns and lets bt start.
///
/// # Errors
///
/// Fails, naming the setting, if yt-dlp can't be started or finds no JavaScript runtime.
pub async fn check(ytdlp: &YtDlp) -> anyhow::Result<()> {
    let out = ytdlp
        .command()
        .arg("-v")
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .with_context(|| format!("running {} (ytdlp / BT_YTDLP)", ytdlp.bin))?;
    // Without a URL yt-dlp exits unsuccessfully, after printing its debug header.
    let stderr = String::from_utf8_lossy(&out.stderr);
    match stderr
        .lines()
        .find_map(|line| line.strip_prefix("[debug] JS runtimes: "))
    {
        Some(found) if found.starts_with("none") => {
            let warnings: String = stderr
                .lines()
                .filter(|line| line.starts_with("WARNING"))
                .map(|line| format!(" {line}"))
                .collect();
            bail!(
                "yt-dlp can't use the JavaScript runtime {:?} (js_runtime / BT_JS_RUNTIME): \
                 JS runtimes: {found}{warnings}",
                ytdlp.js_runtime
            )
        }
        Some(found) => tracing::info!("yt-dlp's JavaScript runtime: {found}"),
        None => tracing::warn!(
            "can't tell whether yt-dlp finds the JavaScript runtime {:?}: {}",
            ytdlp.js_runtime,
            stderr.trim()
        ),
    }
    Ok(())
}

/// The end of an info JSON's file name in the cache, after the Song's ID.
pub const INFO_JSON: &str = ".info.json";

/// How long an info JSON's audio URLs are trusted; YouTube's expire after 6 h.
const INFO_JSON_MAX_AGE: Duration = Duration::from_secs(5 * 60 * 60);

/// Returns where the Song's info JSON is kept in `cache`.
fn info_json(cache: &Path, id: &str) -> PathBuf {
    cache.join(format!("{id}{INFO_JSON}"))
}

/// Fetches a Song's metadata, `yt-dlp -J --no-playlist -- <id>`, and keeps yt-dlp's output in
/// `cache` so [`download`] can skip solving YouTube's challenge again.
///
/// # Errors
///
/// Fails if yt-dlp does, or its output can't be parsed.
pub async fn metadata(ytdlp: &YtDlp, cache: &Path, id: &str) -> anyhow::Result<Metadata> {
    let out = run(ytdlp.command().args(["-J", "--no-playlist", "--", id])).await?;
    let metadata = parse_metadata(&out).context("parsing yt-dlp metadata")?;
    let info = info_json(cache, id);
    if let Err(error) = std::fs::write(&info, &out) {
        tracing::warn!("writing {}: {error}", info.display());
    }
    Ok(metadata)
}

/// Reads the Song's metadata from yt-dlp's JSON output.
fn parse_metadata(json: &[u8]) -> serde_json::Result<Metadata> {
    #[derive(Deserialize)]
    struct Info {
        title: String,
        duration: Option<f64>,
        artists: Option<Vec<String>>,
        album: Option<String>,
        channel: Option<String>,
    }

    let info: Info = serde_json::from_slice(json)?;
    let mut artists = info.artists.unwrap_or_default();
    artists.retain(|name| !name.trim().is_empty());
    if artists.is_empty()
        && let Some(channel) = info.channel.as_deref().map(str::trim)
    {
        let name = channel.strip_suffix(" - Topic").unwrap_or(channel).trim();
        if !name.is_empty() {
            artists.push(name.to_owned());
        }
    }

    Ok(Metadata {
        title: info.title,
        duration: info.duration,
        artists,
        album: info.album.filter(|name| !name.trim().is_empty()),
    })
}

/// Downloads a Song's audio into `cache` and returns the file to play.
///
/// Uses the info JSON [`metadata`] kept if it is fresh, then once more without it if that fails,
/// and removes it.
///
/// # Errors
///
/// Fails if yt-dlp does, or it doesn't produce the file it reports.
pub async fn download(ytdlp: &YtDlp, cache: &Path, id: &str) -> anyhow::Result<PathBuf> {
    let info = info_json(cache, id);
    let fresh = std::fs::metadata(&info)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < INFO_JSON_MAX_AGE);
    let from_info = if fresh {
        fetch(ytdlp, cache, id, Some(&info))
            .await
            .inspect_err(|error| {
                tracing::warn!("{id}: retrying without the info JSON: {error:#}");
            })
            .ok()
    } else {
        None
    };
    let result = match from_info {
        Some(file) => Ok(file),
        None => fetch(ytdlp, cache, id, None).await,
    };
    if let Err(error) = std::fs::remove_file(&info)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("removing {}: {error}", info.display());
    }
    result
}

/// Downloads a Song's audio into `cache` from its `info` JSON, else from YouTube by its ID, and
/// returns the file to play.
///
/// # Errors
///
/// Fails if yt-dlp does, or it doesn't produce the file it reports.
async fn fetch(
    ytdlp: &YtDlp,
    cache: &Path,
    id: &str,
    info: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let staging = tempfile::Builder::new()
        .prefix(DOWNLOAD_PREFIX)
        .tempdir_in(cache)
        .context("creating audio staging directory")?;
    let template = staging.path().join(format!("{id}.%(ext)s"));
    let mut cmd = ytdlp.command();
    cmd.args(["-f", "bestaudio", "-o"])
        .arg(template)
        .args(["--print", "after_move:filepath"]);
    match info {
        Some(info) => cmd.arg("--load-info-json").arg(info),
        None => cmd.args(["--", id]),
    };
    let out = run(&mut cmd).await?;
    let out = String::from_utf8(out).context("yt-dlp printed a non-UTF-8 path")?;
    let reported = Path::new(out.lines().last().unwrap_or_default().trim());
    let name = reported
        .file_name()
        .context("yt-dlp printed no audio file")?;
    let path = staging.path().join(name);
    if !path.is_file() {
        bail!("yt-dlp did not produce {}", path.display());
    }
    let destination = cache.join(name);
    std::fs::rename(&path, &destination)
        .with_context(|| format!("moving audio into {}", destination.display()))?;
    Ok(destination)
}

/// Runs `cmd` to its end, without input, and returns its standard output.
///
/// The process is killed if the future is dropped.
///
/// # Errors
///
/// Fails if `cmd` can't be started or exits unsuccessfully; the error includes [`errors`] from its
/// standard error.
async fn run(cmd: &mut Command) -> anyhow::Result<Vec<u8>> {
    let out = cmd
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("running yt-dlp")?;
    if !out.status.success() {
        bail!(
            "yt-dlp failed ({}): {}",
            out.status,
            errors(&String::from_utf8_lossy(&out.stderr))
        );
    }
    Ok(out.stdout)
}

/// Returns yt-dlp's `ERROR:` lines from `stderr`, else its last 5 lines, on one line.
fn errors(stderr: &str) -> String {
    let lines: Vec<_> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let errors: Vec<_> = lines
        .iter()
        .copied()
        .filter(|line| line.starts_with("ERROR:"))
        .collect();
    if errors.is_empty() {
        lines[lines.len().saturating_sub(5)..].join(" | ")
    } else {
        errors.join(" | ")
    }
}

#[cfg(test)]
mod tests {
    use super::{errors, parse_metadata, video_id};

    const ID: &str = "dQw4w9WgXcQ";

    #[test]
    fn keeps_credited_artists_and_album() {
        let metadata = parse_metadata(
            br#"{"title":"Song","track":"Track","duration":12,
                 "artists":["First Artist","Second Artist"],"album":"An Album","channel":"A Label"}"#,
        )
        .unwrap();
        assert_eq!(metadata.title, "Song");
        assert_eq!(metadata.duration, Some(12.0));
        assert_eq!(metadata.artists, ["First Artist", "Second Artist"]);
        assert_eq!(metadata.album.as_deref(), Some("An Album"));
    }

    #[test]
    fn falls_back_to_the_channel_without_the_topic_suffix() {
        for json in [
            br#"{"title":"Song","channel":"An Artist - Topic"}"#.as_slice(),
            br#"{"title":"Song","artists":[],"album":null,"channel":"An Artist"}"#,
            br#"{"title":"Song","artists":null,"album":"","channel":"An Artist"}"#,
        ] {
            let metadata = parse_metadata(json).unwrap();
            assert_eq!(metadata.artists, ["An Artist"]);
            assert_eq!(metadata.album, None);
        }
    }

    #[test]
    fn artist_and_album_can_both_be_missing() {
        let metadata = parse_metadata(br#"{"title":"Song"}"#).unwrap();
        assert!(metadata.artists.is_empty());
        assert_eq!(metadata.album, None);
    }

    #[test]
    fn accepts_video_links() {
        for url in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com/watch?v=dQw4w9WgXcQ&t=42s",
            "https://m.youtube.com/watch?feature=share&v=dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVM",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?si=abc",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "  https://WWW.YOUTUBE.COM/watch?v=dQw4w9WgXcQ  ",
        ] {
            assert_eq!(video_id(url).as_deref(), Some(ID), "{url}");
        }
        // Real IDs may start with a dash; yt-dlp gets it after `--`.
        assert_eq!(
            video_id("https://youtu.be/-abcdefghij").as_deref(),
            Some("-abcdefghij")
        );
    }

    #[test]
    fn rejects_everything_else() {
        for url in [
            "",
            "dQw4w9WgXcQ",
            "http://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "ftp://youtube.com/watch?v=dQw4w9WgXcQ",
            "https://evil.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com.evil.com/watch?v=dQw4w9WgXcQ",
            "https://evil.com/youtu.be/dQw4w9WgXcQ",
            "https://notyoutube.com/watch?v=dQw4w9WgXcQ",
            "https://user@youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com:8443/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch",
            "https://www.youtube.com/watch?v=",
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQX",
            "https://www.youtube.com/playlist?list=PL123",
            "https://www.youtube.com/@channel",
            "https://youtu.be/dQw4w9WgXcQ/extra",
            "https://youtu.be/",
            // Shell and option injection.
            "https://www.youtube.com/watch?v=dQw4w9WgX;Q",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ;rm -rf /",
            "https://www.youtube.com/watch?v=$(reboot)ab",
            "https://www.youtube.com/watch?v=`id`aaaaaa",
            "https://www.youtube.com/watch?v=--exec rm",
            "https://www.youtube.com/watch?v=--exec=rm-x",
            "https://youtu.be/dQw4w9WgXc%3B",
            "https://youtu.be/dQw4w9WgXc%0A",
            // Path traversal.
            "https://youtu.be/../etc/passwd",
            "https://youtu.be/..%2F..%2Fetc",
            "https://www.youtube.com/shorts/../../dQw4w9WgXcQ",
        ] {
            assert_eq!(video_id(url), None, "{url}");
        }
    }

    #[test]
    fn errors_keep_only_what_went_wrong() {
        let stderr = "WARNING: [youtube] a warning\nERROR: [youtube] x: Video unavailable\n\n";
        assert_eq!(errors(stderr), "ERROR: [youtube] x: Video unavailable");
        let stderr = "1\n2\n3\n4\n5\n6\n";
        assert_eq!(errors(stderr), "2 | 3 | 4 | 5 | 6");
        assert_eq!(errors(""), "");
    }
}
