#!/bin/sh
# SPDX-FileCopyrightText: 2026 Lorena Jiménez, Luis Liñán
# SPDX-License-Identifier: MIT
#
# Stands in for yt-dlp in tests (CI can't rely on YouTube). Every call must start with
# `--no-js-runtimes --js-runtimes <runtime>`, the runtime being FAKE_YTDLP_JS_RUNTIME (default node);
# those arguments are dropped before the rest is logged and read:
#   yt-dlp --no-js-runtimes --js-runtimes <r> -v    → reports the runtime (or none) like yt-dlp
#   yt-dlp -J --no-playlist -- <id>                 → metadata JSON
#   yt-dlp -f bestaudio -o <tmpl> --print … -- <id> → writes a sine wave, prints its path
#   yt-dlp -f bestaudio … --load-info-json <file>   → the same, for the ID in that metadata JSON
# The ID "unavailable" fails like a removed video.
# FAKE_YTDLP_LOG: every call is appended here. FAKE_YTDLP_SECONDS: audio length (default 2).
# FAKE_YTDLP_OLD: when set, rejects the runtime options like a yt-dlp that predates them.
# FAKE_YTDLP_RELEASE: when set, an audio download waits for a file named after its ID here.
# FAKE_YTDLP_STALE: when set, downloads with --load-info-json fail like expired URLs.
set -eu
prev_arg=

if [ -n "${FAKE_YTDLP_OLD:-}" ]; then
  echo "yt-dlp: error: no such option: --no-js-runtimes" >&2
  exit 2
fi

runtime=${FAKE_YTDLP_JS_RUNTIME:-node}
if [ "$#" -eq 4 ] && [ "$4" = -v ]; then
  if [ "$1 $2 $3" = "--no-js-runtimes --js-runtimes $runtime" ]; then
    echo "[debug] JS runtimes: $runtime-0" >&2
  else
    echo "[debug] JS runtimes: none" >&2
  fi
  echo "yt-dlp: error: You must provide at least one URL." >&2
  exit 2
fi
if [ "$#" -lt 3 ] || [ "$1 $2 $3" != "--no-js-runtimes --js-runtimes $runtime" ]; then
  echo "fake yt-dlp: expected --no-js-runtimes --js-runtimes $runtime first, got: $*" >&2
  exit 2
fi
shift 3

if [ -n "${FAKE_YTDLP_LOG:-}" ]; then
  echo "$*" >>"$FAKE_YTDLP_LOG"
fi

mode=download
out=
info=
for arg in "$@"; do
  case "$prev_arg" in -o) out=$arg ;; --load-info-json) info=$arg ;; esac
  case "$arg" in -J) mode=metadata ;; esac
  prev_arg=$arg
  id=$arg
done
if [ -n "$info" ]; then
  if [ -n "${FAKE_YTDLP_STALE:-}" ]; then
    echo "ERROR: unable to download video data: HTTP Error 403: Forbidden" >&2
    exit 1
  fi
  id=$(sed -n 's/^{"id": "\([^"]*\)".*/\1/p' "$info")
fi

if [ "$id" = unavailable ]; then
  echo "ERROR: [youtube] $id: Video unavailable" >&2
  exit 1
fi

seconds=${FAKE_YTDLP_SECONDS:-2}
if [ "$mode" = metadata ]; then
  case "$id" in
    aaaaaaaaaaa) credits=', "artists": ["First Artist", "Second Artist"], "album": "An Album"';;
    bbbbbbbbbbb) credits=', "channel": "Example Channel - Topic"';;
    *) credits='';;
  esac
  printf '{"id": "%s", "title": "Song %s", "duration": %s%s}\n' "$id" "$id" "$seconds" "$credits"
  exit 0
fi

if [ -n "${FAKE_YTDLP_RELEASE:-}" ]; then
  while [ ! -f "$FAKE_YTDLP_RELEASE/$id" ]; do
    sleep 0.05
  done
fi

path=$(printf '%s' "$out" | sed 's/%(ext)s/wav/')
"${BT_FFMPEG:-ffmpeg}" -nostdin -hide_banner -loglevel error -y \
  -f lavfi -i "sine=frequency=440:duration=$seconds" "$path"
echo "$path"
