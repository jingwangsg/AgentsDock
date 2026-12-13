"""Exercise the Rust hub's native CLI update endpoint with disposable provider installations."""
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import re
import subprocess
import tempfile
import time
import unittest
import urllib.error
import urllib.request


class RuntimeUpdateTest(unittest.TestCase):
    def test_native_update_and_install(self):
        binary = Path(__file__).resolve().parents[1] / "target/release/agentsdock-server-rs"
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            tools = home / ".local/bin"
            tools.mkdir(parents=True)
            provider = """#!/bin/sh
case "$1" in
--version) cat "$0.version" ;;
update) echo 2.0 > "$0.version"; echo Updated ;;
*) exit 1 ;;
esac
"""
            for name in ("claude", "codex"):
                path = tools / name
                path.write_text(provider)
                path.chmod(0o755)
                path.with_suffix(".version").write_text("1.0")
            # Exercise the same installer pipeline with a local download fixture.
            curl = tools / "curl"
            curl.write_text("""#!/bin/sh
case "$*" in
*https://cursor.com/install) name=cursor-agent ;;
*https://antigravity.google/cli/install.sh) name=agy ;;
*) exit 22 ;;
esac
if [ "$name" = cursor-agent ]; then
  dir="$HOME/.local/share/cursor-agent/versions/test"
  echo "mkdir -p '$dir'; cp '$HOME/.local/bin/claude' '$dir/$name'; ln -s '$dir/$name' '$HOME/.local/bin/$name'"
else
  echo "cp '$HOME/.local/bin/claude' '$HOME/.local/bin/$name'"
fi
echo "echo installed > '$HOME/.local/bin/$name.version'"
""")
            curl.chmod(0o755)
            proc = subprocess.Popen(
                [binary, "--http", "127.0.0.1:0", "--quic", "127.0.0.1:0", "--state-dir", home / "state"],
                env={"HOME": directory, "PATH": f"{tools}:/usr/bin:/bin", "AGENTSDOCK_TOKEN": "test-only"},
                stdout=subprocess.PIPE, text=True,
            )
            try:
                for line in proc.stdout:
                    match = re.search(r"http=(127\.0\.0\.1:\d+)", line)
                    if match:
                        break
                else:
                    self.fail("Rust hub exited before reporting its listener")
                url = "http://" + match[1] + "/api/"
                auth = {"X-AgentsDock-Token": "test-only"}
                def request(path, method="GET", headers=auth):
                    req = urllib.request.Request(url + path, method=method, headers=headers)
                    try:
                        response = urllib.request.urlopen(req, timeout=10)
                    except urllib.error.HTTPError as error:
                        response = error
                    with response:
                        return response.status, json.loads(response.read() or b"null")
                route = "admin/runtimes/claude/update"
                def assert_health_version(backend, expected):
                    # Provider discovery starts asynchronously and health snapshots are cached for 250 ms.
                    deadline = time.monotonic() + 5
                    while True:
                        actual = request("health")[1]["runtimes"][backend]["version"]
                        if actual == expected or time.monotonic() >= deadline:
                            self.assertEqual(actual, expected)
                            return
                        time.sleep(.05)

                assert_health_version("claude", "1.0")
                for headers, status in (({}, 401), (auth | {"Origin": "http://localhost"}, 403),
                                        ({"Authorization": "Bearer test-only"}, 401),
                                        (auth | {"X-ZenithDock-Token": "test-only"}, 401)):
                    self.assertEqual(request(route, "POST", headers)[0], status)
                self.assertEqual(request(route + "?token=test-only", "POST")[0], 401)
                for backend, expected, version in (("claude", "update", "2.0"), ("codex", "update", "2.0"),
                                                    ("cursor", "install", "installed"), ("gemini", "install", "installed")):
                    status, result = request(f"admin/runtimes/{backend}/update", "POST")
                    self.assertEqual(status, 200, result)
                    self.assertEqual(result["action"], expected)
                    self.assertEqual(result["diagnostic"]["version"], version)
                    assert_health_version(backend, version)
                for backend in ("cursor", "gemini"):
                    status, result = request(f"admin/runtimes/{backend}/update", "POST")
                    self.assertEqual((status, result.get("action")), (200, "update"), result)
                self.assertEqual(request("admin/runtimes/unknown/update", "POST")[0], 422)
                cli = tools / "claude"
                cli.write_text(provider.replace("echo 2.0", 'touch "$HOME/started"; while [ ! -f "$HOME/finish" ]; do sleep .05; done; echo 2.0'))
                with ThreadPoolExecutor(max_workers=1) as pool:
                    updating = pool.submit(request, route, "POST")
                    try:
                        deadline = time.monotonic() + 5
                        while not (home / "started").exists() and time.monotonic() < deadline:
                            time.sleep(.02)
                        self.assertTrue((home / "started").exists())
                        status, busy = request("admin/runtimes/codex/update", "POST")
                        self.assertEqual((status, busy["detail"]), (409, "A CLI update is already running on this server."))
                    finally:
                        (home / "finish").touch()
                    self.assertEqual(updating.result()[0], 200)
                cli.write_text("#!/bin/sh\necho 'update refused by fixture' >&2\nexit 7\n")
                status, error = request(route, "POST")
                self.assertEqual(status, 500)
                self.assertIn("update refused by fixture", error["detail"])
            finally:
                proc.terminate()
                proc.wait(timeout=5)
                proc.stdout.close()


if __name__ == "__main__":
    unittest.main()
