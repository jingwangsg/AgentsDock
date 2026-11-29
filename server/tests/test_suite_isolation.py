"""The test process does not use the account's real home: its AgentsServer state, provider homes and CLIs."""

import os
import pwd
import sys
import unittest
from pathlib import Path

import server_instances
from tests import HOME_VARIABLES


class SuiteIsolationTests(unittest.TestCase):
    def test_the_default_instance_registry_is_empty_and_not_the_real_one(self):
        # The registry's history-import.lock is the one a local server takes during Import Chat.
        real_home = Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()  # not Path.home(): a test may change HOME
        registry = server_instances.Registry()
        self.assertNotEqual(registry.root, real_home / ".config/agents-server-manager")
        self.assertTrue(registry.is_empty())

    def test_home_variables_and_path_do_not_point_into_the_real_home(self):
        real_home = Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()  # not Path.home(): a test may change HOME
        self.assertFalse(Path.home().resolve().is_relative_to(real_home))
        for name in HOME_VARIABLES:
            self.assertNotIn(name, os.environ)
        for entry in os.environ["PATH"].split(os.pathsep):
            if entry != os.path.dirname(sys.executable):
                self.assertFalse(Path(entry).resolve().is_relative_to(real_home), entry)
