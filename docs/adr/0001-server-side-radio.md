# The server is an internet radio

Listeners must hear the same music at the same time, including on phones with the screen locked. An embedded YouTube player in each browser pauses when a phone locks and needs every client kept in sync, so instead the server downloads each song's audio with `yt-dlp`, plays the queue itself and broadcasts one continuous MP3 stream at `GET /stream` that every browser plays with `<audio>`. Sync comes for free (only each browser's buffering differs), and pausing means the server sends silence, so the stream never stops and phones keep the audio session alive.

## Consequences

- Extracting audio with `yt-dlp` goes against YouTube's Terms of Service: this is for private use, at our own risk, and `yt-dlp` must be kept up to date.
- The server needs `ffmpeg`, `yt-dlp` and a JS runtime for `yt-dlp`: Node by default, since Deno's development ends in 2027; `js_runtime` selects another.
- Per-listener seek or time-shifted pause don't fit: everyone hears the same broadcast. A Listener can only tune out and back in, live.
- A plain `<audio src>` buffers seconds of the stream and ignores seeks within it, so where the browser can play MP3 through Media Source Extensions the page feeds `/stream` to `<audio>` itself and a Jump is heard at once; other browsers (iPhones) reconnect the stream on a Jump or resume instead.
- Playback is always 1×, so each Listener keeps its own delay between Jumps, and every Jump or resume syncs them again. Only a delay over 10 s is skipped without one.
