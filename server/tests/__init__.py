"""AgentsServer tests; run with unittest discovery from the server directory."""

import os
import tempfile
from pathlib import Path

# load-bearing: agent_server resolves state/config dirs at import; without this, tests write
# fixtures over the real ~/.agentsdock sessions.json and read its tokens. Overwrite, not setdefault.
_ROOT = tempfile.mkdtemp(prefix="agentsdock-tests-")
os.environ["AGENTSDOCK_STATE_DIR"] = os.path.join(_ROOT, "state")
os.environ["AGENTS_SERVER_CONFIG_DIR"] = os.path.join(_ROOT, "config")

# load-bearing: the provider homes (~/.claude, ~/.codex, ~/.cursor, ~/.sky), the instance registry with
# its history-import lock, and every CLI a test starts find the account's home through HOME, the provider
# variables below, and PATH. With the real home, tests read its credentials, transcripts and CLI configs
# (the Codex config changes server defaults), write under ~/.cursor, take the lock a local server holds
# during Import Chat, and start the CLIs installed there (Sky then works online with the real login).
# Set before any server module is imported: several resolve these paths at import.
_REAL_HOME = os.path.expanduser("~")
_HOME = Path(_ROOT, "home")
_HOME.mkdir(mode=0o700)
os.environ["HOME"] = str(_HOME)
for _name in ("CODEX_HOME", "CLAUDE_CONFIG_DIR", "CURSOR_CONFIG_DIR", "CURSOR_DATA_DIR",
              "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"):
    os.environ.pop(_name, None)
os.environ["PATH"] = os.pathsep.join(
    entry for entry in os.environ.get("PATH", "").split(os.pathsep)
    if entry and not (entry + os.sep).startswith(_REAL_HOME + os.sep))
