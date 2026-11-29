#!/usr/bin/env python3
"""Capability-scoped same-server chat contact CLI for AgentsDock agents."""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any

from agentsdock_cli_common import (
    CLIError,
    attachment_paths,
    bounded_identity_value,
    provider_authority,
    provider_headers,
    provider_opener,
    selected_authority_path,
    validated_server_url,
)

# The legacy ``response_timeout_seconds`` wire field is now only a requested
# heartbeat interval.  There is deliberately no client response-deadline
# constant.  A provider tool call observes at most one bounded slice, then
# returns either the server's explicit pending receipt or an honest retryable
# transport receipt.  The provider immediately invokes ``wait`` with those
# exact opaque IDs until the server lease reaches terminal state.  Keeping
# every network observation at 30 seconds or less bounds the whole idempotent
# command safely below provider shell caps, instead of turning any
# provider-specific Bash limit into a cross-chat response deadline.
LIVE_RESPONSE_HEARTBEAT_SECONDS = 20
LIVE_RESPONSE_MAX_HEARTBEAT_SECONDS = 20
LIVE_RESPONSE_SOCKET_GRACE_SECONDS = 10
LIVE_RESPONSE_POST_SOCKET_SECONDS = 10
# The server copies attachments into the receiving chat before it answers.
ATTACHMENT_POST_SOCKET_SECONDS = 600
# Delete stops the chat's run, fork copies a provider thread, export reads the whole history and new
# saves a chat and its pair durably; below the provider tool's 90 s cap on a helper call.
CHAT_ACTION_POST_SOCKET_SECONDS = 60
IDEMPOTENT_POST_RETRY_DELAYS_SECONDS = (0.1, 0.5)
IDEMPOTENT_GET_RETRY_DELAYS_SECONDS = (0.1, 0.5)
MESSAGE_STDIN_MAX_CHARS = 100_000
MESSAGE_STDIN_MAX_BYTES = 400 * 1024
TITLE_MAX_CHARS = 120


class LiveWaitRetryable(CLIError):
    """One bounded live-wait slice lost transport, but its lease is intact."""


def _bounded_runtime_value(name: str) -> str:
    return bounded_identity_value(os.environ.get(name), name)


def authority(path: str | None) -> str:
    capability, _chat_id = provider_authority(path)
    return capability


def respond_current(args: argparse.Namespace) -> dict[str, Any]:
    if _bounded_runtime_value("AGENTSDOCK_CROSS_CHAT_RESPONSE_MODE") == "async_route_v1":
        route_id = _bounded_runtime_value("AGENTSDOCK_CROSS_CHAT_RESPONSE_ROUTE_ID")
        if re.fullmatch(r"route_[0-9a-f]{32}", route_id) is None:
            raise CLIError("the current inbound conversation route is unavailable")
        values = vars(args).copy()
        values.update({"route": route_id, "target": None,
                       "mode": "async_route_v1", "async_response": True})
        return send_action(argparse.Namespace(**values), "instruction")
    exchange_id = _bounded_runtime_value(
        "AGENTSDOCK_CROSS_CHAT_RESPONSE_EXCHANGE_ID"
    )
    inbound_leg_id = _bounded_runtime_value(
        "AGENTSDOCK_CROSS_CHAT_RESPONSE_INBOUND_LEG_ID"
    )
    followup = _bounded_runtime_value(
        "AGENTSDOCK_CROSS_CHAT_RESPONSE_FOLLOWUP"
    ) or "none"
    if (
        re.fullmatch(r"exchange_[0-9a-f]{32}", exchange_id) is None
        or re.fullmatch(r"leg_[0-9a-f]{32}", inbound_leg_id) is None
        or followup not in {"none", "allowed", "allowed-async"}
    ):
        raise CLIError("the current inbound reply grant is unavailable")
    request_response = bool(args.request_response)
    if request_response and followup == "none":
        raise CLIError("the current inbound reply has no follow-up grant")
    values = vars(args).copy()
    values.update({
        "exchange": exchange_id,
        "inbound_leg": inbound_leg_id,
        "async_response": request_response and followup == "allowed-async",
    })
    return respond(argparse.Namespace(**values))


def post_json(
    path: str,
    payload: dict[str, Any],
    capability: str,
    *,
    socket_timeout: float = LIVE_RESPONSE_POST_SOCKET_SECONDS,
) -> dict[str, Any]:
    server_url = validated_server_url()
    body = json.dumps(payload).encode("utf-8")
    headers = {
        **provider_headers(capability),
        "Content-Type": "application/json",
    }
    request = urllib.request.Request(
        f"{server_url}{path}",
        data=body,
        headers=headers,
        method="POST",
    )
    opener = provider_opener()
    promotion_deadline = time.monotonic() + 10.0
    transport_retry = 0
    while True:
        try:
            # The POST commits and returns a lease; response waiting happens
            # through bounded GET heartbeats below.
            with opener.open(request, timeout=socket_timeout) as response:
                result = json.loads(response.read().decode("utf-8"))
            break
        except urllib.error.HTTPError as exc:
            try:
                raw = exc.read().decode("utf-8", errors="replace")
            except (OSError, http.client.IncompleteRead) as read_exc:
                retryable = bool(payload.get("idempotency_key"))
                if (
                    retryable
                    and transport_retry
                    < len(IDEMPOTENT_POST_RETRY_DELAYS_SECONDS)
                ):
                    delay = IDEMPOTENT_POST_RETRY_DELAYS_SECONDS[
                        transport_retry
                    ]
                    transport_retry += 1
                    time.sleep(delay)
                    continue
                raise CLIError(
                    "could not confirm whether AgentsServer accepted the "
                    "request because its error response was truncated; do "
                    "not resend it with different wording"
                ) from read_exc
            try:
                detail = json.loads(raw).get("detail") or raw
            except json.JSONDecodeError:
                detail = raw
            if (
                exc.code == 409
                and detail == "agent chat access is waiting for turn promotion"
                and time.monotonic() < promotion_deadline
            ):
                # The body and idempotency key are identical on every attempt.
                # Promotion has made no durable target effect yet.
                time.sleep(0.05)
                continue
            raise CLIError(
                f"server rejected handoff ({exc.code}): {detail or exc.reason}"
            ) from exc
        except (
            urllib.error.URLError,
            TimeoutError,
            OSError,
            http.client.IncompleteRead,
            UnicodeDecodeError,
            json.JSONDecodeError,
        ) as exc:
            retryable = bool(payload.get("idempotency_key"))
            if (
                retryable
                and transport_retry < len(IDEMPOTENT_POST_RETRY_DELAYS_SECONDS)
            ):
                delay = IDEMPOTENT_POST_RETRY_DELAYS_SECONDS[transport_retry]
                transport_retry += 1
                # Reuse the byte-identical request and idempotency key. The
                # prior server attempt may still commit after its socket dies.
                time.sleep(delay)
                continue
            detail = getattr(exc, "reason", exc)
            if retryable:
                raise CLIError(
                    "could not confirm whether AgentsServer accepted the "
                    "request after retrying the same idempotency key; do not "
                    f"resend it with different wording: {detail}"
                ) from exc
            raise CLIError(
                f"could not reach AgentsServer: {detail}"
            ) from exc
    if not isinstance(result, dict):
        raise CLIError("AgentsServer returned an invalid response")
    return result


def get_json(
    path: str,
    capability: str,
    *,
    timeout: float = 30,
    live_slice: bool = False,
) -> dict[str, Any]:
    server_url = validated_server_url()
    request = urllib.request.Request(
        f"{server_url}{path}",
        headers=provider_headers(capability),
        method="GET",
    )
    opener = provider_opener()
    transport_retry = 0

    def retry_delay() -> float:
        return IDEMPOTENT_GET_RETRY_DELAYS_SECONDS[transport_retry]

    while True:
        try:
            with opener.open(request, timeout=timeout) as response:
                result = json.loads(response.read().decode("utf-8"))
            break
        except urllib.error.HTTPError as exc:
            try:
                raw = exc.read().decode("utf-8", errors="replace")
            except (OSError, http.client.IncompleteRead) as read_exc:
                if live_slice:
                    raise LiveWaitRetryable(
                        "the live-response transport was interrupted"
                    ) from read_exc
                if (
                    transport_retry < len(IDEMPOTENT_GET_RETRY_DELAYS_SECONDS)
                ):
                    delay = retry_delay()
                    transport_retry += 1
                    time.sleep(delay)
                    continue
                raise CLIError(
                    "AgentsServer returned a truncated error response after "
                    "retrying the exact live-response lease"
                ) from read_exc
            try:
                detail = json.loads(raw).get("detail") or raw
            except json.JSONDecodeError:
                detail = raw
            if live_slice and (
                exc.code in {408, 425, 429, 499}
                or 500 <= exc.code <= 599
            ):
                raise LiveWaitRetryable(
                    "the live-response transport is temporarily unavailable"
                ) from exc
            raise CLIError(
                f"server rejected request ({exc.code}): {detail or exc.reason}"
            ) from exc
        except (
            urllib.error.URLError,
            TimeoutError,
            OSError,
            http.client.IncompleteRead,
        ) as exc:
            if live_slice:
                raise LiveWaitRetryable(
                    "the live-response transport is temporarily unavailable"
                ) from exc
            if (
                transport_retry < len(IDEMPOTENT_GET_RETRY_DELAYS_SECONDS)
            ):
                delay = retry_delay()
                transport_retry += 1
                # GET is side-effect free and the live-response URL contains
                # the same exact lease on every attempt. The server retains
                # the result for this exact live provider-run owner.
                time.sleep(delay)
                continue
            raise CLIError(
                f"could not reach AgentsServer: {getattr(exc, 'reason', exc)}"
            ) from exc
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            # A malformed HTTP success body is a protocol error, not evidence
            # that a busy peer still has work queued. A live slice must also
            # remain one bounded provider-tool observation, so fail it
            # immediately instead of multiplying its socket-timeout budget.
            if live_slice:
                raise CLIError(
                    "AgentsServer returned an invalid live-response body"
                ) from exc
            # Other side-effect-free GETs retain the small ambiguity retry
            # window, then fail instead of spinning forever on a corrupt or
            # incompatible server.
            if transport_retry < len(IDEMPOTENT_GET_RETRY_DELAYS_SECONDS):
                delay = retry_delay()
                transport_retry += 1
                time.sleep(delay)
                continue
            raise CLIError(
                "AgentsServer returned an invalid live-response body"
            ) from exc
    if not isinstance(result, dict):
        raise CLIError("AgentsServer returned an invalid response")
    return result


def live_response_heartbeat_seconds(value: int) -> int:
    return max(1, min(int(value), LIVE_RESPONSE_MAX_HEARTBEAT_SECONDS))


def await_live_response(
    receipt: dict[str, Any],
    capability: str,
    timeout_seconds: int,
) -> dict[str, Any]:
    exchange_id = str(receipt.get("exchange_id") or "")
    inbound_leg_id = str(receipt.get("inbound_leg_id") or "")
    lease_id = str(receipt.get("live_response_lease_id") or "")
    if not re.fullmatch(r"exchange_[0-9a-f]{32}", exchange_id):
        raise CLIError("live response exchange id is invalid")
    if not re.fullmatch(r"leg_[0-9a-f]{32}", inbound_leg_id):
        raise CLIError("live response inbound leg id is invalid")
    if not re.fullmatch(r"lease_[0-9a-f]{32}", lease_id):
        raise CLIError("live response lease id is invalid")
    heartbeat_seconds = live_response_heartbeat_seconds(timeout_seconds)
    query = urllib.parse.urlencode({
        "lease_id": lease_id,
        # Compatibility query name: the server treats it as a bounded
        # transport heartbeat, never a total response deadline.
        "timeout_seconds": heartbeat_seconds,
    })
    path = (
        "/api/agent/cross-chat/exchanges/"
        f"{urllib.parse.quote(exchange_id, safe='')}/legs/"
        f"{urllib.parse.quote(inbound_leg_id, safe='')}/live-response?{query}"
    )
    answer_keys = {
        "ok", "exchange_id", "inbound_leg_id", "body", "request_response",
    }
    deferred_keys = {
        "ok", "exchange_id", "inbound_leg_id", "deferred", "delivery",
        "message",
    }
    pending_keys = {"ok", "exchange_id", "inbound_leg_id", "pending"}
    try:
        result = get_json(
            path,
            capability,
            timeout=(
                heartbeat_seconds
                + LIVE_RESPONSE_SOCKET_GRACE_SECONDS
            ),
            live_slice=True,
        )
    except LiveWaitRetryable:
        # A transport failure says nothing about durable server state.  In
        # particular, the response may already be committed while the HTTP
        # handler is still disconnecting.  Never relabel that ambiguity as a
        # genuine server-owned pending exchange.  Return the same exact lease
        # as a distinct retry receipt; replaying its GET is side-effect free
        # and can recover a committed answer without resending the ask.
        return {
            "ok": False,
            "exchange_id": exchange_id,
            "inbound_leg_id": inbound_leg_id,
            "live_response_lease_id": lease_id,
            "transport_error": True,
            "retryable": True,
            "message": (
                "AgentsServer did not confirm the live-response state because "
                "the transport was interrupted. Retry the existing wait "
                f"exactly with --exchange {exchange_id} "
                f"--inbound-leg {inbound_leg_id} --lease {lease_id}; "
                "do not resend the ask or change its wording."
            ),
        }
    valid_answer = (
        set(result) == answer_keys
        and isinstance(result.get("body"), str)
        and isinstance(result.get("request_response"), bool)
    )
    valid_deferred = (
        set(result) == deferred_keys
        and result.get("deferred") is True
        and result.get("delivery") == "asynchronous"
        and isinstance(result.get("message"), str)
    )
    valid_pending = (
        set(result) == pending_keys
        and result.get("pending") is True
        and result.get("inbound_leg_id") == inbound_leg_id
    )
    if (
        not (valid_answer or valid_deferred or valid_pending)
        or result.get("ok") is not True
        or result.get("exchange_id") != exchange_id
        or not isinstance(result.get("inbound_leg_id"), str)
    ):
        raise CLIError("AgentsServer returned an invalid live response")
    if valid_pending:
        return {**result, "live_response_lease_id": lease_id}
    return result


def wait(args: argparse.Namespace) -> dict[str, Any]:
    """Observe one bounded slice of an already-committed live exchange."""

    capability = authority(args.authority_file)
    return await_live_response(
        {
            "exchange_id": args.exchange,
            "inbound_leg_id": args.inbound_leg,
            "live_response_lease_id": args.lease,
        },
        capability,
        int(getattr(args, "timeout_seconds", LIVE_RESPONSE_HEARTBEAT_SECONDS)),
    )


def list_routes(args: argparse.Namespace) -> dict[str, Any]:
    capability = authority(args.authority_file)
    cursor = str(getattr(args, "cursor", None) or "")
    if cursor and re.fullmatch(r"route_[0-9a-f]{32}", cursor) is None:
        raise CLIError("--cursor must be the previous route page's next_cursor")
    path = "/api/agent/cross-chat/routes"
    if cursor:
        path += "?" + urllib.parse.urlencode({"cursor": cursor})
    result = get_json(path, capability)
    routes = result.get("routes")
    if not isinstance(routes, list) or any(
        not isinstance(route, dict) for route in routes
    ):
        raise CLIError("AgentsServer returned an invalid route list")
    next_cursor = result.get("next_cursor")
    if next_cursor is not None and (
        not isinstance(next_cursor, str)
        or re.fullmatch(r"route_[0-9a-f]{32}", next_cursor) is None
        or next_cursor == cursor
    ):
        raise CLIError("AgentsServer returned an invalid route cursor")
    if cursor and "next_cursor" not in result:
        raise CLIError("this AgentsServer does not support paginated route discovery")
    return result


def inbox(args: argparse.Namespace) -> dict[str, Any]:
    """List body-free pending senders; never claim or start their messages."""
    capability = authority(args.authority_file)
    path = "/api/agent/cross-chat/inbox"
    cursor = getattr(args, "cursor", None)
    if cursor is not None:
        if not isinstance(cursor, str) or not 1 <= len(cursor) <= 128:
            raise CLIError("--cursor must be the previous inbox page's next_cursor")
        path += "?" + urllib.parse.urlencode({"cursor": cursor})
    return get_json(path, capability)


def read_inbox(args: argparse.Namespace) -> dict[str, Any]:
    """Explicitly claim one sender page using a caller-stable durable receipt."""
    sender = str(args.sender or "").strip()
    request_id = str(args.request_id or "").strip()
    if not 1 <= len(sender) <= 128:
        raise CLIError("--sender must contain 1 to 128 characters")
    if not 8 <= len(request_id) <= 128:
        raise CLIError("--request-id must contain 8 to 128 characters and be reused for retries")
    capability = authority(args.authority_file)
    return post_json("/api/agent/cross-chat/inbox/read", {
        "source_session_id": sender, "request_id": request_id,
        "after_seq": args.cursor, "limit": args.limit,
    }, capability)


def set_title(args: argparse.Namespace) -> dict[str, Any]:
    """Name this chat, or a chat this run holds an instruction route to, after its task."""
    title = " ".join(str(args.title or "").split())
    if not 1 <= len(title) <= TITLE_MAX_CHARS:
        raise CLIError(f"the title must contain 1 to {TITLE_MAX_CHARS} characters")
    route_id = str(getattr(args, "route", None) or "")
    if route_id and re.fullmatch(r"route_[0-9a-f]{32}", route_id) is None:
        raise CLIError("--route must be a route_id from chats list")
    capability = authority(args.authority_file)
    payload: dict[str, Any] = {"title": title}
    if route_id:
        payload["route_id"] = route_id
    return post_json("/api/agent/cross-chat/title", payload, capability)


def chat_action(args: argparse.Namespace) -> dict[str, Any]:
    """Use the chat list's menu on this chat, or on the chat behind an instruction route."""
    route_id = str(args.route or "")
    if route_id and re.fullmatch(r"route_[0-9a-f]{32}", route_id) is None:
        raise CLIError("--route must be a route_id from chats list")
    payload: dict[str, Any] = {"action": args.command}
    if route_id:
        payload["route_id"] = route_id
    if args.command == "move":
        payload["folder"] = " ".join(args.folder.split())
        if not payload["folder"]:
            raise CLIError("the folder name is empty")
    if args.command == "export":
        payload["format"] = args.format
    return post_json("/api/agent/cross-chat/chat-action", payload, authority(args.authority_file),
                     socket_timeout=CHAT_ACTION_POST_SOCKET_SECONDS)


def new_chat(args: argparse.Namespace) -> dict[str, Any]:
    """Create a chat paired with this one, as the composer's Create new agent does; the reply carries its route."""
    title = " ".join(str(args.title or "").split())
    if not 1 <= len(title) <= TITLE_MAX_CHARS:
        raise CLIError(f"the title must contain 1 to {TITLE_MAX_CHARS} characters")
    payload: dict[str, Any] = {"title": title}
    for name in ("backend", "model", "effort", "cwd", "folder"):
        if getattr(args, name):
            payload[name] = getattr(args, name)
    return post_json("/api/agent/cross-chat/new-chat", payload, authority(args.authority_file),
                     socket_timeout=CHAT_ACTION_POST_SOCKET_SECONDS)


def inbox_sequence(value: str) -> int:
    if len(value) > 19 or re.fullmatch(r"0|[1-9][0-9]*", value) is None or int(value) > 2**63 - 1:
        raise argparse.ArgumentTypeError("--cursor must be a nonnegative sequence from the previous response")
    return int(value)


def negotiated_route_mode(capability: str, route_id: str, requested: str = "") -> str:
    """Discover mode through a read before sending any state-changing request."""

    # Older servers ignore this additive query and return their complete route
    # list; keep exact filtering for both contracts. New servers return only
    # the requested live route, including routes beyond the first list page.
    response = get_json(
        "/api/agent/cross-chat/routes?" + urllib.parse.urlencode({"route_id": route_id}),
        capability,
    )
    routes = response.get("routes")
    if not isinstance(routes, list):
        raise CLIError("AgentsServer returned an invalid route list")
    matches = [route for route in routes if isinstance(route, dict)
               and route.get("route_id") == route_id]
    if len(matches) != 1 or matches[0].get("available") is not True:
        raise CLIError("the requested route is unavailable")
    mode = str(matches[0].get("mode") or "")
    if mode not in {"", "async_route_v1"} or (requested and mode != requested):
        raise CLIError("AgentsServer did not negotiate the requested conversation mode")
    return mode


def send_action(args: argparse.Namespace, action: str) -> dict[str, Any]:
    capability = authority(args.authority_file)
    message = str(args.message or "").strip()
    if not message:
        raise CLIError("--message must not be empty")
    attachments = attachment_paths(list(getattr(args, "attach", None) or []))
    route = str(getattr(args, "route", None) or "")
    target = str(getattr(args, "target", None) or "")
    if bool(route) == bool(target):
        raise CLIError("provide exactly one of --route or --target")
    destination = route if route else target
    requested_mode = str(getattr(args, "mode", None) or "")
    reply_to = str(getattr(args, "reply_to", None) or "").strip()
    if reply_to and (not route or re.fullmatch(r"handoff_[0-9a-f]{32}", reply_to) is None):
        raise CLIError("--reply-to requires an exact asynchronous route and message ID from the inbox")
    if requested_mode and not route:
        raise CLIError("conversation mode requires an exact route")
    discover_mode = bool(requested_mode or reply_to or attachments) or (
        _bounded_runtime_value("AGENTSDOCK_CROSS_CHAT_MODE") == "async_route_v1"
    )
    mode = negotiated_route_mode(capability, route, requested_mode) if route and discover_mode else ""
    if reply_to and mode != "async_route_v1":
        raise CLIError("--reply-to is not supported by legacy exchanges")
    if attachments and mode != "async_route_v1":
        raise CLIError("--attach is not supported by legacy exchanges")
    if mode == "async_route_v1":
        # Ask is an explicitly sent question in this mode. Any response is a
        # separate message, so neither alias opens a legacy exchange or wait.
        action = "instruction"
    live_wait = (
        action == "request_reply"
        and mode != "async_route_v1"
        and not bool(getattr(args, "async_response", False))
    )
    # A changed file makes a new message, not a retry of the one that carried it.
    attachment_identity = ""
    for path in attachments:
        stat = os.stat(path)
        attachment_identity += f"\0attach:{path}:{stat.st_size}:{stat.st_mtime_ns}"
    stable_key = "cli_" + hashlib.sha256(
        (
            f"{capability}\0{action}\0"
            f"{'route' if route else 'target'}\0{destination}\0"
            f"{int(live_wait)}\0{message}" + (f"\0reply:{reply_to}" if reply_to else "")
            + attachment_identity
        ).encode("utf-8")
    ).hexdigest()
    payload: dict[str, Any] = {
        "action": action,
        "body": message,
        "idempotency_key": args.idempotency_key or stable_key,
        "artifact_grants": [],
    }
    if mode:
        payload["mode"] = mode
    if reply_to:
        payload["reply_to_message_id"] = reply_to
    if attachments:
        payload["attachments"] = attachments
    if live_wait:
        heartbeat_seconds = live_response_heartbeat_seconds(
            int(getattr(
                args,
                "timeout_seconds",
                LIVE_RESPONSE_HEARTBEAT_SECONDS,
            ))
        )
        payload["wait_for_response"] = True
        payload["response_timeout_seconds"] = heartbeat_seconds
    if route:
        path = (
            "/api/agent/cross-chat/routes/"
            f"{urllib.parse.quote(route, safe='')}/handoffs"
        )
    else:
        path = "/api/agent/cross-chat/handoffs"
        payload["target_session_id"] = target
    result = (post_json(path, payload, capability, socket_timeout=ATTACHMENT_POST_SOCKET_SECONDS)
              if attachments else post_json(path, payload, capability))
    if mode == "async_route_v1":
        receipt_fields = {"ok", "route_id", "action", "accepted", "mode", "message_id", "duplicate"}
        if attachments:
            receipt_fields.add("attachments")
        mailbox_fields = {"delivery_mode", "state", "execution_started"}
        if (set(result) not in (receipt_fields, receipt_fields | mailbox_fields,
                               receipt_fields | mailbox_fields | {"wake_policy"})
                or result.get("ok") is not True or result.get("accepted") is not True
                or result.get("route_id") != route or result.get("action") != "instruction"
                or result.get("mode") != mode or not isinstance(result.get("duplicate"), bool)
                or ("delivery_mode" in result and (result.get("delivery_mode") != "mailbox"
                    or result.get("state") not in {"unread", "read", "cancelled", "deleted"}
                    or result.get("execution_started") is not False))
                or ("wake_policy" in result and result["wake_policy"] != "idle_only")
                or (attachments and result.get("attachments") != len(attachments))
                or re.fullmatch(r"handoff_[0-9a-f]{32}", str(result.get("message_id") or "")) is None):
            raise CLIError(
                "AgentsServer returned an invalid asynchronous message receipt. "
                "Delivery may already be stored; do not resend with a new idempotency key."
            )
        return result
    minimal_expected = {"ok", "action", "accepted"}
    if route:
        minimal_expected.add("route_id")
    expected = set(minimal_expected)
    deferred_expected = set(minimal_expected)
    wait_expected = set(minimal_expected)
    pending_expected = set(minimal_expected)
    if live_wait:
        expected.update({
            "exchange_id",
            "inbound_leg_id",
            "body",
            "request_response",
        })
        wait_expected.update({
            "exchange_id",
            "inbound_leg_id",
            "live_response_lease_id",
        })
        pending_expected.update({
            "exchange_id",
            "inbound_leg_id",
            "live_response_lease_id",
            "pending",
        })
        deferred_expected.update({
            "exchange_id",
            "inbound_leg_id",
            "deferred",
            "delivery",
            "message",
        })
        if frozenset(result) == frozenset(wait_expected):
            result = {
                **{key: result[key] for key in minimal_expected},
                "exchange_id": result["exchange_id"],
                "inbound_leg_id": result["inbound_leg_id"],
                "live_response_lease_id": result["live_response_lease_id"],
                "pending": True,
            }
        elif frozenset(result) == frozenset(minimal_expected):
            raise CLIError(
                "AgentsServer does not support a live response for this route"
            )
    has_live_response = live_wait and frozenset(result) == frozenset(expected)
    has_deferred_response = (
        live_wait and frozenset(result) == frozenset(deferred_expected)
    )
    has_pending_response = (
        live_wait and frozenset(result) == frozenset(pending_expected)
    )
    if route:
        if (
            frozenset(result) not in {
                frozenset(minimal_expected),
                frozenset(expected),
                frozenset(deferred_expected),
                frozenset(pending_expected),
            }
            or result.get("ok") is not True
            or result.get("route_id") != route
            or result.get("action") != action
            or result.get("accepted") is not True
            or (has_live_response and not isinstance(result.get("body"), str))
            or (
                has_pending_response
                and (
                    result.get("pending") is not True
                    or not isinstance(result.get("live_response_lease_id"), str)
                )
            )
            or (
                has_deferred_response
                and (
                    result.get("deferred") is not True
                    or result.get("delivery") != "asynchronous"
                )
            )
        ):
            raise CLIError("AgentsServer returned an invalid route handoff response")
    else:
        if (
            frozenset(result) not in {
                frozenset(minimal_expected),
                frozenset(expected),
                frozenset(deferred_expected),
                frozenset(pending_expected),
            }
            or result.get("ok") is not True
            or result.get("action") != action
            or result.get("accepted") is not True
            or (has_live_response and not isinstance(result.get("body"), str))
            or (
                has_pending_response
                and (
                    result.get("pending") is not True
                    or not isinstance(result.get("live_response_lease_id"), str)
                )
            )
            or (
                has_deferred_response
                and (
                    result.get("deferred") is not True
                    or result.get("delivery") != "asynchronous"
                )
            )
        ):
            raise CLIError("AgentsServer returned an invalid direct handoff response")
    return result


def send(args: argparse.Namespace) -> dict[str, Any]:
    return send_action(args, "instruction")


def ask(args: argparse.Namespace) -> dict[str, Any]:
    return send_action(args, "request_reply")


def respond(args: argparse.Namespace) -> dict[str, Any]:
    capability = authority(args.authority_file)
    message = str(args.message or "").strip()
    if not message:
        raise CLIError("--message must not be empty")
    if getattr(args, "attach", None):
        raise CLIError("--attach is not supported by legacy exchanges")
    request_response = bool(args.request_response)
    async_response = bool(getattr(args, "async_response", False))
    if async_response and not request_response:
        raise CLIError("--async-response requires --request-response")
    live_wait = request_response and not async_response
    stable_key = "cli_" + hashlib.sha256(
        (
            f"{capability}\0respond\0{args.exchange}\0{args.inbound_leg}\0"
            f"{int(request_response)}\0{int(live_wait)}\0{message}"
        ).encode("utf-8")
    ).hexdigest()
    payload = {
        "inbound_leg_id": args.inbound_leg,
        "body": message,
        "request_response": request_response,
        "idempotency_key": args.idempotency_key or stable_key,
        "artifact_grants": [],
    }
    if live_wait:
        heartbeat_seconds = live_response_heartbeat_seconds(
            int(getattr(
                args,
                "timeout_seconds",
                LIVE_RESPONSE_HEARTBEAT_SECONDS,
            ))
        )
        payload["wait_for_response"] = True
        payload["response_timeout_seconds"] = heartbeat_seconds
    result = post_json(
        f"/api/agent/cross-chat/exchanges/{urllib.parse.quote(args.exchange, safe='')}/responses",
        payload,
        capability,
    )
    minimal_expected = {"ok", "action", "accepted"}
    expected = set(minimal_expected)
    deferred_expected = set(minimal_expected)
    wait_expected = set(minimal_expected)
    pending_expected = set(minimal_expected)
    if live_wait:
        expected.update({
            "exchange_id",
            "inbound_leg_id",
            "body",
            "request_response",
        })
        wait_expected.update({
            "exchange_id",
            "inbound_leg_id",
            "live_response_lease_id",
        })
        pending_expected.update({
            "exchange_id",
            "inbound_leg_id",
            "live_response_lease_id",
            "pending",
        })
        deferred_expected.update({
            "exchange_id",
            "inbound_leg_id",
            "deferred",
            "delivery",
            "message",
        })
        if frozenset(result) == frozenset(wait_expected):
            result = {
                **{key: result[key] for key in minimal_expected},
                "exchange_id": result["exchange_id"],
                "inbound_leg_id": result["inbound_leg_id"],
                "live_response_lease_id": result["live_response_lease_id"],
                "pending": True,
            }
        elif frozenset(result) == frozenset(minimal_expected):
            raise CLIError(
                "AgentsServer does not support a live follow-up response"
            )
    has_live_response = live_wait and frozenset(result) == frozenset(expected)
    has_deferred_response = (
        live_wait and frozenset(result) == frozenset(deferred_expected)
    )
    has_pending_response = (
        live_wait and frozenset(result) == frozenset(pending_expected)
    )
    if (
        frozenset(result) not in {
            frozenset(minimal_expected),
            frozenset(expected),
            frozenset(deferred_expected),
            frozenset(pending_expected),
        }
        or result.get("ok") is not True
        or result.get("action") != "response"
        or result.get("accepted") is not True
        or (has_live_response and not isinstance(result.get("body"), str))
        or (
            has_pending_response
            and (
                result.get("pending") is not True
                or not isinstance(result.get("live_response_lease_id"), str)
            )
        )
        or (
            has_deferred_response
            and (
                result.get("deferred") is not True
                or result.get("delivery") != "asynchronous"
            )
        )
    ):
        raise CLIError(
            "AgentsServer returned an invalid cross-chat response"
        )
    return result


def read_message_stdin() -> str:
    """Read an explicitly selected body, bounded before any authority or I/O."""
    if sys.stdin.isatty():
        raise CLIError("--message-stdin requires piped text; no message was sent")
    stream = getattr(sys.stdin, "buffer", sys.stdin)
    raw = stream.read(MESSAGE_STDIN_MAX_BYTES + 1)
    try:
        message = raw.decode("utf-8") if isinstance(raw, bytes) else raw
        size = len(message.encode("utf-8"))
    except (UnicodeDecodeError, UnicodeEncodeError) as exc:
        raise CLIError("message stdin is not valid UTF-8; no message was sent") from exc
    if size > MESSAGE_STDIN_MAX_BYTES or len(message) > MESSAGE_STDIN_MAX_CHARS:
        raise CLIError("message stdin is too large; no message was sent")
    if "\x00" in message or not message.strip():
        raise CLIError("message stdin must contain nonempty text; no message was sent")
    return message


def add_message_arguments(command: argparse.ArgumentParser) -> None:
    command.epilog = (
        "Preserve normal word spacing, punctuation, and paragraph breaks in message bodies; "
        "keep technical summaries concise without concatenating words or numbers."
    )
    body = command.add_mutually_exclusive_group(required=True)
    body.add_argument("--message")
    body.add_argument("--message-stdin", action="store_true", help="read the message body from stdin")


def add_attach_argument(command: argparse.ArgumentParser) -> None:
    command.add_argument("--attach", action="append", default=[], metavar="/abs/path",
                         help="attach a file of any type (repeatable); async_route_v1 routes only")


def parser() -> argparse.ArgumentParser:
    root = argparse.ArgumentParser(
        description="Contact an eligible chat on this AgentsDock server.",
        allow_abbrev=False,
    )
    root.add_argument(
        "--authority-file",
        help=(
            "mode-0600 per-run authority file; defaults to the live provider "
            "environment"
        ),
    )
    commands = root.add_subparsers(dest="command", required=True)
    list_command = commands.add_parser(
        "list",
        help="list one page of eligible same-server chats for this live run",
        allow_abbrev=False,
    )
    list_command.add_argument(
        "--cursor",
        help="continue listing with the previous response's non-null next_cursor",
    )
    list_command.set_defaults(handler=list_routes)
    inbox_command = commands.add_parser(
        "inbox", help="list pending senders without reading or running their messages", allow_abbrev=False,
    )
    inbox_command.add_argument("--cursor", help="opaque next_cursor from the previous sender page")
    inbox_command.set_defaults(handler=inbox)
    read_command = commands.add_parser(
        "read", help="explicitly read and claim one sender's pending messages; never automatically reply", allow_abbrev=False,
    )
    read_command.add_argument("--sender", required=True)
    read_command.add_argument("--request-id", required=True, help="stable 8 to 128 character receipt ID; reuse exactly on retry")
    read_command.add_argument("--cursor", type=inbox_sequence, default=0)
    read_command.add_argument("--limit", type=int, choices=range(1, 26), default=25)
    read_command.set_defaults(handler=read_inbox)
    title_command = commands.add_parser(
        "title",
        help="name this chat after its task; with --route, name the chat behind that instruction route",
        allow_abbrev=False,
    )
    title_command.add_argument("--route", help="route_id from chats list; omit to name this chat")
    title_command.add_argument("title", help=f"the new title; whitespace is collapsed, at most {TITLE_MAX_CHARS} characters")
    title_command.set_defaults(handler=set_title)
    # The chat list's menu, minus Rename (title), Share and Open in split view.
    for name, help_text in (
        ("mark-read", "mark this chat, or the chat behind --route, as read"),
        ("mark-unread", "mark this chat, or the chat behind --route, as unread"),
        ("pin", "pin this chat, or the chat behind --route, in the chat list"),
        ("unpin", "unpin this chat, or the chat behind --route"),
        ("move", "move this chat, or the chat behind --route, into a folder of the chat list"),
        ("archive", "archive the chat behind --route; only when the user asks or on a handover_and_archive route after handover"),
        ("unarchive", "unarchive this chat, or the chat behind --route"),
        ("fork", "fork this chat, or the chat behind --route, into a new chat with its history"),
        ("reload-history", "reload the history of the idle chat behind --route from its provider transcript"),
        ("export", "export this chat, or the chat behind --route, as a file attached to this chat; only when the user asks"),
        ("delete", "delete the chat behind --route and stop its run; only when the user asks"),
    ):
        menu_command = commands.add_parser(name, help=help_text, allow_abbrev=False)
        if name in {"archive", "reload-history", "delete"}:
            menu_command.add_argument("--route", required=True, help="route_id from chats list; required: a chat cannot do this to itself while its turn runs")
        else:
            menu_command.add_argument("--route", help="route_id from chats list; omit for this chat")
        if name == "move":
            menu_command.add_argument("folder", help="the folder's name; a new name makes a new folder")
        if name == "export":
            menu_command.add_argument("--format", choices=["markdown", "html", "jsonl"], default="markdown")
        menu_command.set_defaults(handler=chat_action)
    new_command = commands.add_parser(
        "new",
        help=("create a new agent chat paired with this one and return its route; only when the user's own "
              "message asks for new agent chats"),
        allow_abbrev=False,
    )
    new_command.add_argument("title", help=(f"the new chat's title, at most {TITLE_MAX_CHARS} characters; one per chat: "
                                            "a title repeated in the same turn returns the chat already made"))
    new_command.add_argument("--backend", help="the agent, such as claude or codex; defaults to this chat's")
    new_command.add_argument("--model", help="defaults to this chat's when the agent is the same")
    new_command.add_argument("--effort", help=("reasoning effort; defaults to this chat's when the agent is the same "
                                               "and the model supports it"))
    new_command.add_argument("--cwd", help="an existing working directory, relative to this chat's; defaults to this chat's")
    new_command.add_argument("--folder", help="the chat list folder; defaults to this chat's")
    new_command.set_defaults(handler=new_chat)
    command = commands.add_parser(
        "send",
        help="send one authorized instruction",
        allow_abbrev=False,
    )
    send_destination = command.add_mutually_exclusive_group(required=True)
    send_destination.add_argument("--route")
    send_destination.add_argument("--target")
    add_message_arguments(command)
    add_attach_argument(command)
    command.add_argument("--idempotency-key")
    command.add_argument("--mode", choices=["async_route_v1"])
    command.add_argument("--reply-to", help="exact received message ID; asynchronous routes only")
    command.set_defaults(handler=send)
    ask_command = commands.add_parser(
        "ask",
        help=("send one request; async_route_v1 returns a durable delivery receipt without waiting for a reply; "
              "legacy routes wait until answered or stopped"),
        allow_abbrev=False,
    )
    ask_destination = ask_command.add_mutually_exclusive_group(required=True)
    ask_destination.add_argument("--route")
    ask_destination.add_argument("--target")
    add_message_arguments(ask_command)
    add_attach_argument(ask_command)
    ask_command.add_argument("--idempotency-key")
    ask_command.add_argument("--mode", choices=["async_route_v1"])
    ask_command.add_argument("--reply-to", help="exact received message ID; asynchronous routes only")
    ask_command.add_argument(
        "--async-response",
        action="store_true",
        help=(
            "return after durable send and receive the peer reply in a later "
            "turn (required for secure-peer routes)"
        ),
    )
    ask_command.add_argument(
        "--timeout-seconds",
        type=int,
        choices=range(1, 3601),
        default=LIVE_RESPONSE_HEARTBEAT_SECONDS,
        help=(
            "deprecated compatibility value; live same-server waits have no "
            "response deadline"
        ),
    )
    ask_command.set_defaults(handler=ask)
    response_command = commands.add_parser(
        "respond",
        help="respond to the exact inbound exchange leg",
        allow_abbrev=False,
    )
    response_command.add_argument("--exchange", required=True)
    response_command.add_argument("--inbound-leg", required=True)
    add_message_arguments(response_command)
    response_command.add_argument("--request-response", action="store_true")
    response_command.add_argument(
        "--async-response",
        action="store_true",
        help=(
            "with --request-response, receive the peer reply in a later turn "
            "instead of waiting on this provider call"
        ),
    )
    response_command.add_argument("--idempotency-key")
    response_command.add_argument(
        "--timeout-seconds",
        type=int,
        choices=range(1, 3601),
        default=LIVE_RESPONSE_HEARTBEAT_SECONDS,
        help=(
            "deprecated compatibility value; live same-server waits have no "
            "response deadline"
        ),
    )
    response_command.set_defaults(handler=respond)
    current_response_command = commands.add_parser(
        "respond-current",
        help="respond using this run's current inbound reply grant",
        allow_abbrev=False,
    )
    add_message_arguments(current_response_command)
    add_attach_argument(current_response_command)
    current_response_command.add_argument(
        "--request-response",
        action="store_true",
    )
    current_response_command.add_argument("--idempotency-key")
    current_response_command.add_argument(
        "--timeout-seconds",
        type=int,
        choices=range(1, 3601),
        default=LIVE_RESPONSE_HEARTBEAT_SECONDS,
        help=(
            "deprecated compatibility value; live same-server waits have no "
            "response deadline"
        ),
    )
    current_response_command.set_defaults(handler=respond_current)
    wait_command = commands.add_parser(
        "wait",
        help=(
            "observe one bounded foreground slice of a pending same-server "
            "request"
        ),
        allow_abbrev=False,
    )
    wait_command.add_argument("--exchange", required=True)
    wait_command.add_argument("--inbound-leg", required=True)
    wait_command.add_argument("--lease", required=True)
    wait_command.add_argument(
        "--timeout-seconds",
        type=int,
        choices=range(1, 3601),
        default=LIVE_RESPONSE_HEARTBEAT_SECONDS,
        help=(
            "bounded transport slice only; repeat wait after every pending "
            "receipt"
        ),
    )
    wait_command.set_defaults(handler=wait)
    return root


def main(argv: list[str] | None = None) -> int:
    previous_authority_file = os.environ.get(
        "AGENTSDOCK_PROVIDER_AUTHORITY_FILE"
    )
    try:
        args = parser().parse_args(argv)
        if getattr(args, "message_stdin", False):
            args.message = read_message_stdin()
        selected_authority = selected_authority_path(args.authority_file)
        os.environ["AGENTSDOCK_PROVIDER_AUTHORITY_FILE"] = str(
            selected_authority
        )
        result = args.handler(args)
        print(json.dumps(result, ensure_ascii=False))
        # A retryable live-response transport failure is structured so the
        # caller retains its exact lease, but it is not a successful pending
        # observation.  Exit nonzero after printing the receipt so automation
        # cannot silently treat network ambiguity as server-owned waiting.
        return 2 if result.get("transport_error") is True else 0
    except CLIError as exc:
        print(f"agentsdock-chats: {exc}", file=sys.stderr)
        return 2
    finally:
        if previous_authority_file is None:
            os.environ.pop("AGENTSDOCK_PROVIDER_AUTHORITY_FILE", None)
        else:
            os.environ[
                "AGENTSDOCK_PROVIDER_AUTHORITY_FILE"
            ] = previous_authority_file


if __name__ == "__main__":
    raise SystemExit(main())
