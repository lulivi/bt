// SPDX-FileCopyrightText: 2026 Lorena Jiménez, Luis Liñán
// SPDX-License-Identifier: MIT

//! End-to-end tests: run the real `bt` binary with real ffmpeg and `tests/fake-yt-dlp.sh`.

mod common;

use std::time::Duration;

use common::{Bt, get, get_with, post_cmd, status};
use serde_json::{Value, json};

#[test]
fn stream_is_endless_mp3() {
    let bt = Bt::start(2);
    let (head, body) = get(&bt.addr, "/stream", 16 * 1024);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("content-type: audio/mpeg"), "{head}");
    assert!(head.contains("cache-control: no-store"), "{head}");
    assert!(!head.contains("content-length"), "{head}");
    // MP3 frame sync: 11 set bits. The body is chunked-encoded, which doesn't matter for a scan.
    let frames = body
        .windows(2)
        .filter(|w| w[0] == 0xFF && w[1] & 0xE0 == 0xE0)
        .count();
    assert!(
        frames > 5,
        "only {frames} frame syncs in {} bytes",
        body.len()
    );
}

#[test]
fn serves_the_page() {
    let bt = Bt::start(2);
    let (head, body) = get(&bt.addr, "/", 1);
    assert!(head.contains("content-type: text/html"), "{head}");
    assert!(String::from_utf8_lossy(&body).contains("<!doctype html>"));
    for path in ["/", "/app.js", "/style.css"] {
        let (head, _) = get(&bt.addr, path, 0);
        assert!(head.contains("cache-control: no-cache"), "{path}: {head}");
    }
}

#[tokio::test]
async fn pasted_links_play_in_sequence() {
    let bt = Bt::start(2);
    let mut ws = bt.ws().await;
    let first = ws.recv().await;
    assert_eq!(first["type"], "state");
    assert_eq!(first["queue"], json!([]));
    assert_eq!(first["currentIndex"], Value::Null);
    assert_eq!(first["playing"], true);
    assert_eq!(first["jumpAt"], Value::Null);
    assert!(first["clock"].as_f64().is_some());

    ws.add("https://www.youtube.com/watch?v=aaaaaaaaaaa").await;
    let pending = ws.until("an entry", |s| s["queue"][0].is_object()).await;
    // `watch` coalesces updates, so a slow run may already show the download.
    assert!(
        ["pending", "downloading"].contains(&status(&pending, 0)),
        "{pending}"
    );
    assert_eq!(pending["queue"][0]["videoId"], "aaaaaaaaaaa");
    ws.add("https://youtu.be/unavailable").await;
    ws.add("https://youtu.be/bbbbbbbbbbb").await;

    let playing = ws
        .until("the first entry playing", |s| s["currentIndex"] == 0)
        .await;
    assert_eq!(status(&playing, 0), "ready");
    assert_eq!(playing["queue"][0]["title"], "Song aaaaaaaaaaa");
    assert_eq!(playing["queue"][0]["duration"], 2.0);

    // The unavailable video is marked and skipped; the third plays after the first ends.
    let next = ws
        .until("the third entry playing", |s| s["currentIndex"] == 2)
        .await;
    assert_eq!(status(&next, 1), "error");
    assert_eq!(status(&next, 2), "ready");

    // Every Listener sees the same state, including one connecting late.
    let mut late = bt.ws().await;
    assert_eq!(late.recv().await["currentIndex"], 2);

    // The end of the Queue goes idle.
    ws.until("idle", |s| s["currentIndex"].is_null()).await;
}

#[tokio::test]
async fn jumping_to_an_unavailable_or_unknown_entry_leaves_playback_alone() {
    let bt = Bt::start(60);
    let mut ws = bt.ws().await;
    ws.send(json!({"type": "pause"})).await;
    ws.add("https://youtu.be/aaaaaaaaaaa").await;
    ws.add("https://youtu.be/unavailable").await;
    let before = ws
        .until("one ready entry and one error", |s| {
            status(s, 0) == "ready" && status(s, 1) == "error"
        })
        .await;
    for (uid, mode) in [
        (before["queue"][1]["uid"].clone(), "queue"),
        (json!("00000000-0000-0000-0000-000000000000"), "song"),
    ] {
        ws.send(json!({"type": "jump", "uid": uid})).await;
        ws.send(json!({"type": "setLoop", "loop": mode})).await;
        let state = ws
            .until("the next command applied", |s| s["loop"] == mode)
            .await;
        assert_eq!(state["currentIndex"], 0);
        assert_eq!(state["playing"], false);
        assert!(state["jumpAt"].is_null());
    }
}

#[tokio::test]
async fn prefetch_follows_the_queue_and_evicted_entries_can_play_again() {
    let mut bt = Bt::start_with(2, vec![("BT_CACHE_MAX_MB", "0".into())]);
    let mut ws = bt.ws().await;
    ws.send(json!({"type": "pause"})).await;
    for letter in 'a'..='h' {
        let id = letter.to_string().repeat(11);
        ws.add(&format!("https://youtu.be/{id}")).await;
    }
    let initial = ws
        .until("the whole queue described and the first three ready", |s| {
            s["queue"].as_array().unwrap().len() == 8
                && (0..3).all(|i| status(s, i) == "ready")
                && ('a'..='h').enumerate().all(|(i, letter)| {
                    let id = letter.to_string().repeat(11);
                    s["queue"][i]["title"] == format!("Song {id}")
                        && s["queue"][i]["duration"] == 2.0
                })
        })
        .await;
    assert!(
        (3..8).all(|i| status(&initial, i) == "pending"),
        "{initial}"
    );
    let log = std::fs::read_to_string(bt.ytdlp_log()).unwrap();
    assert_eq!(
        log.lines().filter(|line| line.starts_with("-J ")).count(),
        8,
        "{log}"
    );
    let downloads: Vec<_> = log.lines().filter(|line| line.starts_with("-f ")).collect();
    assert_eq!(downloads.len(), 3, "{log}");
    // Each download reuses its metadata's info JSON instead of solving YouTube's challenge again.
    assert!(
        downloads
            .iter()
            .all(|line| line.contains("--load-info-json")),
        "{log}"
    );
    let cache = bt.dir().join("cache");
    assert!(!cache.join("aaaaaaaaaaa.info.json").exists());
    assert!(cache.join("ddddddddddd.info.json").is_file());

    let promoted = &initial["queue"][5]["uid"];
    ws.send(json!({"type": "playNext", "uid": promoted})).await;
    let reordered = ws
        .until("the promoted entry prefetched", |s| {
            s["queue"][1]["uid"] == *promoted && status(s, 1) == "ready"
        })
        .await;
    assert_eq!(status(&reordered, 2), "ready");
    assert_eq!(status(&reordered, 3), "pending");
    assert!(!bt.dir().join("cache/ccccccccccc.wav").exists());
    ws.send(json!({"type": "next"})).await;
    let advanced = ws
        .until("the first entry evicted after advancing", |s| {
            s["currentIndex"] == 1 && status(s, 0) == "pending"
        })
        .await;
    assert_eq!(advanced["queue"][0]["title"], "Song aaaaaaaaaaa");
    ws.send(json!({"type": "prev"})).await;
    ws.until("the evicted entry fetched again", |s| {
        s["currentIndex"] == 0 && status(s, 0) == "ready"
    })
    .await;
    assert!(bt.dir().join("cache/aaaaaaaaaaa.wav").is_file());

    ws.send(json!({"type": "jump", "uid": initial["queue"][7]["uid"]}))
        .await;
    ws.until("the last entry playing", |s| {
        s["currentIndex"] == 7 && s["playing"] == true && status(s, 7) == "ready"
    })
    .await;
    ws.until("idle after the last entry", |s| s["currentIndex"].is_null())
        .await;
    bt.saved("the end of the queue saved as idle", |s| {
        s["currentIndex"].is_null() && s["idleFrom"] == 8
    })
    .await;
    bt.restart(|_| {});
    let mut ws = bt.ws().await;
    assert!(ws.recv().await["currentIndex"].is_null());
    ws.add("https://youtu.be/iiiiiiiiiii").await;
    ws.until("only the new entry becomes current", |s| {
        s["currentIndex"] == 8 && status(s, 8) == "ready"
    })
    .await;
}

#[tokio::test]
async fn a_stale_info_json_falls_back_to_a_full_download() {
    let bt = Bt::start_with(2, vec![("FAKE_YTDLP_STALE", "1".into())]);
    let mut ws = bt.ws().await;
    ws.add("https://youtu.be/aaaaaaaaaaa").await;
    ws.until("the song ready", |s| status(s, 0) == "ready")
        .await;
    let log = std::fs::read_to_string(bt.ytdlp_log()).unwrap();
    let downloads: Vec<_> = log.lines().filter(|line| line.starts_with("-f ")).collect();
    assert_eq!(downloads.len(), 2, "{log}");
    assert!(downloads[0].contains("--load-info-json"), "{log}");
    assert!(downloads[1].ends_with("-- aaaaaaaaaaa"), "{log}");
    assert!(!bt.dir().join("cache/aaaaaaaaaaa.info.json").exists());
}

#[tokio::test]
async fn concurrent_prefetch_waits_for_the_first_entry_and_cancels_obsolete_downloads() {
    let release = tempfile::tempdir().unwrap();
    let bt = Bt::start_with(
        60,
        vec![
            ("BT_DOWNLOAD_CONCURRENCY", "2".into()),
            (
                "FAKE_YTDLP_RELEASE",
                release.path().to_str().unwrap().into(),
            ),
        ],
    );
    let mut ws = bt.ws().await;
    for letter in 'a'..='e' {
        let id = letter.to_string().repeat(11);
        ws.add(&format!("https://youtu.be/{id}")).await;
    }
    let blocked = ws
        .until(
            "two downloads in progress and the last entry described",
            |s| {
                s["queue"].as_array().unwrap().len() == 5
                    && status(s, 0) == "downloading"
                    && status(s, 1) == "downloading"
                    && s["queue"][0]["title"] == "Song aaaaaaaaaaa"
                    && s["queue"][1]["title"] == "Song bbbbbbbbbbb"
                    && s["queue"][4]["title"] == "Song eeeeeeeeeee"
                    && s["queue"][4]["duration"] == 60.0
            },
        )
        .await;
    assert_eq!(status(&blocked, 2), "pending");
    assert_eq!(status(&blocked, 4), "pending");
    ws.add("https://youtu.be/eeeeeeeeeee").await;
    ws.until("the repeated entry reuses the Song's metadata", |s| {
        s["queue"][5]["title"] == "Song eeeeeeeeeee"
            && s["queue"][5]["duration"] == 60.0
            && status(s, 5) == "pending"
    })
    .await;
    let log = std::fs::read_to_string(bt.ytdlp_log()).unwrap();
    assert_eq!(log.matches("-J --no-playlist -- eeeeeeeeeee").count(), 1);
    std::fs::write(release.path().join("bbbbbbbbbbb"), []).unwrap();
    let out_of_order = ws
        .until("the second download done and the third started", |s| {
            status(s, 1) == "ready" && status(s, 2) == "downloading"
        })
        .await;
    assert!(out_of_order["currentIndex"].is_null(), "{out_of_order}");

    std::fs::write(release.path().join("eeeeeeeeeee"), []).unwrap();
    ws.send(json!({"type": "jump", "uid": blocked["queue"][4]["uid"]}))
        .await;
    ws.until("the jump preempts both blocked downloads", |s| {
        s["currentIndex"] == 4
            && status(s, 4) == "ready"
            && status(s, 0) == "pending"
            && status(s, 2) == "pending"
    })
    .await;
    let names: Vec<_> = std::fs::read_dir(bt.dir().join("cache"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| !name.to_string_lossy().ends_with(".info.json"))
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
}

#[tokio::test]
async fn play_next_reorders_the_shared_queue_and_plays_after_the_current_entry() {
    let bt = Bt::start(2);
    let mut ws = bt.ws().await;
    let mut friend = bt.ws().await;
    ws.send(json!({"type": "pause"})).await;
    for id in ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"] {
        ws.add(&format!("https://youtu.be/{id}")).await;
    }
    let ready = ws
        .until("all entries ready", |s| {
            (0..3).all(|i| status(s, i) == "ready")
        })
        .await;
    let current = &ready["queue"][0]["uid"];
    let next = &ready["queue"][2]["uid"];

    ws.send(json!({"type": "playNext", "uid": next})).await;
    let reordered = friend
        .until("the moved entry next in the shared queue", |s| {
            s["queue"][1]["uid"] == *next
        })
        .await;
    assert_eq!(reordered["currentIndex"], 0);
    assert_eq!(reordered["queue"][0]["uid"], *current);
    assert_eq!(reordered["playing"], false);
    assert_eq!(reordered["jumpAt"], Value::Null);

    ws.send(json!({"type": "play"})).await;
    let playing = friend
        .until("the moved entry playing", |s| s["currentIndex"] == 1)
        .await;
    assert_eq!(playing["queue"][1]["uid"], *next);
}

#[tokio::test]
async fn removing_the_current_entry_advances_for_every_listener_and_survives_restart() {
    let mut bt = Bt::start(60);
    let mut ws = bt.ws().await;
    let mut friend = bt.ws().await;
    ws.send(json!({"type": "pause"})).await;
    for id in ["aaaaaaaaaaa", "bbbbbbbbbbb"] {
        ws.add(&format!("https://youtu.be/{id}")).await;
    }
    let before = ws
        .until("both entries ready and paused", |s| {
            s["playing"] == false && (0..2).all(|i| status(s, i) == "ready")
        })
        .await;
    let removed = &before["queue"][0]["uid"];
    let next = &before["queue"][1]["uid"];
    assert_eq!(before["currentIndex"], 0);
    assert!(before["jumpAt"].is_null());

    ws.send(json!({"type": "remove", "uid": removed})).await;
    for listener in [&mut ws, &mut friend] {
        let state = listener
            .until("only the next entry remains", |s| {
                s["queue"][0]["uid"] == *next
            })
            .await;
        assert_eq!(state["queue"].as_array().unwrap().len(), 1);
        assert_eq!(state["currentIndex"], 0);
        assert_eq!(state["positionSec"], 0.0);
        assert_eq!(state["playing"], false);
        assert!(state["jumpAt"].is_number());
    }
    bt.saved("the removal saved", |s| {
        s["queue"].as_array().is_some_and(|q| q.len() == 1) && s["queue"][0]["uid"] == *next
    })
    .await;
    bt.restart(|_| {});
    let mut ws = bt.ws().await;
    let restored = ws.recv().await;
    assert_eq!(restored["queue"].as_array().unwrap().len(), 1);
    assert_eq!(restored["queue"][0]["uid"], *next);
    assert_eq!(restored["currentIndex"], 0);
}

#[tokio::test]
async fn loop_is_shared_restored_and_restarts_the_queue() {
    let mut bt = Bt::start(2);
    let mut ws = bt.ws().await;
    assert_eq!(ws.recv().await["loop"], "off");
    ws.send(json!({"type": "pause"})).await;
    for id in ["aaaaaaaaaaa", "bbbbbbbbbbb"] {
        ws.add(&format!("https://youtu.be/{id}")).await;
    }
    ws.until("both entries ready", |s| {
        (0..2).all(|i| status(s, i) == "ready")
    })
    .await;
    ws.send(json!({"type": "setLoop", "loop": "queue"})).await;
    bt.saved("loop enabled and both entries ready", |s| {
        s["loop"] == "queue" && s["queue"][1]["file"].is_string()
    })
    .await;

    bt.restart(|_| {});
    let mut ws = bt.ws().await;
    let mut friend = bt.ws().await;
    let restored = ws.recv().await;
    assert_eq!(restored["loop"], "queue");
    assert_eq!(restored["currentIndex"], 0);
    assert_eq!(restored["playing"], false);

    ws.send(json!({"type": "play"})).await;
    friend
        .until("the last entry playing", |s| s["currentIndex"] == 1)
        .await;
    friend
        .until("loop back to the first entry", |s| s["currentIndex"] == 0)
        .await;

    ws.send(json!({"type": "setLoop", "loop": "off"})).await;
    friend
        .until("loop disabled for both listeners", |s| s["loop"] == "off")
        .await;
    friend
        .until("queue idle", |s| s["currentIndex"].is_null())
        .await;
}

#[tokio::test]
async fn a_single_entry_loop_publishes_a_fresh_playback_position() {
    let bt = Bt::start(2);
    let mut ws = bt.ws().await;
    ws.send(json!({"type": "setLoop", "loop": true})).await;
    ws.add("https://youtu.be/aaaaaaaaaaa").await;
    let first = ws
        .until("the entry playing", |s| s["currentIndex"] == 0)
        .await;
    assert_eq!(first["loop"], "queue");
    let at = first["at"].as_f64().unwrap();
    let replayed = ws
        .until("the same entry playing again", |s| {
            s["currentIndex"] == 0 && s["at"].as_f64().is_some_and(|new| new > at + 1.0)
        })
        .await;
    assert_eq!(replayed["queue"][0]["uid"], first["queue"][0]["uid"]);
    assert!(replayed["positionSec"].as_f64().unwrap() < 1.0);
}

#[tokio::test]
async fn song_loop_replays_the_current_entry_with_another_ready() {
    let mut bt = Bt::start(2);
    let mut ws = bt.ws().await;
    ws.send(json!({"type": "pause"})).await;
    for id in ["aaaaaaaaaaa", "bbbbbbbbbbb"] {
        ws.add(&format!("https://youtu.be/{id}")).await;
    }
    ws.send(json!({"type": "setLoop", "loop": "song"})).await;
    bt.saved("song loop and both entries ready", |s| {
        s["loop"] == "song" && s["currentIndex"] == 0 && s["queue"][1]["file"].is_string()
    })
    .await;

    bt.restart(|_| {});
    let mut ws = bt.ws().await;
    assert_eq!(ws.recv().await["loop"], "song");
    ws.send(json!({"type": "play"})).await;
    let playing = ws.until("playing", |s| s["playing"] == true).await;
    let at = playing["at"].as_f64().unwrap();

    let replayed = ws
        .until("the first entry playing again", |s| {
            assert_eq!(s["currentIndex"], 0);
            s["at"].as_f64().is_some_and(|new| new > at + 1.0)
        })
        .await;
    assert!(replayed["positionSec"].as_f64().unwrap() < 1.0);

    ws.send(json!({"type": "next"})).await;
    ws.until("manual next still advances", |s| s["currentIndex"] == 1)
        .await;
}

#[tokio::test]
async fn invalid_links_are_rejected_without_running_anything() {
    let bt = Bt::start(2);
    let mut ws = bt.ws().await;
    ws.recv().await;
    for url in [
        "https://evil.com/watch?v=aaaaaaaaaaa",
        "http://www.youtube.com/watch?v=aaaaaaaaaaa",
        "https://www.youtube.com/watch?v=aaaa;reboot",
    ] {
        ws.add(url).await;
        let msg = ws.recv().await;
        assert_eq!(msg["type"], "error", "{url}");
        assert!(msg["message"].is_string());
    }
    ws.send(json!({"type": "nonsense"})).await;
    assert_eq!(ws.recv().await["type"], "error");
    // Give a wrongly started yt-dlp time to show up.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let log = std::fs::read_to_string(bt.ytdlp_log()).unwrap_or_default();
    assert!(
        log.lines().all(|line| line == "-U"),
        "yt-dlp was called: {log}"
    );
}

#[tokio::test]
async fn commands_can_be_posted_without_the_websocket() {
    let bt = Bt::start(60);
    let mut ws = bt.ws().await;
    let add = r#"{"type":"add","url":"https://youtu.be/aaaaaaaaaaa"}"#;
    assert_eq!(post_cmd(&bt.addr, "", add), (204, String::new()));
    ws.until("the entry playing", |s| s["currentIndex"] == 0)
        .await;
    assert_eq!(post_cmd(&bt.addr, "", r#"{"type":"pause"}"#).0, 204);
    ws.until("paused", |s| s["playing"] == false).await;
    for (body, error) in [
        ("{", "Unknown command"),
        (r#"{"type":"explode"}"#, "Unknown command"),
        (
            r#"{"type":"add","url":"https://example.com"}"#,
            "That is not a YouTube video link",
        ),
    ] {
        assert_eq!(post_cmd(&bt.addr, "", body), (400, error.into()), "{body}");
    }
    let huge = format!(r#"{{"type":"add","url":"{}"}}"#, "a".repeat(5000));
    assert_eq!(post_cmd(&bt.addr, "", &huge).0, 413);
}

#[tokio::test]
async fn controls_change_playback_for_everyone() {
    // Long Songs, so nothing ends on its own during the test.
    let bt = Bt::start(60);
    let mut ws = bt.ws().await;
    let mut friend = bt.ws().await;
    ws.recv().await;
    friend.recv().await;
    for id in ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"] {
        ws.add(&format!("https://youtu.be/{id}")).await;
    }
    ws.until("all ready", |s| (0..3).all(|i| status(s, i) == "ready"))
        .await;
    friend
        .until("the first playing", |s| s["currentIndex"] == 0)
        .await;

    ws.send(json!({"type": "pause"})).await;
    friend.until("paused", |s| s["playing"] == false).await;
    ws.send(json!({"type": "play"})).await;
    friend.until("playing", |s| s["playing"] == true).await;

    ws.send(json!({"type": "next"})).await;
    let moved = friend.until("next", |s| s["currentIndex"] == 1).await;
    let jump_at = moved["jumpAt"].as_f64().expect("next sets jumpAt");
    let clock = moved["clock"].as_f64().unwrap();
    assert!(
        jump_at > 0.0 && jump_at <= clock,
        "jumpAt {jump_at}, clock {clock}"
    );
    ws.send(json!({"type": "next"})).await;
    friend.until("next", |s| s["currentIndex"] == 2).await;
    ws.send(json!({"type": "next"})).await;
    friend
        .until("wrap to first", |s| s["currentIndex"] == 0)
        .await;
    // Just started, so prev goes back, wrapping to the last.
    ws.send(json!({"type": "prev"})).await;
    friend
        .until("wrap to last", |s| s["currentIndex"] == 2)
        .await;
    ws.send(json!({"type": "prev"})).await;
    let back = friend.until("prev", |s| s["currentIndex"] == 1).await;
    assert_eq!(back["playing"], true);
}

#[tokio::test]
async fn the_queue_survives_restarts() {
    let mut bt = Bt::start(60);
    let mut ws = bt.ws().await;
    ws.recv().await;
    for id in ["aaaaaaaaaaa", "bbbbbbbbbbb", "unavailable", "ccccccccccc"] {
        ws.add(&format!("https://youtu.be/{id}")).await;
    }
    ws.until("all fetched", |s| status(s, 3) == "ready").await;
    ws.send(json!({"type": "next"})).await;
    let before = ws.until("next", |s| s["currentIndex"] == 1).await;
    assert_eq!(
        before["queue"][0]["artists"],
        json!(["First Artist", "Second Artist"])
    );
    assert_eq!(before["queue"][0]["album"], "An Album");
    assert_eq!(before["queue"][1]["artists"], json!(["Example Channel"]));
    assert_eq!(before["queue"][1]["album"], Value::Null);
    assert_eq!(before["queue"][3]["artists"], json!([]));
    assert_eq!(before["queue"][3]["album"], Value::Null);
    bt.saved("the second as current", |s| {
        s["currentIndex"] == 1 && s["queue"][3]["file"].is_string()
    })
    .await;

    // All the audio is there: same Queue, same Current entry, paused.
    bt.restart(|_| ());
    let mut ws = bt.ws().await;
    let state = ws.recv().await;
    assert_eq!(state["currentIndex"], 1);
    assert_eq!(state["playing"], false);
    assert_eq!(state["jumpAt"], Value::Null);
    for i in [0, 1, 3] {
        assert_eq!(state["queue"][i], before["queue"][i]);
    }
    assert!(state["queue"][0].get("file").is_none(), "{state}");
    // The unavailable one gets another try.
    if status(&state, 2) != "error" {
        ws.until("the retry failing", |s| status(s, 2) == "error")
            .await;
    }
    let log = std::fs::read_to_string(bt.ytdlp_log()).unwrap();
    assert_eq!(log.matches("-J --no-playlist -- unavailable").count(), 2);
    for id in ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"] {
        assert_eq!(log.matches(&format!("-J --no-playlist -- {id}")).count(), 1);
    }
    ws.send(json!({"type": "play"})).await;
    ws.until("playing", |s| s["playing"] == true).await;

    // With audio missing before and at the Current entry, only the Current entry is fetched.
    bt.restart(|dir| {
        std::fs::remove_file(dir.join("cache/aaaaaaaaaaa.wav")).unwrap();
        std::fs::remove_file(dir.join("cache/bbbbbbbbbbb.wav")).unwrap();
    });
    let mut ws = bt.ws().await;
    let state = ws
        .until("the current fetched again", |s| {
            assert_eq!(s["currentIndex"], 1, "{s}");
            assert_eq!(s["playing"], false, "{s}");
            status(s, 1) == "ready"
        })
        .await;
    assert_eq!(status(&state, 0), "pending");
    assert_eq!(state["queue"][1]["uid"], before["queue"][1]["uid"]);
}

#[tokio::test]
async fn a_current_entry_that_cannot_be_fetched_again_is_skipped() {
    let mut bt = Bt::start(2);
    let mut ws = bt.ws().await;
    ws.recv().await;
    ws.send(json!({"type": "pause"})).await;
    for id in ["aaaaaaaaaaa", "bbbbbbbbbbb"] {
        ws.add(&format!("https://youtu.be/{id}")).await;
    }
    bt.saved("both ready", |s| {
        s["currentIndex"] == 0 && s["queue"][1]["file"].is_string()
    })
    .await;
    bt.restart(|dir| {
        // The video was removed meanwhile.
        std::fs::remove_file(dir.join("cache/aaaaaaaaaaa.wav")).unwrap();
        let path = dir.join("data/state.json");
        let json = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, json.replace("aaaaaaaaaaa", "unavailable")).unwrap();
    });
    let mut ws = bt.ws().await;
    let state = ws.until("skipped", |s| s["currentIndex"] == 1).await;
    assert_eq!(status(&state, 0), "error");
    assert_eq!(state["playing"], false);
    // It really plays: the 2 s Song ends and the Radio goes idle.
    ws.send(json!({"type": "play"})).await;
    ws.until("idle", |s| s["currentIndex"].is_null()).await;
}

#[tokio::test]
async fn a_current_entry_fetched_again_plays() {
    let mut bt = Bt::start(2);
    let mut ws = bt.ws().await;
    ws.recv().await;
    ws.send(json!({"type": "pause"})).await;
    ws.add("https://youtu.be/aaaaaaaaaaa").await;
    bt.saved("it ready", |s| s["queue"][0]["file"].is_string())
        .await;
    bt.restart(|dir| std::fs::remove_file(dir.join("cache/aaaaaaaaaaa.wav")).unwrap());
    let mut ws = bt.ws().await;
    ws.until("fetched again", |s| status(s, 0) == "ready").await;
    ws.send(json!({"type": "play"})).await;
    ws.until("its end", |s| s["currentIndex"].is_null()).await;
}

#[tokio::test]
async fn progress_is_shared_on_state_changes() {
    let bt = Bt::start(60);
    let mut ws = bt.ws().await;
    assert_eq!(ws.recv().await["positionSec"], 0.0);

    for id in ["aaaaaaaaaaa", "bbbbbbbbbbb"] {
        ws.add(&format!("https://youtu.be/{id}")).await;
    }
    let playing = ws
        .until("both entries ready", |s| {
            s["currentIndex"] == 0 && status(s, 1) == "ready"
        })
        .await;
    let at = playing["at"].as_f64().unwrap();
    assert!(at <= playing["clock"].as_f64().unwrap());
    assert!(
        tokio::time::timeout(Duration::from_millis(1100), ws.recv())
            .await
            .is_err(),
        "progress should advance without WebSocket messages"
    );

    let mut late = bt.ws().await;
    let snapshot = late.recv().await;
    assert_eq!(snapshot["at"], playing["at"]);
    assert_eq!(snapshot["positionSec"], playing["positionSec"]);
    assert!(snapshot["clock"].as_f64().unwrap() > at);

    ws.send(json!({"type": "pause"})).await;
    let paused = late.until("paused", |s| s["playing"] == false).await;
    assert!(paused["positionSec"].as_f64().unwrap() >= 0.5);

    ws.send(json!({"type": "play"})).await;
    let resumed = late.until("resumed", |s| s["playing"] == true).await;
    assert!(resumed["positionSec"].as_f64().unwrap() >= paused["positionSec"].as_f64().unwrap());

    ws.send(json!({"type": "pause"})).await;
    late.until("paused again", |s| s["playing"] == false).await;
    ws.send(json!({"type": "next"})).await;
    let next = late.until("next song", |s| s["currentIndex"] == 1).await;
    assert_eq!(next["positionSec"], 0.0);
    assert_eq!(next["playing"], false);
}

#[tokio::test]
async fn seeking_while_paused_moves_playback_for_every_listener() {
    let bt = Bt::start(12);
    let mut ws = bt.ws().await;
    let mut friend = bt.ws().await;
    ws.recv().await;
    friend.recv().await;
    ws.send(json!({"type": "pause"})).await;
    for id in ["aaaaaaaaaaa", "bbbbbbbbbbb"] {
        ws.add(&format!("https://youtu.be/{id}")).await;
    }
    friend
        .until("both songs ready", |s| {
            s["currentIndex"] == 0 && status(s, 1) == "ready" && s["playing"] == false
        })
        .await;

    ws.send(json!({"type": "seek", "positionSec": 11.5})).await;
    for listener in [&mut ws, &mut friend] {
        let sought = listener
            .until("seek to 11.5 seconds", |s| s["positionSec"] == 11.5)
            .await;
        assert_eq!(sought["playing"], false);
        assert_eq!(sought["currentIndex"], 0);
        assert!(sought["jumpAt"].as_f64().is_some());
    }

    friend.send(json!({"type": "play"})).await;
    // Resuming from 11.5 s leaves only half a second of the first song.
    tokio::time::timeout(
        Duration::from_secs(4),
        ws.until("the next song", |s| s["currentIndex"] == 1),
    )
    .await
    .expect("first song should finish shortly after resuming");
}

/// An Access link token for the auth tests.
const TOKEN: &str = "67e55044-10b1-426f-9247-bb680e5fe0c8";

/// The public URL the auth tests configure.
const PUBLIC_URL: &str = "https://bt.example.com";

/// Starts `bt` with one Access link, `lorena`'s [`TOKEN`], for [`PUBLIC_URL`].
fn start_private() -> Bt {
    Bt::start_with(
        2,
        vec![
            ("BT_ACCESS_TOKENS", format!("lorena:{TOKEN}")),
            ("BT_PUBLIC_URL", PUBLIC_URL.into()),
        ],
    )
}

/// Opens `/ws` on `bt` with the extra headers `headers` (name and value).
///
/// Returns the HTTP status of the handshake: 101 if it was accepted.
///
/// # Panics
///
/// Panics if a header is invalid or the connection fails for any reason but an HTTP error.
async fn ws_status(bt: &Bt, headers: &[(&'static str, &str)]) -> u16 {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = format!("ws://{}/ws", bt.addr)
        .into_client_request()
        .unwrap();
    for (k, v) in headers {
        req.headers_mut().insert(*k, v.parse().unwrap());
    }
    match tokio_tungstenite::connect_async(req).await {
        Ok((_, res)) => res.status().as_u16(),
        Err(tokio_tungstenite::tungstenite::Error::Http(res)) => res.status().as_u16(),
        Err(e) => panic!("connect /ws: {e}"),
    }
}

#[test]
fn opening_an_access_link_sets_the_cookie() {
    let bt = start_private();
    let (head, _) = get(&bt.addr, &format!("/?token={TOKEN}"), 0);
    assert!(head.starts_with("http/1.1 303"), "{head}");
    assert!(head.contains("location: /\r\n"), "{head}");
    assert!(
        head.contains(&format!(
            "set-cookie: bt_token={TOKEN}; path=/; httponly; samesite=lax; max-age=31536000; secure"
        )),
        "{head}"
    );
    let cookie = format!("Cookie: bt_token={TOKEN}\r\n");
    let (head, body) = get_with(&bt.addr, "/", &cookie, 1);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(String::from_utf8_lossy(&body).contains("<!doctype html>"));
    let (head, _) = get_with(&bt.addr, "/stream", &cookie, 1);
    assert!(head.starts_with("http/1.1 200"), "{head}");
}

#[test]
fn everything_needs_a_valid_access_link() {
    let bt = start_private();
    let wrong = "00000000-0000-0000-0000-000000000000";
    for (path, headers) in [
        ("/".to_string(), String::new()),
        ("/app.js".into(), String::new()),
        ("/stream".into(), String::new()),
        ("/ws".into(), String::new()),
        (format!("/?token={wrong}"), String::new()),
        ("/".into(), format!("Cookie: bt_token={wrong}\r\n")),
        (format!("/stream?token={TOKEN}"), String::new()),
    ] {
        let (head, body) = get_with(&bt.addr, &path, &headers, 1);
        assert!(head.starts_with("http/1.1 401"), "{path} {headers}: {head}");
        assert!(String::from_utf8_lossy(&body).contains("access link"));
    }
}

#[test]
fn every_response_has_the_security_headers() {
    let bt = start_private();
    for (path, headers) in [
        ("/".to_string(), format!("Cookie: bt_token={TOKEN}\r\n")),
        ("/".into(), String::new()),
        (format!("/?token={TOKEN}"), String::new()),
    ] {
        let (head, _) = get_with(&bt.addr, &path, &headers, 0);
        for want in [
            "content-security-policy: default-src 'self'; img-src 'self' https://i.ytimg.com; media-src 'self' blob:; frame-ancestors 'none'",
            "x-content-type-options: nosniff",
            "referrer-policy: no-referrer",
        ] {
            assert!(head.contains(want), "{path} {headers}: {head}");
        }
    }
}

#[tokio::test]
async fn the_websocket_needs_the_cookie_and_the_public_origin() {
    let bt = start_private();
    let cookie = format!("bt_token={TOKEN}");
    assert_eq!(ws_status(&bt, &[("origin", PUBLIC_URL)]).await, 401);
    assert_eq!(ws_status(&bt, &[("cookie", &cookie)]).await, 403);
    let sibling = [
        ("cookie", cookie.as_str()),
        ("origin", "https://evil.example.com"),
    ];
    assert_eq!(ws_status(&bt, &sibling).await, 403);
    let ok = [("cookie", cookie.as_str()), ("origin", PUBLIC_URL)];
    assert_eq!(ws_status(&bt, &ok).await, 101);
}

#[test]
fn posted_commands_need_the_cookie_and_the_public_origin() {
    let bt = start_private();
    let cookie = format!("Cookie: bt_token={TOKEN}\r\n");
    let origin = format!("Origin: {PUBLIC_URL}\r\n");
    let pause = r#"{"type":"pause"}"#;
    assert_eq!(post_cmd(&bt.addr, &origin, pause).0, 401);
    assert_eq!(post_cmd(&bt.addr, &cookie, pause).0, 403);
    let sibling = format!("{cookie}Origin: https://evil.example.com\r\n");
    assert_eq!(post_cmd(&bt.addr, &sibling, pause).0, 403);
    assert_eq!(
        post_cmd(&bt.addr, &format!("{cookie}{origin}"), pause).0,
        204
    );
}

#[tokio::test]
async fn adds_are_limited_per_access_link() {
    let bt = start_private();
    let cookie = format!("bt_token={TOKEN}");
    let headers = [("cookie", cookie.as_str()), ("origin", PUBLIC_URL)];
    let (mut a, mut b) = (bt.ws_with(&headers).await, bt.ws_with(&headers).await);
    for i in 0..10 {
        let ws = if i % 2 == 0 { &mut a } else { &mut b };
        ws.add(&format!("https://www.youtube.com/watch?v=aaaaaaaaaa{i}"))
            .await;
    }
    b.until("10 entries", |s| s["queue"][9].is_object()).await;
    b.add("https://www.youtube.com/watch?v=bbbbbbbbbbb").await;
    let error = b.until("an error", |m| m["type"] == "error").await;
    assert_eq!(error["message"], "Too many songs added; wait a minute");
    // Posted adds count against the same limit.
    let posted = post_cmd(
        &bt.addr,
        &format!("Cookie: bt_token={TOKEN}\r\nOrigin: {PUBLIC_URL}\r\n"),
        r#"{"type":"add","url":"https://youtu.be/ccccccccccc"}"#,
    );
    assert_eq!(posted, (400, "Too many songs added; wait a minute".into()));
}

/// A second Access link token, for `luis`.
const OTHER: &str = "a1a2a3a4-b1b2-c1c2-d1d2-d3d4d5d6d7d8";

/// Starts `bt` with `lorena`'s [`TOKEN`] and `luis`'s [`OTHER`], and `lorena` adding and playing
/// the Song `aaaaaaaaaaa`, which lasts 30 s.
async fn start_two_listeners() -> (Bt, common::Ws) {
    let bt = Bt::start_with(
        30,
        vec![
            ("BT_ACCESS_TOKENS", format!("lorena:{TOKEN},luis:{OTHER}")),
            ("BT_PUBLIC_URL", PUBLIC_URL.into()),
        ],
    );
    let cookie = format!("bt_token={TOKEN}");
    let mut ws = bt
        .ws_with(&[("cookie", &cookie), ("origin", PUBLIC_URL)])
        .await;
    ws.add("https://youtu.be/aaaaaaaaaaa").await;
    ws.until("the song playing", |s| s["currentIndex"] == 0)
        .await;
    (bt, ws)
}

/// Downloads `/api/history` with `token`'s cookie, waiting (up to 5 s) for at least `min` Plays.
fn download_history(bt: &Bt, token: &str, min: usize) -> (String, Vec<Value>) {
    for _ in 0..50 {
        let (head, body) = get_with(
            &bt.addr,
            "/api/history",
            &format!("Cookie: bt_token={token}\r\n"),
            2,
        );
        if let Ok(plays) = serde_json::from_slice::<Vec<Value>>(&body)
            && plays.len() >= min
        {
            return (head, plays);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("no history with {min} plays");
}

#[tokio::test]
async fn each_listener_downloads_only_their_own_plays() {
    let (bt, _ws) = start_two_listeners().await;
    // Listen for two seconds, then disconnect.
    let cookie = format!("Cookie: bt_token={TOKEN}\r\n");
    let addr = bt.addr.clone();
    tokio::task::spawn_blocking(move || get_with(&addr, "/stream", &cookie, 32_000))
        .await
        .unwrap();

    let (head, plays) = download_history(&bt, TOKEN, 1);
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("content-type: application/json"), "{head}");
    assert!(
        head.contains("content-disposition: attachment; filename=\"bt-history-lorena.json\""),
        "{head}"
    );
    let play = &plays[0];
    assert_eq!(plays.len(), 1, "{plays:?}");
    assert!(
        (1000..30_000).contains(&play["ms_played"].as_u64().unwrap()),
        "{play}"
    );
    assert_eq!(play["master_metadata_track_name"], "Song aaaaaaaaaaa");
    assert_eq!(play["master_metadata_album_artist_name"], "First Artist");
    assert_eq!(play["master_metadata_album_album_name"], "An Album");
    assert_eq!(play["reason_end"], "logout");
    assert_eq!(play["platform"], "bt");
    assert_eq!(play["video_id"], "aaaaaaaaaaa");
    assert_eq!(play["added_by"], "lorena");
    assert!(play["ts"].as_str().unwrap().ends_with('Z'), "{play}");

    // luis heard nothing, and has no way to ask for lorena's file.
    let (head, plays) = download_history(&bt, OTHER, 0);
    assert!(head.contains("filename=\"bt-history-luis.json\""), "{head}");
    assert!(plays.is_empty(), "{plays:?}");
    let (head, _) = get(&bt.addr, "/api/history", 0);
    assert!(head.starts_with("http/1.1 401"), "{head}");
}

#[test]
fn history_is_off_without_access_links() {
    let bt = Bt::start(2);
    let (head, _) = get(&bt.addr, "/api/history", 0);
    assert!(head.starts_with("http/1.1 404"), "{head}");
}

#[tokio::test]
async fn stopping_bt_saves_the_plays_in_progress() {
    let (mut bt, _ws) = start_two_listeners().await;
    let mut tcp = std::net::TcpStream::connect(&bt.addr).unwrap();
    std::io::Write::write_all(
        &mut tcp,
        format!("GET /stream HTTP/1.1\r\nHost: x\r\nCookie: bt_token={TOKEN}\r\n\r\n").as_bytes(),
    )
    .unwrap();
    let mut heard = vec![0u8; 32_000];
    std::io::Read::read_exact(&mut tcp, &mut heard).unwrap();
    let status = bt.stop("TERM");
    assert!(status.success(), "SIGTERM: {status}");
    let file = std::fs::read_to_string(bt.dir().join("data/history/lorena.jsonl")).unwrap();
    let play: Value = serde_json::from_str(file.trim()).unwrap();
    assert_eq!(play["reason_end"], "logout");
}

#[tokio::test]
async fn yt_dlp_updates_itself_on_startup() {
    let bt = Bt::start(2);
    for _ in 0..50 {
        let log = std::fs::read_to_string(bt.ytdlp_log()).unwrap_or_default();
        if log.lines().any(|line| line == "-U") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("yt-dlp -U never ran");
}

#[test]
fn refuses_to_start_without_ffmpeg_or_the_js_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-yt-dlp.sh");
    for (var, value, named) in [
        ("BT_JS_RUNTIME", "deno", "BT_JS_RUNTIME"),
        ("BT_FFMPEG", "/nonexistent/ffmpeg", "BT_FFMPEG"),
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_bt"))
            .env_remove("BT_CONFIG")
            .env("XDG_CONFIG_HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path())
            .env("BT_ADDR", "127.0.0.1:0")
            .env("BT_YTDLP", fake)
            .env(var, value)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{var}: {stderr}");
        assert!(stderr.contains(named), "{var}: {stderr}");
        assert!(
            !dir.path().join("bt").exists(),
            "{var}: files set up before the check"
        );
    }
}

#[test]
fn runs_from_a_config_file_alone() {
    let bt = Bt::start_with_config(
        2,
        &format!("public_url = \"{PUBLIC_URL}\"\n[access]\nlorena = \"{TOKEN}\"\n"),
    );
    assert!(bt.dir().join("cache").is_dir());
    assert!(bt.dir().join("data").is_dir());
    let (head, _) = get(&bt.addr, "/", 0);
    assert!(head.starts_with("http/1.1 401"), "{head}");
    let (head, _) = get(&bt.addr, &format!("/?token={TOKEN}"), 0);
    assert!(head.starts_with("http/1.1 303"), "{head}");
    assert!(head.contains("secure"), "{head}");
}

#[test]
fn exits_on_ctrl_c_and_sigterm() {
    for sig in ["INT", "TERM"] {
        let mut bt = Bt::start(2);
        let status = bt.stop(sig);
        assert!(status.success(), "SIG{sig}: {status}");
    }
}
