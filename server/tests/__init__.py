"""AgentsServer tests; run with unittest discovery from the server directory."""

import os
import pwd
import sys
import tempfile
from pathlib import Path

# load-bearing: agent_server resolves state/config dirs at import; without this, tests write
# fixtures over the real ~/.agentsdock sessions.json and read its tokens. Overwrite, not setdefault.
_ROOT = tempfile.mkdtemp(prefix="agentsdock-tests-")
os.environ["AGENTSDOCK_STATE_DIR"] = os.path.join(_ROOT, "state")
os.environ["AGENTS_SERVER_CONFIG_DIR"] = os.path.join(_ROOT, "config")

# Variables that point the server or a provider CLI at a directory of the account; without them, both
# fall back to HOME. An AgentsDock agent's shell sets AGENTSDOCK_AGENT_CWD to the account's home.
HOME_VARIABLES = ("CODEX_HOME", "CODEX_SESSIONS_ROOT", "CLAUDE_CONFIG_DIR", "CLAUDE_PROJECTS_ROOT",
                  "CURSOR_CONFIG_DIR", "CURSOR_DATA_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME",
                  "XDG_STATE_HOME", "AGENTSDOCK_AGENT_CWD", "ZENITHBOT_AGENT_CWD")

# load-bearing: the provider homes (~/.claude, ~/.codex, ~/.cursor, ~/.sky) and the instance registry with
# its history-import lock are found through HOME and the variables above, and the CLIs installed in the
# home through PATH. With the real home, tests read its credentials, transcripts and CLI configs (the Codex
# config changes server defaults), write under ~/.cursor, take the lock a local server holds during Import
# Chat, and start the CLIs installed there (Sky then works online with the real login). Set before any
# server module is imported: several resolve these paths at import. ssh reads ~/.ssh/config through the
# passwd entry, not HOME, so tests that run `ssh -G` fix its answer themselves.
_REAL_HOMES = {os.path.realpath(os.path.expanduser("~")), os.path.realpath(pwd.getpwuid(os.getuid()).pw_dir)}
_HOME = Path(_ROOT, "home")
_HOME.mkdir(mode=0o700)
os.environ["HOME"] = str(_HOME)
for _name in HOME_VARIABLES:
    os.environ.pop(_name, None)
# The interpreter's own directory stays: CI runs the suite through `uv run`, whose venv is under HOME.
os.environ["PATH"] = os.pathsep.join(
    entry for entry in os.environ.get("PATH", os.defpath).split(os.pathsep)
    if entry == os.path.dirname(sys.executable) or (
        os.path.isabs(entry)
        and not any((os.path.realpath(entry) + os.sep).startswith(home + os.sep) for home in _REAL_HOMES)))
