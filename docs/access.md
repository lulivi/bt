# Access links

To keep bt private, give each person a UUID (`uuidgen`) and list them in the [config file](configuration.md), with the address listeners open:

```toml
public_url = "https://bt.example.com"

[access]
lorena = "<uuid>"
luis = "<uuid>"
```

(Or set `BT_ACCESS_TOKENS=lorena:<uuid>,luis:<uuid>` and `BT_PUBLIC_URL`.) Each person opens their access link, `<public_url>/?token=<uuid>`, once; their browser then stays in for a year. Everyone else gets a 401. To revoke a link, remove its entry and restart bt.

bt logs every access link on startup, so don't share its logs (`make logs`) publicly.

Each access link can add 10 songs a minute, across all its tabs and devices.

Wrong links aren't rate-limited: a token is a random UUID, too many possibilities to guess, and behind a proxy every request comes from the proxy's address, so a per-address limit would let one stranger lock everyone out. To cut down scanner noise on a public bt, throttle at the proxy.

## Listening history

Names may only have letters, digits, `-` and `_`, because each person's history is a file named after them.

bt records what each person hears: one JSON line per play (a song heard until it ends, is skipped or jumped away from, or the person disconnects) in `<history_dir>/<name>.jsonl`. Only time the radio was playing and the person was connected counts, so `ms_played` leaves out pauses; plays under a second are dropped. The fields are those of Spotify's extended streaming history (`ts`, `ms_played`, `master_metadata_track_name`, `master_metadata_album_artist_name`, `master_metadata_album_album_name`, `reason_end`) plus `platform` (`"bt"`), `video_id` and `added_by`, so [mw](https://github.com/lulivi/mw) can read it.

Each person downloads their own file with "Download my history" at the bottom of the page (`GET /api/history`, a JSON array); nobody can download someone else's. Without access links there is no history. Muting a device is local to it, so muted time still counts, and a person with two devices connected counts once.

## Behind a reverse proxy

`public_url` must be exactly the origin listeners type (scheme, host and port), because `/ws` and `/api/cmd` only accept pages loaded from it. If the page loads but never connects, the WebSocket is getting a 403: check that `public_url` matches the address bar. Locally, open `http://localhost:3000`, not `http://127.0.0.1:3000`, if that's what `public_url` says. Your proxy's access log records the access links people open (`/?token=<uuid>`), so keep it private too, or have the proxy leave the query string out.
