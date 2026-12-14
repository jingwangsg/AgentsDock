"""NVIDIA Inference Hub's native Gemini protocol, scoped to a single CLI or SSH channel."""
from contextlib import contextmanager, suppress
import hmac
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import stat
from threading import Event, Lock, Thread
import time

import httpx

HUB = "https://inference-api.nvidia.com"
# The Hub supplies the Vertex project. Only the CLI and peer gateways speak /v1beta.
VERTEX_MODELS = "/vertex_ai/v1/projects/-/locations/global/publishers/google/models"
# Captured from the server configuration before spawning any provider.
hub_key = ""
HUB_MODEL_PREFIX = "gcp/google/"
MODEL = re.compile(r"gcp/google/(?:eccn-)?gemini-[A-Za-z0-9._-]{1,100}")
# load-bearing: a remote that has not been redeployed still runs the Gemini CLI. It sends the Hub's model ids, the
# token as a bearer and the chat's reasoning level in this header, which the Antigravity CLI does not; the gateway
# accepts both until every remote requires supportsAntigravity.
ARGON_MODEL = "gcp/google/gemini-4-argon"
ARGON_EFFORTS = ("low", "medium", "high")
EFFORT_HEADER = "X-AgentsDock-Gemini-Effort"
# The Antigravity CLI names a model as the Gemini API does ("gemini-4-argon"); the Gemini CLI sent the Hub's id.
GENERATE = re.compile(r"/v1beta/models/(?P<model>(?:gcp/google/)?(?:eccn-)?gemini-[A-Za-z0-9._-]{1,100})"
                      r":(?P<method>streamGenerateContent|generateContent|countTokens)(?:\?alt=sse)?")
# Multimodal + 1M–2M token Gemini turns and context-summarization payloads routinely exceed
# 16 MiB once inline images are base64-encoded; keep a bounded 128 MiB (9-digit) cap.
MAX_BODY = 128 * 1024 * 1024
CREDENTIAL_RE = re.compile(r"[!-~]{1,16384}")
DIRECT_CONNECT_TIMEOUT = 4.0
DIRECT_UNREACHABLE_COOLDOWN_SECONDS = 300.0
DIRECT_NETWORK_ERRORS = (httpx.ConnectError, httpx.ConnectTimeout, httpx.ProxyError)
TRANSIENT_HTTP_STATUSES = frozenset({500, 502, 503, 504})
TRANSIENT_PRE_RESPONSE_ERRORS = (
    httpx.ReadTimeout,
    httpx.RemoteProtocolError,
    httpx.ReadError,
    httpx.WriteError,
)
GATEWAY_RETRY_WAITS_SECONDS = (0.5, 1.5, 3.0)
NETWORK_RETRY_WAITS_SECONDS = (0.25, 0.75)
MODELS_RETRY_WAITS_SECONDS = (0.5, 1.5)
RELAY_PRE_RESPONSE_ERRORS = (
    httpx.ConnectError,
    httpx.ConnectTimeout,
    httpx.ProxyError,
    httpx.RemoteProtocolError,
    httpx.ReadError,
    httpx.WriteError,
)
_direct_state_lock = Lock()
_direct_unreachable_until = 0.0
_direct_last_unreachable = False


def direct_in_cooldown() -> bool:
    with _direct_state_lock:
        return time.monotonic() < _direct_unreachable_until


def direct_last_unreachable() -> bool:
    with _direct_state_lock:
        return _direct_last_unreachable


def mark_direct_unreachable(cooldown: float = DIRECT_UNREACHABLE_COOLDOWN_SECONDS) -> None:
    deadline = time.monotonic() + max(0.0, float(cooldown))
    with _direct_state_lock:
        global _direct_unreachable_until, _direct_last_unreachable
        _direct_last_unreachable = True
        if deadline > _direct_unreachable_until:
            _direct_unreachable_until = deadline


def mark_direct_reachable() -> None:
    with _direct_state_lock:
        global _direct_unreachable_until, _direct_last_unreachable
        _direct_unreachable_until = 0.0
        _direct_last_unreachable = False


def _upstream_routes(*, direct_key: str = "", relay: tuple[str, str] | None = None) -> list[tuple[str, str, str]]:
    clean_direct = direct_key if isinstance(direct_key, str) and CREDENTIAL_RE.fullmatch(direct_key) else ""
    clean_relay = (
        (relay[0], relay[1])
        if relay is not None and isinstance(relay[0], str) and relay[0] and isinstance(relay[1], str) and relay[1]
        else None
    )
    if clean_direct and clean_relay is not None:
        if direct_in_cooldown():
            return [("relay", clean_relay[0], clean_relay[1]), ("direct", HUB, clean_direct)]
        return [("direct", HUB, clean_direct), ("relay", clean_relay[0], clean_relay[1])]
    if clean_direct:
        return [("direct", HUB, clean_direct)]
    if clean_relay is not None:
        return [("relay", clean_relay[0], clean_relay[1])]
    return []


class GatewayError(RuntimeError):
    def __init__(self, status, *, budget=False, unreachable=False, retryable=False):
        self.status = status if 400 <= status <= 599 else 502
        self.kind = "budget_exceeded" if budget else "gateway_error"
        self.unreachable = bool(unreachable)
        self.retryable = bool(retryable)
        super().__init__("The NVIDIA Inference Hub budget for this credential is exhausted." if budget else {
            400: "NVIDIA Inference Hub rejected the Gemini request.",
            401: "NVIDIA Inference Hub requires a valid Hub credential.",
            403: "This credential cannot access the requested Inference Hub model.",
            413: "NVIDIA Inference Hub rejected the Gemini request because it exceeded the upstream size limit.",
            422: "NVIDIA Inference Hub rejected the Gemini request.",
            429: "NVIDIA Inference Hub is rate limited. Try again later.",
        }.get(self.status, "NVIDIA Inference Hub is unavailable."))


def upstream_failure(response):
    # Upstream messages can contain credential identifiers. Only propagate a recognized machine code.
    budget = False
    if 400 <= response.status_code < 500:
        raw = bytearray()
        for piece in response.iter_bytes(4096):
            raw.extend(piece)
            if len(raw) >= 8192:
                break
        try:
            error = json.loads(raw)["error"]
            budget = isinstance(error, dict) and "budget_exceeded" in (error.get("type"), error.get("code"))
        except (TypeError, ValueError, KeyError):
            pass
    return GatewayError(response.status_code, budget=budget, retryable=response.status_code in TRANSIENT_HTTP_STATUSES)


def credential(config_dir):
    key = hub_key
    if not key:
        try:
            fd = os.open(Path(config_dir) / "gemini-inference-key", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as f:
                info = os.fstat(f.fileno())
                if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
                    raise GatewayError(401)
                raw = f.read(16385)
                if len(raw) > 16384:
                    raise GatewayError(401)
                key = raw.decode("ascii").strip()
        except FileNotFoundError:
            return ""
        except (OSError, UnicodeError):
            raise GatewayError(401) from None
    if not CREDENTIAL_RE.fullmatch(key):
        raise GatewayError(401)
    return key


def models(base, token):
    timeout = httpx.Timeout(5.0, connect=DIRECT_CONNECT_TIMEOUT) if base == HUB else 5
    for attempt in range(len(MODELS_RETRY_WAITS_SECONDS) + 1):
        try:
            response = httpx.get(base + "/v1/models", headers={"Authorization": "Bearer " + token}, timeout=timeout,
                                 follow_redirects=False, trust_env=base == HUB)
            if response.status_code != 200:
                exc = upstream_failure(response)
                if exc.retryable and attempt < len(MODELS_RETRY_WAITS_SECONDS):
                    time.sleep(MODELS_RETRY_WAITS_SECONDS[attempt])
                    continue
                raise exc
            rows = response.json()["data"]
            if not isinstance(rows, list):
                raise GatewayError(502)
            return sorted({row["id"] for row in rows if isinstance(row, dict)
                           and isinstance(row.get("id"), str) and MODEL.fullmatch(row["id"])})
        except DIRECT_NETWORK_ERRORS:
            raise GatewayError(502, unreachable=True) from None
        except TRANSIENT_PRE_RESPONSE_ERRORS:
            if attempt < len(MODELS_RETRY_WAITS_SECONDS):
                time.sleep(MODELS_RETRY_WAITS_SECONDS[attempt])
                continue
            raise GatewayError(502, unreachable=base != HUB, retryable=True) from None
        except RELAY_PRE_RESPONSE_ERRORS:
            raise GatewayError(502, unreachable=base != HUB) from None
        except (httpx.HTTPError, TypeError, KeyError, ValueError):
            raise GatewayError(502) from None
    raise GatewayError(502)


def models_with_fallback(*, direct_key: str = "", relay: tuple[str, str] | None = None):
    routes = _upstream_routes(direct_key=direct_key, relay=relay)
    if not routes:
        raise GatewayError(401)
    last_error = None
    for index, (kind, base, token) in enumerate(routes):
        try:
            result = models(base, token)
        except GatewayError as exc:
            if not (
                kind == "direct"
                and exc.unreachable
                and last_error is not None
                and not last_error.unreachable
                and not last_error.retryable
            ):
                last_error = exc
            has_fallback = index + 1 < len(routes)
            if kind == "direct":
                if exc.unreachable:
                    mark_direct_unreachable()
                if (exc.unreachable or exc.retryable) and has_fallback:
                    continue
            elif kind == "relay" and (exc.unreachable or exc.retryable or exc.status == 403) and has_fallback:
                continue
            raise
        if kind == "direct":
            mark_direct_reachable()
        return result
    raise last_error or GatewayError(502)


def hub_model(name, offered):
    """The Inference Hub id of a model named as the Gemini API names it.

    The Hub publishes some models without the "-preview" the Gemini API has, such as the CLI's helper model
    gemini-3.1-flash-lite-preview.
    """
    for candidate in (name, name.removesuffix("-preview")):
        if HUB_MODEL_PREFIX + candidate in offered:
            return HUB_MODEL_PREFIX + candidate
    return HUB_MODEL_PREFIX + name


@contextmanager
def open_gateway(config_dir=None, *, direct_key="", relay=None, refresh_route=None):
    """Issue a temporary bearer accepted only by this loopback listener.

    When ``config_dir`` is given, reads the local Hub credential on each request and talks directly
    to NVIDIA Inference Hub. When ``direct_key`` / ``relay`` are given instead (hub-managed remote),
    tries direct Inference Hub access first and transparently falls back to the Hub SSH relay on
    transport-level unreachability, optionally refreshing the Hub route live if the relay drops or
    rotates mid-turn.
    """
    token = secrets.token_urlsafe(48)
    revoked = Event()
    offered = []  # The Hub's model ids, read once for the first model named without its Hub prefix.
    offered_lock = Lock()
    route_lock = Lock()
    route_state = {"direct_key": direct_key, "relay": relay}

    def snapshot_route():
        with route_lock:
            return route_state["direct_key"], route_state["relay"]

    def try_refresh_route() -> bool:
        if refresh_route is None or config_dir is not None or revoked.is_set():
            return False
        try:
            updated = refresh_route()
        except Exception:
            return False
        if not isinstance(updated, dict):
            return False
        new_direct = updated.get("direct_key") if isinstance(updated.get("direct_key"), str) else ""
        new_relay = updated.get("relay")
        if not (
            isinstance(new_relay, tuple) and len(new_relay) == 2
            and isinstance(new_relay[0], str) and new_relay[0]
            and isinstance(new_relay[1], str) and new_relay[1]
        ):
            new_relay = None
        if not new_direct and new_relay is None:
            return False
        with route_lock:
            changed = new_direct != route_state["direct_key"] or new_relay != route_state["relay"]
            route_state["direct_key"] = new_direct
            route_state["relay"] = new_relay
        return changed

    class Handler(BaseHTTPRequestHandler):
        timeout = 30
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass  # URLs, headers and provider errors may contain private data.

        def reply(self, status, value):
            body = json.dumps(value).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

        def dispatch(self):
            # The Gemini CLI sent the token as a bearer, the Antigravity CLI sends it as a Gemini API key.
            if revoked.is_set() or "Origin" in self.headers or not (
                hmac.compare_digest(self.headers.get("Authorization", "").encode(), ("Bearer " + token).encode())
                or hmac.compare_digest(self.headers.get("X-Goog-Api-Key", "").encode(), token.encode())
            ):
                self.reply(403, {"error": {"code": 403, "message": "Invalid Gemini gateway session."}})
                return
            catalog = self.command == "GET" and self.path == "/v1/models"
            # Match the entire origin-form target before appending it to the authenticated origin.
            generate = GENERATE.fullmatch(self.path) if self.command == "POST" else None
            if not catalog and not generate:
                self.reply(404, {"error": {"code": 404, "message": "Unsupported Gemini operation."}})
                return
            if not catalog:
                lengths = self.headers.get_all("Content-Length", [])
                if (len(lengths) != 1 or not re.fullmatch(r"[0-9]{1,9}", lengths[0])
                        or int(lengths[0]) > MAX_BODY or "Transfer-Encoding" in self.headers):
                    self.reply(413, {"error": {"code": 413, "message": "Invalid Gemini request size."}})
                    return
                length = int(lengths[0])
                body = self.rfile.read(length)
                if len(body) != length or revoked.is_set():
                    return
                # The scoped CLI header wins over workspace settings only on this
                # model's generation requests. Default, helper models and token counts pass through.
                effort = self.headers.get(EFFORT_HEADER)
                if effort is not None and generate["model"] == ARGON_MODEL and generate["method"] != "countTokens":
                    if effort not in ARGON_EFFORTS:
                        raise GatewayError(400)
                    try:
                        data = json.loads(body)
                        thinking = data.setdefault("generationConfig", {}).setdefault("thinkingConfig", {})
                        thinking.pop("thinkingBudget", None)
                        thinking["thinkingLevel"] = effort.upper()
                        body = json.dumps(data, separators=(",", ":")).encode()
                    except (ValueError, TypeError, AttributeError, RecursionError):
                        raise GatewayError(400) from None

            if config_dir is not None:
                key = credential(config_dir)
                if not key:
                    raise GatewayError(401)
                if catalog:
                    self.reply(200, {"data": [{"id": value} for value in models(HUB, key)]})
                    return
                routes = [("direct", HUB, key)]
            else:
                if catalog:
                    cur_direct, cur_relay = snapshot_route()
                    try:
                        listed = models_with_fallback(direct_key=cur_direct, relay=cur_relay)
                    except GatewayError as exc:
                        if (exc.unreachable or exc.retryable or exc.status == 403) and try_refresh_route():
                            cur_direct, cur_relay = snapshot_route()
                            listed = models_with_fallback(direct_key=cur_direct, relay=cur_relay)
                        else:
                            raise
                    self.reply(200, {"data": [{"id": value} for value in listed]})
                    return
                cur_direct, cur_relay = snapshot_route()
                routes = _upstream_routes(direct_key=cur_direct, relay=cur_relay)
                if not routes:
                    raise GatewayError(401)

            http_retries = 0
            network_retries = 0
            route_refreshed = False
            while True:
                if revoked.is_set():
                    return
                if config_dir is None:
                    cur_direct, cur_relay = snapshot_route()
                    routes = _upstream_routes(direct_key=cur_direct, relay=cur_relay)
                    if not routes:
                        raise GatewayError(401)
                last_error = None
                refreshed_this_pass = False
                for index, (kind, base, upstream_token) in enumerate(routes):
                    if revoked.is_set():
                        return
                    has_fallback = index + 1 < len(routes)
                    headers = {"Authorization": "Bearer " + upstream_token, "Content-Type": "application/json",
                               "Accept": "text/event-stream, application/json"}
                    try:
                        if kind == "direct":
                            model = generate["model"]
                            if not model.startswith(HUB_MODEL_PREFIX):
                                with offered_lock:
                                    if not offered:
                                        offered.extend(models(HUB, upstream_token))
                                    resolved_offered = list(offered)
                                model = hub_model(model, resolved_offered)
                            target = f"{VERTEX_MODELS}/{model}{self.path[generate.end('model'):]}"
                            connect_timeout = DIRECT_CONNECT_TIMEOUT if has_fallback else 10
                            trust_env = True
                        else:
                            # Hub's own gemini_gateway performs the HUB_MODEL_PREFIX / -preview rewrite.
                            target = self.path
                            connect_timeout = 10
                            trust_env = False
                        with httpx.stream("POST", base + target, content=body,
                                          timeout=httpx.Timeout(240, connect=connect_timeout),
                                          follow_redirects=False, headers=headers, trust_env=trust_env) as response:
                            if kind == "direct" and config_dir is None:
                                mark_direct_reachable()
                            if response.status_code != 200:
                                raise upstream_failure(response)
                            self.send_response(200)
                            content_type = response.headers.get("Content-Type", "").split(";")[0].strip().lower()
                            self.send_header("Content-Type", "text/event-stream" if content_type == "text/event-stream" else "application/json")
                            # An incomplete upstream stream must also be visibly incomplete to the native CLI.
                            self.send_header("Transfer-Encoding", "chunked")
                            self.send_header("Connection", "close")
                            self.end_headers()
                            try:
                                for chunk in response.iter_bytes():
                                    if revoked.is_set():
                                        return
                                    self.wfile.write(b"%x\r\n" % len(chunk) + chunk + b"\r\n")
                                    self.wfile.flush()
                                self.wfile.write(b"0\r\n\r\n")
                            except httpx.HTTPError:
                                return  # Headers were sent. Closing without the final chunk signals the failure.
                            return
                    except GatewayError as exc:
                        if kind == "direct" and config_dir is None and exc.unreachable:
                            mark_direct_unreachable()
                        if kind == "relay" and config_dir is None and (exc.unreachable or exc.retryable or exc.status == 403):
                            if not route_refreshed and try_refresh_route():
                                route_refreshed = True
                                refreshed_this_pass = True
                                break
                            if exc.status == 403:
                                # A Hub restart or SSH reconnect revokes the old relay token (403); treat as a
                                # transient relay disconnect so direct fallback or outer retry recovers cleanly.
                                exc = GatewayError(502, unreachable=True, retryable=True)
                        if (exc.unreachable or exc.retryable) and has_fallback:
                            last_error = exc
                            continue
                        if exc.retryable:
                            last_error = exc
                            break
                        raise
                    except DIRECT_NETWORK_ERRORS:
                        if kind == "direct" and config_dir is None:
                            mark_direct_unreachable()
                        if kind == "relay" and config_dir is None and not route_refreshed and try_refresh_route():
                            route_refreshed = True
                            refreshed_this_pass = True
                            break
                        last_error = GatewayError(502, unreachable=True, retryable=True)
                        if has_fallback:
                            continue
                        break
                    except TRANSIENT_PRE_RESPONSE_ERRORS:
                        if kind == "relay" and config_dir is None and not route_refreshed and try_refresh_route():
                            route_refreshed = True
                            refreshed_this_pass = True
                            break
                        last_error = GatewayError(502, unreachable=kind == "relay", retryable=True)
                        if has_fallback:
                            continue
                        break
                    except RELAY_PRE_RESPONSE_ERRORS:
                        if kind == "relay" and config_dir is None and not route_refreshed and try_refresh_route():
                            route_refreshed = True
                            refreshed_this_pass = True
                            break
                        last_error = GatewayError(502, unreachable=kind == "relay", retryable=True)
                        if has_fallback:
                            continue
                        break
                if refreshed_this_pass:
                    continue
                if last_error is not None and last_error.retryable:
                    if last_error.unreachable:
                        if network_retries < len(NETWORK_RETRY_WAITS_SECONDS):
                            if revoked.wait(NETWORK_RETRY_WAITS_SECONDS[network_retries]):
                                return
                            network_retries += 1
                            continue
                    elif http_retries < len(GATEWAY_RETRY_WAITS_SECONDS):
                        if revoked.wait(GATEWAY_RETRY_WAITS_SECONDS[http_retries]):
                            return
                        http_retries += 1
                        continue
                raise last_error or GatewayError(502)

        def do_POST(self):
            self.close_connection = True
            try:
                self.dispatch()
            except (GatewayError, httpx.HTTPError) as exc:
                error = exc if isinstance(exc, GatewayError) else GatewayError(502)
                with suppress(OSError):
                    self.reply(error.status, {"error": {"code": error.status, "type": error.kind, "message": str(error)}})
            except OSError:
                return  # The client closed its connection.

        do_GET = do_POST

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as httpd:
        thread = Thread(target=httpd.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True)
        thread.start()
        try:
            yield {"port": httpd.server_port, "accessToken": token, "supportsThinkingLevel": True, "supportsAntigravity": True}
        finally:
            revoked.set()
            httpd.shutdown()
            thread.join()
