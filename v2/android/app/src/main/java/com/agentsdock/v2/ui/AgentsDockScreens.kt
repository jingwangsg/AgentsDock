package com.agentsdock.v2.ui

import android.webkit.WebView
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import com.agentsdock.v2.core.*
import org.json.JSONObject

enum class MobileTab(val label: String) {
    Chat("Chat"),
    Pinned("Pinned"),
    Terminal("Terminal"),
    Canvas("Canvas")
}

/**
 * Pixel-matched native Android AgentsDock UI matching `docs/assets/agentsdock-overview.png`
 * and `mobile-react/src/theme.ts` (Zed One Dark `#2f343e`/`#282c33` & One Light `#ebebec`/`#fafafa`).
 * Automatically adapts between phone single-pane and foldable/tablet dual-pane!
 */
@Composable
fun AgentsDockRootScreen(repo: AgentsDockRepository) {
    val snap by repo.snapshot.collectAsState()
    val searchHits by repo.searchHits.collectAsState()
    val expandedBlobs by repo.expandedBlobs.collectAsState()
    val statusLine by repo.statusLine.collectAsState()

    val palette = if (snap.theme == "light") ZedOneLight else ZedOneDark
    var showChatScreen by remember { mutableStateOf(false) }
    var showSettings by remember { mutableStateOf(false) }
    var showNewChat by remember { mutableStateOf(false) }
    var activeTab by remember { mutableStateOf(MobileTab.Chat) }
    var searchQuery by remember { mutableStateOf("") }
    var draftText by remember(snap.activeSessionId) { mutableStateOf(snap.draft) }
    var filterMode by remember { mutableStateOf("all") }

    BoxWithConstraints(
        modifier = Modifier
            .fillMaxSize()
            .background(palette.background)
            .statusBarsPadding()
            .navigationBarsPadding()
            .imePadding()
    ) {
        val isWideFoldable = maxWidth >= 680.dp

        if (isWideFoldable) {
            Row(Modifier.fillMaxSize()) {
                Box(Modifier.width(300.dp).fillMaxHeight()) {
                    SidebarScreen(
                        snap = snap,
                        palette = palette,
                        searchQuery = searchQuery,
                        searchHits = searchHits,
                        filterMode = filterMode,
                        onFilterChange = { filterMode = it },
                        onSearchChange = {
                            searchQuery = it
                            repo.search(it)
                        },
                        onSelectSession = { sid ->
                            repo.selectSession(sid)
                            activeTab = MobileTab.Chat
                        },
                        onSync = { repo.syncNow() },
                        onNewChat = { showNewChat = true },
                        onOpenSettings = { showSettings = true }
                    )
                }
                Box(Modifier.width(1.dp).fillMaxHeight().background(palette.border))
                Box(Modifier.weight(1f).fillMaxHeight()) {
                    ChatDetailScreen(
                        snap = snap,
                        palette = palette,
                        activeTab = activeTab,
                        onTabChange = { activeTab = it },
                        draftText = draftText,
                        onDraftChange = { draftText = it },
                        expandedBlobs = expandedBlobs,
                        statusLine = statusLine,
                        showBack = false,
                        onBack = {},
                        repo = repo
                    )
                }
            }
        } else {
            if (!showChatScreen || snap.activeSession == null) {
                SidebarScreen(
                    snap = snap,
                    palette = palette,
                    searchQuery = searchQuery,
                    searchHits = searchHits,
                    filterMode = filterMode,
                    onFilterChange = { filterMode = it },
                    onSearchChange = {
                        searchQuery = it
                        repo.search(it)
                    },
                    onSelectSession = { sid ->
                        repo.selectSession(sid)
                        activeTab = MobileTab.Chat
                        showChatScreen = true
                    },
                    onSync = { repo.syncNow() },
                    onNewChat = { showNewChat = true },
                    onOpenSettings = { showSettings = true }
                )
            } else {
                ChatDetailScreen(
                    snap = snap,
                    palette = palette,
                    activeTab = activeTab,
                    onTabChange = { activeTab = it },
                    draftText = draftText,
                    onDraftChange = { draftText = it },
                    expandedBlobs = expandedBlobs,
                    statusLine = statusLine,
                    showBack = true,
                    onBack = { showChatScreen = false },
                    repo = repo
                )
            }
        }

        if (showNewChat) {
            NewChatModal(
                palette = palette,
                onDismiss = { showNewChat = false },
                onCreate = { title, backend, folder ->
                    repo.createSession(title, backend, folder)
                    showNewChat = false
                    showChatScreen = true
                }
            )
        }

        if (showSettings) {
            SettingsModal(
                snap = snap,
                palette = palette,
                onDismiss = { showSettings = false },
                repo = repo
            )
        }
    }
}

@Composable
private fun SidebarScreen(
    snap: EngineSnapshotUi,
    palette: ZedPalette,
    searchQuery: String,
    searchHits: List<SearchHitUi>,
    filterMode: String,
    onFilterChange: (String) -> Unit,
    onSearchChange: (String) -> Unit,
    onSelectSession: (String) -> Unit,
    onSync: () -> Unit,
    onNewChat: () -> Unit,
    onOpenSettings: () -> Unit
) {
    val activeSessions = remember(snap.sessions, filterMode) {
        snap.sessions.filter { s ->
            !s.archived && when (filterMode) {
                "running" -> s.running
                "unread" -> s.unread
                "emergency" -> s.emergency?.status == "active"
                else -> true
            }
        }
    }
    val runningCount = snap.sessions.count { it.running && !it.archived }
    val unreadTotal = snap.sessions.count { it.unread }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(palette.background)
            .padding(horizontal = 12.dp)
    ) {
        // Wordmark + action icon bar matching overview mobile screenshot
        Spacer(Modifier.height(10.dp))
        Text(
            text = "AgentsDock",
            color = palette.text,
            fontFamily = IbmPlexSansFamily,
            fontWeight = FontWeight.SemiBold,
            fontSize = 18.sp
        )
        Spacer(Modifier.height(10.dp))

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween
        ) {
            SidebarTopAction("↻", "Sync", palette, onSync)
            SidebarTopAction("+", "New", palette, onNewChat)
            SidebarTopAction("⚙", "Settings", palette, onOpenSettings)
        }

        Spacer(Modifier.height(10.dp))

        // Server selector pill (green dot + name + address + blue unread pill)
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .background(palette.surface, RoundedCornerShape(ZedRadii.popover))
                .border(1.dp, palette.border, RoundedCornerShape(ZedRadii.popover))
                .clickable { onOpenSettings() }
                .padding(horizontal = 12.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically
        ) {
            val dotColor = when (snap.connectionState) {
                "online" -> palette.green
                "offline" -> palette.red
                else -> palette.blue
            }
            Box(Modifier.size(8.dp).clip(CircleShape).background(dotColor))
            Spacer(Modifier.width(10.dp))
            Column(Modifier.weight(1f)) {
                Text(
                    text = snap.activeProfile?.name ?: "Rust Hub v2",
                    color = palette.text,
                    fontFamily = IbmPlexSansFamily,
                    fontWeight = FontWeight.Medium,
                    fontSize = 14.sp,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis
                )
                Text(
                    text = (snap.activeProfile?.serverUrl ?: "10.0.2.2:7851")
                        .removePrefix("http://").removePrefix("https://"),
                    color = palette.faint,
                    fontFamily = LilexMonoFamily,
                    fontSize = 11.sp,
                    maxLines = 1
                )
            }
            if (unreadTotal > 0) {
                Box(
                    modifier = Modifier
                        .background(palette.blue, CircleShape)
                        .padding(horizontal = 7.dp, vertical = 2.dp)
                ) {
                    Text(
                        text = "$unreadTotal",
                        color = palette.textOnAccent,
                        fontSize = 11.sp,
                        fontWeight = FontWeight.SemiBold
                    )
                }
            }
        }

        Spacer(Modifier.height(8.dp))

        // Search chats and history (FTS5)
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
                .border(1.dp, palette.border, RoundedCornerShape(ZedRadii.compact))
                .padding(horizontal = 10.dp, vertical = 9.dp)
        ) {
            if (searchQuery.isEmpty()) {
                Text(
                    text = "Search chats and history (FTS5)...",
                    color = palette.faint,
                    fontFamily = IbmPlexSansFamily,
                    fontSize = 13.sp
                )
            }
            BasicTextField(
                value = searchQuery,
                onValueChange = onSearchChange,
                singleLine = true,
                textStyle = TextStyle(
                    color = palette.text,
                    fontFamily = IbmPlexSansFamily,
                    fontSize = 13.sp
                ),
                cursorBrush = SolidColor(palette.blue),
                modifier = Modifier.fillMaxWidth()
            )
        }

        // Fleet filter pills (essential when tracking up to 1,000 concurrent agents!)
        Row(
            modifier = Modifier.fillMaxWidth().padding(vertical = 8.dp),
            horizontalArrangement = Arrangement.spacedBy(6.dp)
        ) {
            listOf("all" to "All", "running" to "Running", "unread" to "Unread", "emergency" to "Alert").forEach { (key, label) ->
                val active = filterMode == key
                Box(
                    modifier = Modifier
                        .background(
                            if (active) palette.selected else palette.surface,
                            RoundedCornerShape(ZedRadii.compact)
                        )
                        .border(1.dp, if (active) palette.borderFocused else palette.borderSoft, RoundedCornerShape(ZedRadii.compact))
                        .clickable { onFilterChange(key) }
                        .padding(horizontal = 8.dp, vertical = 4.dp)
                ) {
                    Text(
                        text = label,
                        color = if (active) palette.text else palette.muted,
                        fontFamily = IbmPlexSansFamily,
                        fontSize = 11.5.sp
                    )
                }
            }
        }

        // Virtualized chat list / search results (smooth at 1,000+ rows via stable keys!)
        LazyColumn(
            modifier = Modifier.weight(1f).fillMaxWidth(),
            verticalArrangement = Arrangement.spacedBy(2.dp)
        ) {
            if (searchQuery.isNotBlank()) {
                items(searchHits, key = { "${it.sessionId}:${it.eventSeq}" }) { hit ->
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
                            .clickable { onSelectSession(hit.sessionId) }
                            .padding(10.dp)
                    ) {
                        Text(hit.sessionTitle, color = palette.text, fontWeight = FontWeight.Medium, fontSize = 13.sp)
                        Text(hit.snippet, color = palette.muted, fontSize = 11.5.sp, maxLines = 2)
                    }
                }
            } else {
                items(activeSessions, key = { it.id }) { sess ->
                    val selected = snap.activeSessionId == sess.id
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .background(
                                if (selected) palette.selected else palette.background,
                                RoundedCornerShape(ZedRadii.compact)
                            )
                            .clickable { onSelectSession(sess.id) }
                            .padding(horizontal = 8.dp, vertical = 9.dp),
                        verticalAlignment = Alignment.CenterVertically
                    ) {
                        Image(
                            painter = painterResource(id = backendDrawable(sess.backend)),
                            contentDescription = sess.backend,
                            modifier = Modifier.size(22.dp).clip(RoundedCornerShape(4.dp))
                        )
                        Spacer(Modifier.width(10.dp))
                        Column(Modifier.weight(1f)) {
                            Text(
                                text = sess.title,
                                color = palette.text,
                                fontFamily = IbmPlexSansFamily,
                                fontWeight = FontWeight.Medium,
                                fontSize = 14.sp,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis
                            )
                            val meta = buildString {
                                append(sess.backend.replaceFirstChar { it.uppercase() })
                                if (!sess.model.isNullOrBlank()) append(" · ${sess.model}")
                                if (sess.running) append(" · running")
                            }
                            Text(
                                text = meta,
                                color = if (sess.running) palette.blue else palette.faint,
                                fontFamily = IbmPlexSansFamily,
                                fontSize = 11.5.sp,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis
                            )
                        }
                        Spacer(Modifier.width(6.dp))
                        when {
                            sess.emergency?.status == "active" ->
                                Box(Modifier.size(8.dp).clip(CircleShape).background(palette.red))
                            sess.running ->
                                Box(Modifier.size(8.dp).clip(CircleShape).background(palette.green))
                            sess.unread ->
                                Box(Modifier.size(8.dp).clip(CircleShape).background(palette.blue))
                        }
                    }
                }
            }
        }

        // Bottom footer: `N chats` · `M active` · QUIC/Zstd badge (exact overview footer)
        Box(Modifier.fillMaxWidth().height(1.dp).background(palette.borderSoft))
        Row(
            modifier = Modifier.fillMaxWidth().padding(vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically
        ) {
            Text(
                text = "${activeSessions.size} chats",
                color = palette.faint,
                fontFamily = IbmPlexSansFamily,
                fontSize = 12.sp
            )
            Spacer(Modifier.weight(1f))
            Text(
                text = "● $runningCount active · ${snap.metrics.transport.uppercase()}",
                color = palette.green,
                fontFamily = LilexMonoFamily,
                fontSize = 11.sp
            )
        }
    }
}

@Composable
private fun SidebarTopAction(icon: String, label: String, palette: ZedPalette, onClick: () -> Unit) {
    Row(
        modifier = Modifier
            .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
            .border(1.dp, palette.borderSoft, RoundedCornerShape(ZedRadii.compact))
            .clickable { onClick() }
            .padding(horizontal = 12.dp, vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically
    ) {
        Text(icon, color = palette.text, fontSize = 13.sp)
        Spacer(Modifier.width(5.dp))
        Text(label, color = palette.muted, fontFamily = IbmPlexSansFamily, fontSize = 12.sp)
    }
}

@Composable
private fun ChatDetailScreen(
    snap: EngineSnapshotUi,
    palette: ZedPalette,
    activeTab: MobileTab,
    onTabChange: (MobileTab) -> Unit,
    draftText: String,
    onDraftChange: (String) -> Unit,
    expandedBlobs: Map<String, String>,
    statusLine: String?,
    showBack: Boolean,
    onBack: () -> Unit,
    repo: AgentsDockRepository
) {
    val sess = snap.activeSession
    val expandedRows = remember { mutableStateMapOf<String, Boolean>() }

    Column(Modifier.fillMaxSize().background(palette.background)) {
        // Header bar
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 12.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically
        ) {
            if (showBack) {
                Text(
                    text = "←",
                    color = palette.text,
                    fontSize = 18.sp,
                    modifier = Modifier.clickable { onBack() }.padding(end = 10.dp)
                )
            }
            Column(Modifier.weight(1f)) {
                Text(
                    text = sess?.title ?: "AgentsDock",
                    color = palette.text,
                    fontFamily = IbmPlexSansFamily,
                    fontWeight = FontWeight.SemiBold,
                    fontSize = 15.sp,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis
                )
                Text(
                    text = statusLine ?: "${sess?.backend ?: "claude"} · ${snap.metrics.transport} · ${snap.metrics.rttMs}ms",
                    color = palette.faint,
                    fontFamily = LilexMonoFamily,
                    fontSize = 11.sp,
                    maxLines = 1
                )
            }
            Text(
                text = if (palette.isLight) "☾" else "☀",
                color = palette.muted,
                fontSize = 16.sp,
                modifier = Modifier.clickable { repo.toggleTheme() }.padding(horizontal = 8.dp)
            )
        }
        Box(Modifier.fillMaxWidth().height(1.dp).background(palette.border))

        // Tab strip: Chat | Pinned | Terminal | Canvas
        Row(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
            horizontalArrangement = Arrangement.spacedBy(14.dp)
        ) {
            MobileTab.entries.forEach { tab ->
                val active = activeTab == tab
                Text(
                    text = if (tab == MobileTab.Pinned && snap.pins.isNotEmpty()) "Pinned (${snap.pins.size})" else tab.label,
                    color = if (active) palette.blue else palette.muted,
                    fontFamily = IbmPlexSansFamily,
                    fontWeight = if (active) FontWeight.SemiBold else FontWeight.Normal,
                    fontSize = 13.sp,
                    modifier = Modifier.clickable { onTabChange(tab) }.padding(vertical = 4.dp)
                )
            }
        }
        Box(Modifier.fillMaxWidth().height(1.dp).background(palette.borderSoft))

        // Active Emergency Dock (explicit ack required)
        if (sess != null && sess.emergency?.status == "active") {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(palette.dangerSurface)
                    .padding(horizontal = 12.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically
            ) {
                Text(
                    text = "EMERGENCY: ${sess.emergency.message}",
                    color = palette.red,
                    fontWeight = FontWeight.SemiBold,
                    fontSize = 12.sp,
                    modifier = Modifier.weight(1f)
                )
                Text(
                    text = "Ack",
                    color = palette.text,
                    fontSize = 12.sp,
                    modifier = Modifier
                        .background(palette.red.copy(alpha = 0.25f), RoundedCornerShape(4.dp))
                        .clickable {
                            repo.dispatchAsync(JSONObject().apply {
                                put("type", "acknowledge_emergency")
                                put("session_id", sess.id)
                            })
                        }
                        .padding(horizontal = 10.dp, vertical = 4.dp)
                )
            }
        }

        // Main center content
        Box(Modifier.weight(1f).fillMaxWidth()) {
            when (activeTab) {
                MobileTab.Chat -> {
                    LazyColumn(
                        modifier = Modifier.fillMaxSize().padding(horizontal = 14.dp),
                        contentPadding = PaddingValues(vertical = 10.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp)
                    ) {
                        items(snap.timelineRows, key = { it.id }) { row ->
                            when (row.kind) {
                                "user_message" -> {
                                    // Exact Zed user message card (--bg surface, 1px border, 6dp radius, Lilex mono)
                                    Column(
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .background(palette.surface, RoundedCornerShape(ZedRadii.popover))
                                            .border(1.dp, palette.border, RoundedCornerShape(ZedRadii.popover))
                                            .padding(12.dp)
                                    ) {
                                        Text(
                                            text = row.text,
                                            color = palette.text,
                                            fontFamily = LilexMonoFamily,
                                            fontSize = 13.sp,
                                            lineHeight = 20.sp
                                        )
                                    }
                                }
                                "assistant_message" -> {
                                    // Exact Zed assistant message: plain prose, no box
                                    Text(
                                        text = row.text,
                                        color = palette.text,
                                        fontFamily = IbmPlexSansFamily,
                                        fontSize = 14.sp,
                                        lineHeight = 21.sp,
                                        modifier = Modifier.padding(horizontal = 4.dp, vertical = 4.dp)
                                    )
                                }
                                "reasoning_trace" -> {
                                    val open = expandedRows[row.id] == true
                                    Column {
                                        Text(
                                            text = "${if (open) "▾" else "▸"} ${row.summary.ifBlank { "Thought trace" }}",
                                            color = palette.muted,
                                            fontFamily = IbmPlexSansFamily,
                                            fontSize = 13.sp,
                                            modifier = Modifier
                                                .fillMaxWidth()
                                                .clickable { expandedRows[row.id] = !open }
                                                .padding(vertical = 4.dp)
                                        )
                                        if (open) {
                                            Row(Modifier.padding(start = 8.dp, bottom = 6.dp)) {
                                                Box(Modifier.width(1.dp).heightIn(min = 24.dp).background(palette.border))
                                                Spacer(Modifier.width(10.dp))
                                                Text(row.body, color = palette.muted, fontSize = 12.5.sp)
                                            }
                                        }
                                    }
                                }
                                "tool_activity" -> {
                                    val open = expandedRows[row.id] == true
                                    Column {
                                        Row(
                                            modifier = Modifier
                                                .fillMaxWidth()
                                                .clickable { expandedRows[row.id] = !open }
                                                .padding(vertical = 4.dp),
                                            verticalAlignment = Alignment.CenterVertically
                                        ) {
                                            Text(
                                                text = "${if (open) "▾" else "▸"} ${row.toolName} ${row.inputPreview}",
                                                color = palette.muted,
                                                fontFamily = LilexMonoFamily,
                                                fontSize = 12.sp,
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                                modifier = Modifier.weight(1f)
                                            )
                                            row.outputBlob?.let { b ->
                                                Text(
                                                    text = "${b.byteSize / 1024}KB",
                                                    color = palette.amber,
                                                    fontFamily = LilexMonoFamily,
                                                    fontSize = 10.sp
                                                )
                                            }
                                        }
                                        if (open) {
                                            val blob = row.outputBlob
                                            Column(
                                                Modifier
                                                    .padding(start = 10.dp, bottom = 6.dp)
                                                    .background(palette.surface, RoundedCornerShape(4.dp))
                                                    .padding(8.dp)
                                            ) {
                                                if (blob != null) {
                                                    val full = expandedBlobs[blob.sha256]
                                                    if (full != null) {
                                                        Text(full, color = palette.muted, fontFamily = LilexMonoFamily, fontSize = 11.5.sp)
                                                    } else {
                                                        Text(
                                                            "${blob.headPreview}\n... [${blob.byteSize} B truncated] ...\n${blob.tailPreview}",
                                                            color = palette.muted,
                                                            fontFamily = LilexMonoFamily,
                                                            fontSize = 11.5.sp
                                                        )
                                                        Text(
                                                            "Expand full output (SHA-256 Blob)",
                                                            color = palette.blue,
                                                            fontSize = 12.sp,
                                                            modifier = Modifier
                                                                .padding(top = 4.dp)
                                                                .clickable { repo.expandBlob(blob.sha256) }
                                                        )
                                                    }
                                                } else if (row.outputPreview.isNotBlank()) {
                                                    Text(row.outputPreview, color = palette.muted, fontFamily = LilexMonoFamily, fontSize = 11.5.sp)
                                                }
                                            }
                                        }
                                    }
                                }
                                "system_notice" -> {
                                    Text(
                                        text = row.text.ifBlank { row.summary },
                                        color = if (row.level == "error" || row.level == "emergency") palette.red else palette.amber,
                                        fontSize = 12.sp,
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .background(palette.amberSurface, RoundedCornerShape(4.dp))
                                            .padding(8.dp)
                                    )
                                }
                            }
                        }
                    }
                }
                MobileTab.Pinned -> {
                    LazyColumn(Modifier.fillMaxSize().padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        items(snap.pins, key = { it.id }) { pin ->
                            Column(
                                Modifier
                                    .fillMaxWidth()
                                    .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
                                    .border(1.dp, palette.border, RoundedCornerShape(ZedRadii.compact))
                                    .padding(10.dp)
                            ) {
                                Text(pin.label, color = palette.text, fontWeight = FontWeight.Medium, fontSize = 13.sp)
                                Text("seq #${pin.eventSeq}", color = palette.faint, fontFamily = LilexMonoFamily, fontSize = 11.sp)
                            }
                        }
                    }
                }
                MobileTab.Terminal -> {
                    NativeTerminalView(
                        terminal = snap.terminal,
                        palette = palette,
                        bandwidthMode = snap.bandwidthMode,
                        onSendInput = { txt ->
                            sess?.let { repo.feedTerminal(it.id, txt) }
                        }
                    )
                }
                MobileTab.Canvas -> {
                    // On-demand WebView mounted ONLY when Canvas tab is active
                    AndroidView(
                        factory = { ctx ->
                            WebView(ctx).apply {
                                settings.javaScriptEnabled = true
                                loadDataWithBaseURL(
                                    null,
                                    "<html><body style='background:#2f343e;color:#dce0e5;font-family:sans-serif;padding:20px'><h3>On-Demand Canvas WebView</h3><p>Mounted lazily only on Canvas tab. Chat, Sidebar, and VT100 Terminal run 100% natively in Compose + Rust JNI.</p></body></html>",
                                    "text/html",
                                    "utf-8",
                                    null
                                )
                            }
                        },
                        modifier = Modifier.fillMaxSize()
                    )
                }
            }
        }

        // Composer bar on Chat tab
        if (activeTab == MobileTab.Chat) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 10.dp, vertical = 8.dp)
                    .background(palette.surface, RoundedCornerShape(ZedRadii.popover))
                    .border(1.dp, palette.border, RoundedCornerShape(ZedRadii.popover))
                    .padding(10.dp)
            ) {
                Box(Modifier.fillMaxWidth().padding(bottom = 8.dp)) {
                    if (draftText.isEmpty()) {
                        Text("Message", color = palette.faint, fontFamily = IbmPlexSansFamily, fontSize = 14.sp)
                    }
                    BasicTextField(
                        value = draftText,
                        onValueChange = onDraftChange,
                        textStyle = TextStyle(color = palette.text, fontFamily = IbmPlexSansFamily, fontSize = 14.sp),
                        cursorBrush = SolidColor(palette.blue),
                        modifier = Modifier.fillMaxWidth()
                    )
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    Text(
                        text = "${sess?.backend?.replaceFirstChar { it.uppercase() } ?: "Claude"} · ${snap.bandwidthMode.uppercase()}",
                        color = palette.muted,
                        fontFamily = LilexMonoFamily,
                        fontSize = 11.sp
                    )
                    Spacer(Modifier.weight(1f))
                    if (sess?.running == true) {
                        Box(
                            modifier = Modifier
                                .background(palette.red, RoundedCornerShape(4.dp))
                                .clickable { repo.stopSession(sess.id) }
                                .padding(horizontal = 12.dp, vertical = 6.dp)
                        ) {
                            Text("Stop", color = palette.textOnAccent, fontSize = 12.sp, fontWeight = FontWeight.SemiBold)
                        }
                    } else {
                        Box(
                            modifier = Modifier
                                .background(palette.blue, RoundedCornerShape(4.dp))
                                .clickable {
                                    if (draftText.isNotBlank()) {
                                        val sid = sess?.id
                                        if (sid != null) {
                                            repo.sendTurn(sid, draftText)
                                            onDraftChange("")
                                        }
                                    }
                                }
                                .padding(horizontal = 14.dp, vertical = 6.dp)
                        ) {
                            Text("↑ Send", color = palette.textOnAccent, fontSize = 12.sp, fontWeight = FontWeight.SemiBold)
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun NewChatModal(
    palette: ZedPalette,
    onDismiss: () -> Unit,
    onCreate: (String, String, String) -> Unit
) {
    var title by remember { mutableStateOf("") }
    var backend by remember { mutableStateOf("claude") }
    var folder by remember { mutableStateOf("General") }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = palette.background,
        title = { Text("New Agent Chat", color = palette.text, fontFamily = IbmPlexSansFamily) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    listOf("claude", "codex", "cursor", "gemini").forEach { b ->
                        Box(
                            modifier = Modifier
                                .background(if (backend == b) palette.blue else palette.surface, RoundedCornerShape(4.dp))
                                .clickable { backend = b }
                                .padding(horizontal = 8.dp, vertical = 5.dp)
                        ) {
                            Text(
                                b.replaceFirstChar { it.uppercase() },
                                color = if (backend == b) palette.textOnAccent else palette.text,
                                fontSize = 11.5.sp
                            )
                        }
                    }
                }
                OutlinedTextField(value = title, onValueChange = { title = it }, label = { Text("Title") })
                OutlinedTextField(value = folder, onValueChange = { folder = it }, label = { Text("Folder") })
            }
        },
        confirmButton = {
            TextButton(onClick = { onCreate(title, backend, folder) }) {
                Text("Create", color = palette.blue)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text("Cancel", color = palette.muted) }
        }
    )
}

@Composable
private fun SettingsModal(
    snap: EngineSnapshotUi,
    palette: ZedPalette,
    onDismiss: () -> Unit,
    repo: AgentsDockRepository
) {
    var url by remember { mutableStateOf(snap.activeProfile?.serverUrl ?: "http://10.0.2.2:7851") }
    var quic by remember { mutableStateOf(snap.activeProfile?.quicAddr ?: "10.0.2.2:7852") }
    var token by remember { mutableStateOf(snap.activeProfile?.accessToken ?: "") }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = palette.background,
        title = { Text("Settings · Hub & Bandwidth", color = palette.text) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedTextField(value = url, onValueChange = { url = it }, label = { Text("HTTP URL") })
                OutlinedTextField(value = quic, onValueChange = { quic = it }, label = { Text("QUIC Addr") })
                OutlinedTextField(value = token, onValueChange = { token = it }, label = { Text("Access Token") })
                Text("Bandwidth Mode", color = palette.muted, fontSize = 12.sp)
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    listOf("auto", "full", "constrained", "extreme").forEach { m ->
                        Box(
                            modifier = Modifier
                                .background(
                                    if (snap.bandwidthMode == m) palette.blue else palette.surface,
                                    RoundedCornerShape(4.dp)
                                )
                                .clickable { repo.setBandwidthMode(m) }
                                .padding(horizontal = 8.dp, vertical = 4.dp)
                        ) {
                            Text(
                                m.replaceFirstChar { it.uppercase() },
                                color = if (snap.bandwidthMode == m) palette.textOnAccent else palette.text,
                                fontSize = 11.sp
                            )
                        }
                    }
                }
            }
        },
        confirmButton = {
            TextButton(onClick = {
                val prof = JSONObject().apply {
                    put("id", snap.activeProfileId ?: "default")
                    put("name", "Rust Hub v2")
                    put("server_url", url)
                    if (quic.isNotBlank()) put("quic_addr", quic)
                    put("access_token", token)
                    put("hidden", false)
                    put("preferred_transport", if (quic.isNotBlank()) "adk2quic" else "legacyhttpws")
                    put("bandwidth_mode", snap.bandwidthMode)
                }
                repo.dispatchAsync(JSONObject().apply {
                    put("type", "upsert_profile")
                    put("profile", prof)
                }, thenSync = true)
                onDismiss()
            }) { Text("Save & Sync", color = palette.blue) }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text("Close", color = palette.muted) }
        }
    )
}
