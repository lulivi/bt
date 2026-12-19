#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Lorena Jiménez, Luis Liñán
# SPDX-License-Identifier: MIT
#
# Telegram control panel for the bt user service. `/bt` in CHAT_ID sends one message with
# On, Off and Logs buttons; pressing one edits that message to show bt's state.
# Needs BOT_TOKEN and CHAT_ID in the environment, plus curl and jq. BT_URL, if set, is shown
# in the panel.

set -uo pipefail

SEP=$'\x1f'
KEYBOARD='{"inline_keyboard":[[
  {"text":"🟢 On","callback_data":"on"},
  {"text":"🔴 Off","callback_data":"off"}],
  [{"text":"📃 Logs","callback_data":"logs"}]]}'

# api METHOD [curl args]: call a Bot API method. The token goes in a curl config read from a
# pipe, so it never shows in `ps`.
api() {
  local method=$1
  shift
  curl -sS --fail-with-body -m 60 \
    -K <(printf 'url = "https://api.telegram.org/bot%s/%s"\n' "$BOT_TOKEN" "$method") "$@"
}

# json METHOD KEY=VALUE...: call METHOD with a JSON body; values are strings, except
# chat_id and message_id (numbers) and reply_markup (raw JSON).
json() {
  local method=$1 args=() pair
  shift
  for pair in "$@"; do
    case ${pair%%=*} in
      chat_id | message_id) args+=(--argjson "${pair%%=*}" "${pair#*=}") ;; # Telegram wants numbers
      *) args+=(--arg "${pair%%=*}" "${pair#*=}") ;;
    esac
  done
  api "$method" -H 'Content-Type: application/json' \
    -d "$(jq -nc '$ARGS.named | if .reply_markup then .reply_markup |= fromjson else . end' "${args[@]}")"
}

# panel: the panel text. "Updated" also keeps a redraw from repeating the text, which
# Telegram rejects ("message is not modified").
panel() {
  local state since
  state=$(systemctl --user is-active bt)
  case $state in
    active)
      echo "🎛 bt: 🟢 on"
      since=$(systemctl --user show bt -p ActiveEnterTimestamp --value)
      ;;
    *)
      echo "🎛 bt: 🔴 off ($state)"
      since=$(systemctl --user show bt -p InactiveEnterTimestamp --value) # empty if never run
      ;;
  esac
  [[ -z $since ]] || echo "Since: $since"
  [[ -z ${BT_URL:-} ]] || echo "URL: $BT_URL"
  echo "Updated: $(date +%T)"
}

# redraw MESSAGE_ID [NOTE]: show the current state in the panel, led by NOTE if any.
redraw() {
  local text
  text=$(panel)
  json editMessageText chat_id="$CHAT_ID" message_id="$1" text="${2:+$2$'\n\n'}$text" \
    reply_markup="$KEYBOARD" >/dev/null
}

# send_logs: send bt's last 100 log lines as a file.
# Access link tokens are redacted: the chat must not get a way to sign in as another Listener.
# Nothing is sent if the journal can't be read.
send_logs() {
  local logs
  logs=$(journalctl --user-unit bt -n 100 --no-pager |
    sed -E 's/token=[^[:space:]&]+/token=REDACTED/g') || return
  api sendDocument -F "chat_id=$CHAT_ID" -F "document=@-;filename=bt-logs.txt" <<<"$logs" >/dev/null
}

# press QUERY_ID MESSAGE_ID DATA: run a button's action and redraw the panel. While it runs,
# the panel says so and has no buttons, so nobody presses twice.
press() {
  local note="" busy
  json answerCallbackQuery callback_query_id="$1" >/dev/null
  case $3 in
    on) busy="Starting bt" ;;
    off) busy="Stopping bt" ;;
    logs) busy="Getting the logs" ;;
    *) return ;;
  esac
  json editMessageText chat_id="$CHAT_ID" message_id="$2" text="⏳ $busy…" >/dev/null # no reply_markup: no buttons
  case $3 in
    # reset-failed: after systemd gave up restarting bt, a plain start is refused.
    on) { systemctl --user reset-failed bt 2>/dev/null; systemctl --user start bt; } || note="⚠️ start failed" ;;
    off) systemctl --user stop bt || note="⚠️ stop failed" ;;
    logs) send_logs || note="⚠️ logs failed" ;;
  esac
  redraw "$2" "$note"
}

# handle UPDATE_ID CHAT QUERY_ID MESSAGE_ID DATA COMMAND
handle() {
  [[ $2 == "$CHAT_ID" ]] || return 0
  if [[ -n $3 ]]; then
    press "$3" "$4" "$5"
  elif [[ ${6,,} == "/bt" || ${6,,} == "/bt@${USERNAME_LC}" ]]; then
    json sendMessage chat_id="$CHAT_ID" text="$(panel)" reply_markup="$KEYBOARD" >/dev/null
  fi
}

# retry the call until it succeeds, so a flaky network at boot doesn't kill the bot.
until USERNAME_LC=$(api getMe | jq -er '.result.username | ascii_downcase'); do sleep 5; done

# Skip what was sent while the bot was down: -1 returns the last update, and asking for the
# one after it acknowledges everything before.
offset=0
until last=$(api getUpdates -d offset=-1 -d timeout=0 | jq -r '.result[-1].update_id // empty'); do
  sleep 5
done
[[ -z $last ]] || offset=$((last + 1))

while true; do
  if ! updates=$(api getUpdates -d "offset=$offset" -d timeout=30 \
    -d 'allowed_updates=["message","callback_query"]'); then
    sleep 5
    continue
  fi
  while IFS=$SEP read -r id chat query message data command; do
    offset=$((id + 1))
    handle "$id" "$chat" "$query" "$message" "$data" "$command"
  done < <(jq -r --arg sep "$SEP" '.result[] | [
      .update_id,
      (.message.chat.id // .callback_query.message.chat.id // ""),
      (.callback_query.id // ""),
      (.callback_query.message.message_id // ""),
      (.callback_query.data // ""),
      ((.message.text // "") | split(" ")[0] // "" | split("\n")[0] // "")
    ] | map(tostring) | join($sep)' <<<"$updates")
done
