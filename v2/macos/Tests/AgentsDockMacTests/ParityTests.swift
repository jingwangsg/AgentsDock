import AgentsDockCoreSwift
import XCTest

final class AgentsDockMacParityTests: XCTestCase {
    func testSwiftToRustFFIFullBehavioralParity() throws {
        let core = try AgentsDockCoreBridge(dbPath: ":memory:")

        // Default profile must stay on canonical port 7850 (no hardcoded 7851 clobbering);
        // runtime_catalog stays empty until live /api/runtime/catalog is synced (no fake hardcoded models).
        let initSnap = try core.snapshot()
        XCTAssertEqual(initSnap.profiles.first?.server_url, "http://127.0.0.1:7850")
        XCTAssertTrue(initSnap.runtime_catalog.backends.isEmpty)

        // Upsert profile with token -> snapshot MUST redact access_token
        _ = try core.dispatchRaw([
            "type": "upsert_profile",
            "profile": [
                "id": "default",
                "name": "Local Hub",
                "server_url": "http://127.0.0.1:7850",
                "access_token": "super-secret-token-xyz",
                "hidden": false,
                "preferred_transport": "adk2quic",
                "bandwidth_mode": "auto",
            ],
        ])
        let redactedSnap = try core.snapshot()
        XCTAssertEqual(redactedSnap.profiles.first?.access_token, "")

        // 1. Session creation, sorting, pinning, folders
        let sid = try core.createSession(
            title: "CLIP and LLaVA",
            backend: "codex",
            folder: "Research",
            cwd: "/workspace/eval",
            model: "GPT-5.5",
            effort: "xhigh"
        )
        XCTAssertFalse(sid.isEmpty)

        // Secondary session selection populates secondary_session_id & secondary_timeline
        let sid2 = try core.createSession(title: "Secondary Pane Chat", backend: "claude", folder: "Research")
        try core.selectSession(sid, secondaryPane: false)
        try core.selectSession(sid2, secondaryPane: true)
        try core.sendTurn(sessionId: sid2, prompt: "Split pane message", mode: "start")
        let snapSplit = try core.snapshot()
        XCTAssertEqual(snapSplit.active_session_id, sid)
        XCTAssertEqual(snapSplit.secondary_session_id, sid2)
        XCTAssertFalse(snapSplit.secondary_timeline.rows.isEmpty)

        // selectSession(nil) must cleanly clear active_session_id without JSONSerialization errors
        try core.selectSession(nil, secondaryPane: false)
        XCTAssertNil((try core.snapshot()).active_session_id)
        try core.selectSession(sid, secondaryPane: false)

        // 2. Offline turn admission + queue + reorder + outbox durability
        try core.sendTurn(sessionId: sid, prompt: "Measure QUIC latency on 27 KiB/s relay", mode: "start")
        try core.sendTurn(sessionId: sid, prompt: "Follow-up task A", mode: "queue")
        try core.sendTurn(sessionId: sid, prompt: "Follow-up task B", mode: "queue")

        let snap1 = try core.snapshot()
        XCTAssertEqual(snap1.sessions.count, 2)
        XCTAssertEqual(snap1.queued_turns.count, 2)
        XCTAssertGreaterThanOrEqual(snap1.outbox_count, 3)

        let secondQueuedId = snap1.queued_turns[1].id
        _ = try core.dispatchRaw([
            "type": "reorder_queue",
            "session_id": sid,
            "queued_id": secondQueuedId,
            "new_index": 0,
        ])
        let snap2 = try core.snapshot()
        XCTAssertEqual(snap2.queued_turns.first?.id, secondQueuedId)

        // 3. FTS5 Full-Text History Search via Rust SQLite
        let hits = try core.searchHistory(query: "QUIC relay")
        XCTAssertEqual(hits.count, 1)
        XCTAssertEqual(hits[0].session_id, sid)

        // 4. Emergency Alert survives MarkRead until explicit Acknowledge + emits notification
        _ = try core.dispatchRaw([
            "type": "raise_emergency",
            "session_id": sid,
            "message": "GPU thermal throttling",
        ])
        let notes = core.pollNotifications()
        XCTAssertTrue(notes.contains { ($0["kind"] as? String) == "emergency" })

        _ = try core.dispatchRaw(["type": "mark_read", "session_id": sid])
        let snapEm = try core.snapshot()
        XCTAssertEqual(snapEm.sessions.first { $0.id == sid }?.emergency_alert?.status, "active")

        _ = try core.dispatchRaw(["type": "acknowledge_emergency", "session_id": sid])
        let snapAck = try core.snapshot()
        XCTAssertEqual(snapAck.sessions.first { $0.id == sid }?.emergency_alert?.status, "acknowledged")

        // 5. Native VT100 Terminal Grid Feed + Resize
        _ = try core.dispatchRaw([
            "type": "terminal_resize",
            "session_id": sid,
            "cols": 100,
            "rows": 30,
        ])
        _ = try core.dispatchRaw([
            "type": "terminal_feed",
            "session_id": sid,
            "data_utf8": "\u{001B}[32mALL PARITY CHECKS PASSED\u{001B}[0m\r\n",
        ])
        let snapTerm = try core.snapshot()
        XCTAssertNotNil(snapTerm.terminal)
        XCTAssertTrue(
            snapTerm.terminal?.changed_rows.contains { $0.text.contains("ALL PARITY CHECKS PASSED") && !$0.attrs.isEmpty } ?? false
        )

        // 6. Theme, Bandwidth Mode, Jobs, Pins, SideChat, SecurePeer, TeamMail, Export
        _ = try core.dispatchRaw(["type": "set_theme", "theme": "light"])
        _ = try core.dispatchRaw(["type": "set_bandwidth_mode", "mode": "extreme"])
        _ = try core.dispatchRaw([
            "type": "create_job",
            "session_id": sid,
            "title": "Hourly check",
            "prompt": "Check status",
            "cron_expression": "0 * * * *",
            "context_mode": "standalone",
        ])
        // Offline optimistic turns have no synced server event_id yet; AddPin must fail closed
        // instead of fabricating a synthetic `seq_1` id that triggers HTTP 404/422 on servers.
        XCTAssertThrowsError(try core.dispatchRaw([
            "type": "add_pin",
            "session_id": sid,
            "event_seq": 1,
            "label": "Initial prompt",
        ])) { err in
            XCTAssertTrue(String(describing: err).contains("no synced event_id"))
        }
        _ = try core.dispatchRaw([
            "type": "create_side_chat",
            "parent_session_id": sid,
            "question": "Why QUIC?",
        ])
        let inviteRes = try core.dispatchRaw([
            "type": "secure_peer_generate_invite",
            "endpoint": "quic://127.0.0.1:7852",
        ])
        let inviteData = inviteRes["data"] as? [String: Any]
        XCTAssertNotNil(inviteData?["signature_hex"] as? String)

        _ = try core.dispatchRaw([
            "type": "send_team_mail",
            "team_id": "core",
            "recipient": "@@bulletin",
            "subject": "v2 ready",
            "body": "Rust core active",
        ])

        let snapFull = try core.snapshot()
        XCTAssertEqual(snapFull.theme, "light")
        XCTAssertEqual(snapFull.bandwidth_mode, "extreme")
        XCTAssertEqual(snapFull.jobs.count, 1)
        XCTAssertEqual(snapFull.pins.count, 0)
        XCTAssertEqual(snapFull.side_chats.count, 1)
        XCTAssertEqual(snapFull.secure_peers.count, 1)
        XCTAssertEqual(snapFull.team_mail.count, 1)

        // Export HTML must set strict CSP
        let exported = try core.dispatchRaw([
            "type": "export_session",
            "session_id": sid,
            "format": "html",
        ])
        let expData = exported["data"] as? [String: Any]
        let html = (expData?["content"] as? String) ?? ""
        XCTAssertTrue(html.contains("Content-Security-Policy"))
    }

    func testFleetAndQuicSyncDeltaCABIWrappers() throws {
        let fleet = try AgentsDockFleetBridge()
        let sessionsJSON = """
        [
          {"id":"s1","title":"Agent 1","backend":"claude","running":true},
          {"id":"s2","title":"Agent 2","backend":"codex","running":false}
        ]
        """
        let ingested = try fleet.ingestJSON(serverId: "srv-a", sessionsJSON: sessionsJSON)
        let stats = ingested["stats"] as? [String: Any]
        XCTAssertEqual(stats?["total_agents"] as? Int, 2)
        XCTAssertEqual(stats?["running_agents"] as? Int, 1)

        let running = try fleet.query(filter: "running", limit: 20)
        let runningItems = running["items"] as? [[String: Any]]
        XCTAssertEqual(runningItems?.count, 1)

        XCTAssertTrue(fleet.removeSession(serverId: "srv-a", sessionId: "s1"))
        let afterRemove = try fleet.query(filter: "all", limit: 20)
        XCTAssertEqual(afterRemove["total"] as? Int, 1)

        // Missing quic_addr returns structured {ok: false, error: ...} without crashing
        let profile = ServerProfileModel(id: "p1", name: "No QUIC", server_url: "http://127.0.0.1:7850")
        let quicRes = try AgentsDockCoreBridge.quicSyncDelta(profile: profile, clientLsn: 0)
        XCTAssertEqual(quicRes["ok"] as? Bool, false)
        XCTAssertNotNil(quicRes["error"] as? String)
    }

    func testSnapshotDecodingAndMarkdownBlockIndexedIds() throws {
        let json = """
        {
          "revision": 42,
          "theme": "dark",
          "bandwidth_mode": "auto",
          "connection_state": "online",
          "active_profile_id": "default",
          "active_session_id": "s1",
          "secondary_session_id": "s2",
          "profiles": [],
          "sessions": [],
          "folder_order": ["Research", "General"],
          "timeline": {"rows": [], "latest_seq": 3},
          "rendered_markdown_by_seq": {
            "3": [
              {"block_hash": "dup_hash", "block": {"kind": "thematic_break"}},
              {"block_hash": "dup_hash", "block": {"kind": "thematic_break"}}
            ]
          },
          "secondary_timeline": {"rows": [{"kind": "system_notice", "seq": 9, "level": "info", "message": "Split notice"}], "latest_seq": 9},
          "secondary_rendered_markdown_by_seq": {
            "9": [
              {"block_hash": "sec_h", "block": {"kind": "paragraph", "inlines": [{"kind": "math_inline", "latex": "E=mc^2"}]}}
            ]
          },
          "queued_turns": [{"id":"q1","session_id":"s1","prompt":"Next","position":0,"mode":"queue","created_at":"2026-12-05T00:00:00Z"}],
          "pins": [],
          "jobs": [],
          "surfaces": [{"id":"surf1","kind":"browser","name":"Docs","folder":"General","url":"https://example.com"}],
          "group_chats": [{"id":"g1","title":"Infra","latest_seq":5}],
          "files": [{"id":"f1","session_id":"s1","filename":"report.md","size":512,"content_type":"text/markdown","created_at":"2026-12-05T00:00:00Z"}],
          "canvases": [{"id":"c1","name":"Bench","path":"bench.html","revision":2,"size":1024,"updated_at":"2026-12-05T00:00:00Z","title":"Benchmark Report"}],
          "side_chats": [],
          "team_mail": [],
          "secure_peers": [],
          "outbox_count": 0,
          "draft": "hello",
          "metrics": {"transport":"adk2quic","bandwidth_mode":"auto","rtt_ms":9,"estimated_bps":100000,"bytes_raw_in":100,"bytes_wire_in":50,"bytes_raw_out":10,"bytes_wire_out":5,"frames_coalesced":1,"reconnect_count":0},
          "health": {"ok":true,"server_identity":"srv_id_1","default_cwd":"/srv/work","default_backend":"codex"},
          "runtime_catalog": {"backends":[{"backend":"codex","label":"Codex","available":true,"default_model":"gpt-5","default_effort":"high","models":[{"value":"gpt-5","label":"GPT-5"}],"efforts":[],"permission_modes":[]}]},
          "last_error": "temporary timeout"
        }
        """
        let snap = try JSONDecoder().decode(EngineSnapshotModel.self, from: Data(json.utf8))
        XCTAssertEqual(snap.folder_order, ["Research", "General"])
        XCTAssertEqual(snap.secondary_timeline.rows.count, 1)
        XCTAssertEqual(snap.secondary_timeline.rows[0].message, "Split notice")
        XCTAssertEqual(snap.secondary_rendered_markdown_by_seq["9"]?.first?.block.inlines?.first?.latex, "E=mc^2")
        XCTAssertEqual(snap.files.first?.filename, "report.md")
        XCTAssertEqual(snap.canvases.first?.displayTitle, "Benchmark Report")
        XCTAssertEqual(snap.health?.default_cwd, "/srv/work")
        XCTAssertEqual(snap.runtime_catalog.catalog(for: "codex")?.default_model, "gpt-5")
        XCTAssertEqual(snap.last_error, "temporary timeout")
        XCTAssertEqual(snap.surfaces.first?.url, "https://example.com")
        XCTAssertEqual(snap.group_chats.first?.title, "Infra")
        XCTAssertEqual(snap.queued_turns.count, 1)

        // Duplicate block_hash entries MUST produce distinct SwiftUI ForEach IDs using block index!
        let blocks = snap.rendered_markdown_by_seq["3"] ?? []
        XCTAssertEqual(blocks.count, 2)
        XCTAssertNotEqual(blocks[0].id, blocks[1].id)
        XCTAssertEqual(blocks[0].id, "0-dup_hash")
        XCTAssertEqual(blocks[1].id, "1-dup_hash")
    }

    func testTerminalKeyTranslatorAndIncrementalScreenBuffer() {
        // ANSI key sequences
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 126, characters: nil, charactersIgnoringModifiers: nil, control: false, shift: false, command: false), "\u{001B}[A")
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 125, characters: nil, charactersIgnoringModifiers: nil, control: false, shift: false, command: false), "\u{001B}[B")
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 124, characters: nil, charactersIgnoringModifiers: nil, control: false, shift: false, command: false), "\u{001B}[C")
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 123, characters: nil, charactersIgnoringModifiers: nil, control: false, shift: false, command: false), "\u{001B}[D")
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 115, characters: nil, charactersIgnoringModifiers: nil, control: false, shift: false, command: false), "\u{001B}[H")
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 119, characters: nil, charactersIgnoringModifiers: nil, control: false, shift: false, command: false), "\u{001B}[F")
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 51, characters: nil, charactersIgnoringModifiers: nil, control: false, shift: false, command: false), "\u{007F}")
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 117, characters: nil, charactersIgnoringModifiers: nil, control: false, shift: false, command: false), "\u{001B}[3~")
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 48, characters: "\t", charactersIgnoringModifiers: "\t", control: false, shift: false, command: false), "\t")
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 48, characters: "\t", charactersIgnoringModifiers: "\t", control: false, shift: true, command: false), "\u{001B}[Z")
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 36, characters: "\r", charactersIgnoringModifiers: "\r", control: false, shift: false, command: false), "\r")
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 8, characters: "\u{0003}", charactersIgnoringModifiers: "c", control: true, shift: false, command: false), "\u{0003}")
        XCTAssertEqual(TerminalKeyTranslator.translate(keyCode: 0, characters: "\u{0001}", charactersIgnoringModifiers: "a", control: true, shift: false, command: false), "\u{0001}")
        XCTAssertNil(TerminalKeyTranslator.translate(keyCode: 40, characters: "k", charactersIgnoringModifiers: "k", control: false, shift: false, command: true))

        // Incremental terminal screen buffer preservation & resets
        var buf = TerminalScreenBuffer()
        buf.apply(TerminalScreenSnapshotModel(
            session_id: "s1", cols: 80, rows: 4, cursor_row: 1, cursor_col: 2,
            cursor_visible: true, generation: 1, full_refresh: true,
            changed_rows: [
                TerminalRowDiffModel(row: 0, text: "row-zero", attrs: "0:3:0:1"),
                TerminalRowDiffModel(row: 1, text: "row-one", attrs: ""),
            ]
        ))
        XCTAssertEqual(buf.lines[0], "row-zero")
        XCTAssertEqual(buf.lines[1], "row-one")
        XCTAssertTrue(buf.cursorVisible)

        // Incremental diff updates only row 1; row 0 MUST remain preserved!
        buf.apply(TerminalScreenSnapshotModel(
            session_id: "s1", cols: 80, rows: 4, cursor_row: 2, cursor_col: 0,
            cursor_visible: false, generation: 2, full_refresh: false,
            changed_rows: [TerminalRowDiffModel(row: 1, text: "row-one-updated", attrs: "0:2:0:0")]
        ))
        XCTAssertEqual(buf.lines[0], "row-zero")
        XCTAssertEqual(buf.rowAttrs[0], "0:3:0:1")
        XCTAssertEqual(buf.lines[1], "row-one-updated")
        XCTAssertFalse(buf.cursorVisible)

        // Session switch resets previous session's lines
        buf.apply(TerminalScreenSnapshotModel(
            session_id: "s2", cols: 80, rows: 4, cursor_row: 0, cursor_col: 0,
            cursor_visible: true, generation: 1, full_refresh: false,
            changed_rows: [TerminalRowDiffModel(row: 0, text: "other-session", attrs: "")]
        ))
        XCTAssertEqual(buf.lines[0], "other-session")
        XCTAssertEqual(buf.lines[1], "")

        // Nil snapshot clears lines and hides cursor
        buf.apply(nil)
        XCTAssertTrue(buf.lines.isEmpty)
        XCTAssertFalse(buf.cursorVisible)

        // Attrs parsing & ANSI RGB mapping
        let runs = TerminalAttrParser.parseRuns(attrs: "0:3:0:1;4:0:0:0", lineLength: 8)
        XCTAssertEqual(runs.count, 2)
        XCTAssertEqual(runs[0], TerminalStyleRun(startCol: 0, endCol: 4, fgCode: 3, bgCode: 0, bold: true))
        XCTAssertEqual(runs[1], TerminalStyleRun(startCol: 4, endCol: 8, fgCode: 0, bgCode: 0, bold: false))
        XCTAssertNotNil(TerminalAttrParser.rgb(forCode: 3, isLight: false))
        XCTAssertNil(TerminalAttrParser.rgb(forCode: 0, isLight: false))
    }

    func testURLSchemeValidationAndTokenStore() throws {
        // Case-insensitive HTTP/HTTPS validation
        XCTAssertNotNil(URLSchemeValidator.validatedHTTPURL("HTTPS://Example.com/docs"))
        XCTAssertNotNil(URLSchemeValidator.validatedHTTPURL("http://127.0.0.1:7850"))
        XCTAssertNil(URLSchemeValidator.validatedHTTPURL("file:///etc/passwd"))
        XCTAssertNil(URLSchemeValidator.validatedHTTPURL("javascript:alert(1)"))
        XCTAssertNil(URLSchemeValidator.validatedHTTPURL("data:text/html,<h1>x</h1>"))

        // Markdown links allow http, https, mailto only
        XCTAssertNotNil(URLSchemeValidator.validatedMarkdownLinkURL("MAILTO:ops@example.com"))
        XCTAssertNotNil(URLSchemeValidator.validatedMarkdownLinkURL("https://agentsdock.dev"))
        XCTAssertNil(URLSchemeValidator.validatedMarkdownLinkURL("javascript:void(0)"))
        XCTAssertNil(URLSchemeValidator.validatedMarkdownLinkURL("file:///tmp/x"))

        // WKNavigationDelegate policy fencing
        XCTAssertTrue(URLSchemeValidator.shouldAllowWebKitNavigation(to: URL(string: "about:blank"), isHTMLMode: true))
        XCTAssertFalse(URLSchemeValidator.shouldAllowWebKitNavigation(to: URL(string: "about:blank"), isHTMLMode: false))
        XCTAssertTrue(URLSchemeValidator.shouldAllowWebKitNavigation(to: URL(string: "https://example.com"), isHTMLMode: false))
        XCTAssertFalse(URLSchemeValidator.shouldAllowWebKitNavigation(to: URL(string: "file:///etc/hosts"), isHTMLMode: true))
        XCTAssertFalse(URLSchemeValidator.shouldAllowWebKitNavigation(to: URL(string: "javascript:alert(1)"), isHTMLMode: true))

        // Token store lifecycle
        let store = InMemoryTokenStore()
        XCTAssertNil(store.readToken(profileId: "p1"))
        try store.saveToken("tok_123", profileId: "p1")
        XCTAssertEqual(store.readToken(profileId: "p1"), "tok_123")
        try store.saveToken("tok_456", profileId: "p1")
        XCTAssertEqual(store.readToken(profileId: "p1"), "tok_456")
        try store.deleteToken(profileId: "p1")
        XCTAssertNil(store.readToken(profileId: "p1"))
    }
}
