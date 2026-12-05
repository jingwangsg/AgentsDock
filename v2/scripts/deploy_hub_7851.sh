#!/bin/zsh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release/agentsdock-server-rs"
STATE_DIR="${AGENTSDOCK_V2_STATE_DIR:-$HOME/.agentsdock-v2-hub-7851}"
HTTP_PORT="${AGENTSDOCK_V2_HTTP_PORT:-7851}"
QUIC_PORT="${AGENTSDOCK_V2_QUIC_PORT:-7852}"
PID_FILE="$STATE_DIR/hub.pid"
LOG_FILE="$STATE_DIR/hub.log"
TOKEN_FILE="$STATE_DIR/token"

mkdir -p "$STATE_DIR"
chmod 700 "$STATE_DIR"

if [[ ! -x "$BIN" ]]; then
  echo "Building agentsdock-server-rs (release)..."
  (cd "$ROOT" && cargo build --release -p agentsdock-server-rs)
fi

if [[ ! -f "$TOKEN_FILE" ]]; then
  python3 -c 'import secrets; print(secrets.token_urlsafe(32))' > "$TOKEN_FILE"
  chmod 600 "$TOKEN_FILE"
fi
TOKEN="$(cat "$TOKEN_FILE")"

# Stop any previous v2 hub instance owned by this PID file (never touch port 7850!)
if [[ -f "$PID_FILE" ]]; then
  OLD_PID="$(cat "$PID_FILE" 2>/dev/null || true)"
  if [[ -n "$OLD_PID" ]] && kill -0 "$OLD_PID" 2>/dev/null; then
    kill "$OLD_PID" 2>/dev/null || true
    sleep 0.5
  fi
  rm -f "$PID_FILE"
fi

LEGACY_SOURCE="${AGENTSDOCK_LEGACY_STATE_DIR:-$HOME/.agentsdock}"
IMPORT_ARGS=()
if [[ -f "$LEGACY_SOURCE/sessions.json" ]]; then
  IMPORT_ARGS=(--import-legacy-dir "$LEGACY_SOURCE")
fi

nohup "$BIN" \
  --http "[::]:${HTTP_PORT}" \
  --quic "0.0.0.0:${QUIC_PORT}" \
  --state-dir "$STATE_DIR" \
  --token "$TOKEN" \
  --name "AgentsDock Rust Hub v2 (7851)" \
  "${IMPORT_ARGS[@]}" \
  > "$LOG_FILE" 2>&1 < /dev/null &

NEW_PID=$!
echo "$NEW_PID" > "$PID_FILE"

for i in {1..50}; do
  if curl --noproxy '*' -fsS -H "X-AgentsDock-Token: $TOKEN" "http://[::1]:${HTTP_PORT}/api/health" > "$STATE_DIR/health.json" 2>/dev/null; then
    echo "Deployed AgentsDock Rust Hub v2 (PID $NEW_PID):"
    cat "$LOG_FILE" | head -n 5
    echo "Health check (http://localhost:${HTTP_PORT}/api/health):"
    cat "$STATE_DIR/health.json"
    echo ""
    echo "Token file: $TOKEN_FILE (mode 0600)"
    exit 0
  fi
  sleep 0.1
done

echo "ERROR: Hub failed to become healthy on port $HTTP_PORT. Log:" >&2
cat "$LOG_FILE" >&2
exit 1
