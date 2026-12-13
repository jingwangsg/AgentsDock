import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import shutil
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch

import runtime_cli_cache as cache


class RuntimeCliCacheTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.cli = self.root / "curl"
        self.cli.write_text(
            "#!/bin/sh\n"
            "resume=no\n"
            "while [ $# -gt 0 ]; do case \"$1\" in\n"
            '  -C) resume=yes; shift 2 ;; -o) out=$2; shift 2 ;; *) shift ;; esac; done\n'
            'if [ "$resume" = no ]; then printf abc > "$out"; exit 28; fi\n'
            '[ "$(cat "$out")" = abc ] || exit 44\n'
            'printf def >> "$out"\n'
        )
        self.cli.chmod(0o755)

    def test_codex_fallback_resumes_original_archive_and_returns_it_to_the_installer(self):
        requests = []

        class Mirror(BaseHTTPRequestHandler):
            def do_GET(self):
                requests.append(self.headers.get("Range"))
                if self.path == "/primary":
                    self.send_response(200)
                    self.send_header("Content-Length", "6")
                else:
                    self.send_response(206)
                    self.send_header("Content-Range", "bytes 3-5/6")
                    self.send_header("Content-Length", "3")
                self.end_headers()
                self.wfile.write(b"abc" if self.path == "/primary" else b"def")

            def log_message(self, *args):
                pass

        with ThreadingHTTPServer(("127.0.0.1", 0), Mirror) as server:
            worker = threading.Thread(target=server.serve_forever, daemon=True)
            worker.start()
            try:
                self.cli.write_text(
                    f"#!{sys.executable}\nimport os, sys\n"
                    f"base = 'http://127.0.0.1:{server.server_port}/'\n"
                    "args = [base + ('primary' if 'releases.openai.com' in a else 'mirror') "
                    "if a.startswith('https://') else a for a in sys.argv[1:]]\n"
                    f"os.execv({shutil.which('curl')!r}, ['curl', *args])\n"
                )
                name = "codex-package-aarch64-apple-darwin.tar.gz"
                urls = ["https://releases.openai.com/codex/releases/1.2.3/" + name,
                        "https://github.com/openai/codex/releases/download/rust-v1.2.3/" + name]
                for url, status in zip(urls, [18, 0]):
                    output = self.root / ("primary" if status else "mirror")
                    result = subprocess.run([sys.executable, cache.__file__, "--curl", self.cli, self.root / "cache",
                                             "-fsSL", url, "-o", output])
                    self.assertEqual(result.returncode, status)
            finally:
                server.shutdown()
                worker.join()
        self.assertEqual(requests, [None, "bytes=3-"])
        self.assertEqual(output.read_bytes(), b"abcdef")
        self.assertEqual(list((self.root / "cache").iterdir()), [])

    def test_claude_only_publishes_a_verified_completed_download(self):
        versions = self.root / "versions"
        versions.mkdir()
        old = versions / "1.0.0"
        old.write_bytes(b"old")
        target = versions / "1.0.1"
        target.touch()
        stage = self.root / "claude/staging/1.0.1.12345.123.random/claude"
        stage.parent.mkdir(parents=True)
        stage.write_bytes(b"abc")
        manifest = {"version": target.name, "platforms": {"darwin-arm64": {
            "size": 6, "checksum": hashlib.sha256(b"abcdef").hexdigest(),
        }}}
        self.enterContext(patch.dict(os.environ, {"XDG_CACHE_HOME": str(self.root)}))
        self.enterContext(patch.object(cache.platform, "machine", return_value="arm64"))
        self.enterContext(patch.object(cache.os, "kill", side_effect=ProcessLookupError))
        self.enterContext(patch.object(cache.subprocess, "check_output", return_value=json.dumps(manifest)))
        with patch.object(cache.shutil, "which", return_value=str(self.cli)), patch.dict(os.environ, {"PATH": str(self.root) + os.pathsep + os.environ["PATH"]}):
            with patch.object(cache, "signed_by", side_effect=ValueError("signature refused")):
                with self.assertRaisesRegex(ValueError, "signature refused"):
                    cache.resume_claude_release(old)
            self.assertEqual(target.stat().st_size, 0)
            with patch.object(cache, "signed_by") as verified:
                cache.resume_claude_release(old)
                verified.assert_called_once()
        self.assertEqual(target.read_bytes(), b"abcdef")
        self.assertEqual(old.read_bytes(), b"old")
        self.assertEqual(stage.read_bytes(), b"abc")

    @unittest.skipUnless(shutil.which("zstd"), "zstd is optional in the vendor's installer")
    def test_claude_prefers_a_smaller_compressed_download(self):
        raw = b"Claude release" * 2048
        compressed = subprocess.check_output(["zstd", "-qc"], input=raw)
        partial = self.root / "release.part"
        partial.write_bytes(raw[:3])
        version = "1.2.3"
        manifest = {"version": version, "platforms": {"darwin-arm64": {
            "size": len(compressed), "checksum": hashlib.sha256(compressed).hexdigest(),
        }}}

        def download(curl, url, dest, size):
            self.assertEqual((url, size), ("https://vendor/claude.zst", len(compressed)))
            dest.write_bytes(compressed)

        with patch.object(cache.subprocess, "check_output", return_value=json.dumps(manifest)), \
                patch.object(cache, "resume_file", side_effect=download):
            cache.use_smaller_claude_download(["curl"], "https://vendor/claude", "https://vendor", version,
                                             "arm64", partial, len(raw), hashlib.sha256(raw).hexdigest())
        self.assertEqual(partial.read_bytes(), raw)

    def test_codex_keeps_stores_independent_and_rejects_unverified_helpers(self):
        packages = self.root / "packages"
        standalone = packages / "standalone"
        old = standalone / "releases/1.0.0-aarch64-apple-darwin/bin/codex"
        old.parent.mkdir(parents=True)
        old.touch()
        source = packages / "app-server-daemon/releases/1.0.1-aarch64-apple-darwin"
        for name in ["bin/codex", "bin/codex-code-mode-host", "bin/codex-exec-server", "codex-path/rg"]:
            f = source / name
            f.parent.mkdir(parents=True, exist_ok=True)
            f.write_bytes(b"test-package")
        (source / "codex-package.json").write_text(json.dumps({"version": "1.0.1", "layoutVersion": 1, "target": "aarch64-apple-darwin"}))
        (source.parent.parent / "current").symlink_to(source)
        dest = standalone / "releases" / source.name
        self.enterContext(patch.object(cache.platform, "machine", return_value="arm64"))
        with patch.object(cache, "signed_by", side_effect=ValueError):
            with self.assertRaises(ValueError):
                cache.reuse_codex_release(standalone, old)
        self.assertFalse(dest.exists())
        with patch.object(cache, "signed_by") as verified:
            cache.reuse_codex_release(standalone, old)
            self.assertEqual(verified.call_count, 4)
        (source / "bin/codex").unlink()
        self.assertEqual((dest / "bin/codex").read_bytes(), b"test-package")

    def test_vendor_curl_serializes_concurrent_writers_sharing_part_file(self):
        import concurrent.futures
        import time

        download_cache = self.root / "download-cache"
        url = "https://releases.openai.com/codex/releases/2.0.0/codex-package-aarch64-apple-darwin.tar.gz"
        fake_curl = self.root / "slow-curl"
        payload = b"COMPLETE-ARCHIVE-BYTES"
        # Fake curl writes its payload gradually and verifies no concurrent writer truncates/removes the .part file.
        fake_curl.write_text(
            "#!/bin/sh\n"
            "out=''\n"
            "while [ $# -gt 0 ]; do\n"
            "  if [ \"$1\" = '-o' ]; then out=\"$2\"; shift 2; continue; fi\n"
            "  shift\n"
            "done\n"
            "printf 'COMPLETE-' > \"$out\"\n"
            "sleep 0.15\n"
            "printf 'ARCHIVE-BYTES' >> \"$out\"\n"
            "exit 0\n"
        )
        fake_curl.chmod(0o755)
        dest_a = self.root / "out-a.tar.gz"
        dest_b = self.root / "out-b.tar.gz"

        def run_one(dest: Path) -> int:
            return cache.vendor_curl(str(fake_curl), download_cache, ["-fsSL", "-o", str(dest), url])

        t0 = time.monotonic()
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            f1 = pool.submit(run_one, dest_a)
            f2 = pool.submit(run_one, dest_b)
            self.assertEqual(f1.result(), 0)
            self.assertEqual(f2.result(), 0)
        elapsed = time.monotonic() - t0
        self.assertGreaterEqual(elapsed, 0.25, "flock must serialize concurrent vendor_curl writers on shared .part")
        self.assertEqual(dest_a.read_bytes(), payload)
        self.assertEqual(dest_b.read_bytes(), payload)
