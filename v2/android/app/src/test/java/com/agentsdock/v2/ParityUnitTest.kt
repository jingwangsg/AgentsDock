package com.agentsdock.v2

import com.agentsdock.v2.core.SnapshotParser
import com.agentsdock.v2.ui.ZedOneDark
import com.agentsdock.v2.ui.ZedOneLight
import org.junit.Assert.*
import org.junit.Test

class ParityUnitTest {
    @Test
    fun snapshotParserMatchesRustCoreWireFormat() {
        val sample = """
        {
          "revision": 7,
          "theme": "dark",
          "bandwidth_mode": "extreme",
          "connection_state": "online",
          "active_profile_id": "default",
          "active_session_id": "sess_1",
          "profiles": [{"id":"default","name":"Rust Hub v2","server_url":"http://10.0.2.2:7851","quic_addr":"10.0.2.2:7852","access_token":"","bandwidth_mode":"extreme"}],
          "sessions": [{
            "id":"sess_1","title":"CLIP and LLaVA","folder":"Research","backend":"codex",
            "model":"GPT-5.5","effort":"xhigh","pinned":true,"archived":false,"running":true,
            "latest_event_seq":4,"latest_agent_event_seq":4,"last_read_agent_event_seq":1,"manual_unread":false,
            "emergency_alert":{"id":"em1","status":"active","message":"GPU thermal"},
            "goal":{"objective":"Run parity","status":"active"}
          }],
          "timeline": {
            "rows": [
              {"kind":"user_message","seq":1,"text":"Hello @Testing"},
              {"kind":"reasoning_trace","seq":2,"summary":"Analyzing","body":"Full trace"},
              {"kind":"tool_activity","seq":3,"tool_name":"Bash","input_preview":"cargo test","output_blob":{"sha256":"abc","byte_size":204800,"head_preview":"head","tail_preview":"tail"}},
              {"kind":"assistant_message","seq":4,"text":"Done"}
            ],
            "latest_seq": 4
          },
          "queued_turns": [{"id":"q1","prompt":"Next step","position":0,"mode":"queue"}],
          "pins": [{"id":"p1","session_id":"sess_1","event_seq":1,"label":"Key prompt"}],
          "jobs": [{"id":"j1","title":"Nightly","cron_expression":"0 2 * * *","next_run_at_iso":"2026-12-05T02:00:00Z"}],
          "outbox_count": 0,
          "draft": "",
          "terminal": {"cols":80,"rows":24,"cursor_row":1,"cursor_col":5,"changed_rows":[{"row":0,"text":"$ cargo test"}]},
          "metrics": {"transport":"adk2quic","bandwidth_mode":"extreme","rtt_ms":14,"bytes_raw_in":10000,"bytes_wire_in":1200}
        }
        """.trimIndent()

        val snap = SnapshotParser.parse(sample)
        assertEquals(7L, snap.revision)
        assertEquals("extreme", snap.bandwidthMode)
        assertEquals(1, snap.sessions.size)
        assertTrue(snap.sessions[0].unread)
        assertEquals("active", snap.sessions[0].emergency?.status)
        assertEquals("Run parity", snap.sessions[0].goalObjective)
        assertEquals(4, snap.timelineRows.size)
        assertEquals(204800L, snap.timelineRows[2].outputBlob?.byteSize)
        assertEquals(1, snap.queuedTurns.size)
        assertEquals(1, snap.pins.size)
        assertEquals(1, snap.jobs.size)
        assertEquals("$ cargo test", snap.terminal?.lines?.get(0))
        assertEquals(14, snap.metrics.rttMs)
    }

    @Test
    fun zedPaletteMatchesExactOriginalTokens() {
        assertFalse(ZedOneDark.isLight)
        assertTrue(ZedOneLight.isLight)
        assertEquals(0xFF2F343E.toInt(), ZedOneDark.background.value.shr(32).toInt())
        assertEquals(0xFF282C33.toInt(), ZedOneDark.surface.value.shr(32).toInt())
        assertEquals(0xFFEBEBEC.toInt(), ZedOneLight.background.value.shr(32).toInt())
        assertEquals(0xFFFAFAFA.toInt(), ZedOneLight.surface.value.shr(32).toInt())
    }
}
