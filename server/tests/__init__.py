"""AgentsServer tests; run with unittest discovery from the server directory."""

import os
import tempfile
from pathlib import Path

import server_instances

# load-bearing: agent_server resolves state/config dirs at import; without this, tests write
# fixtures over the real ~/.agentsdock sessions.json and read its tokens. Overwrite, not setdefault.
_ROOT = tempfile.mkdtemp(prefix="agentsdock-tests-")
os.environ["AGENTSDOCK_STATE_DIR"] = os.path.join(_ROOT, "state")
os.environ["AGENTS_SERVER_CONFIG_DIR"] = os.path.join(_ROOT, "config")

# load-bearing: Registry() without a home uses the real one, so tests read the instances installed
# there and take the registry's history-import.lock, which a local server also takes during Import
# Chat. Replacing that `home=None` default with an empty home leaves the tests no installed instance.
_HOME = Path(_ROOT, "home")
_HOME.mkdir(mode=0o700)
server_instances.Registry.__init__.__defaults__ = (_HOME,)
