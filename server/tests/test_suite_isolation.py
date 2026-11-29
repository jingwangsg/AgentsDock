"""The test process does not use the AgentsServer state under the account's real home."""

import os
import pwd
import unittest
from pathlib import Path

import server_instances


class SuiteIsolationTests(unittest.TestCase):
    def test_the_default_instance_registry_is_empty_and_not_the_real_one(self):
        # The registry's history-import.lock is the one a local server takes during Import Chat.
        real_home = Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()  # not Path.home(): a test may change HOME
        registry = server_instances.Registry()
        self.assertNotEqual(registry.root, real_home / ".config/agents-server-manager")
        self.assertTrue(registry.is_empty())

    def test_home_provider_variables_and_path_lead_away_from_the_real_home(self):
        # The provider homes, their credentials and transcripts, and the CLIs installed there.
        real_home = Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()
        self.assertFalse(Path.home().resolve().is_relative_to(real_home))
        for name in ("CODEX_HOME", "CLAUDE_CONFIG_DIR", "CURSOR_CONFIG_DIR", "CURSOR_DATA_DIR",
                     "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"):
            self.assertNotIn(name, os.environ)
        for entry in os.environ["PATH"].split(os.pathsep):
            self.assertFalse(Path(entry).resolve().is_relative_to(real_home), entry)
