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
