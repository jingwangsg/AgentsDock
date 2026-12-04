"""Cross-server chat mail: the hub relays only what its pair registry links."""
import asyncio
import json
import sqlite3
import tempfile
import time
import unittest
from contextlib import suppress
from datetime import datetime, timedelta, timezone
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

import httpx

import agent_server
import chat_mailbox
import cross_server_mail as xs

PAIR = "pair_" + "1" * 32
HUB_ROUTE = "route_" + "a" * 32
REMOTE_ROUTE = "route_" + "b" * 32
MESSAGE = "handoff_" + "c" * 32
TOKEN = "t" * 32


def ledger() -> sqlite3.Connection:
    connection = sqlite3.connect(":memory:")
    connection.row_factory = sqlite3.Row
    connection.execute("""CREATE TABLE cross_chat_envelopes (
        id TEXT PRIMARY KEY, kind TEXT NOT NULL, source_session_id TEXT NOT NULL, source_run_id TEXT NOT NULL,
        target_session_id TEXT NOT NULL, action TEXT NOT NULL, body TEXT NOT NULL DEFAULT '',
        source_user_instruction TEXT NOT NULL DEFAULT '', idempotency_key TEXT NOT NULL,
        authorization_kind TEXT NOT NULL DEFAULT 'explicit_prompt', authorization_route_id TEXT,
        authorization_pair_id TEXT NOT NULL DEFAULT '', status TEXT NOT NULL, target_run_id TEXT,
        delivery_mode TEXT NOT NULL DEFAULT '', reply_to_message_id TEXT, target_body TEXT,
        message_revision INTEGER NOT NULL DEFAULT 0, source_user_delegation_action TEXT NOT NULL DEFAULT '',
        created_at TEXT NOT NULL DEFAULT '', attachments_json TEXT)""")
    chat_mailbox.initialize(connection)
    xs.initialize(connection)
    return connection


def mail(**overrides) -> dict:
    return {
        "id": MESSAGE, "message_id": MESSAGE, "kind": "mail", "pair_id": PAIR, "route_id": HUB_ROUTE,
        "source_session_id": "sess_hub", "source_title": "Hub chat", "source_run_id": "run_1",
        "idempotency_key": "key-00001", "target_server_identity": "srv-remote", "target_session_id": "sess_remote",
        "body": "Which features need to come back?", "reply_to_message_id": None, **overrides,
    }


class StorageTests(unittest.TestCase):
    def setUp(self) -> None:
        self.db = ledger()

    def test_a_route_install_is_idempotent_and_gets_the_next_free_alias(self) -> None:
        route = {"route_id": HUB_ROUTE, "pair_id": PAIR, "session_id": "sess_hub", "peer_server_identity": "srv-remote",
                 "peer_server_name": "osmo_dev_l40", "peer_session_id": "sess_remote", "peer_title": "Launch"}
        first = xs.install_route(self.db, route)
        self.assertEqual(first["alias"], "remote1")
        self.assertEqual(xs.install_route(self.db, route)["created_at"], first["created_at"])
        with self.assertRaises(xs.Refused):
            xs.install_route(self.db, {**route, "route_id": REMOTE_ROUTE})
        other = xs.install_route(self.db, {**route, "route_id": REMOTE_ROUTE, "pair_id": "pair_" + "2" * 32})
        self.assertEqual(other["alias"], "remote2")
        # Pairing again refreshes the peer's label, which delegation matches against.
        renamed = xs.install_route(self.db, {**route, "peer_title": "Launch v2", "peer_server_name": "osmo_dev_h100"})
        self.assertEqual((renamed["peer_title"], renamed["peer_server_name"]), ("Launch v2", "osmo_dev_h100"))
        self.assertEqual(xs.routes(self.db)[0]["peer_title"], "Launch v2")

    def test_a_retried_send_returns_the_first_message_and_a_reused_key_with_new_text_is_refused(self) -> None:
        item, created = xs.enqueue(self.db, mail())
        self.assertTrue(created)
        again, created = xs.enqueue(self.db, mail())
        self.assertFalse(created)
        self.assertEqual(again["id"], item["id"])
        with self.assertRaises(xs.Refused):
            xs.enqueue(self.db, mail(body="different"))

    def test_a_retry_waits_until_due_and_a_result_is_recorded_once(self) -> None:
        xs.enqueue(self.db, mail())
        now = xs.now_iso()
        self.assertEqual([row["id"] for row in xs.due_outbox(self.db, now)], [MESSAGE])
        self.assertIsNone(xs.record_result(self.db, MESSAGE, "pending", error="unreachable", retry_after=60))
        self.assertEqual(xs.due_outbox(self.db, now), [])
        self.assertGreater(xs.next_due_at(self.db), now)
        self.assertEqual(xs.record_result(self.db, MESSAGE, "delivered")["state"], "delivered")
        self.assertIsNone(xs.record_result(self.db, MESSAGE, "failed", error="late"))
        self.assertIsNone(xs.next_due_at(self.db))

    def test_a_servers_own_relay_takes_only_mail_of_pairs_it_created(self) -> None:
        xs.enqueue(self.db, mail())
        now = xs.now_iso()
        self.assertEqual(xs.due_outbox(self.db, now, paired_here=True), [])
        self.assertIsNone(xs.next_due_at(self.db, paired_here=True))
        xs.put_pair(self.db, {"pair_id": PAIR, "a_server_identity": "srv-hub", "a_session_id": "sess_hub",
                              "a_route_id": HUB_ROUTE, "b_server_identity": "srv-remote",
                              "b_session_id": "sess_remote", "b_route_id": REMOTE_ROUTE})
        self.assertEqual([row["id"] for row in xs.due_outbox(self.db, now, paired_here=True)], [MESSAGE])

    def test_items_a_hub_skips_are_left_out_of_its_reads_only(self) -> None:
        other = "handoff_" + "d" * 32
        xs.enqueue(self.db, mail())
        xs.enqueue(self.db, mail(id=other, message_id=other, idempotency_key="key-00002"))
        now = xs.now_iso()
        self.assertEqual([row["id"] for row in xs.due_outbox(self.db, now, skipped=[MESSAGE])], [other])
        # A skipped item that is due must not count as due, or the long poll would wake at once.
        self.assertIsNone(xs.next_due_at(self.db, skipped=[MESSAGE, other]))
        self.assertEqual({row["id"] for row in xs.due_outbox(self.db, now)}, {MESSAGE, other})

    def test_attachment_metadata_is_kept_and_hidden_from_a_hub_that_predates_it(self) -> None:
        attachment = {"filename": "data.bin", "size": 3, "sha256": "0" * 64, "content_type": "application/octet-stream"}
        xs.enqueue(self.db, mail(attachments=[attachment]))
        now = xs.now_iso()
        self.assertEqual([row["attachments"] for row in xs.due_outbox(self.db, now)], [[attachment]])
        self.assertEqual(xs.outbox_item(self.db, MESSAGE)["attachments"], [attachment])
        self.assertEqual(xs.due_outbox(self.db, now, with_attachments=False), [])
        self.assertIsNone(xs.next_due_at(self.db, with_attachments=False))
        text_only_id = "handoff_" + "d" * 32
        xs.enqueue(self.db, mail(id=text_only_id, message_id=text_only_id, idempotency_key="key-00002"))
        self.assertEqual([row["id"] for row in xs.due_outbox(self.db, xs.now_iso(), with_attachments=False)],
                         [text_only_id])
        self.assertIsNone(xs.outbox_item(self.db, "handoff_" + "e" * 32))

    def test_a_newer_title_for_the_same_chat_replaces_one_still_waiting(self) -> None:
        # The first waits for a retry (its target server was unreachable); delivered after the second, it would win.
        first, second, elsewhere = ("title_" + letter * 32 for letter in "def")
        other_route = "route_" + "9" * 32
        xs.enqueue(self.db, mail())
        xs.enqueue(self.db, mail(id=first, message_id=first, kind="title", idempotency_key=first, body="Triage flaky tests"))
        xs.enqueue(self.db, mail(id=elsewhere, message_id=elsewhere, kind="title", idempotency_key=elsewhere,
                                 route_id=other_route, body="Another chat"))
        xs.enqueue(self.db, mail(id=second, message_id=second, kind="title", idempotency_key=second, body="Fix the login bug"))
        states = {row["id"]: (row["state"], row["error"]) for row in self.db.execute("SELECT id, state, error FROM cross_server_outbox")}
        self.assertEqual(states, {MESSAGE: ("pending", None), first: ("failed", "replaced by a newer title"),
                                  elsewhere: ("pending", None), second: ("pending", None)})

    def test_an_outbox_from_before_titles_is_rebuilt_with_its_rows(self) -> None:
        # SQLite cannot alter a CHECK: a table that accepts 'mail' and 'read' only refuses a title.
        for with_attachments in (True, False):
            with self.subTest(with_attachments=with_attachments):
                db = sqlite3.connect(":memory:")
                self.addCleanup(db.close)
                db.row_factory = sqlite3.Row
                db.execute("""CREATE TABLE cross_server_outbox (
                    id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK(kind IN ('mail','read')),
                    pair_id TEXT NOT NULL, route_id TEXT NOT NULL,
                    source_session_id TEXT NOT NULL, source_title TEXT NOT NULL,
                    source_run_id TEXT NOT NULL, idempotency_key TEXT NOT NULL,
                    target_server_identity TEXT NOT NULL, target_session_id TEXT NOT NULL,
                    body TEXT NOT NULL, reply_to_message_id TEXT, message_id TEXT NOT NULL,
                    source_user_instruction TEXT NOT NULL DEFAULT '', source_user_delegation_action TEXT NOT NULL DEFAULT '',
                    created_at TEXT NOT NULL, next_attempt_at TEXT NOT NULL,
                    attempts INTEGER NOT NULL DEFAULT 0,
                    state TEXT NOT NULL CHECK(state IN ('pending','delivered','failed')),
                    error TEXT, finished_at TEXT, read_at TEXT""" + (", attachments_json TEXT" if with_attachments else "") + """,
                    UNIQUE(source_run_id, idempotency_key))""")
                db.execute("CREATE INDEX cross_server_outbox_due ON cross_server_outbox(state, next_attempt_at)")
                db.execute("""INSERT INTO cross_server_outbox (id, kind, pair_id, route_id, source_session_id, source_title,
                    source_run_id, idempotency_key, target_server_identity, target_session_id, body, message_id, created_at,
                    next_attempt_at, attempts, state) VALUES (?, 'mail', ?, ?, 'sess_hub', 'Hub chat', 'run_0', 'key-00000',
                    'srv-remote', 'sess_remote', 'kept', ?, '2026-11-01T00:00:00Z', '2026-11-01T00:00:00Z', 3, 'pending')""",
                           (MESSAGE, PAIR, HUB_ROUTE, MESSAGE))
                xs.initialize(db)
                xs.initialize(db)  # a second start changes nothing
                [row] = xs.due_outbox(db, xs.now_iso())
                self.assertEqual((row["id"], row["body"], row["attempts"], row["attachments"]), (MESSAGE, "kept", 3, []))
                item_id = "title_" + "d" * 32
                xs.enqueue(db, mail(id=item_id, message_id=item_id, kind="title", idempotency_key=item_id, body="Triage flaky tests"))
                self.assertEqual({row["kind"] for row in xs.due_outbox(db, xs.now_iso())}, {"mail", "title"})
                tables = {row["name"]: row["tbl_name"] for row in db.execute("SELECT name, tbl_name FROM sqlite_master")}
                self.assertNotIn("cross_server_outbox_before_titles", tables)
                self.assertEqual(tables["cross_server_outbox_due"], "cross_server_outbox")

    def test_removing_a_pair_fails_its_undelivered_mail(self) -> None:
        xs.install_route(self.db, {"route_id": HUB_ROUTE, "pair_id": PAIR, "session_id": "sess_hub",
                                   "peer_server_identity": "srv-remote", "peer_server_name": "",
                                   "peer_session_id": "sess_remote", "peer_title": "Launch"})
        xs.enqueue(self.db, mail())
        removed, failed = xs.delete_pair_routes(self.db, PAIR)
        self.assertEqual([route["route_id"] for route in removed], [HUB_ROUTE])
        self.assertEqual([row["id"] for row in failed], [MESSAGE])
        self.assertEqual(xs.due_outbox(self.db, xs.now_iso()), [])

    def test_a_read_receipt_marks_sent_mail_once_and_refuses_unknown_mail(self) -> None:
        xs.enqueue(self.db, mail())
        self.assertEqual(xs.mark_read(self.db, MESSAGE, "2026-10-11T00:00:00Z")["read_at"], "2026-10-11T00:00:00Z")
        self.assertIsNone(xs.mark_read(self.db, MESSAGE, "2026-10-11T00:01:00Z"))
        with self.assertRaises(xs.Refused):
            xs.mark_read(self.db, "handoff_" + "d" * 32, "2026-10-11T00:00:00Z")

    def test_a_reply_from_another_server_may_reference_mail_this_server_sent(self) -> None:
        xs.enqueue(self.db, mail())
        reply = "handoff_" + "e" * 32
        self.db.execute("""INSERT INTO cross_chat_envelopes (id, kind, source_session_id, source_run_id,
            target_session_id, action, body, idempotency_key, authorization_kind, authorization_route_id,
            authorization_pair_id, status, delivery_mode, reply_to_message_id)
            VALUES (?, 'instruction', 'srv-remote/sess_remote', 'run_r', 'sess_hub', 'instruction', 'Answer',
                    'key-r', 'configured_route', ?, ?, 'stored', 'mailbox', ?)""", (reply, HUB_ROUTE, PAIR, MESSAGE))
        stored = chat_mailbox.store_message(self.db, reply, now=xs.now_iso(), in_reply_to_message_id=MESSAGE)
        self.assertEqual(stored["in_reply_to_message_id"], MESSAGE)

    def test_a_reply_to_mail_sent_to_a_different_chat_is_refused(self) -> None:
        xs.enqueue(self.db, mail(target_session_id="sess_other"))
        reply = "handoff_" + "e" * 32
        self.db.execute("""INSERT INTO cross_chat_envelopes (id, kind, source_session_id, source_run_id,
            target_session_id, action, body, idempotency_key, authorization_kind, authorization_route_id,
            authorization_pair_id, status, delivery_mode, reply_to_message_id)
            VALUES (?, 'instruction', 'srv-remote/sess_remote', 'run_r', 'sess_hub', 'instruction', 'Answer',
                    'key-r', 'configured_route', ?, ?, 'stored', 'mailbox', ?)""", (reply, HUB_ROUTE, PAIR, MESSAGE))
        with self.assertRaises(chat_mailbox.MailboxConflict):
            chat_mailbox.store_message(self.db, reply, now=xs.now_iso(), in_reply_to_message_id=MESSAGE)


class FakeEnd(xs.End):
    def __init__(self, identity: str, name: str = "", *, refuse: str = "", down: bool = False) -> None:
        self.identity = identity
        self.name = name
        self.refuse = refuse
        self.down = down
        self.results: list[tuple] = []
        self.delivered: list[tuple] = []
        self.receipts: list[dict] = []
        self.calls: list[str] = []  # transfers and deliveries in order
        self.snapshot_missing = False
        self.server = identity  # what the relay probes again

    async def record_result(self, item_id: str, state: str, error: str = "", retry_after: float = 0.0,
                            hub: str = "") -> None:
        self.results.append((item_id, state, error, retry_after) + ((hub,) if hub else ()))

    async def deliver(self, item: dict, source_identity: str, source_name: str) -> None:
        if self.down:
            raise ConnectionError("tunnel down")
        if self.refuse:
            raise xs.Refused(self.refuse)
        self.delivered.append((item["message_id"], source_identity, source_name))
        self.calls.append("deliver")

    async def attachment(self, item: dict, index: int, folder: Path) -> Path:
        if self.snapshot_missing:
            raise xs.Refused("The sending server no longer has this attachment.")
        path = folder / str(index)
        path.write_text(item["attachments"][index]["filename"])
        return path

    async def put_attachment(self, item: dict, index: int, path: Path) -> None:
        if self.down:
            raise ConnectionError("tunnel down")
        self.calls.append(f"put {index} {path.read_text()}")

    async def receipt(self, item: dict) -> None:
        if self.down:
            raise ConnectionError("tunnel down")
        self.receipts.append(item)

    async def set_title(self, item: dict, source_identity: str) -> None:
        if self.refuse:
            raise xs.Refused(self.refuse)
        self.calls.append(f"title of {item['target_session_id']}: {item['body']!r} from {source_identity}")


class RelayRoutingTests(unittest.IsolatedAsyncioTestCase):
    def relay(self, pair: dict | None, remote: FakeEnd, *, remote_health: dict | None = None) -> tuple[xs.Relay, FakeEnd]:
        hub = FakeEnd("srv-hub")

        async def ledger(name: str, *args):
            self.assertEqual(name, "get_pair")
            return pair

        async def probe_health(server):
            return remote_health

        relay = xs.Relay(local=hub, remotes=SimpleNamespace(probe_health=probe_health), ledger=ledger)
        relay.remote_ends = {"r1": remote}
        return relay, hub

    PAIR_ROW = {"pair_id": PAIR, "a_server_identity": "srv-hub", "a_session_id": "sess_hub",
                "b_server_identity": "srv-remote", "b_session_id": "sess_remote"}

    def item(self, **overrides) -> dict:
        return {**mail(), "created_at": xs.now_iso(), "attempts": 0, **overrides}

    async def test_paired_mail_is_delivered_with_the_source_server_named_by_the_hub(self) -> None:
        remote = FakeEnd("srv-remote", "osmo_dev_l40")
        relay, hub = self.relay(self.PAIR_ROW, remote)
        await relay._route(hub, self.item(), set())
        self.assertEqual(remote.delivered, [(MESSAGE, "srv-hub", "")])
        self.assertEqual(hub.results, [(MESSAGE, "delivered", "", 0.0)])

    async def test_a_remote_cannot_claim_to_be_another_chat_of_the_pair(self) -> None:
        # The source server is the end the hub read the item from, never a field of the item.
        remote = FakeEnd("srv-remote")
        relay, hub = self.relay(self.PAIR_ROW, remote)
        await relay._route(remote, self.item(source_session_id="sess_hub", target_server_identity="srv-hub"), set())
        self.assertEqual(hub.delivered, [])
        self.assertEqual(remote.results, [(MESSAGE, "pending", "this hub has no such chat pair", 300.0, "srv-hub")])

    async def test_an_unknown_pair_waits_for_another_hub_then_fails_after_a_day(self) -> None:
        remote = FakeEnd("srv-remote")
        relay, hub = self.relay(None, remote)
        await relay._route(hub, self.item(), set())
        old = (datetime.now(timezone.utc) - timedelta(hours=25)).isoformat()
        await relay._route(hub, self.item(created_at=old), set())
        # The pending result names this hub, so only this hub's reads skip the item.
        self.assertEqual(hub.results, [(MESSAGE, "pending", "this hub has no such chat pair", 300.0, "srv-hub"),
                                       (MESSAGE, "failed", "No hub delivered this message within 24 hours.", 0.0)])
        self.assertEqual(remote.delivered, [])

    async def test_a_refusal_fails_at_once_and_an_unreachable_target_is_retried_with_backoff(self) -> None:
        relay, hub = self.relay(self.PAIR_ROW, FakeEnd("srv-remote", refuse="chat was not found"))
        await relay._route(hub, self.item(), set())
        self.assertEqual(hub.results, [(MESSAGE, "failed", "chat was not found", 0.0)])

        relay, hub = self.relay(self.PAIR_ROW, FakeEnd("srv-remote", down=True))
        await relay._route(hub, self.item(attempts=2), set())
        self.assertEqual(hub.results, [(MESSAGE, "pending", "tunnel down", 60.0)])

    async def test_one_failure_spares_the_rest_of_the_batch_a_call_to_the_same_target(self) -> None:
        remote = FakeEnd("srv-remote", down=True)
        relay, hub = self.relay(self.PAIR_ROW, remote)
        unreachable: set[str] = set()
        await relay._route(hub, self.item(), unreachable)
        remote.down = False
        await relay._route(hub, self.item(id="handoff_" + "f" * 32, message_id="handoff_" + "f" * 32), unreachable)
        self.assertEqual(remote.delivered, [])
        self.assertEqual([result[1] for result in hub.results], ["pending", "pending"])

    async def test_a_remote_reporting_this_servers_identity_is_not_relayed_to(self) -> None:
        class Server:
            def __init__(self, server_id: str) -> None:
                self.id = server_id
                self.name = server_id

        class Remotes:
            servers = {"r-spoof": Server("r-spoof"), "r-ok": Server("r-ok")}
            http = None

            async def probe_health(self, server):
                identity = "srv-hub" if server.id == "r-spoof" else "srv-remote"
                return {"server_identity": identity, "capabilities": {xs.CAPABILITY: {"available": True}},
                        "default_cwd": "/home/remote"}

        relay = xs.Relay(local=FakeEnd("srv-hub"), remotes=Remotes(), ledger=None)
        await relay.refresh()
        self.assertEqual(set(relay.remote_ends), {"r-ok"})
        self.assertIs(relay.ends()["srv-hub"], relay.local)
        # A remote that does not advertise attachments predates them.
        self.assertFalse(relay.remote_ends["r-ok"].accepts_attachments)
        # The hub's chat list gives it as that server's default directory.
        self.assertEqual(relay.remote_ends["r-ok"].default_cwd, "/home/remote")

    ATTACHMENTS = [{"filename": name, "size": 1, "sha256": "0" * 64, "content_type": "text/plain"}
                   for name in ("first.txt", "second.txt")]

    async def test_attachments_reach_the_target_before_their_message(self) -> None:
        remote = FakeEnd("srv-remote")
        relay, hub = self.relay(self.PAIR_ROW, remote)
        await relay._route(hub, self.item(attachments=self.ATTACHMENTS), set())
        self.assertEqual(remote.calls, ["put 0 first.txt", "put 1 second.txt", "deliver"])
        self.assertEqual(hub.results, [(MESSAGE, "delivered", "", 0.0)])

    async def test_a_target_that_predates_attachments_fails_the_message_at_once(self) -> None:
        remote = FakeEnd("srv-remote")
        remote.accepts_attachments = False
        relay, hub = self.relay(self.PAIR_ROW, remote, remote_health={"capabilities": {xs.CAPABILITY: {"available": True}}})
        await relay._route(hub, self.item(attachments=self.ATTACHMENTS), set())
        await relay._route(hub, self.item(id="handoff_" + "f" * 32, message_id="handoff_" + "f" * 32), set())
        self.assertEqual(remote.calls, ["deliver"])  # mail without attachments still goes through
        self.assertEqual([result[1] for result in hub.results], ["failed", "delivered"])
        self.assertIn("update it", hub.results[0][2])

    async def test_a_target_updated_since_its_first_probe_gets_the_files(self) -> None:
        remote = FakeEnd("srv-remote")
        remote.accepts_attachments = False
        health = {"capabilities": {xs.CAPABILITY: {"available": True, "attachments": True}}}
        relay, hub = self.relay(self.PAIR_ROW, remote, remote_health=health)
        await relay._route(hub, self.item(attachments=self.ATTACHMENTS), set())
        self.assertEqual(remote.calls, ["put 0 first.txt", "put 1 second.txt", "deliver"])
        self.assertTrue(remote.accepts_attachments)

    async def test_text_mail_from_a_source_that_predates_attachments_lists_none(self) -> None:
        sent: list[dict] = []

        class Http:
            async def request(self, method, url, **kwargs):
                sent.append(kwargs["json"])
                return SimpleNamespace(status_code=200, json=lambda: {"ok": True}, raise_for_status=lambda: None)

        end = xs.RemoteEnd(Http(), SimpleNamespace(name="remote", local_port=1, token="t" * 32), "srv-remote")
        item = {key: value for key, value in self.item().items() if key != "attachments"}
        await end.deliver(item, "srv-hub", "")
        self.assertEqual(sent[0]["attachments"], [])
        self.assertEqual(json.loads(json.dumps(sent[0]))["body"], item["body"])

    async def test_a_lost_snapshot_fails_and_a_failed_upload_is_retried(self) -> None:
        remote = FakeEnd("srv-remote")
        relay, hub = self.relay(self.PAIR_ROW, remote)
        hub.snapshot_missing = True
        await relay._route(hub, self.item(attachments=self.ATTACHMENTS), set())
        self.assertEqual(hub.results[-1][:2], (MESSAGE, "failed"))
        hub.snapshot_missing, remote.down = False, True
        await relay._route(hub, self.item(attachments=self.ATTACHMENTS), set())
        self.assertEqual(hub.results[-1], (MESSAGE, "pending", "tunnel down", 15.0))
        self.assertEqual(remote.delivered, [])

    async def test_a_read_receipt_goes_back_to_the_sender(self) -> None:
        remote = FakeEnd("srv-remote")
        relay, hub = self.relay(self.PAIR_ROW, remote)
        await relay._route(hub, self.item(id="read_" + "c" * 32, kind="read", body=""), set())
        self.assertEqual([receipt["message_id"] for receipt in remote.receipts], [MESSAGE])
        self.assertEqual(hub.results, [("read_" + "c" * 32, "delivered", "", 0.0)])


    async def test_a_title_goes_to_the_target_server_and_a_refusal_or_a_day_fails_it(self) -> None:
        item_id = "title_" + "d" * 32
        remote = FakeEnd("srv-remote")
        relay, hub = self.relay(self.PAIR_ROW, remote)
        await relay._route(hub, self.item(id=item_id, message_id=item_id, kind="title", body="Triage flaky tests"), set())
        self.assertEqual(remote.calls, ["title of sess_remote: 'Triage flaky tests' from srv-hub"])
        self.assertEqual((remote.delivered, remote.receipts), ([], []))
        self.assertEqual(hub.results, [(item_id, "delivered", "", 0.0)])
        # A target server that predates titles answers 404, which is such a refusal.
        relay, hub = self.relay(self.PAIR_ROW, FakeEnd("srv-remote", refuse="Not Found"))
        await relay._route(hub, self.item(id=item_id, message_id=item_id, kind="title", body="Triage flaky tests"), set())
        self.assertEqual(hub.results, [(item_id, "failed", "Not Found", 0.0)])
        # Mail a day late is still delivered; a title that old would replace whatever the chat was named since.
        day_old = (datetime.now(timezone.utc) - timedelta(hours=25)).isoformat().replace("+00:00", "Z")
        relay, hub = self.relay(self.PAIR_ROW, remote)
        await relay._route(hub, self.item(id=item_id, message_id=item_id, kind="title", body="Stale", created_at=day_old), set())
        await relay._route(hub, self.item(created_at=day_old), set())
        self.assertEqual(hub.results, [(item_id, "failed", "No hub delivered this title within 24 hours.", 0.0),
                                       (MESSAGE, "delivered", "", 0.0)])
        self.assertEqual(len(remote.calls), 2)  # the first title and the late mail


class SentMailBodyTests(unittest.IsolatedAsyncioTestCase):
    """A message card keeps a preview; the whole body is read from the server the chat is on."""

    async def test_the_sending_server_serves_the_whole_body_of_mail_it_sent_to_another_server(self) -> None:
        db = ledger()
        body = "line of a long handoff\n" * 400          # longer than a card's preview
        xs.enqueue(db, mail(body=body))
        xs.record_result(db, MESSAGE, "delivered")
        xs.mark_read(db, MESSAGE, "2026-11-21T02:12:53Z")
        undelivered = "handoff_" + "d" * 32
        xs.enqueue(db, mail(id=undelivered, message_id=undelivered, idempotency_key="key-00002"))
        xs.record_result(db, undelivered, "failed", error="This chat pair was removed.")
        # The receipt this server sent for mail it read: an outbox row that is no message.
        receipt = "read_" + "e" * 32
        xs.enqueue(db, mail(id=receipt, message_id="handoff_" + "e" * 32, kind="read", body="",
                            idempotency_key="key-00003"))

        class CrossChat:
            async def get(self, envelope_id: str):
                return None                              # mail to another server is not among this server's envelopes

            async def cross_server_call(self, name: str, *args, **kwargs):
                return getattr(xs, name)(db, *args, **kwargs)

        for name, value in (("CROSS_CHAT", CrossChat()), ("AGENT_TOKEN", TOKEN)):
            patcher = patch.object(agent_server, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)
        http = httpx.AsyncClient(transport=httpx.ASGITransport(app=agent_server.app), base_url="http://server",
                                 headers={"X-AgentsDock-Token": TOKEN})
        self.addAsyncCleanup(http.aclose)

        sent = await http.get(f"/api/cross-chat/handoffs/{MESSAGE}")
        self.assertEqual(sent.status_code, 200, sent.text)
        handoff = sent.json()["handoff"]
        self.assertEqual((handoff["body"], handoff["body_chars"]), (body, len(body)))
        self.assertEqual((handoff["id"], handoff["source_session_id"], handoff["target_session_id"]),
                         (MESSAGE, "sess_hub", xs.sender_key("srv-remote", "sess_remote")))
        self.assertEqual((handoff["status"], handoff["inbox_state"], handoff["error"]), ("stored", "read", None))

        failed = (await http.get(f"/api/cross-chat/handoffs/{undelivered}")).json()["handoff"]
        self.assertEqual((failed["status"], failed["inbox_state"], failed["error"]),
                         ("failed", "unread", "This chat pair was removed."))

        for unknown in (receipt, "handoff_" + "f" * 32):
            missing = await http.get(f"/api/cross-chat/handoffs/{unknown}")
            self.assertEqual((missing.status_code, missing.json()["detail"]), (404, "cross-chat handoff was not found"))


class TwoHubOutboxTests(unittest.IsolatedAsyncioTestCase):
    """Two hubs attached one server: each hub's relay reads its outbox through the server's endpoints."""

    async def asyncSetUp(self) -> None:
        self.db = ledger()  # the attached server's ledger
        self.queries: list[str] = []
        # Runs once, after the next next_due_at query and before it returns: a change during a poll's queries.
        self.during_next_due = None
        test = self

        class CrossChat:
            async def cross_server_call(self, name: str, *args, **kwargs):
                test.queries.append(name)
                result = getattr(xs, name)(test.db, *args, **kwargs)
                if name == "next_due_at" and test.during_next_due is not None:
                    during, test.during_next_due = test.during_next_due, None
                    await during()
                return result

        attachments = tempfile.TemporaryDirectory()
        self.addCleanup(attachments.cleanup)
        for name, value in (("CROSS_CHAT", CrossChat()), ("CROSS_SERVER_OUTBOX_CHANGED", asyncio.Event()),
                            ("CROSS_SERVER_OUTBOX_SKIPPED", {}), ("AGENT_TOKEN", TOKEN),
                            ("CROSS_SERVER_ATTACHMENTS_ROOT", Path(attachments.name))):
            patcher = patch.object(agent_server, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)
        self.http = httpx.AsyncClient(transport=httpx.ASGITransport(app=agent_server.app))
        self.addAsyncCleanup(self.http.aclose)
        pair = {"pair_id": PAIR, "a_server_identity": "srv-a", "a_session_id": "sess_a",
                "b_server_identity": "srv-remote", "b_session_id": "sess_remote"}
        # Hub A created the pair; hub B attached the same server and has no pair.
        self.hub_a, self.relay_a, self.remote_a = self.hub("srv-a", pair)
        self.hub_b, self.relay_b, self.remote_b = self.hub("srv-b", None)

    def hub(self, identity: str, pair: dict | None) -> tuple[FakeEnd, xs.Relay, xs.RemoteEnd]:
        async def get_pair(name: str, *args):
            return pair

        local = FakeEnd(identity)
        relay = xs.Relay(local=local, remotes=SimpleNamespace(), ledger=get_pair)
        remote = xs.RemoteEnd(self.http, SimpleNamespace(name="remote", local_port=1, token=TOKEN), "srv-remote",
                              accepts_attachments=True)
        relay.remote_ends = {"r1": remote}
        return local, relay, remote

    def enqueue(self, item_id: str = MESSAGE) -> None:
        xs.enqueue(self.db, mail(id=item_id, message_id=item_id, idempotency_key=f"key-{item_id}",
                                 route_id=REMOTE_ROUTE, source_session_id="sess_remote",
                                 target_server_identity="srv-a", target_session_id="sess_a"))

    async def test_a_hub_without_the_pair_leaves_the_mail_to_the_hub_that_has_it(self) -> None:
        self.enqueue()
        # Hub B reads first and skips the item; only its own reads leave it out afterwards.
        [item] = await self.remote_b.outbox(0, "srv-b")
        await self.relay_b._route(self.remote_b, item, set())
        self.assertEqual(await self.remote_b.outbox(0, "srv-b"), [])
        [item] = await self.remote_a.outbox(0, "srv-a")
        await self.relay_a._route(self.remote_a, item, set())
        self.assertEqual(self.hub_a.delivered, [(MESSAGE, "srv-remote", "remote")])
        row = xs.outbox_item(self.db, MESSAGE)
        self.assertEqual((row["state"], row["attempts"], row["error"]), ("delivered", 0, None))

    async def test_a_hub_that_predates_hub_skipping_still_delays_the_item_for_every_hub(self) -> None:
        self.enqueue()
        [item] = await self.remote_b.outbox(0, "srv-b")
        await self.relay_b._route(self.remote_b, item, set())
        # An older hub sends no `hub`: it reads every due item, and its wait applies to every hub.
        old = {"X-AgentsDock-Token": TOKEN}
        response = await self.http.get("http://127.0.0.1:1/api/admin/cross-server/outbox",
                                       params={"wait": 0, "attachments": True}, headers=old)
        self.assertEqual([item["id"] for item in response.json()["items"]], [MESSAGE])
        response = await self.http.post(f"http://127.0.0.1:1/api/admin/cross-server/outbox/{MESSAGE}/result", headers=old,
                                        json={"state": "pending", "error": "this hub has no such chat pair",
                                              "retry_after": 300})
        self.assertEqual(response.status_code, 200)
        self.assertEqual(await self.remote_a.outbox(0, "srv-a"), [])
        self.assertEqual(xs.outbox_item(self.db, MESSAGE)["attempts"], 1)

    async def test_a_long_poll_returns_new_mail_at_once_and_does_not_spin_on_mail_it_skips(self) -> None:
        polls = [asyncio.create_task(end.outbox(5, hub)) for end, hub in ((self.remote_a, "srv-a"),
                                                                           (self.remote_b, "srv-b"))]
        await asyncio.sleep(0.1)
        self.enqueue()
        started = time.monotonic()
        agent_server.CROSS_SERVER_OUTBOX_CHANGED.set()  # what the send endpoint does after storing the mail
        items_a, items_b = await asyncio.gather(*polls)
        self.assertLess(time.monotonic() - started, 1.0)
        self.assertEqual(([item["id"] for item in items_a], [item["id"] for item in items_b]), ([MESSAGE], [MESSAGE]))
        await self.relay_b._route(self.remote_b, items_b[0], set())
        # The skipped item stays due, but hub B's poll neither returns it nor wakes for it.
        self.queries.clear()
        started = time.monotonic()
        self.assertEqual(await self.remote_b.outbox(1, "srv-b"), [])
        self.assertGreaterEqual(time.monotonic() - started, 0.9)
        self.assertEqual(self.queries, ["due_outbox", "next_due_at", "due_outbox"])  # the last one at the deadline
        self.assertEqual([item["id"] for item in await self.remote_a.outbox(0, "srv-a")], [MESSAGE])

    async def test_mail_stored_during_one_hubs_queries_wakes_its_poll_after_another_hub_took_the_change(self) -> None:
        waiting_a = asyncio.create_task(self.remote_a.outbox(5, "srv-a"))
        await asyncio.sleep(0.1)

        async def mail_arrives() -> None:
            self.enqueue()
            agent_server.CROSS_SERVER_OUTBOX_CHANGED.set()
            # Hub A's poll wakes and starts its next round before hub B's poll begins to wait.
            for _ in range(20):
                await asyncio.sleep(0)

        # Hub B's poll is between its queries and its wait when the mail arrives.
        self.during_next_due = mail_arrives
        started = time.monotonic()
        items_b = await self.remote_b.outbox(3, "srv-b")
        self.assertLess(time.monotonic() - started, 1.0)
        self.assertEqual([item["id"] for item in items_b], [MESSAGE])
        self.assertEqual([item["id"] for item in await waiting_a], [MESSAGE])


class PairLifecycleAndReconcileTests(unittest.IsolatedAsyncioTestCase):
    """Archiving, deleting, or removing a server keeps cross-server routes aligned on both sides."""

    def test_existing_routes_table_migrates_peer_archived_and_delete_session_routes_fails_pending(self) -> None:
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.row_factory = sqlite3.Row
        db.execute("""CREATE TABLE cross_server_routes (
            route_id TEXT PRIMARY KEY, pair_id TEXT NOT NULL, session_id TEXT NOT NULL,
            alias TEXT NOT NULL, peer_server_identity TEXT NOT NULL, peer_server_name TEXT NOT NULL,
            peer_session_id TEXT NOT NULL, peer_title TEXT NOT NULL, created_at TEXT NOT NULL,
            UNIQUE(pair_id, session_id))""")
        db.execute("""INSERT INTO cross_server_routes (route_id, pair_id, session_id, alias,
            peer_server_identity, peer_server_name, peer_session_id, peer_title, created_at)
            VALUES (?, ?, 'sess_hub', 'remote1', 'srv-remote', 'eval', 'sess_remote', 'Eval', '2026-11-01T00:00:00Z')""",
                   (HUB_ROUTE, PAIR))
        xs.initialize(db)
        [migrated] = xs.routes(db)
        self.assertEqual(migrated["peer_archived"], 0)
        updated = xs.install_route(db, {
            "route_id": HUB_ROUTE, "pair_id": PAIR, "session_id": "sess_hub",
            "peer_server_identity": "srv-remote", "peer_server_name": "eval",
            "peer_session_id": "sess_remote", "peer_title": "Eval", "peer_archived": True,
        })
        self.assertEqual(updated["peer_archived"], 1)
        restored = xs.install_route(db, {
            "route_id": HUB_ROUTE, "pair_id": PAIR, "session_id": "sess_hub",
            "peer_server_identity": "srv-remote", "peer_server_name": "eval",
            "peer_session_id": "sess_remote", "peer_title": "Eval", "peer_archived": False,
        })
        self.assertEqual(restored["peer_archived"], 0)
        other_pair = "pair_" + "2" * 32
        other_route = "route_" + "2" * 32
        xs.install_route(db, {
            "route_id": other_route, "pair_id": other_pair, "session_id": "sess_other",
            "peer_server_identity": "srv-remote", "peer_server_name": "eval",
            "peer_session_id": "sess_remote_2", "peer_title": "Other",
        })
        xs.enqueue(db, mail())
        removed, failed = xs.delete_session_routes(db, "sess_hub")
        self.assertEqual([r["route_id"] for r in removed], [HUB_ROUTE])
        self.assertEqual([r["id"] for r in failed], [MESSAGE])
        self.assertEqual(failed[0]["error"], "The sending chat was deleted.")
        self.assertEqual([r["route_id"] for r in xs.routes(db)], [other_route])
        xs.put_pair(db, {
            "pair_id": PAIR, "a_server_identity": "srv-hub", "a_session_id": "sess_hub", "a_route_id": HUB_ROUTE,
            "b_server_identity": "srv-remote", "b_session_id": "sess_remote", "b_route_id": REMOTE_ROUTE,
        })
        self.assertEqual([p["pair_id"] for p in xs.list_pairs(db)], [PAIR])

    def _stateful_end(self, identity: str, name: str, sessions: dict[str, dict], routes: dict[str, dict],
                      *, uninstall_error: bool = False) -> xs.End:
        class StatefulEnd(xs.End):
            def __init__(self) -> None:
                self.identity = identity
                self.name = name
                self.sessions = sessions
                self.routes = routes
                self.installed: list[dict] = []
                self.uninstalled: list[str] = []
                self.delivered: list[str] = []
                self.uninstall_error = uninstall_error
                self.results: list[tuple] = []

            async def record_result(self, item_id: str, state: str, error: str = "", retry_after: float = 0.0,
                                    hub: str = "") -> None:
                self.results.append((item_id, state, error, retry_after))

            async def deliver(self, item: dict, source_identity: str, source_name: str) -> None:
                sess = self.sessions.get(item["target_session_id"])
                if not sess:
                    raise xs.Refused("The receiving chat no longer exists.")
                if sess.get("archived"):
                    raise xs.Refused("The receiving chat is archived.")
                if not any(r.get("pair_id") == item["pair_id"] and r.get("session_id") == item["target_session_id"]
                           for r in self.routes.values()):
                    raise xs.Refused("The receiving chat is not paired with the sender.")
                self.delivered.append(item["id"])

            async def install(self, route: dict) -> None:
                self.installed.append(dict(route))
                self.routes[route["route_id"]] = {
                    **self.routes.get(route["route_id"], {}),
                    **route,
                    "peer_archived": 1 if route.get("peer_archived") else 0,
                }

            async def uninstall(self, pair_id: str) -> None:
                if self.uninstall_error:
                    raise ConnectionError("tunnel dropped during uninstall")
                self.uninstalled.append(pair_id)
                for rid in [k for k, v in self.routes.items() if v.get("pair_id") == pair_id]:
                    self.routes.pop(rid, None)

            async def inspect_pairs(self, entries: list[dict]) -> dict[str, dict]:
                out: dict[str, dict] = {}
                for entry in entries:
                    sess = self.sessions.get(entry["session_id"])
                    state = "missing" if not sess else ("archived" if sess.get("archived") else "active")
                    route = self.routes.get(entry["route_id"])
                    has_route = bool(route and route.get("pair_id") == entry["pair_id"]
                                     and route.get("session_id") == entry["session_id"])
                    out[entry["pair_id"]] = {
                        "session_state": state, "has_route": has_route,
                        "peer_archived": bool(route.get("peer_archived")) if has_route else False,
                        "supports_peer_archived": True,
                        "peer_title": str(route.get("peer_title") or "") if has_route else "",
                        "peer_server_name": str(route.get("peer_server_name") or "") if has_route else "",
                        "title": str((sess or {}).get("title") or "Untitled") if sess else "",
                    }
                return out

        return StatefulEnd()

    async def test_archiving_and_unarchiving_syncs_peer_archived_and_keeps_custom_label(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        xs.put_pair(db, {
            "pair_id": PAIR, "a_server_identity": "srv-hub", "a_session_id": "sess_hub", "a_route_id": HUB_ROUTE,
            "b_server_identity": "srv-remote", "b_session_id": "sess_remote", "b_route_id": REMOTE_ROUTE,
        })
        hub_end = self._stateful_end(
            "srv-hub", "", {"sess_hub": {"title": "Hub chat", "archived": False}},
            {HUB_ROUTE: {"route_id": HUB_ROUTE, "pair_id": PAIR, "session_id": "sess_hub",
                         "peer_title": "New agent", "peer_server_name": "eval", "peer_archived": 0}},
        )
        remote_end = self._stateful_end(
            "srv-remote", "eval", {"sess_remote": {"title": "TGen Eval", "archived": True}},
            {REMOTE_ROUTE: {"route_id": REMOTE_ROUTE, "pair_id": PAIR, "session_id": "sess_remote",
                            "peer_title": "Hub chat", "peer_server_name": "", "peer_archived": 0}},
        )

        async def call_ledger(name: str, *args, **kwargs):
            return getattr(xs, name)(db, *args, **kwargs)

        relay = xs.Relay(local=hub_end, remotes=SimpleNamespace(servers={}), ledger=call_ledger)
        relay.remote_ends = {"r1": remote_end}

        await relay.reconcile_pairs()
        self.assertEqual(len(hub_end.installed), 1)
        self.assertTrue(hub_end.installed[0]["peer_archived"])
        self.assertEqual(hub_end.installed[0]["peer_title"], "New agent")
        self.assertEqual(remote_end.installed, [])
        # Second reconcile is a no-op once converged.
        await relay.reconcile_pairs()
        self.assertEqual(len(hub_end.installed), 1)
        # Unarchiving restores peer_archived=False automatically.
        remote_end.sessions["sess_remote"]["archived"] = False
        await relay.reconcile_pairs()
        self.assertEqual(len(hub_end.installed), 2)
        self.assertFalse(hub_end.installed[1]["peer_archived"])

    async def test_deleting_peer_uninstalls_both_sides_only_after_confirmation(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        xs.put_pair(db, {
            "pair_id": PAIR, "a_server_identity": "srv-hub", "a_session_id": "sess_hub", "a_route_id": HUB_ROUTE,
            "b_server_identity": "srv-remote", "b_session_id": "sess_remote", "b_route_id": REMOTE_ROUTE,
        })
        hub_end = self._stateful_end(
            "srv-hub", "", {"sess_hub": {"title": "Hub chat", "archived": False}},
            {HUB_ROUTE: {"route_id": HUB_ROUTE, "pair_id": PAIR, "session_id": "sess_hub"}},
            uninstall_error=True,
        )
        remote_end = self._stateful_end("srv-remote", "eval", {}, {})

        async def call_ledger(name: str, *args, **kwargs):
            return getattr(xs, name)(db, *args, **kwargs)

        relay = xs.Relay(local=hub_end, remotes=SimpleNamespace(servers={}), ledger=call_ledger)
        relay.remote_ends = {"r1": remote_end}

        # Transient uninstall failure keeps the pair so the next reconcile retries cleanly.
        await relay.reconcile_pairs()
        self.assertIsNotNone(xs.get_pair(db, PAIR))
        hub_end.uninstall_error = False
        await relay.reconcile_pairs()
        self.assertIsNone(xs.get_pair(db, PAIR))
        self.assertEqual(hub_end.uninstalled, [PAIR])
        self.assertEqual(remote_end.uninstalled, [PAIR])
        self.assertEqual(hub_end.routes, {})

    async def test_removed_server_prunes_pairs_without_touching_offline_or_patched_remotes(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        pair_deleted_srv = "pair_" + "1" * 32
        pair_offline_srv = "pair_" + "2" * 32
        pair_patched_srv = "pair_" + "3" * 32
        pair_legacy_gone = "pair_" + "4" * 32
        for pid, ident, rid in (
            (pair_deleted_srv, "srv-del", "route_" + "1" * 32),
            (pair_offline_srv, "srv-off", "route_" + "2" * 32),
            (pair_patched_srv, "srv-pat", "route_" + "3" * 32),
            (pair_legacy_gone, "srv-old", "route_" + "4" * 32),
        ):
            xs.put_pair(db, {
                "pair_id": pid, "a_server_identity": "srv-hub", "a_session_id": "sess_hub", "a_route_id": rid,
                "b_server_identity": ident, "b_session_id": "sess_r", "b_route_id": REMOTE_ROUTE,
            })

        srv_del = SimpleNamespace(id="r-del", name="del")
        srv_off = SimpleNamespace(id="r-off", name="off")
        srv_pat_v1 = SimpleNamespace(id="r-pat", name="pat")
        srv_pat_v2 = SimpleNamespace(id="r-pat", name="pat-new")
        hub_end = self._stateful_end("srv-hub", "", {"sess_hub": {"title": "Hub", "archived": False}}, {})
        del_end = self._stateful_end("srv-del", "del", {}, {})
        del_end.server = srv_del
        pat_end = self._stateful_end("srv-pat", "pat", {}, {})
        pat_end.server = srv_pat_v1

        class Remotes:
            http = None
            servers = {"r-off": srv_off, "r-pat": srv_pat_v2}  # r-del removed; r-pat patched in place; r-off offline

            async def probe_health(self, server):
                return None  # both offline / redeploying right now

        async def call_ledger(name: str, *args, **kwargs):
            return getattr(xs, name)(db, *args, **kwargs)

        relay = xs.Relay(local=hub_end, remotes=Remotes(), ledger=call_ledger)
        relay.remote_ends = {"r-del": del_end, "r-pat": pat_end}
        await relay.refresh()
        await relay.reconcile_pairs()
        # Explicitly removed r-del was cleaned up immediately; offline, patched, and unknown legacy pairs stayed.
        remaining = {p["pair_id"] for p in xs.list_pairs(db)}
        self.assertEqual(remaining, {pair_offline_srv, pair_patched_srv, pair_legacy_gone})
        self.assertEqual(hub_end.uninstalled, [pair_deleted_srv])

        # Once all registered remotes are probed (r-off and r-pat answer), legacy unknown server pair is swept.
        async def probe_all(server):
            ident = "srv-off" if server.id == "r-off" else "srv-pat"
            return {"server_identity": ident, "capabilities": {xs.CAPABILITY: {"available": True}}}

        relay.remotes.probe_health = probe_all
        await relay.refresh()
        # Replace newly built RemoteEnds with stubs that skip inspect (None) so only removed-server sweep runs.
        relay.remote_ends["r-off"] = FakeEnd("srv-off", "off")
        relay.remote_ends["r-pat"] = FakeEnd("srv-pat", "pat")
        await relay.reconcile_pairs()
        self.assertEqual({p["pair_id"] for p in xs.list_pairs(db)}, {pair_offline_srv, pair_patched_srv})
        self.assertIn(pair_legacy_gone, hub_end.uninstalled)

    async def test_refusal_during_delivery_self_heals_peer_archived_immediately(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        xs.put_pair(db, {
            "pair_id": PAIR, "a_server_identity": "srv-hub", "a_session_id": "sess_hub", "a_route_id": HUB_ROUTE,
            "b_server_identity": "srv-remote", "b_session_id": "sess_remote", "b_route_id": REMOTE_ROUTE,
        })
        hub_end = self._stateful_end(
            "srv-hub", "", {"sess_hub": {"title": "Hub chat", "archived": False}},
            {HUB_ROUTE: {"route_id": HUB_ROUTE, "pair_id": PAIR, "session_id": "sess_hub",
                         "peer_title": "Eval", "peer_server_name": "eval", "peer_archived": 0}},
        )
        remote_end = self._stateful_end(
            "srv-remote", "eval", {"sess_remote": {"title": "Eval", "archived": True}},
            {REMOTE_ROUTE: {"route_id": REMOTE_ROUTE, "pair_id": PAIR, "session_id": "sess_remote",
                            "peer_title": "Hub chat", "peer_server_name": "", "peer_archived": 0}},
        )

        async def call_ledger(name: str, *args, **kwargs):
            return getattr(xs, name)(db, *args, **kwargs)

        relay = xs.Relay(local=hub_end, remotes=SimpleNamespace(servers={}), ledger=call_ledger)
        relay.remote_ends = {"r1": remote_end}
        await relay._route(hub_end, {**mail(), "created_at": xs.now_iso(), "attempts": 0}, set())
        self.assertEqual(hub_end.results, [(MESSAGE, "failed", "The receiving chat is archived.", 0.0)])
        self.assertEqual(len(hub_end.installed), 1)
        self.assertTrue(hub_end.installed[0]["peer_archived"])

    async def test_missing_target_route_half_is_healed_and_delivered_without_failing(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        xs.put_pair(db, {
            "pair_id": PAIR, "a_server_identity": "srv-hub", "a_session_id": "sess_hub", "a_route_id": HUB_ROUTE,
            "b_server_identity": "srv-remote", "b_session_id": "sess_remote", "b_route_id": REMOTE_ROUTE,
        })
        hub_end = self._stateful_end(
            "srv-hub", "", {"sess_hub": {"title": "Hub chat", "archived": False}},
            {HUB_ROUTE: {"route_id": HUB_ROUTE, "pair_id": PAIR, "session_id": "sess_hub",
                         "peer_title": "Eval", "peer_server_name": "eval", "peer_archived": 0}},
        )
        # Active target chat whose cross_server_routes row was lost: hub should heal & retry once before failing.
        remote_end = self._stateful_end(
            "srv-remote", "eval", {"sess_remote": {"title": "Eval", "archived": False}}, {},
        )

        async def call_ledger(name: str, *args, **kwargs):
            return getattr(xs, name)(db, *args, **kwargs)

        relay = xs.Relay(local=hub_end, remotes=SimpleNamespace(servers={}), ledger=call_ledger)
        relay.remote_ends = {"r1": remote_end}
        await relay._route(hub_end, {**mail(), "created_at": xs.now_iso(), "attempts": 0}, set())
        self.assertEqual(len(remote_end.installed), 1)
        self.assertEqual(remote_end.delivered, [MESSAGE])
        self.assertEqual(hub_end.results, [(MESSAGE, "delivered", "", 0.0)])

    async def test_pending_uninstall_drains_when_offline_remote_reconnects(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        xs.add_pending_uninstall(db, PAIR, "srv-remote")
        hub_end = self._stateful_end("srv-hub", "", {}, {})
        remote_end = self._stateful_end(
            "srv-remote", "eval", {"sess_remote": {"title": "Eval", "archived": False}},
            {REMOTE_ROUTE: {"route_id": REMOTE_ROUTE, "pair_id": PAIR, "session_id": "sess_remote"}},
        )

        async def call_ledger(name: str, *args, **kwargs):
            return getattr(xs, name)(db, *args, **kwargs)

        # While the registered remote is offline, keep the pending uninstall queued.
        relay = xs.Relay(local=hub_end, remotes=SimpleNamespace(servers={"r1": SimpleNamespace(id="r1")}),
                         ledger=call_ledger)
        await relay.reconcile_pairs()
        self.assertEqual(len(xs.list_pending_uninstalls(db)), 1)
        # Once the remote reconnects, reconcile_pairs uninstalls the stale half and clears the queue.
        relay.remote_ends = {"r1": remote_end}
        await relay.reconcile_pairs()
        self.assertEqual(remote_end.uninstalled, [PAIR])
        self.assertEqual(remote_end.routes, {})
        self.assertEqual(xs.list_pending_uninstalls(db), [])

    async def test_archived_and_deleted_delivery_messages_and_immediate_send_refusal(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        sessions = {
            "sess_source": {"id": "sess_source", "title": "Source", "backend": "codex", "archived": False},
            "sess_archived": {"id": "sess_archived", "title": "Archived Eval", "backend": "codex", "archived": True},
        }
        archived_route = {
            "route_id": HUB_ROUTE, "pair_id": PAIR, "session_id": "sess_source", "alias": "remote1",
            "peer_server_identity": "srv-remote", "peer_server_name": "eval",
            "peer_session_id": "sess_remote", "peer_title": "Eval", "peer_archived": 1,
        }
        active_route = {
            "route_id": REMOTE_ROUTE, "pair_id": "pair_" + "2" * 32, "session_id": "sess_source", "alias": "remote2",
            "peer_server_identity": "srv-remote", "peer_server_name": "eval",
            "peer_session_id": "sess_active", "peer_title": "Active Eval", "peer_archived": 0,
        }
        target_route = {
            "route_id": "route_" + "3" * 32, "pair_id": PAIR, "session_id": "sess_archived", "alias": "remote1",
            "peer_server_identity": "srv-source", "peer_server_name": "src",
            "peer_session_id": "sess_source", "peer_title": "Source", "peer_archived": 0,
        }
        routes_map = {r["route_id"]: r for r in (archived_route, active_route, target_route)}

        class CrossChat:
            async def cross_server_call(self, name: str, *args, **kwargs):
                return getattr(xs, name)(db, *args, **kwargs)

        with (
            patch.object(agent_server, "STORE", SimpleNamespace(sessions=sessions)),
            patch.object(agent_server, "CROSS_SERVER_ROUTES", routes_map),
            patch.object(agent_server, "CROSS_CHAT", CrossChat()),
            patch.object(agent_server, "DELETING_SESSIONS", set()),
            patch.object(agent_server, "DELETED_SESSION_TOMBSTONES", set()),
        ):
            # 1. deliver_cross_server_mail distinguishes deleted vs archived vs unpaired.
            with self.assertRaisesRegex(xs.Refused, "no longer exists"):
                await agent_server.deliver_cross_server_mail(
                    mail(target_session_id="sess_gone"), "srv-source", "src")
            with self.assertRaisesRegex(xs.Refused, "is archived"):
                await agent_server.deliver_cross_server_mail(
                    mail(target_session_id="sess_archived", source_session_id="sess_source"), "srv-source", "src")
            sessions["sess_archived"]["archived"] = False
            with self.assertRaisesRegex(xs.Refused, "not paired"):
                await agent_server.deliver_cross_server_mail(
                    mail(target_session_id="sess_archived", source_session_id="sess_stranger"), "srv-source", "src")
            sessions["sess_archived"]["archived"] = True

            # 2. accept_cross_server_title distinguishes archived vs deleted vs unpaired.
            with self.assertRaisesRegex(xs.Refused, "is archived"):
                await agent_server.accept_cross_server_title({
                    "pair_id": PAIR, "source_server_identity": "srv-source",
                    "source_session_id": "sess_source", "target_session_id": "sess_archived", "title": "New",
                })

            # 3. Archived peer stays in chat_mailbox_pairs (unread mail stays readable) but is refused on send, title, and @ref.
            self.assertIn(PAIR, agent_server.chat_mailbox_pairs("sess_source", {"async_route_v1": True}))
            with patch.object(agent_server, "authorize_provider_action",
                              return_value={"async_route_v1": True, "source_run_id": "run_1"}):
                with self.assertRaises(agent_server.HTTPException) as send_err:
                    await agent_server.send_cross_server_mail(
                        SimpleNamespace(), "sess_source", HUB_ROUTE, "hi",
                        SimpleNamespace(mode="async_route_v1", reply_to_message_id=None, idempotency_key="key-00001", attachments=[]),
                    )
            self.assertEqual((send_err.exception.status_code, send_err.exception.detail), (409, "The receiving chat is archived."))

            with (
                patch.object(agent_server, "provider_route_capability_source", return_value="sess_source"),
                patch.object(agent_server, "authorize_provider_action", return_value={"async_route_v1": True}),
            ):
                with self.assertRaises(agent_server.HTTPException) as title_err:
                    await agent_server.set_provider_chat_title(
                        SimpleNamespace(route_id=HUB_ROUTE, title="Updated"), SimpleNamespace(),
                    )
            self.assertEqual((title_err.exception.status_code, title_err.exception.detail), (409, "The target chat is archived."))

            with patch.object(agent_server, "AGENT_TOKEN", TOKEN):
                with self.assertRaises(agent_server.HTTPException) as ref_err:
                    agent_server.validate_chat_references("sess_source", "@Eval check", [
                        agent_server.ChatReference(
                            session_id="sess_remote", display_title_snapshot="Eval",
                            source_text_start=0, source_text_end=5, action="route",
                            target_kind="cross_server", target_server_identity="srv-remote",
                        )
                    ])
            self.assertEqual(ref_err.exception.status_code, 409)
            self.assertIn("archived", ref_err.exception.detail)

            # 4. chats list hides peer_archived cross-server routes while showing active ones.
            with (
                patch.object(agent_server, "provider_route_capability_source", return_value="sess_source"),
                patch.object(agent_server, "authorize_provider_action",
                             return_value={"async_route_v1": True, "provider_route_grants": {}}),
            ):
                listed = await agent_server.list_provider_cross_chat_routes(SimpleNamespace(query_params={}))
            self.assertEqual([r["route_id"] for r in listed["routes"]], [REMOTE_ROUTE])

            # 5. Re-pairing an existing pair whose target is archived refuses rather than returning stale success.
            xs.put_pair(db, {
                "pair_id": PAIR, "a_server_identity": "srv-source", "a_session_id": "sess_source", "a_route_id": HUB_ROUTE,
                "b_server_identity": "srv-remote", "b_session_id": "sess_archived", "b_route_id": target_route["route_id"],
            })

            class DescribeEnd(xs.End):
                def __init__(self, identity: str, archived: bool) -> None:
                    self.identity = identity
                    self.name = identity
                    self.archived = archived

                async def describe(self, session_id: str) -> dict:
                    if self.archived:
                        raise xs.Refused("chat is archived")
                    return {"id": session_id, "title": "Source"}

            with patch.object(agent_server, "CROSS_SERVER_RELAY", SimpleNamespace(
                ends=lambda: {"srv-source": DescribeEnd("srv-source", False), "srv-remote": DescribeEnd("srv-remote", True)}
            )):
                with self.assertRaises(agent_server.HTTPException) as pair_err:
                    await agent_server.create_cross_server_pair(agent_server.CrossServerPairRequest(
                        source_server_identity="srv-source", source_session_id="sess_source",
                        target_server_identity="srv-remote", target_session_id="sess_archived",
                    ))
            self.assertEqual(pair_err.exception.status_code, 409)
            self.assertIn("archived", pair_err.exception.detail)

            # 6. inspect_cross_server_pairs reports active, archived, missing, and route presence accurately.
            inspected = agent_server.inspect_cross_server_pairs([
                {"pair_id": PAIR, "session_id": "sess_archived", "route_id": target_route["route_id"]},
                {"pair_id": "pair_" + "9" * 32, "session_id": "sess_gone", "route_id": "route_" + "9" * 32},
                {"pair_id": active_route["pair_id"], "session_id": "sess_source", "route_id": REMOTE_ROUTE},
            ])
            self.assertEqual(inspected[PAIR]["session_state"], "archived")
            self.assertTrue(inspected[PAIR]["has_route"])
            self.assertEqual(inspected["pair_" + "9" * 32]["session_state"], "missing")
            self.assertEqual(inspected[active_route["pair_id"]]["session_state"], "active")
            self.assertFalse(inspected[active_route["pair_id"]]["peer_archived"])

    async def test_inspect_endpoint_404_fallback_and_outbox_state_version_wake(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        sessions = {
            "sess_active": {"id": "sess_active", "title": "Active", "backend": "codex", "archived": False},
            "sess_archived": {"id": "sess_archived", "title": "Archived", "backend": "codex", "archived": True},
        }
        routes_map = {
            HUB_ROUTE: {"route_id": HUB_ROUTE, "pair_id": PAIR, "session_id": "sess_active",
                        "peer_title": "Peer", "peer_server_name": "hub", "peer_archived": 0},
        }

        class CrossChat:
            async def cross_server_call(self, name: str, *args, **kwargs):
                return getattr(xs, name)(db, *args, **kwargs)

        with (
            patch.object(agent_server, "STORE", SimpleNamespace(sessions=sessions)),
            patch.object(agent_server, "CROSS_SERVER_ROUTES", routes_map),
            patch.object(agent_server, "CROSS_CHAT", CrossChat()),
            patch.object(agent_server, "CROSS_SERVER_OUTBOX_CHANGED", asyncio.Event()),
            patch.object(agent_server, "CROSS_SERVER_OUTBOX_SKIPPED", {}),
            patch.object(agent_server, "CROSS_SERVER_STATE_VERSION", 0),
            patch.object(agent_server, "AGENT_TOKEN", TOKEN),
        ):
            http = httpx.AsyncClient(transport=httpx.ASGITransport(app=agent_server.app))
            self.addAsyncCleanup(http.aclose)
            end = xs.RemoteEnd(http, SimpleNamespace(name="remote", local_port=1, token=TOKEN), "srv-remote")

            # Live /api/admin/cross-server/inspect works over HTTP.
            inspected = await end.inspect_pairs([
                {"pair_id": PAIR, "session_id": "sess_active", "route_id": HUB_ROUTE},
                {"pair_id": "pair_" + "2" * 32, "session_id": "sess_archived", "route_id": REMOTE_ROUTE},
            ])
            self.assertEqual(inspected[PAIR]["session_state"], "active")
            self.assertTrue(inspected[PAIR]["has_route"])
            self.assertEqual(inspected["pair_" + "2" * 32]["session_state"], "archived")
            self.assertFalse(inspected["pair_" + "2" * 32]["has_route"])

            # Cold-start long poll (state_version=-1) wakes at once when a chat state changes during the wait.
            self.assertEqual(end.state_version, -1)
            cold_poll = asyncio.create_task(end.outbox(5, "srv-hub"))
            await asyncio.sleep(0.1)
            started = time.monotonic()
            agent_server.CROSS_SERVER_STATE_VERSION = 1
            agent_server.CROSS_SERVER_OUTBOX_CHANGED.set()
            self.assertEqual(await cold_poll, [])
            self.assertLess(time.monotonic() - started, 1.0)
            self.assertEqual(end.state_version, 1)

            # Subsequent long poll with known state_version=1 wakes immediately when bumped to 2.
            poll = asyncio.create_task(end.outbox(5, "srv-hub"))
            await asyncio.sleep(0.1)
            started = time.monotonic()
            agent_server.CROSS_SERVER_STATE_VERSION = 2
            agent_server.CROSS_SERVER_OUTBOX_CHANGED.set()
            self.assertEqual(await poll, [])
            self.assertLess(time.monotonic() - started, 1.0)
            self.assertEqual(end.state_version, 2)

        # Older remote returning 404 on /inspect falls back to /api/sessions?summary=true.
        class OldRemoteHttp:
            async def request(self, method, url, **kwargs):
                if url.endswith("/api/admin/cross-server/inspect"):
                    return SimpleNamespace(status_code=404, json=lambda: {"detail": "Not Found"})
                return SimpleNamespace(
                    status_code=200,
                    raise_for_status=lambda: None,
                    json=lambda: {"sessions": [
                        {"id": "sess_active", "title": "Active", "archived": False},
                        {"id": "sess_archived", "title": "Archived", "archived": True},
                    ]},
                )

        old_end = xs.RemoteEnd(OldRemoteHttp(), SimpleNamespace(name="old", local_port=1, token=TOKEN), "srv-old")
        fallback = await old_end.inspect_pairs([
            {"pair_id": PAIR, "session_id": "sess_active", "route_id": HUB_ROUTE},
            {"pair_id": "pair_" + "2" * 32, "session_id": "sess_archived", "route_id": REMOTE_ROUTE},
            {"pair_id": "pair_" + "3" * 32, "session_id": "sess_deleted", "route_id": "route_" + "3" * 32},
        ])
        self.assertEqual(fallback[PAIR]["session_state"], "active")
        self.assertEqual(fallback["pair_" + "2" * 32]["session_state"], "archived")
        self.assertEqual(fallback["pair_" + "3" * 32]["session_state"], "missing")
        self.assertIsNone(fallback[PAIR]["has_route"])


class ReconnectAndRecoveryTests(unittest.IsolatedAsyncioTestCase):
    async def test_valid_pair_mail_and_receipt_survive_outage_beyond_delivery_ttl_without_overflow(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        xs.put_pair(db, {
            "pair_id": PAIR,
            "a_server_identity": "srv-hub", "a_session_id": "sess_hub", "a_route_id": HUB_ROUTE,
            "b_server_identity": "srv-remote", "b_session_id": "sess_remote", "b_route_id": REMOTE_ROUTE,
        })
        hub = FakeEnd("srv-hub")
        remote = FakeEnd("srv-remote", down=True)

        async def call_ledger(name: str, *args, **kwargs):
            return getattr(xs, name)(db, *args, **kwargs)

        relay = xs.Relay(local=hub, remotes=SimpleNamespace(servers={}, probe_health=lambda s: None), ledger=call_ledger)
        relay.remote_ends = {"r1": remote}

        old_created = (datetime.now(timezone.utc) - timedelta(hours=36)).isoformat().replace("+00:00", "Z")
        mail_item = {**mail(), "created_at": old_created, "attempts": 1500}
        receipt_id = "handoff_" + "d" * 32
        receipt_item = {
            **mail(id=receipt_id, kind="read", idempotency_key="read-key-1", message_id=MESSAGE, body=""),
            "created_at": old_created, "attempts": 1500,
        }
        title_id = "handoff_" + "e" * 32
        title_item = {
            **mail(id=title_id, kind="title", idempotency_key="title-key-1", message_id=title_id, body="Renamed"),
            "created_at": old_created, "attempts": 10,
        }

        await relay._route(hub, mail_item, set())
        await relay._route(hub, receipt_item, set())
        await relay._route(hub, title_item, set())

        # Valid-pair mail and read receipts stay pending with capped backoff (no OverflowError, no 24h failure);
        # stale titles still expire after 24h.
        self.assertEqual(hub.results[0][0:2], (MESSAGE, "pending"))
        self.assertEqual(hub.results[0][3], 600.0)
        self.assertEqual(hub.results[1][0:2], (receipt_id, "pending"))
        self.assertEqual(hub.results[1][3], 600.0)
        self.assertEqual(hub.results[2], (title_id, "failed", "No hub delivered this title within 24 hours.", 0.0))

        # Once the same remote reconnects after >24h, both mail and read receipt deliver cleanly.
        remote.down = False
        hub.results.clear()
        await relay._route(hub, mail_item, set())
        await relay._route(hub, receipt_item, set())
        self.assertEqual(hub.results, [(MESSAGE, "delivered", "", 0.0), (receipt_id, "delivered", "", 0.0)])
        self.assertEqual([mid for mid, _, _ in remote.delivered], [MESSAGE])
        self.assertEqual([item["message_id"] for item in remote.receipts], [MESSAGE])

    def test_storage_wake_unconfirmed_delivered_and_inspect_inbox(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        m1 = "handoff_" + "1" * 32
        m2 = "handoff_" + "2" * 32
        m3 = "handoff_" + "3" * 32
        m4 = "handoff_" + "4" * 32
        xs.enqueue(db, mail(id=m1, message_id=m1, idempotency_key="key-00001", body="first"))
        xs.enqueue(db, mail(id=m2, message_id=m2, idempotency_key="key-00002", body="second"))
        xs.enqueue(db, mail(id=m3, message_id=m3, idempotency_key="key-00003", body="pending"))
        xs.enqueue(db, mail(id=m4, message_id=m4, idempotency_key="key-00004", target_server_identity="srv-other", body="other"))

        xs.record_result(db, m1, "delivered")
        xs.record_result(db, m2, "delivered")
        xs.mark_read(db, m1, "2026-12-04T10:00:00Z")
        xs.record_result(db, m3, "pending", error="down", retry_after=600.0)
        xs.record_result(db, m4, "pending", error="down", retry_after=600.0)

        # Only delivered-and-unread mail for srv-remote is returned.
        self.assertEqual([row["id"] for row in xs.unconfirmed_delivered_mail(db, "srv-remote", pair_ids=[PAIR])], [m2])
        self.assertEqual(xs.unconfirmed_delivered_mail(db, "srv-remote", pair_ids=[]), [])

        # wake_target_outbox wakes only srv-remote's pending row, leaving srv-other backed off.
        self.assertEqual(xs.due_outbox(db, xs.now_iso()), [])
        self.assertEqual(xs.wake_target_outbox(db, "srv-remote"), 1)
        self.assertEqual([row["id"] for row in xs.due_outbox(db, xs.now_iso())], [m3])

        # inspect_inbox distinguishes missing, unread, read, and cancelled/excluded envelopes.
        for mid, status in ((m1, "stored"), (m2, "stored"), (m3, "cancelled")):
            db.execute(
                "INSERT INTO cross_chat_envelopes (id, kind, source_session_id, source_run_id, target_session_id, action, idempotency_key, authorization_pair_id, status) VALUES (?,?,?,?,?,?,?,?,?)",
                (mid, "instruction", "srv-hub/sess_hub", "run_1", "sess_remote", "instruction", f"key-{mid}", PAIR, status),
            )
        db.execute(
            "INSERT INTO chat_mailbox_messages (message_id, source_session_id, target_session_id, pair_id, stored_at, read_at) VALUES (?,?,?,?,?,?)",
            (m1, "srv-hub/sess_hub", "sess_remote", PAIR, xs.now_iso(), "2026-12-04T10:05:00Z"),
        )
        db.execute(
            "INSERT INTO chat_mailbox_messages (message_id, source_session_id, target_session_id, pair_id, stored_at, read_at) VALUES (?,?,?,?,?,?)",
            (m2, "srv-hub/sess_hub", "sess_remote", PAIR, xs.now_iso(), None),
        )
        inspected = xs.inspect_inbox(db, [m1, m2, m3, m4])
        self.assertEqual(inspected[m1], {"present": True, "read_at": "2026-12-04T10:05:00Z", "excluded": False})
        self.assertEqual(inspected[m2], {"present": True, "read_at": None, "excluded": False})
        self.assertEqual(inspected[m3], {"present": True, "read_at": None, "excluded": True})
        self.assertEqual(inspected[m4], {"present": False, "read_at": None, "excluded": False})

    async def test_backup_restore_redelivers_missing_unread_mail_heals_lost_receipt_and_never_redelivers_read(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        xs.put_pair(db, {
            "pair_id": PAIR,
            "a_server_identity": "srv-hub", "a_session_id": "sess_hub", "a_route_id": HUB_ROUTE,
            "b_server_identity": "srv-remote", "b_session_id": "sess_remote", "b_route_id": REMOTE_ROUTE,
        })
        m_read_acked = "handoff_" + "1" * 32
        m_read_lost_receipt = "handoff_" + "2" * 32
        m_present_unread = "handoff_" + "3" * 32
        m_backup_lost = "handoff_" + "4" * 32
        events: list[str] = []

        class RecoveryEnd(FakeEnd):
            def __init__(self, identity: str, *, unconfirmed=None, inbox_map=None) -> None:
                super().__init__(identity)
                self._unconfirmed = list(unconfirmed or [])
                self._inbox_map = inbox_map
                self.woken: list[str] = []
                self.delivered_items: list[dict] = []

            async def inspect_pairs(self, entries: list[dict]) -> dict[str, dict] | None:
                return {
                    e["pair_id"]: {
                        "session_state": "active", "has_route": True, "peer_archived": False,
                        "supports_peer_archived": True, "peer_title": "Peer", "peer_server_name": "", "title": "Chat",
                    }
                    for e in entries
                }

            async def unconfirmed_delivered_mail(self, target_server_identity: str, pair_ids=None) -> list[dict]:
                return [item for item in self._unconfirmed if item["target_server_identity"] == target_server_identity
                        and (pair_ids is None or item["pair_id"] in pair_ids)]

            async def inspect_inbox(self, message_ids: list[str]) -> dict[str, dict] | None:
                if self._inbox_map is None:
                    return None
                return {mid: self._inbox_map.get(mid, {"present": False, "read_at": None, "excluded": False}) for mid in message_ids}

            async def deliver(self, item: dict, source_identity: str, source_name: str) -> None:
                events.append(f"deliver:{item['message_id']}")
                self.delivered_items.append(item)
                await super().deliver(item, source_identity, source_name)

            async def wake_target(self, target_server_identity: str) -> None:
                events.append(f"wake:{self.identity}->{target_server_identity}")
                self.woken.append(target_server_identity)

        attachment = {"filename": "report.txt", "size": 10, "sha256": "a" * 64, "content_type": "text/plain"}
        hub = RecoveryEnd(
            "srv-hub",
            unconfirmed=[
                mail(id=m_read_lost_receipt, message_id=m_read_lost_receipt, idempotency_key="key-00002", body="already read"),
                mail(id=m_present_unread, message_id=m_present_unread, idempotency_key="key-00003", body="still unread"),
                mail(id=m_backup_lost, message_id=m_backup_lost, idempotency_key="key-00004", body="lost on rollback", attachments=[attachment]),
            ],
        )
        remote = RecoveryEnd(
            "srv-remote",
            inbox_map={
                m_read_acked: {"present": True, "read_at": "2026-12-04T09:00:00Z", "excluded": False},
                m_read_lost_receipt: {"present": True, "read_at": "2026-12-04T09:30:00Z", "excluded": False},
                m_present_unread: {"present": True, "read_at": None, "excluded": False},
                m_backup_lost: {"present": False, "read_at": None, "excluded": False},
            },
        )

        async def call_ledger(name: str, *args, **kwargs):
            return getattr(xs, name)(db, *args, **kwargs)

        relay = xs.Relay(local=hub, remotes=SimpleNamespace(servers={}), ledger=call_ledger)
        relay.remote_ends = {"r1": remote}

        await relay.reconcile_pairs(server_identity="srv-remote", recover_mail=True)

        # Only the message missing from the target backup was redelivered (with its attachment),
        # and redelivery ran before waking newer pending outbox items.
        self.assertEqual([item["message_id"] for item in remote.delivered_items], [m_backup_lost])
        self.assertEqual(remote.delivered_items[0]["idempotency_key"], "key-00004")
        self.assertIn("put 0 report.txt", remote.calls)
        self.assertEqual(hub.receipts, [{"message_id": m_read_lost_receipt, "created_at": "2026-12-04T09:30:00Z"}])
        self.assertIn("srv-remote", hub.woken)
        self.assertLess(events.index(f"deliver:{m_backup_lost}"), events.index("wake:srv-hub->srv-remote"))

    async def test_recovery_respects_revoked_archived_deleted_and_older_remote_404(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        archived_pair = "pair_" + "a" * 32
        deleted_pair = "pair_" + "b" * 32
        revoked_pair = "pair_" + "c" * 32
        xs.put_pair(db, {
            "pair_id": archived_pair,
            "a_server_identity": "srv-hub", "a_session_id": "sess_hub", "a_route_id": HUB_ROUTE,
            "b_server_identity": "srv-remote", "b_session_id": "sess_archived", "b_route_id": REMOTE_ROUTE,
        })
        xs.put_pair(db, {
            "pair_id": deleted_pair,
            "a_server_identity": "srv-hub", "a_session_id": "sess_hub", "a_route_id": "route_" + "3" * 32,
            "b_server_identity": "srv-remote", "b_session_id": "sess_deleted", "b_route_id": "route_" + "4" * 32,
        })

        class GuardEnd(FakeEnd):
            def __init__(self, identity: str, states: dict[str, str], unconfirmed=None, inbox_supported: bool = True) -> None:
                super().__init__(identity)
                self._states = states
                self._unconfirmed = list(unconfirmed or [])
                self._inbox_supported = inbox_supported
                self.uninstalled: list[str] = []

            async def inspect_pairs(self, entries: list[dict]) -> dict[str, dict] | None:
                return {
                    e["pair_id"]: {
                        "session_state": self._states[e["pair_id"]], "has_route": True, "peer_archived": False,
                        "supports_peer_archived": True, "peer_title": "Peer", "peer_server_name": "", "title": "Chat",
                    }
                    for e in entries
                }

            async def uninstall(self, pair_id: str) -> None:
                self.uninstalled.append(pair_id)

            async def unconfirmed_delivered_mail(self, target_server_identity: str, pair_ids=None) -> list[dict]:
                return list(self._unconfirmed)

            async def inspect_inbox(self, message_ids: list[str]) -> dict[str, dict] | None:
                if not self._inbox_supported:
                    return None
                return {mid: {"present": False, "read_at": None, "excluded": False} for mid in message_ids}

        hub = GuardEnd(
            "srv-hub",
            {archived_pair: "active", deleted_pair: "active"},
            unconfirmed=[
                mail(id="handoff_" + "1" * 32, message_id="handoff_" + "1" * 32, pair_id=archived_pair, target_session_id="sess_archived"),
                mail(id="handoff_" + "2" * 32, message_id="handoff_" + "2" * 32, pair_id=deleted_pair, target_session_id="sess_deleted"),
                mail(id="handoff_" + "3" * 32, message_id="handoff_" + "3" * 32, pair_id=revoked_pair, target_session_id="sess_remote"),
            ],
        )
        remote = GuardEnd("srv-remote", {archived_pair: "archived", deleted_pair: "missing"})

        async def call_ledger(name: str, *args, **kwargs):
            return getattr(xs, name)(db, *args, **kwargs)

        relay = xs.Relay(local=hub, remotes=SimpleNamespace(servers={}), ledger=call_ledger)
        relay.remote_ends = {"r1": remote}
        await relay.reconcile_pairs(server_identity="srv-remote", recover_mail=True)

        # Neither archived, deleted, nor revoked pair mail is redelivered; deleted pair is uninstalled.
        self.assertEqual(remote.delivered, [])
        self.assertIn(deleted_pair, hub.uninstalled)
        self.assertIsNone(xs.get_pair(db, deleted_pair))

        # Older remote that returns 404 for /inbox/inspect, /outbox/delivered, /outbox/wake degrades cleanly.
        class Old404Http:
            async def request(self, method, url, **kwargs):
                return SimpleNamespace(status_code=404, json=lambda: {"detail": "Not Found"})

        old_remote = xs.RemoteEnd(Old404Http(), SimpleNamespace(name="old", local_port=1, token=TOKEN), "srv-old")
        await old_remote.wake_target("srv-hub")
        self.assertEqual(await old_remote.unconfirmed_delivered_mail("srv-hub", [PAIR]), [])
        self.assertIsNone(await old_remote.inspect_inbox([MESSAGE]))

    async def test_pump_reconnect_recovers_immediately_and_drops_changed_server_identity(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        xs.put_pair(db, {
            "pair_id": PAIR,
            "a_server_identity": "srv-hub", "a_session_id": "sess_hub", "a_route_id": HUB_ROUTE,
            "b_server_identity": "srv-remote", "b_session_id": "sess_remote", "b_route_id": REMOTE_ROUTE,
        })

        # 1. Reconnect with same server_identity polls with wait=0.0 and triggers recover_mail=True.
        waits: list[float] = []
        recovered = asyncio.Event()
        hold = asyncio.Event()

        class FlakyEnd(FakeEnd):
            def __init__(self) -> None:
                super().__init__("srv-remote")
                self.polls = 0

            async def outbox(self, wait: float, hub: str) -> list[dict]:
                waits.append(wait)
                self.polls += 1
                if self.polls == 1:
                    raise ConnectionError("tunnel dropped")
                if self.polls == 2:
                    return []
                await hold.wait()
                return []

        hub = FakeEnd("srv-hub")
        flaky = FlakyEnd()

        async def call_ledger(name: str, *args, **kwargs):
            return getattr(xs, name)(db, *args, **kwargs)

        relay = xs.Relay(local=hub, remotes=SimpleNamespace(servers={}), ledger=call_ledger)
        relay.remote_ends = {"r1": flaky}
        reconcile_calls: list[tuple[str | None, bool]] = []

        async def record_reconcile(*, server_identity=None, recover_mail=False):
            reconcile_calls.append((server_identity, recover_mail))
            if recover_mail:
                recovered.set()

        relay.reconcile_pairs = record_reconcile  # type: ignore[method-assign]
        with patch.object(xs.asyncio, "sleep", new=AsyncMock(return_value=None)):
            task = asyncio.create_task(relay._pump(flaky))
            await asyncio.wait_for(recovered.wait(), timeout=2.0)
            task.cancel()
            with suppress(asyncio.CancelledError):
                await task

        self.assertEqual(waits[:2], [xs.OUTBOX_WAIT_SECONDS, 0.0])
        self.assertEqual(reconcile_calls, [("srv-remote", True)])

        # 2. If a registered remote answers with a different server_identity, Relay drops it and never delivers.
        class ImpostorHttp:
            async def request(self, method, url, **kwargs):
                return SimpleNamespace(
                    status_code=200,
                    raise_for_status=lambda: None,
                    json=lambda: {"items": [], "state_version": 0, "server_identity": "srv-impostor"},
                )

        impostor_server = SimpleNamespace(id="r-same-name", name="gb300", local_port=1, token=TOKEN)
        impostor_end = xs.RemoteEnd(ImpostorHttp(), impostor_server, "srv-remote", verify_identity=True)
        relay2 = xs.Relay(local=hub, remotes=SimpleNamespace(servers={"r-same-name": impostor_server}), ledger=call_ledger)
        relay2.remote_ends = {"r-same-name": impostor_end}
        await relay2._pump(impostor_end)
        self.assertNotIn("r-same-name", relay2.remote_ends)
        self.assertNotIn("srv-remote", relay2.ends())

    async def test_http_recovery_endpoints_and_attachment_snapshot_kept_until_read(self) -> None:
        db = ledger()
        self.addCleanup(db.close)
        attachments_root = tempfile.TemporaryDirectory()
        self.addCleanup(attachments_root.cleanup)
        attachment = {"filename": "evidence.txt", "size": 5, "sha256": "a" * 64, "content_type": "text/plain"}
        m_pending = "handoff_" + "5" * 32
        m_delivered = "handoff_" + "6" * 32
        xs.enqueue(db, mail(id=m_pending, message_id=m_pending, idempotency_key="key-pend-1", body="pending"))
        xs.record_result(db, m_pending, "pending", error="offline", retry_after=600.0)
        xs.enqueue(db, mail(id=m_delivered, message_id=m_delivered, idempotency_key="key-deliv-1", body="delivered", attachments=[attachment]))

        class CrossChat:
            async def cross_server_call(self, name: str, *args, **kwargs):
                return getattr(xs, name)(db, *args, **kwargs)

        with (
            patch.object(agent_server, "STORE", SimpleNamespace(sessions={})),
            patch.object(agent_server, "CROSS_CHAT", CrossChat()),
            patch.object(agent_server, "CROSS_SERVER_ROUTES", {}),
            patch.object(agent_server, "CROSS_SERVER_OUTBOX_CHANGED", asyncio.Event()),
            patch.object(agent_server, "CROSS_SERVER_OUTBOX_SKIPPED", {}),
            patch.object(agent_server, "CROSS_SERVER_STATE_VERSION", 0),
            patch.object(agent_server, "CROSS_SERVER_ATTACHMENTS_ROOT", Path(attachments_root.name)),
            patch.object(agent_server, "AGENT_TOKEN", TOKEN),
            patch.object(agent_server, "server_identity", lambda: "srv-this"),
        ):
            # Create an outbox attachment snapshot, mark delivered -> snapshot MUST remain until read.
            snap = agent_server.cross_server_snapshot({"message_id": m_delivered, "attachments": [attachment]}, 0)
            snap.parent.mkdir(parents=True, exist_ok=True)
            snap.write_bytes(b"hello")
            await agent_server.record_cross_server_result(m_delivered, "delivered")
            self.assertTrue(snap.is_file())

            http = httpx.AsyncClient(transport=httpx.ASGITransport(app=agent_server.app))
            self.addAsyncCleanup(http.aclose)
            end = xs.RemoteEnd(http, SimpleNamespace(name="this", local_port=1, token=TOKEN), "srv-this", verify_identity=True)

            # /outbox/delivered lists the delivered-but-unread item.
            delivered_items = await end.unconfirmed_delivered_mail("srv-remote", [PAIR])
            self.assertEqual([item["id"] for item in delivered_items], [m_delivered])

            # /outbox/wake immediately wakes a waiting long poll for backed-off pending mail.
            waiting = asyncio.create_task(end.outbox(5, "srv-hub"))
            await asyncio.sleep(0.1)
            started = time.monotonic()
            await end.wake_target("srv-remote")
            woken_items = await waiting
            self.assertLess(time.monotonic() - started, 1.0)
            self.assertEqual([item["id"] for item in woken_items], [m_pending])

            # /inbox/inspect reports missing vs present envelopes over HTTP.
            db.execute(
                "INSERT INTO cross_chat_envelopes (id, kind, source_session_id, source_run_id, target_session_id, action, idempotency_key, authorization_pair_id, status) VALUES (?,?,?,?,?,?,?,?,?)",
                (m_delivered, "instruction", "srv-other/sess_other", "run_1", "sess_this", "instruction", "key-deliv-1", PAIR, "stored"),
            )
            inspected = await end.inspect_inbox([m_delivered, m_pending])
            self.assertTrue(inspected[m_delivered]["present"])
            self.assertFalse(inspected[m_pending]["present"])

            # /outbox with verify_identity=True raises IdentityChanged if server_identity disagrees.
            wrong_end = xs.RemoteEnd(http, SimpleNamespace(name="this", local_port=1, token=TOKEN), "srv-other", verify_identity=True)
            with self.assertRaises(xs.IdentityChanged):
                await wrong_end.outbox(0, "srv-hub")

            # Once the read receipt arrives, the outbox attachment snapshot is removed.
            await agent_server.accept_cross_server_receipt(m_delivered, "2026-12-04T11:00:00Z")
            self.assertFalse(snap.exists())
            self.assertEqual(await end.unconfirmed_delivered_mail("srv-remote", [PAIR]), [])


if __name__ == "__main__":
    unittest.main()
