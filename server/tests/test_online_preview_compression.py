"""Online-viewed files, workspace reads, and Canvas assets gzip cleanly with X-Uncompressed-Length."""

import gzip
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from fastapi.testclient import TestClient

import agent_server as server

SESSION = "sess_preview_gzip_test"


class OnlinePreviewCompressionTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.work = self.root / "work"
        self.work.mkdir()
        self.files_root = self.root / "files"
        self.files_root.mkdir()

        self.html_text = "<!doctype html><html><body>" + ("<div class='row'>trajectory frame 0.123456</div>\n" * 1500) + "</body></html>"
        self.html_bytes = self.html_text.encode("utf-8")
        (self.work / "report.html").write_bytes(self.html_bytes)

        self.png_bytes = b"\x89PNG\r\n\x1a\n" + bytes(i % 251 for i in range(4096))

        self._write_file_record("file_html", "trajectory.html", "text/html", self.html_bytes)
        self._write_file_record("file_png", "frame.png", "image/png", self.png_bytes)

        self.enterContext(patch.object(server, "AGENT_TOKEN", "test-secret"))
        self.enterContext(patch.object(server, "FILES_ROOT", self.files_root))
        self.enterContext(patch.dict(server.STORE.sessions, {SESSION: {
            "id": SESSION,
            "title": "preview-gzip",
            "backend": "codex",
            "cwd": str(self.work),
            "created_at": "2026-10-23T01:00:00Z",
        }}))
        self.client = TestClient(server.app)

    def _write_file_record(self, file_id: str, filename: str, content_type: str, content: bytes) -> None:
        folder = self.files_root / file_id
        folder.mkdir(parents=True, exist_ok=True)
        blob = folder / filename
        blob.write_bytes(content)
        meta = {
            "id": file_id,
            "session_id": SESSION,
            "filename": filename,
            "path": str(blob),
            "content_type": content_type,
            "size": len(content),
        }
        (folder / "meta.json").write_text(json.dumps(meta))

    def raw(self, method: str, url: str, extra_headers: dict[str, str] | None = None):
        headers = {"Authorization": "Bearer test-secret"}
        if extra_headers:
            headers.update(extra_headers)
        with self.client.stream(method, url, headers=headers) as response:
            return response.status_code, response.headers, b"".join(response.iter_raw())

    def test_html_file_is_gzipped_while_range_head_and_png_stay_uncompressed(self):
        url = f"/api/sessions/{SESSION}/files/file_html"

        status, headers, packed = self.raw("GET", url, {"Accept-Encoding": "gzip, deflate"})
        self.assertEqual(status, 200)
        self.assertEqual(headers.get("content-encoding"), "gzip")
        self.assertEqual(headers.get("vary"), "Accept-Encoding")
        self.assertEqual(int(headers["content-length"]), len(packed))
        self.assertEqual(int(headers["x-uncompressed-length"]), len(self.html_bytes))
        self.assertLess(len(packed), len(self.html_bytes) / 5)
        self.assertEqual(gzip.decompress(packed), self.html_bytes)

        # Range requests must remain 206 Partial Content without gzip.
        status, headers, partial = self.raw("GET", url, {"Accept-Encoding": "gzip", "Range": "bytes=0-99"})
        self.assertEqual(status, 206)
        self.assertNotIn("content-encoding", headers)
        self.assertEqual(partial, self.html_bytes[:100])

        # HEAD must return exact uncompressed Content-Length with no Content-Encoding.
        status, headers, head_body = self.raw("HEAD", url, {"Accept-Encoding": "gzip"})
        self.assertEqual(status, 200)
        self.assertNotIn("content-encoding", headers)
        self.assertEqual(int(headers["content-length"]), len(self.html_bytes))
        self.assertEqual(head_body, b"")

        # Binary PNG must never be gzipped.
        status, headers, png_raw = self.raw("GET", f"/api/sessions/{SESSION}/files/file_png", {"Accept-Encoding": "gzip"})
        self.assertEqual(status, 200)
        self.assertNotIn("content-encoding", headers)
        self.assertEqual(png_raw, self.png_bytes)

    def test_workspace_file_is_gzipped_with_uncompressed_length(self):
        url = f"/api/sessions/{SESSION}/workspace/file?path=report.html"
        status, headers, plain = self.raw("GET", url, {"Accept-Encoding": "identity"})
        self.assertEqual(status, 200)
        self.assertNotIn("content-encoding", headers)

        status, headers, packed = self.raw("GET", url, {"Accept-Encoding": "gzip"})
        self.assertEqual(status, 200)
        self.assertEqual(headers.get("content-encoding"), "gzip")
        self.assertEqual(int(headers["content-length"]), len(packed))
        self.assertEqual(int(headers["x-uncompressed-length"]), len(plain))
        self.assertLess(len(packed), len(plain) / 5)
        self.assertEqual(gzip.decompress(packed), plain)

    def test_canvas_runtime_asset_includes_uncompressed_length(self):
        status, headers, packed = self.raw("GET", "/api/canvas-runtime/shell.html", {"Accept-Encoding": "gzip"})
        self.assertEqual(status, 200)
        if headers.get("content-encoding") == "gzip":
            plain = gzip.decompress(packed)
            self.assertEqual(int(headers["content-length"]), len(packed))
            self.assertEqual(int(headers["x-uncompressed-length"]), len(plain))


if __name__ == "__main__":
    unittest.main()
