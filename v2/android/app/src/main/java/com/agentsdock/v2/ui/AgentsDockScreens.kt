package com.agentsdock.v2.ui

import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.itemsIndexed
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
import com.agentsdock.v2.core.*
import kotlinx.coroutines.delay
import org.json.JSONObject

enum class MobileTab(val label: String) {
    Chat("Chat"),
    Pinned("Pinned"),
    Terminal("Terminal"),
    Canvas("Canvas")
}

/**
 * Tracks active terminal vs browser surfaces independently so a browser surface ID can never leak
 * into terminal input/resize or the Terminal tab header, and new/selected chats cleanly reset
 * surface state and active tab.
 */
data class WorkspaceSurfaceState(
    val activeTab: MobileTab = MobileTab.Chat,
    val activeTerminalSurfaceId: String? = null,
    val activeBrowserSurfaceId: String? = null,
    val canvasUrl: String = ""
) {
    val hasActiveSurface: Boolean
        get() = !activeTerminalSurfaceId.isNullOrBlank() || !activeBrowserSurfaceId.isNullOrBlank()

    fun resolveTerminalTargetId(surfaces: List<SurfaceUi>, activeSessionId: String?): String? {
        val termId = activeTerminalSurfaceId?.trim()?.takeIf { id ->
            id.isNotEmpty() &&
                !id.startsWith("browser_") &&
                surfaces.none { it.id == id && it.kind == "browser" }
        }
        return termId ?: activeSessionId?.trim()?.takeIf { it.isNotEmpty() }
    }

    fun resolveHeaderTitle(surfaces: List<SurfaceUi>, activeSessionTitle: String?): String =
        when (activeTab) {
            MobileTab.Terminal -> {
                val termSurf = activeTerminalSurfaceId?.let { id ->
                    surfaces.firstOrNull { it.id == id && it.kind != "browser" }
                }
                termSurf?.name?.takeIf { it.isNotBlank() }
                    ?: activeSessionTitle?.takeIf { it.isNotBlank() }
                    ?: "AgentsDock"
            }
            MobileTab.Canvas -> {
                val browserSurf = activeBrowserSurfaceId?.let { id ->
                    surfaces.firstOrNull { it.id == id && it.kind == "browser" }
                }
                browserSurf?.name?.takeIf { it.isNotBlank() }
                    ?: activeSessionTitle?.takeIf { it.isNotBlank() }
                    ?: "AgentsDock"
            }
            else -> activeSessionTitle?.takeIf { it.isNotBlank() } ?: "AgentsDock"
        }

    fun onOpenSurface(surface: SurfaceUi): WorkspaceSurfaceState =
        if (surface.kind == "browser") {
            copy(
                activeTab = MobileTab.Canvas,
                activeBrowserSurfaceId = surface.id,
                activeTerminalSurfaceId = null,
                canvasUrl = surface.url.orEmpty()
            )
        } else {
            copy(
                activeTab = MobileTab.Terminal,
                activeTerminalSurfaceId = surface.id,
                activeBrowserSurfaceId = null
            )
        }

    fun onSelectSession(): WorkspaceSurfaceState = copy(
        activeTab = MobileTab.Chat,
        activeTerminalSurfaceId = null,
        activeBrowserSurfaceId = null
    )

    fun onCreateSession(): WorkspaceSurfaceState = copy(
        activeTab = MobileTab.Chat,
        activeTerminalSurfaceId = null,
        activeBrowserSurfaceId = null
    )

    fun onBackFromDetail(): WorkspaceSurfaceState = copy(
        activeTerminalSurfaceId = null,
        activeBrowserSurfaceId = null
    )

    fun onTabChange(tab: MobileTab): WorkspaceSurfaceState = copy(activeTab = tab)

    fun onCanvasUrlChange(url: String): WorkspaceSurfaceState = copy(canvasUrl = url)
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
    val loadingBlobs by repo.loadingBlobs.collectAsState()
    val blobErrors by repo.blobErrors.collectAsState()
    val notifications by repo.notifications.collectAsState()
    val statusLine by repo.statusLine.collectAsState()

    val palette = if (snap.theme == "light") ZedOneLight else ZedOneDark
    var showChatScreen by remember { mutableStateOf(false) }
    var showSettings by remember { mutableStateOf(false) }
    var showNewChat by remember { mutableStateOf(false) }
    var managingSession by remember { mutableStateOf<SessionUi?>(null) }
    var surfaceState by remember(snap.activeProfileId) { mutableStateOf(WorkspaceSurfaceState()) }
    var lastNotifiedTerminalSurfaceId by remember(snap.activeProfileId) { mutableStateOf<String?>(null) }
    var searchQuery by remember(snap.activeProfileId) { mutableStateOf("") }
    var draftText by remember(snap.activeProfileId, snap.activeSessionId) { mutableStateOf(snap.draft) }
    var filterMode by remember { mutableStateOf("all") }

    // Notify Rust core immediately whenever activeTerminalSurfaceId changes (critical on wide/foldable layouts).
    LaunchedEffect(snap.activeProfileId, surfaceState.activeTerminalSurfaceId) {
        val next = surfaceState.activeTerminalSurfaceId
        if (next != lastNotifiedTerminalSurfaceId) {
            lastNotifiedTerminalSurfaceId = next
            repo.selectTerminalSurface(next)
        }
    }

    // Debounced draft persistence via set_draft so unfinished input survives restarts/rotation.
    LaunchedEffect(draftText, snap.activeSessionId) {
        val sid = snap.activeSessionId ?: return@LaunchedEffect
        if (draftText == snap.draft) return@LaunchedEffect
        delay(350L)
        repo.setDraft(sid, draftText)
    }

    val selectSessionWithDraft: (String) -> Unit = { sid ->
        val prevSid = snap.activeSessionId
        repo.selectSession(sid, previousSessionId = prevSid, draftToPersist = draftText)
        surfaceState = surfaceState.onSelectSession()
    }

    val openSurface: (SurfaceUi) -> Unit = { surf ->
        surfaceState = surfaceState.onOpenSurface(surf)
        showChatScreen = true
    }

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
                        onSelectSession = selectSessionWithDraft,
                        onManageSession = { managingSession = it },
                        onSelectSurface = openSurface,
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
                        surfaceState = surfaceState,
                        onTabChange = { surfaceState = surfaceState.onTabChange(it) },
                        draftText = draftText,
                        onDraftChange = { draftText = it },
                        onCanvasUrlChange = { surfaceState = surfaceState.onCanvasUrlChange(it) },
                        expandedBlobs = expandedBlobs,
                        loadingBlobs = loadingBlobs,
                        blobErrors = blobErrors,
                        notifications = notifications,
                        statusLine = statusLine,
                        showBack = false,
                        onBack = {},
                        onSelectSession = selectSessionWithDraft,
                        onManageSession = { managingSession = it },
                        repo = repo
                    )
                }
            }
        } else {
            if (!showChatScreen || (snap.activeSession == null && !surfaceState.hasActiveSurface)) {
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
                        selectSessionWithDraft(sid)
                        showChatScreen = true
                    },
                    onManageSession = { managingSession = it },
                    onSelectSurface = openSurface,
                    onSync = { repo.syncNow() },
                    onNewChat = { showNewChat = true },
                    onOpenSettings = { showSettings = true }
                )
            } else {
                ChatDetailScreen(
                    snap = snap,
                    palette = palette,
                    surfaceState = surfaceState,
                    onTabChange = { surfaceState = surfaceState.onTabChange(it) },
                    draftText = draftText,
                    onDraftChange = { draftText = it },
                    onCanvasUrlChange = { surfaceState = surfaceState.onCanvasUrlChange(it) },
                    expandedBlobs = expandedBlobs,
                    loadingBlobs = loadingBlobs,
                    blobErrors = blobErrors,
                    notifications = notifications,
                    statusLine = statusLine,
                    showBack = true,
                    onBack = {
                        snap.activeSessionId?.let { repo.setDraft(it, draftText) }
                        surfaceState = surfaceState.onBackFromDetail()
                        showChatScreen = false
                    },
                    onSelectSession = selectSessionWithDraft,
                    onManageSession = { managingSession = it },
                    repo = repo
                )
            }
        }

        if (showNewChat) {
            NewChatModal(
                snap = snap,
                palette = palette,
                onDismiss = { showNewChat = false },
                onCreate = { title, backend, folder, cwd, model, effort ->
                    snap.activeSessionId?.let { repo.setDraft(it, draftText) }
                    surfaceState = surfaceState.onCreateSession()
                    repo.createSession(title, backend, folder, cwd, model, effort)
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

        managingSession?.let { target ->
            SessionActionsModal(
                session = target,
                palette = palette,
                onDismiss = { managingSession = null },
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
    onManageSession: (SessionUi) -> Unit,
    onSelectSurface: (SurfaceUi) -> Unit,
    onSync: () -> Unit,
    onNewChat: () -> Unit,
    onOpenSettings: () -> Unit
) {
    val activeSessions = remember(snap.sessions, snap.folderOrder, filterMode) {
        val folderRanks = snap.folderOrder.withIndex().associate { (i, name) -> name to i }
        snap.sessions.filter { s ->
            when (filterMode) {
                "archived" -> s.archived
                "running" -> !s.archived && s.running
                "unread" -> !s.archived && s.unread
                "emergency" -> !s.archived && s.emergency?.status == "active"
                else -> !s.archived
            }
        }.sortedWith(
            compareByDescending<SessionUi> { it.pinned }
                .thenBy { folderRanks[it.folder] ?: Int.MAX_VALUE }
        )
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
                    text = snap.activeProfile?.name ?: "Local Hub",
                    color = palette.text,
                    fontFamily = IbmPlexSansFamily,
                    fontWeight = FontWeight.Medium,
                    fontSize = 14.sp,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis
                )
                Text(
                    text = (snap.activeProfile?.serverUrl ?: "127.0.0.1:7850")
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
            horizontalArrangement = Arrangement.spacedBy(5.dp)
        ) {
            listOf("all" to "All", "running" to "Run", "unread" to "Unread", "emergency" to "Alert", "archived" to "Arch").forEach { (key, label) ->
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
                itemsIndexed(searchHits, key = { idx, it -> SnapshotParser.searchHitKey(idx, it) }) { _, hit ->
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
                        Text(
                            text = "⋯",
                            color = palette.muted,
                            fontSize = 14.sp,
                            modifier = Modifier
                                .clickable { onManageSession(sess) }
                                .padding(start = 6.dp, end = 2.dp, top = 2.dp, bottom = 2.dp)
                        )
                    }
                }
                if (snap.surfaces.isNotEmpty()) {
                    item(key = "__section_surfaces__") {
                        Text(
                            text = "SURFACES (${snap.surfaces.size})",
                            color = palette.faint,
                            fontSize = 10.5.sp,
                            fontWeight = FontWeight.SemiBold,
                            modifier = Modifier.padding(top = 8.dp, bottom = 2.dp, start = 4.dp)
                        )
                    }
                    items(snap.surfaces, key = { "surf:${it.id}" }) { surf ->
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
                                .clickable { onSelectSurface(surf) }
                                .padding(horizontal = 10.dp, vertical = 7.dp),
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text(
                                text = if (surf.kind == "browser") "🌐" else ">_",
                                color = palette.blue,
                                fontFamily = LilexMonoFamily,
                                fontSize = 12.sp
                            )
                            Spacer(Modifier.width(8.dp))
                            Text(
                                text = surf.name ?: if (surf.kind == "browser") "Browser" else "Terminal",
                                color = palette.text,
                                fontSize = 13.sp,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis
                            )
                        }
                    }
                }
                if (snap.groupChats.isNotEmpty()) {
                    item(key = "__section_group_chats__") {
                        Text(
                            text = "GROUP CHATS (${snap.groupChats.size})",
                            color = palette.faint,
                            fontSize = 10.5.sp,
                            fontWeight = FontWeight.SemiBold,
                            modifier = Modifier.padding(top = 8.dp, bottom = 2.dp, start = 4.dp)
                        )
                    }
                    items(snap.groupChats, key = { "grp:${it.id}" }) { grp ->
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
                                .padding(horizontal = 10.dp, vertical = 6.dp),
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text(grp.title, color = palette.text, fontSize = 12.5.sp, modifier = Modifier.weight(1f))
                            Text("#${grp.latestSeq}", color = palette.faint, fontFamily = LilexMonoFamily, fontSize = 10.5.sp)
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
    surfaceState: WorkspaceSurfaceState,
    onTabChange: (MobileTab) -> Unit,
    draftText: String,
    onDraftChange: (String) -> Unit,
    onCanvasUrlChange: (String) -> Unit,
    expandedBlobs: Map<String, String>,
    loadingBlobs: Set<String>,
    blobErrors: Map<String, String>,
    notifications: List<EngineNotificationUi>,
    statusLine: String?,
    showBack: Boolean,
    onBack: () -> Unit,
    onSelectSession: (String) -> Unit,
    onManageSession: (SessionUi) -> Unit,
    repo: AgentsDockRepository
) {
    val activeTab = surfaceState.activeTab
    val canvasUrl = surfaceState.canvasUrl
    val sess = snap.activeSession
    val expandedRows = remember(snap.activeProfileId, snap.activeSessionId) {
        mutableStateMapOf<String, Boolean>()
    }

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
                    text = surfaceState.resolveHeaderTitle(snap.surfaces, sess?.title),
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
            if (sess != null) {
                Text(
                    text = "⋯",
                    color = palette.muted,
                    fontSize = 18.sp,
                    modifier = Modifier.clickable { onManageSession(sess) }.padding(horizontal = 6.dp)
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

        // Error banner (last_error) & live notification banner
        val bannerErr = snap.lastError?.takeIf { it.isNotBlank() }
        if (bannerErr != null) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(palette.amberSurface)
                    .padding(horizontal = 12.dp, vertical = 6.dp),
                verticalAlignment = Alignment.CenterVertically
            ) {
                Text(bannerErr, color = palette.amber, fontSize = 11.5.sp, modifier = Modifier.weight(1f), maxLines = 2)
                Text(
                    text = "Retry",
                    color = palette.blue,
                    fontSize = 11.5.sp,
                    fontWeight = FontWeight.SemiBold,
                    modifier = Modifier.clickable { repo.syncNow() }.padding(start = 8.dp)
                )
            }
        }
        val latestNote = notifications.lastOrNull()
        if (latestNote != null) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(palette.raised)
                    .padding(horizontal = 12.dp, vertical = 5.dp),
                verticalAlignment = Alignment.CenterVertically
            ) {
                Text(
                    text = "${latestNote.title}: ${latestNote.message}",
                    color = if (latestNote.kind == "emergency" || latestNote.kind == "server_identity_mismatch") palette.red else palette.text,
                    fontSize = 11.5.sp,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f)
                )
                if (!latestNote.sessionId.isNullOrBlank() && latestNote.sessionId != snap.activeSessionId) {
                    Text(
                        text = "Open",
                        color = palette.blue,
                        fontSize = 11.sp,
                        modifier = Modifier
                            .clickable {
                                onSelectSession(latestNote.sessionId)
                                repo.dismissNotification(latestNote.id)
                            }
                            .padding(horizontal = 6.dp)
                    )
                }
                Text(
                    text = "×",
                    color = palette.muted,
                    fontSize = 13.sp,
                    modifier = Modifier.clickable { repo.dismissNotification(latestNote.id) }.padding(start = 4.dp)
                )
            }
        }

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
                        itemsIndexed(snap.timelineRows, key = { idx, row -> "${row.id}:$idx" }) { _, row ->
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
                                    // Exact Zed assistant message: Rust pre-parsed markdown blocks, no box
                                    RenderedMarkdownBlocks(
                                        blocks = snap.renderedMarkdownBySeq[row.seq].orEmpty(),
                                        fallbackText = row.text,
                                        palette = palette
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
                                                Box(Modifier.weight(1f)) {
                                                    RenderedMarkdownBlocks(
                                                        blocks = snap.renderedMarkdownBySeq[row.seq].orEmpty(),
                                                        fallbackText = row.body,
                                                        palette = palette
                                                    )
                                                }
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
                                                        val err = blobErrors[blob.sha256]
                                                        if (err != null) {
                                                            Text(
                                                                text = "Blob error: $err",
                                                                color = palette.red,
                                                                fontSize = 11.5.sp,
                                                                modifier = Modifier.padding(top = 4.dp)
                                                            )
                                                        }
                                                        val isLoading = loadingBlobs.contains(blob.sha256)
                                                        Text(
                                                            text = when {
                                                                isLoading -> "Loading full output..."
                                                                err != null -> "Retry full output (SHA-256 Blob)"
                                                                else -> "Expand full output (SHA-256 Blob)"
                                                            },
                                                            color = if (isLoading) palette.muted else palette.blue,
                                                            fontSize = 12.sp,
                                                            modifier = Modifier
                                                                .padding(top = 4.dp)
                                                                .clickable(enabled = !isLoading) { repo.expandBlob(blob.sha256) }
                                                        )
                                                    }
                                                } else if (row.outputPreview.isNotBlank()) {
                                                    Text(row.outputPreview, color = palette.muted, fontFamily = LilexMonoFamily, fontSize = 11.5.sp)
                                                }
                                            }
                                        }
                                    }
                                }
                                "cross_chat_card" -> {
                                    Column(
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
                                            .border(1.dp, palette.border, RoundedCornerShape(ZedRadii.compact))
                                            .padding(10.dp),
                                        verticalArrangement = Arrangement.spacedBy(3.dp)
                                    ) {
                                        Text(
                                            text = "${if (row.direction == "incoming") "From" else "To"} @${row.peerTitle.ifBlank { "Peer" }} · ${row.status}",
                                            color = palette.text,
                                            fontWeight = FontWeight.SemiBold,
                                            fontSize = 12.sp
                                        )
                                        if (row.preview.isNotBlank()) {
                                            Text(
                                                text = row.preview,
                                                color = palette.muted,
                                                fontSize = 12.5.sp,
                                                maxLines = 4,
                                                overflow = TextOverflow.Ellipsis
                                            )
                                        }
                                    }
                                }
                                "subagent_summary_row" -> {
                                    Column(
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .padding(horizontal = 4.dp, vertical = 3.dp)
                                    ) {
                                        Text(
                                            text = "Subagent ${row.subagentId} · ${row.stepCount} steps · ${row.status}",
                                            color = palette.blue,
                                            fontSize = 12.sp
                                        )
                                        if (row.latestText.isNotBlank()) {
                                            Text(
                                                text = row.latestText,
                                                color = palette.muted,
                                                fontSize = 11.5.sp,
                                                maxLines = 2,
                                                overflow = TextOverflow.Ellipsis
                                            )
                                        }
                                    }
                                }
                                "system_notice" -> {
                                    val isErr = row.level == "error" || row.level == "emergency"
                                    Text(
                                        text = row.message.ifBlank { row.text.ifBlank { row.summary } },
                                        color = if (isErr) palette.red else palette.amber,
                                        fontSize = 12.sp,
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .background(if (isErr) palette.dangerSurface else palette.amberSurface, RoundedCornerShape(4.dp))
                                            .padding(8.dp)
                                    )
                                }
                            }
                        }
                    }
                }
                MobileTab.Pinned -> {
                    LazyColumn(Modifier.fillMaxSize().padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        items(snap.pins, key = { "pin:${it.id}" }) { pin ->
                            Row(
                                Modifier
                                    .fillMaxWidth()
                                    .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
                                    .border(1.dp, palette.border, RoundedCornerShape(ZedRadii.compact))
                                    .padding(10.dp),
                                verticalAlignment = Alignment.CenterVertically
                            ) {
                                Column(Modifier.weight(1f)) {
                                    Text(pin.label.ifBlank { "Pinned item" }, color = palette.text, fontWeight = FontWeight.Medium, fontSize = 13.sp)
                                    Text("seq #${pin.eventSeq}", color = palette.faint, fontFamily = LilexMonoFamily, fontSize = 11.sp)
                                }
                                Text(
                                    text = "×",
                                    color = palette.muted,
                                    fontSize = 14.sp,
                                    modifier = Modifier.clickable { repo.removePin(pin.sessionId, pin.id) }.padding(horizontal = 6.dp)
                                )
                            }
                        }
                        if (snap.jobs.isNotEmpty()) {
                            item(key = "__hdr_jobs__") {
                                Text("JOBS (${snap.jobs.size})", color = palette.faint, fontSize = 11.sp, fontWeight = FontWeight.SemiBold)
                            }
                            items(snap.jobs, key = { "job:${it.id}" }) { job ->
                                Row(
                                    Modifier
                                        .fillMaxWidth()
                                        .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
                                        .padding(10.dp),
                                    verticalAlignment = Alignment.CenterVertically
                                ) {
                                    Column(Modifier.weight(1f)) {
                                        Text(job.title, color = palette.text, fontWeight = FontWeight.Medium, fontSize = 12.5.sp)
                                        Text("${job.cron} · ${job.nextRun}", color = palette.faint, fontFamily = LilexMonoFamily, fontSize = 10.5.sp)
                                    }
                                    Text(
                                        text = if (job.enabled) "ON" else "OFF",
                                        color = if (job.enabled) palette.green else palette.muted,
                                        fontFamily = LilexMonoFamily,
                                        fontSize = 11.sp,
                                        fontWeight = FontWeight.SemiBold,
                                        modifier = Modifier
                                            .clickable { repo.toggleJob(job.id, !job.enabled) }
                                            .padding(horizontal = 8.dp, vertical = 4.dp)
                                    )
                                }
                            }
                        }
                        if (snap.files.isNotEmpty()) {
                            item(key = "__hdr_files__") {
                                Text("FILES (${snap.files.size})", color = palette.faint, fontSize = 11.sp, fontWeight = FontWeight.SemiBold)
                            }
                            items(snap.files, key = { "file:${it.id}" }) { f ->
                                Column(
                                    Modifier.fillMaxWidth().background(palette.surface, RoundedCornerShape(ZedRadii.compact)).padding(10.dp)
                                ) {
                                    Text(f.filename.ifBlank { f.path ?: f.id }, color = palette.text, fontFamily = LilexMonoFamily, fontSize = 12.sp)
                                    Text("${f.contentType} · ${f.size} B", color = palette.faint, fontSize = 11.sp)
                                }
                            }
                        }
                        if (snap.sideChats.isNotEmpty()) {
                            item(key = "__hdr_side__") {
                                Text("SIDE CHATS (${snap.sideChats.size})", color = palette.faint, fontSize = 11.sp, fontWeight = FontWeight.SemiBold)
                            }
                            items(snap.sideChats, key = { "side:${it.id}" }) { sc ->
                                Column(
                                    Modifier.fillMaxWidth().background(palette.surface, RoundedCornerShape(ZedRadii.compact)).padding(10.dp)
                                ) {
                                    Text(sc.question, color = palette.text, fontWeight = FontWeight.Medium, fontSize = 12.5.sp)
                                    Text(sc.answer ?: sc.status, color = palette.muted, fontSize = 11.5.sp)
                                }
                            }
                        }
                        if (snap.teamMail.isNotEmpty() || snap.securePeers.isNotEmpty()) {
                            item(key = "__hdr_team__") {
                                Text(
                                    "TEAM MAIL (${snap.teamMail.size}) · PEERS (${snap.securePeers.size})",
                                    color = palette.faint,
                                    fontSize = 11.sp,
                                    fontWeight = FontWeight.SemiBold
                                )
                            }
                            items(snap.teamMail, key = { "mail:${it.id}" }) { mail ->
                                Column(
                                    Modifier.fillMaxWidth().background(palette.surface, RoundedCornerShape(ZedRadii.compact)).padding(10.dp)
                                ) {
                                    Text(mail.subject, color = palette.text, fontWeight = FontWeight.SemiBold, fontSize = 12.sp)
                                    Text("${mail.recipient} · ${mail.body}", color = palette.muted, fontSize = 11.5.sp)
                                }
                            }
                            items(snap.securePeers, key = { "peer:${it.peerId}" }) { peer ->
                                Column(
                                    Modifier.fillMaxWidth().background(palette.surface, RoundedCornerShape(ZedRadii.compact)).padding(10.dp)
                                ) {
                                    Text("${peer.name} (${peer.status})", color = palette.text, fontFamily = LilexMonoFamily, fontSize = 12.sp)
                                    Text(peer.endpoint ?: peer.peerId, color = palette.faint, fontFamily = LilexMonoFamily, fontSize = 10.5.sp)
                                }
                            }
                        }
                    }
                }
                MobileTab.Terminal -> {
                    val terminalTargetId = surfaceState.resolveTerminalTargetId(snap.surfaces, sess?.id)
                    key(terminalTargetId) {
                        NativeTerminalView(
                            terminal = snap.terminal?.takeIf { it.sessionId == terminalTargetId },
                            palette = palette,
                            bandwidthMode = snap.bandwidthMode,
                            onSendInput = { txt ->
                                terminalTargetId?.let { repo.feedTerminal(it, txt) }
                            },
                            onResize = { cols, rows ->
                                terminalTargetId?.let { repo.resizeTerminal(it, cols, rows) }
                            }
                        )
                    }
                }
                MobileTab.Canvas -> {
                    CanvasTabContent(
                        snap = snap,
                        palette = palette,
                        expandedBlobs = expandedBlobs,
                        initialUrl = canvasUrl,
                        onUrlChange = onCanvasUrlChange,
                        repo = repo
                    )
                }
            }
        }

        // Queued turns shelf + Composer bar on Chat tab
        if (activeTab == MobileTab.Chat) {
            if (snap.queuedTurns.isNotEmpty()) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 10.dp, vertical = 4.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp)
                ) {
                    Text(
                        text = "QUEUED TURNS (${snap.queuedTurns.size})",
                        color = palette.amber,
                        fontSize = 10.5.sp,
                        fontWeight = FontWeight.SemiBold
                    )
                    snap.queuedTurns.forEachIndexed { idx, q ->
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .background(palette.amberSurface, RoundedCornerShape(4.dp))
                                .padding(horizontal = 8.dp, vertical = 5.dp),
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text("#${idx + 1} ", color = palette.faint, fontFamily = LilexMonoFamily, fontSize = 11.sp)
                            Text(
                                text = q.prompt,
                                color = palette.text,
                                fontSize = 12.sp,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                                modifier = Modifier.weight(1f)
                            )
                            if (idx > 0 && sess != null) {
                                Text(
                                    text = "↑",
                                    color = palette.muted,
                                    fontSize = 13.sp,
                                    modifier = Modifier
                                        .clickable { repo.reorderQueue(sess.id, q.id, idx - 1) }
                                        .padding(horizontal = 6.dp)
                                )
                            }
                            if (sess != null) {
                                Text(
                                    text = "⚡",
                                    color = palette.blue,
                                    fontSize = 12.sp,
                                    modifier = Modifier
                                        .clickable { repo.steerQueuedTurn(sess.id, q.id) }
                                        .padding(horizontal = 4.dp)
                                )
                                Text(
                                    text = "×",
                                    color = palette.red,
                                    fontSize = 13.sp,
                                    modifier = Modifier
                                        .clickable { repo.deleteQueuedTurn(sess.id, q.id) }
                                        .padding(start = 4.dp)
                                )
                            }
                        }
                    }
                }
            }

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
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp)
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
                                .background(palette.amberSurface, RoundedCornerShape(4.dp))
                                .border(1.dp, palette.amber.copy(alpha = 0.5f), RoundedCornerShape(4.dp))
                                .clickable {
                                    if (draftText.isNotBlank()) {
                                        repo.sendTurn(sess.id, draftText, mode = "queue")
                                        onDraftChange("")
                                        repo.setDraft(sess.id, "")
                                    }
                                }
                                .padding(horizontal = 10.dp, vertical = 6.dp)
                        ) {
                            Text("Queue", color = palette.amber, fontSize = 12.sp, fontWeight = FontWeight.SemiBold)
                        }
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
                                            repo.sendTurn(sid, draftText, mode = "start")
                                            onDraftChange("")
                                            repo.setDraft(sid, "")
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
