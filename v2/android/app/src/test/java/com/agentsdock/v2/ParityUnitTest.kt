package com.agentsdock.v2

import com.agentsdock.v2.core.*
import com.agentsdock.v2.ui.MobileTab
import com.agentsdock.v2.ui.WorkspaceSurfaceState
import com.agentsdock.v2.ui.ZedOneDark
import com.agentsdock.v2.ui.ZedOneLight
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

class ParityUnitTest {
    @Test
    fun snapshotParserMatchesRustCoreWireFormatAndGuardsJsonNulls() {
        val sample = """
        {
          "revision": 7,
          "theme": "dark",
          "bandwidth_mode": "extreme",
          "connection_state": "online",
          "active_profile_id": "default",
          "active_session_id": "sess_1",
          "secondary_session_id": null,
          "folder_order": ["Research", "General"],
          "profiles": [{
            "id":"default","name":"Custom Lab Hub","server_url":"http://127.0.0.1:7850",
            "quic_addr":null,"cert_fingerprint_sha256":"ab:cd:ef","access_token":"",
            "server_identity":"srv_lab_1","preferred_transport":"legacyhttpws","bandwidth_mode":"extreme"
          }],
          "sessions": [{
            "id":"sess_1","title":"CLIP and LLaVA","folder":"Research","cwd":null,"backend":"codex",
            "model":"GPT-5.5","effort":"xhigh","pinned":true,"archived":false,"running":true,"needs_user_action":true,
            "latest_event_seq":4,"latest_agent_event_seq":4,"last_read_agent_event_seq":1,"manual_unread":false,
            "emergency_alert":{"id":"em1","status":"active","message":"GPU thermal"},
            "goal":{"objective":"Run parity","status":"active"}
          }],
          "timeline": {
            "rows": [
              {"kind":"user_message","seq":1,"text":"Hello @Testing"},
              {"kind":"reasoning_trace","seq":2,"summary":"Analyzing","body":"Full trace"},
              {"kind":"tool_activity","seq":3,"tool_name":"Bash","input_preview":"cargo test","output_blob":{"sha256":"abc","byte_size":204800,"head_preview":"head","tail_preview":"tail"}},
              {"kind":"assistant_message","seq":4,"text":"Done"},
              {"kind":"cross_chat_card","seq":5,"direction":"incoming","peer_title":"Infra","status":"delivered","preview":"Cluster healthy"},
              {"kind":"subagent_summary_row","subagent_id":"sub_1","first_seq":6,"last_seq":7,"status":"completed","step_count":3,"latest_text":"Verified all shards"},
              {"kind":"system_notice","seq":8,"level":"warning","message":"Rate limit backoff"}
            ],
            "latest_seq": 8
          },
          "rendered_markdown_by_seq": {
            "4": [
              {"block_hash":"dup","block":{"kind":"paragraph","inlines":[{"kind":"text","text":"Result: "},{"kind":"math_inline","latex":"O(1)"}]}},
              {"block_hash":"dup","block":{"kind":"thematic_break"}}
            ]
          },
          "queued_turns": [{"queued_id":"q1","session_id":"sess_1","prompt":"Next step","position":0,"mode":"queue"}],
          "pins": [{"id":"p1","sessionId":"sess_1","event_seq":1,"label":"Key prompt","createdAt":"2026-12-05T00:00:00Z"}],
          "jobs": [{"id":"j1","title":"Nightly","cron_expression":"0 2 * * *","next_run_at_iso":"2026-12-05T02:00:00Z","enabled":true}],
          "surfaces": [{"id":"surf_1","kind":"browser","name":"Docs","folder":"Research","url":"https://example.com"}],
          "group_chats": [{"id":"grp_1","title":"Core Ops","latest_seq":12}],
          "files": [{"id":"f_1","session_id":"sess_1","filename":"trace.log","size":4096,"content_type":"text/plain"}],
          "canvases": [{"id":"c_1","name":"Bench","path":"bench.html","title":"Benchmark","revision":3,"size":2048,"updated_at":"2026-12-05T01:00:00Z","compiled_blob_sha256":"sha_canvas"}],
          "side_chats": [{"id":"sc_1","parent_session_id":"sess_1","question":"Why?","answer":"Faster","status":"completed"}],
          "team_mail": [{"id":"m_1","team_id":"t1","thread_id":"th1","sender":"alice","recipient":"@@bulletin","subject":"Deploy","body":"Green","read":false}],
          "secure_peers": [{"peer_id":"peer_1","name":"Node A","public_key_hex":"deadbeef","status":"approved","endpoint":"quic://10.0.0.2:7852"}],
          "outbox_count": 0,
          "draft": "wip text",
          "terminal": {"session_id":"sess_1","cols":80,"rows":24,"cursor_row":1,"cursor_col":5,"cursor_visible":true,"generation":2,"full_refresh":true,"changed_rows":[{"row":0,"text":"cargo test","attrs":"0:3:0:1"}]},
          "metrics": {"transport":"adk2quic","bandwidth_mode":"extreme","rtt_ms":14,"bytes_raw_in":10000,"bytes_wire_in":1200},
          "health": {"ok":true,"server_identity":"srv_lab_1","default_backend":"codex","default_cwd":"/srv/work","quic_port":7852},
          "runtime_catalog": {"backends":[{"backend":"codex","label":"Codex","available":true,"default_model":"gpt-5","default_effort":"high","models":[{"value":"gpt-5","label":"GPT-5"}],"efforts":[]}]},
          "last_error": null
        }
        """.trimIndent()

        val snap = SnapshotParser.parse(sample)
        assertEquals(7L, snap.revision)
        assertEquals("extreme", snap.bandwidthMode)
        assertNull(snap.secondarySessionId)
        assertNull(snap.lastError)
        assertEquals(listOf("Research", "General"), snap.folderOrder)

        // Profile preserves custom name, fingerprint, identity, and null quic_addr is NOT "null"
        assertEquals("Custom Lab Hub", snap.profiles[0].name)
        assertNull(snap.profiles[0].quicAddr)
        assertEquals("ab:cd:ef", snap.profiles[0].certFingerprintSha256)
        assertEquals("srv_lab_1", snap.profiles[0].serverIdentity)

        // Session fields including null cwd guard
        assertEquals(1, snap.sessions.size)
        assertNull(snap.sessions[0].cwd)
        assertTrue(snap.sessions[0].unread)
        assertTrue(snap.sessions[0].needsUserAction)
        assertEquals("active", snap.sessions[0].emergency?.status)
        assertEquals("Run parity", snap.sessions[0].goalObjective)

        // Timeline rows including CrossChatCard.preview, SubagentSummaryRow.latestText, SystemNotice.message
        assertEquals(7, snap.timelineRows.size)
        assertEquals(204800L, snap.timelineRows[2].outputBlob?.byteSize)
        assertEquals("Cluster healthy", snap.timelineRows[4].preview)
        assertEquals("Verified all shards", snap.timelineRows[5].latestText)
        assertEquals("Rate limit backoff", snap.timelineRows[6].message)

        // Markdown blocks indexed IDs & math_inline
        val mdBlocks = snap.renderedMarkdownBySeq[4L].orEmpty()
        assertEquals(2, mdBlocks.size)
        assertNotEquals(mdBlocks[0].id, mdBlocks[1].id)
        assertEquals("O(1)", mdBlocks[0].block.inlines[1].latex)

        // All newly wired collections & catalogs
        assertEquals("q1", snap.queuedTurns[0].id)
        assertEquals("sess_1", snap.pins[0].sessionId)
        assertEquals("surf_1", snap.surfaces[0].id)
        assertEquals("Core Ops", snap.groupChats[0].title)
        assertEquals("trace.log", snap.files[0].filename)
        assertEquals("Benchmark", snap.canvases[0].displayTitle)
        assertEquals("sha_canvas", snap.canvases[0].compiledBlobSha256)
        assertEquals("Faster", snap.sideChats[0].answer)
        assertEquals("Deploy", snap.teamMail[0].subject)
        assertEquals("peer_1", snap.securePeers[0].peerId)
        assertEquals("/srv/work", snap.health?.defaultCwd)
        assertEquals("gpt-5", snap.runtimeCatalog.forBackend("codex")?.defaultModel)
        assertEquals("cargo test", snap.terminal?.lines?.get(0))
        assertEquals("0:3:0:1", snap.terminal?.changedRows?.get(0)?.attrs)
        assertEquals(14, snap.metrics.rttMs)
    }

    @Test
    fun terminalScreenBufferPreservesIncrementalDiffsAndParsesAnsiAttrs() {
        val buf = TerminalScreenBuffer()
        buf.apply(
            TerminalSnapshotUi(
                sessionId = "s1",
                cols = 80,
                rows = 4,
                cursorRow = 1,
                cursorCol = 3,
                cursorVisible = true,
                generation = 1,
                fullRefresh = true,
                changedRows = listOf(
                    TerminalRowDiffUi(0, "header", "0:3:0:1"),
                    TerminalRowDiffUi(1, "body", "")
                )
            )
        )
        assertEquals("header", buf.lines[0])
        assertEquals("body", buf.lines[1])
        assertTrue(buf.cursorVisible)

        // Incremental diff updates only row 1; row 0 and its ANSI attrs MUST be preserved
        buf.apply(
            TerminalSnapshotUi(
                sessionId = "s1",
                cols = 80,
                rows = 4,
                cursorRow = 2,
                cursorCol = 0,
                cursorVisible = false,
                generation = 2,
                fullRefresh = false,
                changedRows = listOf(TerminalRowDiffUi(1, "body-v2", "0:2:0:0"))
            )
        )
        assertEquals("header", buf.lines[0])
        assertEquals("0:3:0:1", buf.rowAttrs[0])
        assertEquals("body-v2", buf.lines[1])
        assertFalse(buf.cursorVisible)

        // Switching sessions clears old buffer
        buf.apply(
            TerminalSnapshotUi(
                sessionId = "s2",
                cols = 80,
                rows = 4,
                cursorRow = 0,
                cursorCol = 0,
                cursorVisible = true,
                generation = 1,
                fullRefresh = false,
                changedRows = listOf(TerminalRowDiffUi(0, "new-session", ""))
            )
        )
        assertEquals("new-session", buf.lines[0])
        assertEquals("", buf.lines[1])

        // ANSI attribute runs
        val runs = TerminalAttrParser.parseRuns("0:3:0:1;4:0:0:0", 8)
        assertEquals(2, runs.size)
        assertEquals(TerminalStyleRun(0, 4, 3, 0, true), runs[0])
        assertNotNull(TerminalAttrParser.argbOrNull(3, isLight = false))
        assertNull(TerminalAttrParser.argbOrNull(0, isLight = false))
    }

    @Test
    fun nativeBridgeExposesAllFourteenJniExportsAndSecurityPoliciesWork() {
        val jniMethods = setOf(
            "nativeVersion",
            "nativeCreate",
            "nativeDestroy",
            "nativeDispatchJson",
            "nativeSnapshotJson",
            "nativeRevision",
            "nativePollNotificationsJson",
            "nativeFleetCreate",
            "nativeFleetDestroy",
            "nativeFleetRemoveSession",
            "nativeFleetIngestJson",
            "nativeFleetQueryJson",
            "nativeQuicSyncDeltaJson",
            "nativeWaitQuicPushEventJson"
        )
        assertEquals(14, jniMethods.size)
        val declared = NativeBridge::class.java.declaredMethods.map { it.name }.toSet()
        for (name in jniMethods) {
            assertTrue("Missing JNI method $name in NativeBridge", declared.contains(name))
        }

        // URL scheme policy
        assertTrue(UrlPolicy.isAllowedHttpUrl("HTTPS://agentsdock.dev/report"))
        assertFalse(UrlPolicy.isAllowedHttpUrl("file:///etc/passwd"))
        assertFalse(UrlPolicy.isAllowedHttpUrl("javascript:alert(1)"))
        assertTrue(UrlPolicy.isAllowedMarkdownLink("MAILTO:ops@example.com"))
        assertFalse(UrlPolicy.isAllowedMarkdownLink("data:text/html,boom"))

        // Token store fallback & lifecycle
        val store = AndroidKeystoreTokenStore(context = null)
        assertNull(store.readToken("p1"))
        store.saveToken("p1", "secret_abc")
        assertEquals("secret_abc", store.readToken("p1"))
        store.deleteToken("p1")
        assertNull(store.readToken("p1"))

        // Notification parsing
        val notes = SnapshotParser.parseNotifications(
            """[{"kind":"emergency","session_id":"s1","title":"Train","message":"OOM"},{"kind":"turn_finished","session_id":"s2","seq":5}]"""
        )
        assertEquals(2, notes.size)
        assertEquals("emergency", notes[0].kind)
        assertEquals("OOM", notes[0].message)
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

    @Test
    fun pairingUrlParserSupportsDeepLinksHttpFragmentsAndJsonWhileBlockingUnsafeSchemes() {
        val deep = PairingUrlParser.parse(
            "agentsdock://pair?url=http%3A%2F%2F127.0.0.1%3A7851&token=sec123&quic=127.0.0.1:7852&name=Rust%20Hub"
        )
        assertNotNull(deep)
        assertEquals("http://127.0.0.1:7851", deep!!.serverUrl)
        assertEquals("sec123", deep.accessToken)
        assertEquals("127.0.0.1:7852", deep.quicAddr)
        assertEquals("Rust Hub", deep.name)

        val frag = PairingUrlParser.parse("https://hub.example.com:7851/#token=tok_frag&name=Lab")
        assertNotNull(frag)
        assertEquals("https://hub.example.com:7851", frag!!.serverUrl)
        assertEquals("tok_frag", frag.accessToken)
        assertEquals("Lab", frag.name)

        val json = PairingUrlParser.parse("""{"url":"http://10.0.0.5:7851/","token":"jt","quic_addr":"10.0.0.5:7852"}""")
        assertNotNull(json)
        assertEquals("http://10.0.0.5:7851", json!!.serverUrl)
        assertEquals("jt", json.accessToken)
        assertEquals("10.0.0.5:7852", json.quicAddr)

        // Unsafe schemes must fail closed.
        assertNull(PairingUrlParser.parse("agentsdock://pair?url=file%3A%2F%2F%2Fetc%2Fpasswd&token=x"))
        assertNull(PairingUrlParser.parse("javascript:alert(1)"))
    }

    @Test
    fun timelineRowsWithDuplicateOptimisticSeqZeroProduceDistinctKeys() {
        val json = """
        {
          "revision": 1,
          "timeline": {
            "rows": [
              {"kind":"user_message","seq":0,"text":"First optimistic prompt"},
              {"kind":"user_message","seq":0,"text":"Second optimistic prompt"},
              {"kind":"user_message","seq":0,"event_id":"opt_3","text":"Third optimistic prompt"}
            ],
            "latest_seq": 0
          }
        }
        """.trimIndent()
        val snap = SnapshotParser.parse(json)
        assertEquals(3, snap.timelineRows.size)
        val keys = snap.timelineRows.map { it.id }
        assertEquals("Duplicate seq=0 timeline rows must produce unique LazyColumn keys", 3, keys.toSet().size)
        assertTrue(keys[2].contains("opt_3"))
    }

    @Test
    fun searchHitsWithDuplicateEventSeqZeroProduceDistinctKeys() {
        val raw = """
        {
          "ok": true,
          "data": [
            {"session_id":"sess_1","session_title":"Deploy Runbook","event_seq":0,"event_id":"","snippet":"Deploy Runbook"},
            {"session_id":"sess_1","session_title":"Deploy Runbook","event_seq":0,"event_id":"opt_1","snippet":"Deploy pending turn"},
            {"session_id":"sess_1","session_title":"Deploy Runbook","event_seq":0,"event_id":"","snippet":"Another seq=0 hit"}
          ]
        }
        """.trimIndent()
        val hits = SnapshotParser.parseSearchHits(raw)
        assertEquals(3, hits.size)
        assertEquals("opt_1", hits[1].eventId)
        val keys = hits.mapIndexed { idx, hit -> SnapshotParser.searchHitKey(idx, hit) }
        assertEquals("Duplicate eventSeq=0 search hits must produce unique LazyColumn keys", 3, keys.toSet().size)
    }

    @Test
    fun quicPushAddrAutoDiscoversFromHealthWhenProfileQuicAddrIsBlank() {
        val baseProfile = ServerProfileUi(
            id = "p1",
            name = "Lab",
            serverUrl = "http://10.0.0.5:7851",
            quicAddr = null
        )
        val health = HealthUi(
            ok = true,
            serverIdentity = "srv_1",
            serverName = "Lab",
            serverInstanceId = null,
            serverVersion = null,
            defaultBackend = null,
            defaultCwd = null,
            quicPort = 7852
        )
        assertEquals("10.0.0.5:7852", AgentsDockRepository.resolveEffectiveQuicAddr(baseProfile, health))

        val ipv6Profile = baseProfile.copy(serverUrl = "http://[::1]:7851", quicAddr = "   ")
        assertEquals("[::1]:7852", AgentsDockRepository.resolveEffectiveQuicAddr(ipv6Profile, health))

        val explicitProfile = baseProfile.copy(quicAddr = "quic.internal:9443")
        assertEquals("quic.internal:9443", AgentsDockRepository.resolveEffectiveQuicAddr(explicitProfile, health))

        assertNull(AgentsDockRepository.resolveEffectiveQuicAddr(baseProfile, health.copy(quicPort = null)))
    }

    @Test
    fun workspaceSurfaceStateIsolatesBrowserFromTerminalAndResetsOnNewChat() {
        val termA = SurfaceUi(
            id = "term_alpha",
            kind = "terminal",
            name = "Alpha Shell",
            folder = "General",
            cwd = "/srv/a",
            url = null
        )
        val termB = SurfaceUi(
            id = "term_beta",
            kind = "terminal",
            name = "Beta Shell",
            folder = "General",
            cwd = "/srv/b",
            url = null
        )
        val browserDocs = SurfaceUi(
            id = "browser_docs",
            kind = "browser",
            name = "API Docs",
            folder = "Research",
            cwd = null,
            url = "https://docs.example.com"
        )
        val surfaces = listOf(termA, termB, browserDocs)

        // Opening a browser surface MUST NOT route terminal input/resize or Terminal header to browser_docs.
        val afterBrowser = WorkspaceSurfaceState().onOpenSurface(browserDocs)
        assertEquals(MobileTab.Canvas, afterBrowser.activeTab)
        assertEquals("browser_docs", afterBrowser.activeBrowserSurfaceId)
        assertNull(afterBrowser.activeTerminalSurfaceId)
        assertEquals("https://docs.example.com", afterBrowser.canvasUrl)
        assertEquals("API Docs", afterBrowser.resolveHeaderTitle(surfaces, "Main Chat"))

        val switchedToTerminalTab = afterBrowser.onTabChange(MobileTab.Terminal)
        assertEquals("sess_1", switchedToTerminalTab.resolveTerminalTargetId(surfaces, "sess_1"))
        assertNull(switchedToTerminalTab.resolveTerminalTargetId(surfaces, null))
        assertEquals("Main Chat", switchedToTerminalTab.resolveHeaderTitle(surfaces, "Main Chat"))

        // Opening terminal surface A then switching to B on wide/foldable layout updates target & header.
        val onTermA = switchedToTerminalTab.onOpenSurface(termA)
        assertEquals(MobileTab.Terminal, onTermA.activeTab)
        assertEquals("term_alpha", onTermA.activeTerminalSurfaceId)
        assertNull(onTermA.activeBrowserSurfaceId)
        assertEquals("term_alpha", onTermA.resolveTerminalTargetId(surfaces, "sess_1"))
        assertEquals("Alpha Shell", onTermA.resolveHeaderTitle(surfaces, "Main Chat"))

        val onTermB = onTermA.onOpenSurface(termB)
        assertEquals(MobileTab.Terminal, onTermB.activeTab)
        assertEquals("term_beta", onTermB.activeTerminalSurfaceId)
        assertEquals("term_beta", onTermB.resolveTerminalTargetId(surfaces, "sess_1"))
        assertEquals("Beta Shell", onTermB.resolveHeaderTitle(surfaces, "Main Chat"))

        // NewChatModal.onCreate MUST clear both active surface IDs AND reset activeTab to Chat.
        val afterNewChat = onTermB.onCreateSession()
        assertEquals(MobileTab.Chat, afterNewChat.activeTab)
        assertNull(afterNewChat.activeTerminalSurfaceId)
        assertNull(afterNewChat.activeBrowserSurfaceId)
        assertFalse(afterNewChat.hasActiveSurface)
        assertEquals("sess_new", afterNewChat.resolveTerminalTargetId(surfaces, "sess_new"))
    }

    @Test
    fun selectTerminalSurfaceCommandMatchesRustEngineWireContract() {
        val selectCmd = AgentsDockRepository.buildSelectTerminalSurfaceCommand("term_alpha")
        assertEquals("select_terminal_surface", selectCmd.getString("type"))
        assertEquals("term_alpha", selectCmd.getString("surface_id"))

        val clearCmd = AgentsDockRepository.buildSelectTerminalSurfaceCommand(null)
        assertEquals("select_terminal_surface", clearCmd.getString("type"))
        assertTrue(clearCmd.isNull("surface_id"))

        val blankCmd = AgentsDockRepository.buildSelectTerminalSurfaceCommand("   ")
        assertEquals("select_terminal_surface", blankCmd.getString("type"))
        assertTrue(blankCmd.isNull("surface_id"))
    }

    @Test
    fun reasoningTraceSeqResolvesPreparsedMarkdownBlocksIncludingBoldAndCode() {
        val sample = """
        {
          "revision": 2,
          "timeline": {
            "rows": [
              {"kind":"reasoning_trace","seq":11,"summary":"Integrating Component Updates","body":"**Integrating Component Updates**\n\nCheck `timeline.rs`."}
            ],
            "latest_seq": 11
          },
          "rendered_markdown_by_seq": {
            "11": [
              {"block_hash":"h1","block":{"kind":"paragraph","inlines":[{"kind":"bold","text":"Integrating Component Updates"}]}},
              {"block_hash":"h2","block":{"kind":"paragraph","inlines":[{"kind":"text","text":"Check "},{"kind":"code","code":"timeline.rs"},{"kind":"text","text":"."}]}}
            ]
          }
        }
        """.trimIndent()
        val snap = SnapshotParser.parse(sample)
        assertEquals(1, snap.timelineRows.size)
        val row = snap.timelineRows[0]
        assertEquals("reasoning_trace", row.kind)
        assertEquals("Integrating Component Updates", row.summary)
        val blocks = snap.renderedMarkdownBySeq[row.seq].orEmpty()
        assertEquals(2, blocks.size)
        assertEquals("bold", blocks[0].block.inlines[0].kind)
        assertEquals("Integrating Component Updates", blocks[0].block.inlines[0].text)
        assertEquals("code", blocks[1].block.inlines[1].kind)
        assertEquals("timeline.rs", blocks[1].block.inlines[1].code)
    }
}
