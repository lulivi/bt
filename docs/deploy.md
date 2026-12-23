# Deploy

`make deploy` cross-compiles a static binary and installs it on any Linux host over SSH as a systemd **user** service (`deploy/bt.service`).

On the host, once:
- put `ffmpeg`, `yt-dlp` and `node` (Node ≥ 22) in `PATH` (`~/.local/bin` works). Debian and Raspberry Pi OS ship an older Node: untar the [prebuilt binaries](https://nodejs.org/en/download) and link their `bin/node` into `~/.local/bin`;
- run `loginctl enable-linger <user>` so the service runs without an open session.

Then, from your machine:

```sh
make deploy DEPLOY_HOST=<ssh host>   # DEPLOY_TARGET=x86_64-unknown-linux-musl for x86_64 hosts
# or just one: make deploy-app / make deploy-bot
make logs DEPLOY_HOST=<ssh host>
```

Audio is cached in `~/.local/share/bt/cache`, and the queue is saved in `~/.local/share/bt/state.json`. To configure bt, copy [`deploy/config.example.toml`](../deploy/config.example.toml) to `~/.config/bt/config.toml` on the host, edit it (see [Configuration](configuration.md)) and run `systemctl --user restart bt`; `make deploy` never touches that file. If listeners connect from outside your network, put a reverse proxy with HTTPS in front of `addr`.

## Telegram panel

The optional `bt-bot` service (`deploy/bt-bot.sh`) lets you turn bt on and off from Telegram. Send `/bt` in the configured chat and it replies with one message that shows whether bt is on, since when, and when the message was last updated, with **On**, **Off** and **Logs** buttons. Each press edits that message, hiding the buttons until it is done; **Logs** also sends bt's last 100 log lines as a file, with Access link tokens replaced by `REDACTED`.

Set it up once:
1. Create the bot with [@BotFather](https://t.me/BotFather) (`/newbot`) and copy its token.
2. Find the chat ID: add the bot to a private group with whoever should use it, send `/bt`, then open `https://api.telegram.org/bot<token>/getUpdates` and read `message.chat.id` (negative for groups).
3. On the host, install `jq` and `curl`, and write `~/.config/bt/telegram.env`:
   ```sh
   BOT_TOKEN=123456:ABC...
   CHAT_ID=-1001234567890
   BT_URL=https://bt.example.com   # optional, shown in the panel
   ```
   then `chmod 600 ~/.config/bt/telegram.env`. Everyone in the chat sees `BT_URL`, so never put an Access link there.
4. `make deploy-bot` installs and restarts `bt-bot` (`make deploy` runs it after `make deploy-app`); neither touches `telegram.env`. Without that file the bot simply doesn't run.

Only messages and buttons from `CHAT_ID` are acted on, so anyone in that chat can switch bt off. Commands sent while the bot is down are dropped when it starts. If a panel is left without buttons (say the network failed mid-press), send `/bt` for a new one. `make deploy` and `make deploy-app` restart bt, and a host reboot starts it, even after Off. If bt keeps failing to start (say a tool is missing), systemd gives up after 5 tries; fix the cause, then press **On**, run `make deploy-app` or `systemctl --user reset-failed bt && systemctl --user restart bt`.
