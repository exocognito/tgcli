#!/usr/bin/env bash
# End-to-end demo of the ADR 0001 channel-adapter interface on Telegram:
# receive -> normalized event log -> reply (with result receipt).
#
# Uses an ISOLATED store (default ~/.tgcli-spike) — never ~/.tgcli or ~/.wacli*.
#
# Prereqs:
#   1. TELEGRAM_API_ID / TELEGRAM_API_HASH in the environment (as for tgcli).
#   2. A one-time login into the spike store:  tgcli --store "$STORE" auth
#   3. cargo build (this script uses target/debug/tgcli).
#
# What it does:
#   - starts `tgcli daemon --stream` against the spike store
#   - waits for the first inbound `message` envelope in log/events.jsonl
#   - replies to that chat via the `op` command grammar (send.text, quoted
#     reply, idempotency key), which appends intent + result events
#   - re-runs the same op to demonstrate idempotent replay (no double send)
#   - prints the tail of the unified event log
set -euo pipefail

STORE="${TGCLI_SPIKE_STORE:-$HOME/.tgcli-spike}"
case "$STORE" in
  *wacli*) echo "refusing to touch a wacli store: $STORE" >&2; exit 1;;
esac

REPO_DIR="$(cd "$(dirname "$0")/.." && pwd)"
TGCLI="$REPO_DIR/target/debug/tgcli"
LOG="$STORE/log/events.jsonl"
TIMEOUT_SECS="${TIMEOUT_SECS:-120}"

[ -x "$TGCLI" ] || { echo "build first: cargo build" >&2; exit 1; }
[ -f "$STORE/session.db" ] || {
  echo "no session in $STORE — run: $TGCLI --store \"$STORE\" auth" >&2; exit 1; }

mkdir -p "$STORE/log"
BASELINE=$(wc -l < "$LOG" 2>/dev/null || echo 0)

echo "==> starting daemon (store: $STORE)"
"$TGCLI" --store "$STORE" daemon --stream --quiet &
DAEMON_PID=$!
trap 'kill "$DAEMON_PID" 2>/dev/null || true' EXIT

echo "==> waiting up to ${TIMEOUT_SECS}s for an inbound message (send the account a Telegram message now)"
EVENT=""
for _ in $(seq "$TIMEOUT_SECS"); do
  if [ -f "$LOG" ]; then
    EVENT=$(tail -n +"$((BASELINE + 1))" "$LOG" | \
      grep '"type":"message"' | grep '"dir":"in"' | head -1 || true)
    [ -n "$EVENT" ] && break
  fi
  kill -0 "$DAEMON_PID" 2>/dev/null || { echo "daemon exited early" >&2; exit 1; }
  sleep 1
done
[ -n "$EVENT" ] || { echo "no inbound message arrived within ${TIMEOUT_SECS}s" >&2; exit 1; }

echo "==> inbound envelope:"
echo "$EVENT"

CHAT=$(echo "$EVENT" | sed -E 's/.*"chat":"([^"]+)".*/\1/')
MSG_ID=$(echo "$EVENT" | sed -E 's/.*"msg_id":"([0-9]+)".*/\1/')
IDEM="spike-e2e-$(date +%s)"

echo "==> replying via op (chat: $CHAT, reply_to: $MSG_ID, idempotency_key: $IDEM)"
"$TGCLI" --store "$STORE" op --json "{\"verb\":\"send.text\",\"to\":\"$CHAT\",\"text\":\"spike-e2e: got your message (interface reply)\",\"reply_to\":\"$MSG_ID\",\"idempotency_key\":\"$IDEM\"}"

echo "==> re-running the same op (idempotent replay — must NOT send again)"
"$TGCLI" --store "$STORE" op --json "{\"verb\":\"send.text\",\"to\":\"$CHAT\",\"text\":\"spike-e2e: got your message (interface reply)\",\"reply_to\":\"$MSG_ID\",\"idempotency_key\":\"$IDEM\"}"

echo "==> unified event log tail:"
tail -n 8 "$LOG"
echo "==> done (daemon stopping)"
