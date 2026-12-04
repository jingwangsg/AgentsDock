import AgentsDockCoreSwift
import XCTest

final class AgentsDockMacParityTests: XCTestCase {
    func testSwiftToRustFFIFullBehavioralParity() throws {
        let core = try AgentsDockCoreBridge(dbPath: ":memory:")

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

        // 2. Offline turn admission + queue + reorder + outbox durability
        try core.sendTurn(sessionId: sid, prompt: "Measure QUIC latency on 27 KiB/s relay", mode: "start")
        try core.sendTurn(sessionId: sid, prompt: "Follow-up task A", mode: "queue")
        try core.sendTurn(sessionId: sid, prompt: "Follow-up task B", mode: "queue")

        let snap1 = try core.snapshot()
        XCTAssertEqual(snap1.sessions.count, 1)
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

        // 4. Emergency Alert survives MarkRead until explicit Acknowledge
        _ = try core.dispatchRaw([
            "type": "raise_emergency",
            "session_id": sid,
            "message": "GPU thermal throttling",
        ])
        _ = try core.dispatchRaw(["type": "mark_read", "session_id": sid])
        let snapEm = try core.snapshot()
        XCTAssertEqual(snapEm.sessions.first?.emergency_alert?.status, "active")

        _ = try core.dispatchRaw(["type": "acknowledge_emergency", "session_id": sid])
        let snapAck = try core.snapshot()
        XCTAssertEqual(snapAck.sessions.first?.emergency_alert?.status, "acknowledged")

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
            "data_utf8": "$ cargo test\r\nALL PARITY CHECKS PASSED\r\n",
        ])
        let snapTerm = try core.snapshot()
        XCTAssertNotNil(snapTerm.terminal)
        XCTAssertTrue(
            snapTerm.terminal?.changed_rows.contains { $0.text.contains("ALL PARITY CHECKS PASSED") } ?? false
        )

        // 6. Theme, Bandwidth Mode, Jobs, Pins, SideChat, SecurePeer, TeamMail, Fork, Export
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
        _ = try core.dispatchRaw([
            "type": "add_pin",
            "session_id": sid,
            "event_seq": 1,
            "label": "Initial prompt",
        ])
        _ = try core.dispatchRaw([
            "type": "create_side_chat",
            "parent_session_id": sid,
            "question": "Why QUIC?",
        ])
        _ = try core.dispatchRaw([
            "type": "secure_peer_generate_invite",
            "endpoint": "quic://127.0.0.1:7852",
        ])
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
        XCTAssertEqual(snapFull.pins.count, 1)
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
}
