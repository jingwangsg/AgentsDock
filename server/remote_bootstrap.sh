set -eu
if ! [[ ${AGENTSDOCK_HUB_PROOF:-} =~ ^[a-f0-9]{64}$ ]]; then
  echo "Missing or invalid Hub deployment proof." >&2
  exit 1
fi
readonly deploy_proof="$AGENTSDOCK_HUB_PROOF"
unset AGENTSDOCK_HUB_PROOF
INSTALL_DIR="$1"
case "$INSTALL_DIR" in "~"*) INSTALL_DIR="$HOME${INSTALL_DIR#\~}" ;; esac
PORT="$2"
HOME_DIR="$3"
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
log() { printf '[AgentsDock setup] %s\n' "$1"; }
# The hub ends a deploy whose host prints nothing for 180 s, and the steps below print nothing while
# they run. When shared storage is slow, a silent stretch exceeds that: on 2026-11-13 an NFS home took
# 0.3 s per file operation, and a deploy ended during the Claude Code install. A line each minute shows
# the host is still at work; a deploy that lost its host still gets none and ends. An hour at most: a
# step that never returns would otherwise never end the deploy.
# load-bearing: sleep's output goes to /dev/null. The trap ends only the subshell, and the sleep still
# running would otherwise keep the ssh session's stdout open for up to a minute.
( for minute in $(seq 1 60); do sleep 60 >/dev/null 2>&1; log "Setup is still running ($minute min)"; done ) &
# || true: after the hour the subshell is gone, and a failed kill would become the script's exit status.
trap "kill $! 2>/dev/null || true" EXIT
mkdir -p "$INSTALL_DIR/logs" "$INSTALL_DIR/state"
# The server refuses a state directory that group/others can write (a host umask
# of 002 makes mkdir produce 775), so pin the two directories it checks. It also
# writes its config env (a Claude token saved in the app) only into a directory
# that group/others cannot write.
chmod go-w "$INSTALL_DIR"
chmod 700 "$INSTALL_DIR/state"
[ -d "$INSTALL_DIR/state/admin" ] && chmod 700 "$INSTALL_DIR/state/admin"
# Chat import verifies other instances under ~/.config and refuses group/other-writable
# ancestors of the state dir, the home directory included (Lustre homes are often
# created with umask 002). Warn for each offending directory so the operator can chmod it.
for check_dir in "$HOME_DIR" "$HOME_DIR/.config"; do
  if [ -d "$check_dir" ] && [ -n "$(find "$check_dir" -maxdepth 0 -perm /022 2>/dev/null)" ]; then
    log "Warning: $check_dir is group/other-writable; chat import on this host will refuse to run until you chmod g-w,o-w it."
  fi
done
# A copied ~/.claude/settings.json or ~/.cursor/hooks.json whose PreToolUse hook points
# to a missing script (e.g. a partial HOME migration off a full shared mount) causes python3
# to exit 2, which both Claude Code and Cursor CLI interpret as a hard tool block.
if [ -f "$HOME_DIR/.claude/settings.json" ] || [ -f "$HOME_DIR/.cursor/hooks.json" ]; then
  python3 - "$HOME_DIR" <<'PY' || true
import json, os, re, shlex, sys

home_dir = sys.argv[1].rstrip("/")
claude_dir = os.path.join(home_dir, ".claude")
HOME_REF = re.compile(r'(?:~|\$\{?HOME\}?|\$\{CLAUDE_CONFIG_DIR:-(?:\$HOME|~)/\.claude\})/[A-Za-z0-9._/@+-]+')
INTERPRETERS = {"python", "python3", "bash", "sh", "zsh", "node", "ruby", "perl"}
INLINE_FLAGS = {"-c", "-e", "-m"}

def expand_ref(token):
    token = re.sub(r'\$\{CLAUDE_CONFIG_DIR:-(?:\$HOME|~)/\.claude\}', lambda _: claude_dir, token)
    token = token.replace("${HOME}", home_dir).replace("$HOME", home_dir)
    if token.startswith("~/"):
        token = home_dir + token[1:]
    return token

def missing_scripts(cmd):
    candidates = []
    for match in HOME_REF.finditer(cmd):
        if re.search(r'>\s*["\']?$', cmd[:match.start()]):
            continue
        candidates.append(expand_ref(match.group(0)))
    if not any(op in cmd for op in (";", "&&", "||", "|", "\n")):
        try:
            tokens = shlex.split(cmd)
        except ValueError:
            tokens = []
        if tokens:
            idx = 1 if os.path.basename(tokens[0]) == "env" else 0
            while idx < len(tokens) and "=" in tokens[idx] and not tokens[idx].startswith("/"):
                idx += 1
            if idx < len(tokens):
                head = tokens[idx]
                if head.startswith("/"):
                    candidates.append(head)
                if os.path.basename(head) in INTERPRETERS:
                    for arg in tokens[idx + 1:]:
                        if arg in INLINE_FLAGS:
                            break
                        if arg.startswith("-"):
                            continue
                        if arg.startswith(("/", "~/", "$HOME/", "${HOME}/")):
                            candidates.append(expand_ref(arg))
                        break
    return [path for path in dict.fromkeys(candidates) if not os.path.isfile(path)]

def hook_commands(cfg_path):
    try:
        with open(cfg_path, encoding="utf-8") as handle:
            data = json.load(handle)
    except Exception:
        return []
    hooks = data.get("hooks") if isinstance(data, dict) else None
    if not isinstance(hooks, dict):
        return []
    cmds = []
    for entries in hooks.values():
        if not isinstance(entries, list):
            continue
        for item in entries:
            if not isinstance(item, dict):
                continue
            if isinstance(item.get("command"), str):
                cmds.append(item["command"])
            nested = item.get("hooks")
            if isinstance(nested, list):
                for sub in nested:
                    if isinstance(sub, dict) and sub.get("type", "command") == "command" and isinstance(sub.get("command"), str):
                        cmds.append(sub["command"])
    return cmds

seen = set()
for cfg in (os.path.join(home_dir, ".claude", "settings.json"), os.path.join(home_dir, ".cursor", "hooks.json")):
    if not os.path.isfile(cfg):
        continue
    for cmd in hook_commands(cfg):
        for target in missing_scripts(cmd):
            key = (cfg, target)
            if key in seen:
                continue
            seen.add(key)
            print(f"[AgentsDock setup] Warning: {cfg} references missing hook script {target}; missing PreToolUse hooks can block Claude/Cursor tool calls (exit 2).", flush=True)
PY
fi
cd "$INSTALL_DIR"

DRAIN_SOURCE=
if [ -f upload.tgz ]; then
  log "Unpacking AgentsServer source"
  rm -rf server.new && mkdir server.new
  tar -xzf upload.tgz -C server.new 2>tar.err || { cat tar.err >&2; exit 2; }
  rm -f tar.err
  DRAIN_SOURCE=server.new
elif [ -f env ]; then
  if { ! grep -qxF 'export AGENTSDOCK_HUB_PROVIDER_AUTH=1' env && ! grep -qxF 'export AGENTSDOCK_HUB_PROVIDER_AUTH=0' env; } ||
      { [ -n "${AGENTSDOCK_CLAUDE_TOKEN:-}" ] && ! grep -qxF "export CLAUDE_CODE_OAUTH_TOKEN=$AGENTSDOCK_CLAUDE_TOKEN" env; }; then
    DRAIN_SOURCE=server
  fi
fi
# The incumbent uses the port in its own env even when the requested port has changed.
# A config-only deploy needs the same cutover before start.sh reloads its credentials.
# AGENTSDOCK_DEPLOY_FORCE (RemoteServerManager._deploy): the user confirmed that running chats stop, so
# the cutover does not wait for them.
if [ -n "$DRAIN_SOURCE" ]; then
  (
    export AGENTSDOCK_STATE_DIR="$INSTALL_DIR/state" AGENTSDOCK_AGENT_TOKEN="" AGENTSDOCK_AGENT_PORT="$PORT"
    [ ! -f env ] || . ./env
    python=server/.venv/bin/python
    [ -x "$python" ] || python=python3
    "$python" "$DRAIN_SOURCE/remote_deploy_drain.py" "$AGENTSDOCK_AGENT_PORT" "$PORT" ${AGENTSDOCK_DEPLOY_FORCE:+force}
  )
fi
if [ -f upload.tgz ]; then
  if [ -d server/.venv ]; then mv server/.venv server.new/.venv; fi
  rm -rf server.old; [ -d server ] && mv server server.old; mv server.new server; rm -rf server.old upload.tgz
elif [ ! -f server/agent_server.py ]; then
  printf 'No server source was uploaded to %s.\n' "$INSTALL_DIR" >&2
  exit 2
fi

if ! command -v uv >/dev/null 2>&1; then
  log "Installing uv"
  curl -LsSf https://astral.sh/uv/install.sh | sh >/dev/null 2>&1
  export PATH="$HOME/.local/bin:$PATH"
fi
command -v uv >/dev/null 2>&1 || { printf 'uv could not be installed.\n' >&2; exit 2; }
# The server needs 3.11+ (tomllib) although pyproject still says >=3.10; without
# the pin uv happily picks an older managed interpreter it finds on the host.
# Upper bound: the newest CPython the locked compiled packages (pydantic-core, cffi,
# rpds-py) ship wheels for. Without it, a host whose system Python is too old gets uv's
# newest managed CPython and builds those packages from source, which fails without a
# compiler. Raise it when a uv.lock update brings wheels for a newer CPython; install.sh
# carries the same bound.
log "Preparing the Python runtime (uv sync)"
( cd server && uv sync --frozen --quiet --python '>=3.11,<3.15' )

# Agent CLIs. Claude Code has a dependency-free installer; install it under the
# server's HOME so the binary lands on a persistent path. The hub ends the deploy with
# the started server's CLI update, which installs Codex and Cursor if missing.
if ! PATH="$HOME_DIR/.local/bin:$PATH" command -v claude >/dev/null 2>&1; then
  log "Installing Claude Code into $HOME_DIR/.local/bin"
  if ! HOME="$HOME_DIR" bash -c 'curl -fsSL https://claude.ai/install.sh | bash' >/dev/null 2>&1; then
    log "Claude Code install failed; install it manually and reconnect"
  fi
fi

# Canvas compiles reports with node, which a non-interactive ssh PATH often lacks
# even when the user's own shell has it (conda, nvm). Install the current Node.js
# 22 LTS under the server's HOME, checked against nodejs.org's published checksums.
if ! PATH="$HOME_DIR/.local/bin:$PATH" command -v node >/dev/null 2>&1; then
  if ! mkdir -p "$HOME_DIR/.local" "$HOME_DIR/.local/bin" 2>/dev/null || [ ! -w "$HOME_DIR/.local" ] || [ ! -w "$HOME_DIR/.local/bin" ]; then
    log "Node.js install failed; Canvas stays unavailable until node is on the server PATH"
  else
    (
      NODE_LOCK="$HOME_DIR/.local/.node-install.lock"
      NODE_RECLAIM="$NODE_LOCK.reclaim"
      NODE_STAGE=""
      NODE_TMP_LINK=""
      NODE_LOCKED=0
      NODE_OWNER_WRITTEN=0
      NODE_RECLAIM_LOCKED=0
      my_host="$(hostname 2>/dev/null || uname -n 2>/dev/null || true)"
      my_pid="${BASHPID:-$$}"
      safe_host="${my_host//[^A-Za-z0-9._-]/_}"
      cleanup_node_install() {
        if [ -n "$NODE_TMP_LINK" ]; then rm -f "$NODE_TMP_LINK" 2>/dev/null || true; NODE_TMP_LINK=""; fi
        if [ -n "$NODE_STAGE" ]; then rm -rf "$NODE_STAGE" 2>/dev/null || true; NODE_STAGE=""; fi
        if [ "$NODE_RECLAIM_LOCKED" -eq 1 ]; then
          NODE_RECLAIM_LOCKED=0
          rmdir "$NODE_RECLAIM" 2>/dev/null || true
        fi
        if [ "$NODE_LOCKED" -eq 1 ]; then
          NODE_LOCKED=0
          lock_host=""
          lock_pid=""
          if [ -f "$NODE_LOCK/owner" ]; then
            lock_host="$(sed -n '1p' "$NODE_LOCK/owner" 2>/dev/null || true)"
            lock_pid="$(sed -n '2p' "$NODE_LOCK/owner" 2>/dev/null || true)"
          fi
          if { [ "$lock_host" = "$my_host" ] && [ "$lock_pid" = "$my_pid" ]; } \
            || { [ "$NODE_OWNER_WRITTEN" -eq 0 ] && [ ! -f "$NODE_LOCK/owner" ]; }; then
            rm -rf "$NODE_LOCK" 2>/dev/null || true
          fi
        fi
      }
      trap cleanup_node_install EXIT
      trap 'exit 129' HUP
      trap 'exit 130' INT
      trap 'exit 143' TERM
      # Atomic mkdir lock works across hosts on shared NFS/Lustre as well as locally.
      # Single-winner reclaim avoids deleting a peer's freshly acquired lock.
      node_lock_is_stale() {
        if [ -f "$NODE_LOCK/owner" ]; then
          lock_host="$(sed -n '1p' "$NODE_LOCK/owner" 2>/dev/null || true)"
          lock_pid="$(sed -n '2p' "$NODE_LOCK/owner" 2>/dev/null || true)"
          if [ -n "$my_host" ] && [ "$lock_host" = "$my_host" ] && [[ "$lock_pid" =~ ^[0-9]+$ ]]; then
            if kill -0 "$lock_pid" 2>/dev/null; then
              return 1
            fi
            return 0
          fi
        fi
        [ -d "$NODE_LOCK" ] && [ -n "$(find "$NODE_LOCK" -maxdepth 0 -mmin +10 2>/dev/null || true)" ]
      }
      wait_deadline=$((SECONDS + 300))
      while ! mkdir "$NODE_LOCK" 2>/dev/null; do
        if node_lock_is_stale; then
          if [ -d "$NODE_RECLAIM" ] && [ -n "$(find "$NODE_RECLAIM" -maxdepth 0 -mmin +10 2>/dev/null || true)" ]; then
            rmdir "$NODE_RECLAIM" 2>/dev/null || true
          fi
          if mkdir "$NODE_RECLAIM" 2>/dev/null; then
            NODE_RECLAIM_LOCKED=1
            reclaimed=0
            if node_lock_is_stale; then
              rm -rf "$NODE_LOCK" 2>/dev/null || true
              reclaimed=1
            fi
            NODE_RECLAIM_LOCKED=0
            rmdir "$NODE_RECLAIM" 2>/dev/null || true
            if [ "$reclaimed" -eq 1 ]; then
              continue
            fi
          fi
        fi
        if [ "$SECONDS" -ge "$wait_deadline" ]; then
          log "Timed out waiting for another Node.js install in $HOME_DIR/.local"
          exit 0
        fi
        sleep 1
      done
      NODE_LOCKED=1
      if printf '%s\n%s\n' "$my_host" "$my_pid" > "$NODE_LOCK/owner" 2>/dev/null; then
        NODE_OWNER_WRITTEN=1
      fi
      # Re-check after acquiring the lock: a peer installer may have finished.
      if PATH="$HOME_DIR/.local/bin:$PATH" command -v node >/dev/null 2>&1; then
        exit 0
      fi
      log "Installing Node.js into $HOME_DIR/.local (Canvas needs node)"
      NODE_DIST=https://nodejs.org/dist/latest-v22.x
      case "$(uname -m)" in x86_64) NODE_ARCH=x64 ;; aarch64|arm64) NODE_ARCH=arm64 ;; *) NODE_ARCH=unsupported ;; esac
      NODE_SUM="$(curl -fsSL "$NODE_DIST/SHASUMS256.txt" 2>/dev/null | grep -E " node-v[0-9.]+-linux-$NODE_ARCH\.tar\.gz\$" | head -1 || true)"
      NODE_TMP_LINK="$HOME_DIR/.local/bin/.node.tmp.${safe_host}.${my_pid}"
      if [ -n "$NODE_SUM" ] \
        && NODE_STAGE="$(mktemp -d "$HOME_DIR/.local/.node-stage.XXXXXXXXXX" 2>/dev/null)" \
        && curl -fsSL "$NODE_DIST/${NODE_SUM##* }" -o "$NODE_STAGE/node.tgz" \
        && [ "$(sha256sum "$NODE_STAGE/node.tgz" | cut -d' ' -f1)" = "${NODE_SUM%% *}" ] \
        && mkdir -p "$NODE_STAGE/node" \
        && tar -xzf "$NODE_STAGE/node.tgz" -C "$NODE_STAGE/node" --strip-components=1 \
        && [ -x "$NODE_STAGE/node/bin/node" ] \
        && { [ ! -e "$HOME_DIR/.local/node" ] && [ ! -L "$HOME_DIR/.local/node" ] || mv "$HOME_DIR/.local/node" "$NODE_STAGE/node.old"; } \
        && mv "$NODE_STAGE/node" "$HOME_DIR/.local/node" \
        && ln -sf "$HOME_DIR/.local/node/bin/node" "$NODE_TMP_LINK" \
        && mv -f "$NODE_TMP_LINK" "$HOME_DIR/.local/bin/node"; then
        NODE_TMP_LINK=""
      else
        log "Node.js install failed; Canvas stays unavailable until node is on the server PATH"
      fi
    ) || log "Node.js install failed; Canvas stays unavailable until node is on the server PATH"
  fi
fi

# Chat terminals and a detached server session need tmux. Install it through the system
# package manager where this user may (root or passwordless sudo); start.sh below then uses it.
if ! command -v tmux >/dev/null 2>&1; then
  if [ "$(id -u)" = 0 ]; then AS_ROOT=""; elif sudo -n true 2>/dev/null; then AS_ROOT="sudo -n"; else AS_ROOT=none; fi
  if [ "$AS_ROOT" != none ]; then
    log "Installing tmux"
    if command -v apt-get >/dev/null 2>&1; then
      # A fresh container often has no package lists yet.
      $AS_ROOT apt-get update -q >/dev/null 2>&1 || true
      $AS_ROOT env DEBIAN_FRONTEND=noninteractive apt-get install -y -q tmux >/dev/null 2>&1 || true
    elif command -v dnf >/dev/null 2>&1; then
      $AS_ROOT dnf install -y -q tmux >/dev/null 2>&1 || true
    elif command -v yum >/dev/null 2>&1; then
      $AS_ROOT yum install -y -q tmux >/dev/null 2>&1 || true
    fi
  fi
  command -v tmux >/dev/null 2>&1 || log "tmux could not be installed here; the server runs under nohup and chat terminals stay disabled"
fi

if [ ! -f env ]; then
  log "Generating access token"
  TOKEN="$(python3 -c 'import secrets; print(secrets.token_hex(32))')"
  umask 077
  {
    printf 'export AGENTSDOCK_AGENT_TOKEN=%s\n' "$TOKEN"
    printf 'export AGENTSDOCK_STATE_DIR=%s/state\n' "$INSTALL_DIR"
    printf 'export AGENTSDOCK_AGENT_BIND=127.0.0.1\n'
    printf 'export AGENTSDOCK_AGENT_PORT=%s\n' "$PORT"
    printf 'export HOME=%s\n' "$HOME_DIR"
    printf 'export AGENTSDOCK_AGENT_CWD=%s\n' "$HOME_DIR"
    printf 'export DISABLE_AUTOUPDATER=1\n'
    if [ "$(id -u)" = 0 ]; then printf 'export IS_SANDBOX=1\n'; fi
    # Keep the bootstrap PATH at the end: interpreters that live only there
    # (e.g. /opt/conda/bin) must stay visible to the server and start.sh.
    printf 'export PATH=%s/.local/bin:%s/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:%s\n' "$HOME_DIR" "$HOME" "$PATH"
  } > env
fi
# Keep the requested port even for an existing install that was moved.
sed -i.bak "s|^export AGENTSDOCK_AGENT_PORT=.*|export AGENTSDOCK_AGENT_PORT=$PORT|" env && rm -f env.bak
# An install made while its cluster home held no login yet runs with the container's own ~,
# which the next container drops. A deploy that chose the install's parent moves it there, and
# the move never goes back.
ENV_HOME="$(sed -n 's/^export HOME=//p' env | tail -n 1)"
if [ -n "$ENV_HOME" ] && [ "$ENV_HOME" != "$HOME_DIR" ] && [ "$HOME_DIR" = "$(dirname "$INSTALL_DIR")" ]; then
  sed -i.bak -e "s|^export HOME=.*|export HOME=$HOME_DIR|" \
    -e "s|^export AGENTSDOCK_AGENT_CWD=$ENV_HOME\$|export AGENTSDOCK_AGENT_CWD=$HOME_DIR|" \
    -e "/^export PATH=/s|=$ENV_HOME/.local/bin|=$HOME_DIR/.local/bin|" \
    -e "/^export PATH=/s|:$ENV_HOME/.local/bin|:$HOME_DIR/.local/bin|g" env && rm -f env.bak
fi
# The server saves settings such as a Claude token pasted in the app into its config env
# file; point that at this env so start.sh reads them back.
if ! grep -qxF "export AGENTS_SERVER_CONFIG_DIR=$INSTALL_DIR" env; then
  (umask 077; { grep -v '^export AGENTS_SERVER_CONFIG_DIR=' env || true; printf 'export AGENTS_SERVER_CONFIG_DIR=%s\n' "$INSTALL_DIR"; } > env.new && mv env.new env)
fi
# A home shared between machines (the install's parent, not the container's ~) cannot
# hold Codex's SQLite state as well: WAL mode needs shared memory, so the second machine's
# `codex app-server` exits with "failed to initialize sqlite state runtime". Each install
# keeps its own copy; rollouts stay in the shared ~/.codex/sessions.
if [ "$HOME_DIR" != "$HOME" ] && ! grep -qxF "export CODEX_SQLITE_HOME=$INSTALL_DIR/codex-state" env; then
  (umask 077; { grep -v '^export CODEX_SQLITE_HOME=' env || true; printf 'export CODEX_SQLITE_HOME=%s/codex-state\n' "$INSTALL_DIR"; } > env.new && mv env.new env)
fi
# Start that state as a copy of the shared home's databases. Left empty, Codex builds
# its thread index from every rollout file on the shared mount before it answers the
# server, and a start ended during the build leaves a "running" marker that makes
# every later start wait and fail. Logs are diagnostics only and the largest file.
if [ "$HOME_DIR" != "$HOME" ] && [ -d "$HOME_DIR/.codex" ] && [ ! -d "$INSTALL_DIR/codex-state" ]; then
  mkdir -p "$INSTALL_DIR/codex-state"
  python3 - "$HOME_DIR/.codex" "$INSTALL_DIR/codex-state" <<'PY'
import glob, os, sqlite3, sys
legacy, target = sys.argv[1:]
for path in glob.glob(os.path.join(legacy, "*.sqlite")):
    name = os.path.basename(path)
    if name.startswith("logs_"):
        continue
    source = sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=30)
    copy = sqlite3.connect(os.path.join(target, name))
    source.backup(copy)
    copy.close()
    source.close()
PY
fi
# Only bootstrap-enrolled installs request provider access over their hub's SSH channel.
# Installs promoted to a standalone Always-On Hub keep AGENTSDOCK_HUB_PROVIDER_AUTH=0 across redeploys.
if ! grep -qxF 'export AGENTSDOCK_HUB_PROVIDER_AUTH=1' env && ! grep -qxF 'export AGENTSDOCK_HUB_PROVIDER_AUTH=0' env; then
  printf '%s\n' 'export AGENTSDOCK_HUB_PROVIDER_AUTH=1' >> env
fi
# The hub's Claude token (RemoteServerManager._deploy); the server uses no other Claude auth.
if [ -n "${AGENTSDOCK_CLAUDE_TOKEN:-}" ] && ! grep -qxF "export CLAUDE_CODE_OAUTH_TOKEN=$AGENTSDOCK_CLAUDE_TOKEN" env; then
  (umask 077; { grep -v '^export CLAUDE_CODE_OAUTH_TOKEN=' env || true; printf 'export CLAUDE_CODE_OAUTH_TOKEN=%s\n' "$AGENTSDOCK_CLAUDE_TOKEN"; } > env.new && mv env.new env)
  log "Installed the Claude token from the hub"
fi

cat > start.sh <<'START'
#!/usr/bin/env bash
# Start AgentsServer for this install in a tmux session (nohup without tmux). Idempotent.
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
source "$DIR/env"
HEALTH="http://127.0.0.1:$AGENTSDOCK_AGENT_PORT/api/health"
health_ok() {
  curl -fsS -m 3 -H "Authorization: Bearer $AGENTSDOCK_AGENT_TOKEN" "$HEALTH" >/dev/null 2>&1
}
if health_ok; then
  echo "AgentsServer already listening on port $AGENTSDOCK_AGENT_PORT"; exit 0
fi
# A dead default tmux socket left by a container's startup makes new-session fail.
sock="${TMUX_TMPDIR:-/tmp}/tmux-$(id -u)/default"
if [[ -S "$sock" ]] && ! tmux -S "$sock" list-sessions >/dev/null 2>&1; then rm -f "$sock"; fi
# The command lives in a file so tmux never expands $AGENTSDOCK_* itself: a
# tmux server started earlier from a login shell has no env file loaded, and
# `bash -c "... --bind \"$AGENTSDOCK_AGENT_BIND\" ..."` collapsed to `--bind --port`.
PID_FILE="$DIR/server.pid"
rm -f "$PID_FILE"
cat > "$DIR/run.sh" <<RUN
#!/usr/bin/env bash
printf '%s\n' "\$\$" > '$PID_FILE'
cd '$DIR/server' && source '$DIR/env' && exec .venv/bin/python agent_server.py serve --bind "\${AGENTSDOCK_AGENT_BIND:-127.0.0.1}" --port "\${AGENTSDOCK_AGENT_PORT:-7850}" >> '$DIR/logs/server.log' 2>&1
RUN
chmod +x "$DIR/run.sh"
SESSION="agentsdock-$AGENTSDOCK_AGENT_PORT"
USE_TMUX=0
LAUNCH_PID=""
SERVER_PID=""
cleanup_failed_start() {
  local pid="$SERVER_PID"
  if [[ ! "$pid" =~ ^[0-9]+$ && -s "$PID_FILE" ]]; then
    pid="$(cat "$PID_FILE" 2>/dev/null || true)"
  fi
  if [[ ! "$pid" =~ ^[0-9]+$ && "$LAUNCH_PID" =~ ^[0-9]+$ ]]; then
    pid="$LAUNCH_PID"
  fi
  if [[ "$pid" =~ ^[0-9]+$ ]] && kill -0 "$pid" 2>/dev/null; then
    kill -TERM "$pid" 2>/dev/null || true
    for _ in 1 2 3 4 5; do
      kill -0 "$pid" 2>/dev/null || break
      sleep 1
    done
    if kill -0 "$pid" 2>/dev/null; then
      kill -KILL "$pid" 2>/dev/null || true
    fi
  fi
  if [[ "$USE_TMUX" -eq 1 ]]; then
    tmux kill-session -t "=$SESSION" 2>/dev/null || true
  fi
  rm -f "$PID_FILE"
}
if command -v tmux >/dev/null 2>&1; then
  USE_TMUX=1
  tmux new-session -d -s "$SESSION" "bash '$DIR/run.sh'"
elif command -v setsid >/dev/null 2>&1; then
  setsid nohup bash "$DIR/run.sh" >/dev/null 2>&1 < /dev/null &
  LAUNCH_PID=$!
else
  nohup bash "$DIR/run.sh" >/dev/null 2>&1 < /dev/null &
  LAUNCH_PID=$!
fi
# Stop the still-booting server if this wait is cancelled or SSH drops mid-deploy.
trap 'cleanup_failed_start; exit 1' INT TERM HUP
# Cold imports from shared NFS storage have taken 75 s before listening; wait up to 180 s
# wall-clock and stop early if the launched process exits.
START_WAIT_SECONDS=180
DEADLINE=$((SECONDS + START_WAIT_SECONDS))
EXITED=0
while (( SECONDS < DEADLINE )); do
  sleep 1
  if health_ok; then
    trap - INT TERM HUP
    echo "AgentsServer started on port $AGENTSDOCK_AGENT_PORT (tmux session $SESSION)"; exit 0
  fi
  if [[ -z "$SERVER_PID" && -s "$PID_FILE" ]]; then
    candidate="$(cat "$PID_FILE" 2>/dev/null || true)"
    if [[ "$candidate" =~ ^[0-9]+$ ]]; then SERVER_PID="$candidate"; fi
  fi
  if [[ -n "$SERVER_PID" ]]; then
    if ! kill -0 "$SERVER_PID" 2>/dev/null; then EXITED=1; break; fi
  elif [[ "$USE_TMUX" -eq 0 && "$LAUNCH_PID" =~ ^[0-9]+$ ]] && ! kill -0 "$LAUNCH_PID" 2>/dev/null; then
    EXITED=1; break
  fi
  if [[ "$USE_TMUX" -eq 1 ]] && ! tmux has-session -t "=$SESSION" 2>/dev/null; then
    EXITED=1; break
  fi
done
trap - INT TERM HUP
# Do not leave a still-booting server behind on timeout: a failed deploy never reports its
# token to the hub, so a late start would answer the hub's old token with 401.
cleanup_failed_start
if [[ "$EXITED" -eq 1 ]]; then
  msg="AgentsServer exited before becoming healthy"
else
  msg="AgentsServer did not become healthy within ${START_WAIT_SECONDS}s"
fi
if [[ -s "$DIR/logs/server.log" ]]; then
  echo "error: $msg." >&2
  echo "Server log tail:" >&2
  tail -30 "$DIR/logs/server.log" >&2
else
  echo "error: $msg (no server log output)." >&2
fi
exit 1
START
chmod +x start.sh

log "Starting AgentsServer on port $PORT"
bash start.sh

. ./env
VERSION="$(tr -d '[:space:]' < server/VERSION 2>/dev/null || true)"
# Keep the prior relay authorized throughout the drain. The hub adopts this key at the setup receipt.
(
  proof_tmp="$(mktemp "$INSTALL_DIR/.hub-provider-proof.XXXXXXXXXX")"
  trap 'rm -f "$proof_tmp"' EXIT
  printf %s "$deploy_proof" > "$proof_tmp"
  mv -f "$proof_tmp" "$INSTALL_DIR/.hub-provider-proof"
)
# The venv interpreter exists after uv sync; python3 depends on the PATH env just replaced.
printf 'AGENTSDOCK_SETUP_RESULT=%s\n' "$(server/.venv/bin/python -c 'import json,sys; print(json.dumps({"server_url": "http://127.0.0.1:" + sys.argv[1], "access_token": sys.argv[2], "service": "ssh-tunnel", "tailscale_ip": "", "server_version": sys.argv[3], "remote_port": int(sys.argv[1]), "install_dir": sys.argv[4]}))' "$PORT" "$AGENTSDOCK_AGENT_TOKEN" "$VERSION" "$INSTALL_DIR")"
