import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
from tempfile import TemporaryDirectory
from threading import Event, Thread
import unittest
from unittest.mock import patch

import gemini_gateway as gateway


MODEL = "gcp/google/gemini-fixture"
PATH = f"/v1beta/models/{MODEL}:streamGenerateContent?alt=sse"
VERTEX_MODELS = "/vertex_ai/v1/projects/-/locations/global/publishers/google/models"
VERTEX_PATH = f"{VERTEX_MODELS}/{MODEL}:streamGenerateContent?alt=sse"
PART = b'data: {"candidates":[{"content":{"parts":[{"text":"one"}]}}]}\n\n'


class Upstream(BaseHTTPRequestHandler):
    def do_POST(self):
        self.server.calls.append((self.path, self.headers, self.rfile.read(int(self.headers["Content-Length"]))))
        status_queue = getattr(self.server, "status_queue", None)
        status = status_queue.pop(0) if status_queue else self.server.status
        if status:
            self.send_response(status)
            self.send_header("Location", "/untrusted-redirect")
            self.end_headers()
            self.wfile.write(self.server.error)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        if self.server.truncate:
            self.send_header("Content-Length", str(len(PART) + 1))
        self.end_headers()
        self.wfile.write(PART)
        self.wfile.flush()
        if not self.server.truncate and self.server.finish.wait(2):
            self.wfile.write(b"data: {}\n\n")

    def do_GET(self):
        self.server.calls.append((self.path, self.headers, b""))
        get_queue = getattr(self.server, "get_status_queue", None)
        if get_queue:
            status = get_queue.pop(0)
            if status:
                self.send_response(status)
                self.end_headers()
                self.wfile.write(b'{"error":{"message":"transient"}}')
                return
        self.send_response(200)
        self.end_headers()
        rows = [MODEL, MODEL, "openai/gpt", "gcp/google/gemini-injected:op"]
        self.wfile.write(json.dumps({"data": [{"id": row} for row in rows]}).encode())

    def log_message(self, *args):
        pass


class GeminiGatewayTests(unittest.TestCase):
    def setUp(self):
        self.config = Path(self.enterContext(TemporaryDirectory()))
        self.key = self.config / "gemini-inference-key"
        self.key.write_text("fixture-key")
        self.key.chmod(0o600)
        self.upstream = self.enterContext(ThreadingHTTPServer(("127.0.0.1", 0), Upstream))
        self.upstream.status = 0
        self.upstream.finish = Event()
        self.upstream.truncate = False
        self.upstream.calls = []
        thread = Thread(target=self.upstream.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(self.upstream.shutdown)
        self.addCleanup(self.upstream.finish.set)
        self.enterContext(patch.dict(os.environ, {"NO_PROXY": "127.0.0.1"}))
        self.enterContext(patch.object(gateway, "HUB", f"http://127.0.0.1:{self.upstream.server_port}"))
        self.enterContext(patch.object(gateway, "hub_key", ""))
        self.access = self.enterContext(gateway.open_gateway(self.config))
        self.headers = {"Authorization": "Bearer " + self.access["accessToken"]}

    def request(self, method="POST", path=PATH, body=b"{}", headers=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.access["port"], timeout=4)
        self.addCleanup(conn.close)
        conn.request(method, path, body, self.headers if headers is None else headers)
        return conn.getresponse()

    def test_native_sse_arrives_before_upstream_finishes_and_only_hub_headers_are_sent(self):
        native = b'{"contents":[{"parts":[{"text":"hello"}]}]}'
        headers = {**self.headers, "x-goog-api-key": "local-only", "Cookie": "local-only", "X-Forwarded-Host": "bad"}
        with self.request(body=native, headers=headers) as response:
            self.assertEqual(response.status, 200)
            self.assertEqual(response.headers.get_content_type(), "text/event-stream")
            self.assertEqual(response.read(len(PART)), PART)
            self.upstream.finish.set()
            self.assertEqual(response.read(), b"data: {}\n\n")
        [(path, sent, body)] = self.upstream.calls
        self.assertEqual((path, body, sent["Authorization"]), (VERTEX_PATH, native, "Bearer fixture-key"))
        self.assertFalse({"x-goog-api-key", "cookie", "x-forwarded-host"} & {k.lower() for k in sent})

    def test_antigravity_api_key_and_model_name_reach_the_hub_under_its_model_id(self):
        self.upstream.finish.set()
        self.assertIs(self.access["supportsAntigravity"], True)
        key = {"X-Goog-Api-Key": self.access["accessToken"]}
        # The Hub publishes gemini-fixture; a helper model of the CLI is named with -preview.
        for requested, forwarded in (("gemini-fixture", MODEL), ("gemini-fixture-preview", MODEL),
                                     ("gemini-other", "gcp/google/gemini-other")):
            with self.request(path=f"/v1beta/models/{requested}:streamGenerateContent?alt=sse", headers=key) as response:
                self.assertEqual(response.status, 200)
                response.read()
            path, sent, _ = self.upstream.calls[-1]
            self.assertEqual((path, sent["Authorization"]),
                             (f"{VERTEX_MODELS}/{forwarded}:streamGenerateContent?alt=sse", "Bearer fixture-key"))
            self.assertNotIn("x-goog-api-key", {name.lower() for name in sent})
        self.assertEqual([path for path, _, _ in self.upstream.calls].count("/v1/models"), 1)
        with self.request(path="/v1beta/models/gemini-fixture:generateContent", headers={"X-Goog-Api-Key": "wrong"}) as response:
            self.assertEqual(response.status, 403)

    def test_argon_effort_changes_only_thinking_level_on_generation(self):
        self.upstream.finish.set()
        self.assertIs(self.access["supportsThinkingLevel"], True)
        generation = {"temperature": 0.2, "thinkingConfig": {"includeThoughts": True, "thinkingBudget": 512}}
        native = {"contents": [{"parts": [{"text": "hello"}]}], "generationConfig": generation}
        body = json.dumps(native, indent=2).encode()
        argon = "/v1beta/models/gcp/google/gemini-4-argon:"
        for level, method in (("low", "streamGenerateContent?alt=sse"), ("medium", "generateContent"),
                              ("high", "streamGenerateContent?alt=sse")):
            headers = {**self.headers, gateway.EFFORT_HEADER: level}
            with self.subTest(level=level), self.request(path=argon + method, body=body, headers=headers) as response:
                self.assertEqual(response.status, 200)
                response.read()
                path, forwarded_headers, forwarded_body = self.upstream.calls[-1]
                self.assertEqual(path, f"{VERTEX_MODELS}/gcp/google/gemini-4-argon:{method}")
                self.assertNotIn(gateway.EFFORT_HEADER, forwarded_headers)
                self.assertEqual(json.loads(forwarded_body), {**native, "generationConfig": {
                    **generation, "thinkingConfig": {"includeThoughts": True, "thinkingLevel": level.upper()},
                }})

        selected = {**self.headers, gateway.EFFORT_HEADER: "low"}
        for path, headers in ((argon + "generateContent", self.headers), (argon + "countTokens", selected), (PATH, selected)):
            with self.subTest(path=path), self.request(path=path, body=body, headers=headers) as response:
                self.assertEqual(response.status, 200)
                response.read()
                self.assertEqual(self.upstream.calls[-1][0], path.replace("/v1beta/models", VERTEX_MODELS))
                self.assertEqual(self.upstream.calls[-1][2], body)
                self.assertNotIn(gateway.EFFORT_HEADER, self.upstream.calls[-1][1])

    def test_invalid_explicit_effort_and_malformed_generation_are_rejected_locally(self):
        path = "/v1beta/models/gcp/google/gemini-4-argon:generateContent"
        for level, body in (("xhigh", b"{}"), ("low", b"{"), ("high", b'{"generationConfig":{"thinkingConfig":[]}}')):
            with self.subTest(level=level), self.request(
                path=path, body=body, headers={**self.headers, gateway.EFFORT_HEADER: level},
            ) as response:
                self.assertEqual(response.status, 400)
        self.assertFalse(self.upstream.calls)

    def test_authorization_and_full_request_target_checked_before_forwarding(self):
        for target, headers, status in [
            (PATH, {}, 403), (PATH, {**self.headers, "Origin": ""}, 403),
            ("x.example.org://host" + PATH, self.headers, 404),
            (PATH + "&key=other", self.headers, 404), (PATH + "#fragment", self.headers, 404),
            (PATH.replace("gemini-fixture", "../not-a-model"), self.headers, 404),
            (PATH, {**self.headers, "Content-Length": str(gateway.MAX_BODY + 1)}, 413),
        ]:
            with self.subTest(target=target, status=status), self.request(path=target, headers=headers) as response:
                self.assertEqual(response.status, status)
        self.assertFalse(self.upstream.calls)

    def test_large_multimodal_payload_above_16mib_is_forwarded(self):
        big_body = b'{"contents":[{"text":"' + (b"a" * (18 * 1024 * 1024)) + b'"}]}'
        with self.request(path=PATH, body=big_body, headers=self.headers) as response:
            self.assertEqual(response.status, 200)
            response.read()
        self.assertEqual(len(self.upstream.calls[-1][2]), len(big_body))

    def test_filtered_catalog_and_rotation_or_removal_on_existing_gateway(self):
        for key in ("fixture-key", "rotated-key"):
            self.key.write_text(key)
            with self.request("GET", "/v1/models", None) as response:
                self.assertEqual(json.load(response), {"data": [{"id": MODEL}]})
            self.assertEqual(self.upstream.calls[-1][1]["Authorization"], "Bearer " + key)
        self.key.unlink()
        with self.request("GET", "/v1/models", None) as response:
            self.assertEqual(response.status, 401)
        self.assertEqual(len(self.upstream.calls), 2)

    def test_error_categories_do_not_expose_upstream_detail_or_follow_redirects(self):
        for status, kind, expected in [(422, "budget_exceeded", 422), (422, "invalid_request", 422),
                                        (429, "limited", 429), (307, "", 502)]:
            self.upstream.status = status
            self.upstream.error = json.dumps({"error": {"type": kind, "message": "sensitive detail"}}).encode()
            with self.subTest(status=status, kind=kind), self.request() as response:
                self.assertEqual(response.status, expected)
                self.assertIsNone(response.headers.get("Location"))
                reply = json.load(response)["error"]
                self.assertEqual(reply["type"], "budget_exceeded" if kind == "budget_exceeded" else "gateway_error")
                self.assertNotIn("sensitive", str(reply))
        self.assertEqual(len(self.upstream.calls), 4)

    def test_network_failures_before_and_after_response_headers(self):
        self.upstream.truncate = True
        with self.request() as response:
            self.assertEqual(response.status, 200)
            with self.assertRaises(http.client.IncompleteRead):
                response.read()
        self.upstream.shutdown()
        self.upstream.server_close()
        with self.request() as response:
            self.assertEqual(response.status, 502)
            self.assertEqual(json.load(response)["error"]["type"], "gateway_error")

    def test_a_hub_without_an_answer_reaches_the_model_list_as_a_server_error_also_through_the_gateway(self):
        # The readiness check keeps a ready result on a 5xx (agent_server.probe_runtime); a refusal is a 4xx. A managed
        # server asks the hub's gateway, which relays what the Hub gave.
        through_gateway = f"http://127.0.0.1:{self.access['port']}"
        self.assertEqual(gateway.models(through_gateway, self.access["accessToken"]), [MODEL])
        with self.assertRaises(gateway.GatewayError) as refused:
            gateway.models(through_gateway, "not-the-token")
        self.assertEqual(refused.exception.status, 403)
        self.upstream.shutdown()
        self.upstream.server_close()
        for base, token in ((gateway.HUB, "fixture-key"), (through_gateway, self.access["accessToken"])):
            with self.subTest(base=base), self.assertRaises(gateway.GatewayError) as failed:
                gateway.models(base, token)
            self.assertGreaterEqual(failed.exception.status, 500)

    def test_an_open_connection_cannot_send_after_revocation(self):
        with gateway.open_gateway(self.config) as grant:
            conn = self.enterContext(socket.create_connection(("127.0.0.1", grant["port"]), timeout=3))
            # An authenticated partial body can outlive even closure of the listening socket.
            headers = (f"POST {PATH} HTTP/1.1\r\nAuthorization: Bearer {grant['accessToken']}\r\n"
                       "Expect: 100-continue\r\nContent-Length: 2\r\n\r\n")
            conn.sendall(headers.encode() + b"{")
            self.assertIn(b"100 Continue", conn.recv(1024))
        try:
            conn.sendall(b"}")
            self.assertNotIn(b"200 OK", conn.recv(1024))
        except (BrokenPipeError, ConnectionResetError):
            pass
        self.assertFalse(self.upstream.calls)

    def test_private_regular_key_file_required(self):
        self.key.chmod(0o644)
        with self.assertRaises(gateway.GatewayError):
            gateway.credential(self.config)
        self.key.rename(self.config / "target")
        self.key.symlink_to(self.config / "target")
        with self.assertRaises(gateway.GatewayError):
            gateway.credential(self.config)

    def test_transient_5xx_on_generation_and_models_retries_transparently(self):
        self.upstream.status_queue = [502, 503, 0]
        self.upstream.error = b'{"error":{"message":"transient upstream"}}'
        self.upstream.finish.set()
        with patch.object(gateway, "GATEWAY_RETRY_WAITS_SECONDS", (0.01, 0.01, 0.01)):
            with self.request() as response:
                self.assertEqual(response.status, 200)
                self.assertEqual(response.read(), PART + b"data: {}\n\n")
        self.assertEqual(len(self.upstream.calls), 3)

        self.upstream.calls.clear()
        self.upstream.get_status_queue = [503, 0]
        with patch.object(gateway, "MODELS_RETRY_WAITS_SECONDS", (0.01, 0.01)):
            self.assertEqual(gateway.models(gateway.HUB, "fixture-key"), [MODEL])
        self.assertEqual(len(self.upstream.calls), 2)


class DualTestUpstream(Upstream):
    def do_GET(self):
        if getattr(self.server, "get_status", 0):
            self.server.calls.append((self.path, self.headers, b""))
            self.send_response(self.server.get_status)
            self.end_headers()
            self.wfile.write(self.server.error)
            return
        super().do_GET()


class GeminiGatewayDirectFirstFallbackTests(unittest.TestCase):
    def setUp(self):
        self.addCleanup(gateway.mark_direct_reachable)
        gateway.mark_direct_reachable()
        self.direct_upstream = self._start_upstream()
        self.relay_upstream = self._start_upstream()
        self.relay_token = "hub-relay-secret-token"
        self.direct_key = "nvapi-direct-secret-key"

    def _start_upstream(self):
        server = self.enterContext(ThreadingHTTPServer(("127.0.0.1", 0), DualTestUpstream))
        server.status = 0
        server.get_status = 0
        server.finish = Event()
        server.finish.set()
        server.truncate = False
        server.calls = []
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        self.addCleanup(server.finish.set)
        return server

    def _closed_port(self):
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            return sock.getsockname()[1]

    def _request(self, port, token, method="POST", path="/v1beta/models/gemini-fixture:streamGenerateContent?alt=sse", body=b"{}"):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=4)
        self.addCleanup(conn.close)
        headers = {"X-Goog-Api-Key": token}
        if method == "POST":
            headers["Content-Length"] = str(len(body))
        conn.request(method, path, body if method == "POST" else None, headers)
        return conn.getresponse()

    def test_direct_first_uses_direct_without_touching_relay_and_hides_direct_key(self):
        with patch.dict(os.environ, {"NO_PROXY": "127.0.0.1"}), \
                patch.object(gateway, "HUB", f"http://127.0.0.1:{self.direct_upstream.server_port}"):
            relay = (f"http://127.0.0.1:{self.relay_upstream.server_port}", self.relay_token)
            with gateway.open_gateway(direct_key=self.direct_key, relay=relay) as access:
                self.assertNotEqual(access["accessToken"], self.direct_key)
                self.assertNotEqual(access["accessToken"], self.relay_token)
                with self._request(access["port"], access["accessToken"], "GET", "/v1/models") as resp:
                    self.assertEqual(resp.status, 200)
                    self.assertEqual(json.load(resp), {"data": [{"id": MODEL}]})
                with self._request(access["port"], access["accessToken"], "POST") as resp:
                    self.assertEqual(resp.status, 200)
                    self.assertEqual(resp.read(), PART + b"data: {}\n\n")
        self.assertEqual(len(self.relay_upstream.calls), 0)
        self.assertEqual(self.direct_upstream.calls[-1][0], VERTEX_PATH)
        self.assertEqual(self.direct_upstream.calls[-1][1]["Authorization"], "Bearer " + self.direct_key)
        self.assertFalse(gateway.direct_in_cooldown())

    def test_unreachable_direct_falls_back_to_relay_sets_cooldown_and_ignores_proxy_for_loopback_relay(self):
        closed_direct = self._closed_port()
        closed_proxy = self._closed_port()
        relay = (f"http://127.0.0.1:{self.relay_upstream.server_port}", self.relay_token)
        # Set HTTP_PROXY to a dead local proxy and clear NO_PROXY: direct fails, relay must still work (trust_env=False).
        with patch.dict(os.environ, {"HTTP_PROXY": f"http://127.0.0.1:{closed_proxy}", "NO_PROXY": ""}, clear=False), \
                patch.object(gateway, "HUB", f"http://127.0.0.1:{closed_direct}"):
            with gateway.open_gateway(direct_key=self.direct_key, relay=relay) as access:
                with self._request(access["port"], access["accessToken"], "POST") as resp:
                    self.assertEqual(resp.status, 200)
                    self.assertEqual(resp.read(), PART + b"data: {}\n\n")
                self.assertTrue(gateway.direct_in_cooldown())
                # Unprefixed CLI model path is forwarded as-is to Hub's gateway.
                self.assertEqual(self.relay_upstream.calls[-1][0], "/v1beta/models/gemini-fixture:streamGenerateContent?alt=sse")
                self.assertEqual(self.relay_upstream.calls[-1][1]["Authorization"], "Bearer " + self.relay_token)

                # During cooldown, requests go straight to relay without re-probing direct.
                with patch.object(gateway, "HUB", f"http://127.0.0.1:{self.direct_upstream.server_port}"):
                    with self._request(access["port"], access["accessToken"], "GET", "/v1/models") as resp:
                        self.assertEqual(resp.status, 200)
                        self.assertEqual(json.load(resp), {"data": [{"id": MODEL}]})
                    with self._request(access["port"], access["accessToken"], "POST") as resp:
                        self.assertEqual(resp.status, 200)
                        resp.read()
                self.assertEqual(len(self.direct_upstream.calls), 0)
                self.assertEqual(len(self.relay_upstream.calls), 3)

                # If Hub relay subsequently drops while direct is now reachable, fall back to direct and clear cooldown.
                self.relay_upstream.shutdown()
                self.relay_upstream.server_close()
                with patch.dict(os.environ, {"HTTP_PROXY": "", "NO_PROXY": "127.0.0.1"}), \
                        patch.object(gateway, "HUB", f"http://127.0.0.1:{self.direct_upstream.server_port}"):
                    with self._request(access["port"], access["accessToken"], "POST") as resp:
                        self.assertEqual(resp.status, 200)
                        self.assertEqual(resp.read(), PART + b"data: {}\n\n")
                self.assertFalse(gateway.direct_in_cooldown())
                self.assertEqual(self.direct_upstream.calls[-1][1]["Authorization"], "Bearer " + self.direct_key)

    def test_direct_http_business_errors_do_not_fall_back_or_enter_cooldown(self):
        relay = (f"http://127.0.0.1:{self.relay_upstream.server_port}", self.relay_token)
        with patch.dict(os.environ, {"NO_PROXY": "127.0.0.1"}), \
                patch.object(gateway, "HUB", f"http://127.0.0.1:{self.direct_upstream.server_port}"):
            with gateway.open_gateway(direct_key=self.direct_key, relay=relay) as access:
                for status, kind in ((401, "gateway_error"), (403, "gateway_error"), (422, "budget_exceeded"), (429, "gateway_error")):
                    self.direct_upstream.status = status
                    self.direct_upstream.get_status = 0
                    self.direct_upstream.error = json.dumps({"error": {"type": kind, "message": "upstream"}}).encode()
                    with self.subTest(status=status, kind=kind):
                        with self._request(access["port"], access["accessToken"], "POST") as resp:
                            self.assertEqual(resp.status, status)
                            self.assertEqual(json.load(resp)["error"]["type"], kind)
                        self.direct_upstream.get_status = status
                        with self.assertRaises(gateway.GatewayError) as exc:
                            gateway.models_with_fallback(direct_key=self.direct_key, relay=relay)
                        self.assertEqual(exc.exception.status, status)
                        self.assertEqual(exc.exception.kind, kind)
                        self.assertFalse(gateway.direct_in_cooldown())
        self.assertEqual(len(self.relay_upstream.calls), 0)

    def test_models_with_fallback_recovers_from_unreachable_direct_and_caches_cooldown(self):
        closed_direct = self._closed_port()
        relay = (f"http://127.0.0.1:{self.relay_upstream.server_port}", self.relay_token)
        with patch.dict(os.environ, {"NO_PROXY": "127.0.0.1"}), \
                patch.object(gateway, "HUB", f"http://127.0.0.1:{closed_direct}"):
            self.assertEqual(gateway.models_with_fallback(direct_key=self.direct_key, relay=relay), [MODEL])
            self.assertTrue(gateway.direct_in_cooldown())
            self.assertEqual(len(self.relay_upstream.calls), 1)
        # During cooldown, even when direct is patched to a live upstream, relay is used directly.
        with patch.dict(os.environ, {"NO_PROXY": "127.0.0.1"}), \
                patch.object(gateway, "HUB", f"http://127.0.0.1:{self.direct_upstream.server_port}"):
            self.assertEqual(gateway.models_with_fallback(direct_key=self.direct_key, relay=relay), [MODEL])
            self.assertEqual(len(self.direct_upstream.calls), 0)
            self.assertEqual(len(self.relay_upstream.calls), 2)

    def test_transient_5xx_retries_transparently_and_falls_back_to_relay(self):
        relay = (f"http://127.0.0.1:{self.relay_upstream.server_port}", self.relay_token)
        self.direct_upstream.status = 502
        self.direct_upstream.error = b'{"error":{"message":"bad gateway"}}'
        with patch.dict(os.environ, {"NO_PROXY": "127.0.0.1"}), \
                patch.object(gateway, "HUB", f"http://127.0.0.1:{self.direct_upstream.server_port}"), \
                patch.object(gateway, "GATEWAY_RETRY_WAITS_SECONDS", (0.01, 0.01)):
            with gateway.open_gateway(direct_key=self.direct_key, relay=relay) as access:
                with self._request(access["port"], access["accessToken"], "POST") as resp:
                    self.assertEqual(resp.status, 200)
                    self.assertEqual(resp.read(), PART + b"data: {}\n\n")
        direct_posts = [call for call in self.direct_upstream.calls if call[0] != "/v1/models"]
        self.assertEqual(len(direct_posts), 1)
        self.assertEqual(len(self.relay_upstream.calls), 1)

    def test_live_relay_refresh_recovers_after_hub_restart_port_and_token_rotation(self):
        # Case 1: old relay port dies mid-turn -> refresh_route supplies the new live relay port/token.
        dead_relay_port = self._closed_port()
        relay2 = self._start_upstream()
        relay2_token = "hub-relay-token-2"
        relay3 = self._start_upstream()
        relay3_token = "hub-relay-token-3"
        refreshed = [
            {"direct_key": "", "relay": (f"http://127.0.0.1:{relay2.server_port}", relay2_token)},
            {"direct_key": "", "relay": (f"http://127.0.0.1:{relay3.server_port}", relay3_token)},
        ]
        refresh_calls = 0

        def next_route():
            nonlocal refresh_calls
            refresh_calls += 1
            return refreshed.pop(0)

        with gateway.open_gateway(
            direct_key="",
            relay=(f"http://127.0.0.1:{dead_relay_port}", "stale-token-1"),
            refresh_route=next_route,
        ) as access:
            with self._request(access["port"], access["accessToken"], "POST") as resp:
                self.assertEqual(resp.status, 200)
                self.assertEqual(resp.read(), PART + b"data: {}\n\n")
            self.assertEqual(refresh_calls, 1)
            self.assertEqual(len(relay2.calls), 1)
            self.assertEqual(relay2.calls[-1][1]["Authorization"], "Bearer " + relay2_token)

            # Case 2: Hub restarts and revokes relay2's token (403) -> refresh_route rotates to relay3 transparently.
            relay2.status = 403
            relay2.get_status = 403
            relay2.error = b'{"error":{"code":403,"message":"Invalid Gemini gateway session."}}'
            with self._request(access["port"], access["accessToken"], "POST") as resp:
                self.assertEqual(resp.status, 200)
                self.assertEqual(resp.read(), PART + b"data: {}\n\n")
            with self._request(access["port"], access["accessToken"], "GET", "/v1/models") as resp:
                self.assertEqual(resp.status, 200)
                self.assertEqual(json.load(resp), {"data": [{"id": MODEL}]})
            self.assertEqual(refresh_calls, 2)
            self.assertEqual(len(relay3.calls), 2)
            self.assertEqual(relay3.calls[-1][1]["Authorization"], "Bearer " + relay3_token)

    def test_models_with_fallback_recovers_from_direct_5xx_and_stale_relay_403(self):
        relay = (f"http://127.0.0.1:{self.relay_upstream.server_port}", self.relay_token)
        self.direct_upstream.get_status = 502
        self.direct_upstream.error = b'{"error":{"message":"bad gateway"}}'
        with patch.dict(os.environ, {"NO_PROXY": "127.0.0.1"}), \
                patch.object(gateway, "HUB", f"http://127.0.0.1:{self.direct_upstream.server_port}"), \
                patch.object(gateway, "MODELS_RETRY_WAITS_SECONDS", (0.01,)):
            self.assertEqual(gateway.models_with_fallback(direct_key=self.direct_key, relay=relay), [MODEL])
            self.assertFalse(gateway.direct_in_cooldown())
            self.assertEqual(len(self.relay_upstream.calls), 1)

        # During direct cooldown, a stale relay 403 falls back to direct and clears cooldown.
        gateway.mark_direct_unreachable()
        self.direct_upstream.get_status = 0
        self.relay_upstream.get_status = 403
        self.relay_upstream.error = b'{"error":{"code":403,"message":"Invalid Gemini gateway session."}}'
        with patch.dict(os.environ, {"NO_PROXY": "127.0.0.1"}), \
                patch.object(gateway, "HUB", f"http://127.0.0.1:{self.direct_upstream.server_port}"):
            self.assertEqual(gateway.models_with_fallback(direct_key=self.direct_key, relay=relay), [MODEL])
            self.assertFalse(gateway.direct_in_cooldown())
