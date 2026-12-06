package com.agentsdock.v2.ui

import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import com.agentsdock.v2.core.*

@Composable
fun CanvasTabContent(
    snap: EngineSnapshotUi,
    palette: ZedPalette,
    expandedBlobs: Map<String, String>,
    initialUrl: String,
    onUrlChange: (String) -> Unit,
    repo: AgentsDockRepository
) {
    var selectedCanvasId by remember(snap.activeProfileId, snap.activeSessionId) {
        mutableStateOf<String?>(null)
    }
    var lastLoadedKey by remember { mutableStateOf("") }

    val activeCanvas = snap.canvases.firstOrNull { it.id == selectedCanvasId } ?: snap.canvases.firstOrNull()

    LaunchedEffect(activeCanvas?.id, activeCanvas?.compiledBlobSha256, activeCanvas?.sourceBlobSha256) {
        val sha = activeCanvas?.compiledBlobSha256 ?: activeCanvas?.sourceBlobSha256
        if (!sha.isNullOrBlank() && initialUrl.isBlank()) {
            repo.expandBlob(sha)
        }
    }

    val trimmedUrl = initialUrl.trim()
    val urlValid = trimmedUrl.isNotEmpty() && UrlPolicy.isAllowedHttpUrl(trimmedUrl)
    val htmlPayload = remember(activeCanvas, expandedBlobs, trimmedUrl, urlValid) {
        when {
            trimmedUrl.isNotEmpty() && !urlValid ->
                "<html><body style='background:#2f343e;color:#dce0e5;font-family:sans-serif;padding:20px'>" +
                    "<h3 style='color:#d07277'>Navigation blocked</h3>" +
                    "<p>Only http:// and https:// URLs are allowed.</p></body></html>"
            activeCanvas != null -> {
                val sha = activeCanvas.compiledBlobSha256 ?: activeCanvas.sourceBlobSha256
                val blobHtml = sha?.let { expandedBlobs[it] }
                if (!blobHtml.isNullOrBlank()) {
                    blobHtml
                } else {
                    val title = escapeHtml(activeCanvas.displayTitle)
                    val path = escapeHtml(activeCanvas.path)
                    val updated = escapeHtml(activeCanvas.updatedAt)
                    "<html><body style='background:#2f343e;color:#dce0e5;font-family:sans-serif;padding:20px'>" +
                        "<h3>$title</h3>" +
                        "<p>Path: <code>$path</code> · Revision #${activeCanvas.revision} · ${activeCanvas.size} B</p>" +
                        "<p>Updated: $updated</p></body></html>"
                }
            }
            else ->
                "<html><body style='background:#2f343e;color:#dce0e5;font-family:sans-serif;padding:20px'>" +
                    "<h3>On-Demand Canvas WebView</h3>" +
                    "<p>No canvases attached to this session yet. Select a canvas above or enter an http(s) URL.</p></body></html>"
        }
    }
    val contentKey = if (urlValid) "url:$trimmedUrl" else "html:${activeCanvas?.id}:${activeCanvas?.revision}:${htmlPayload.hashCode()}"

    Column(Modifier.fillMaxSize()) {
        // Canvas picker + URL bar
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .background(palette.background)
                .padding(horizontal = 10.dp, vertical = 6.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp)
        ) {
            if (snap.canvases.isNotEmpty()) {
                Row(
                    modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(6.dp)
                ) {
                    snap.canvases.forEach { c ->
                        val active = trimmedUrl.isEmpty() && activeCanvas?.id == c.id
                        Box(
                            modifier = Modifier
                                .background(if (active) palette.blue else palette.surface, RoundedCornerShape(4.dp))
                                .border(1.dp, palette.border, RoundedCornerShape(4.dp))
                                .clickable {
                                    onUrlChange("")
                                    selectedCanvasId = c.id
                                    val sha = c.compiledBlobSha256 ?: c.sourceBlobSha256
                                    if (!sha.isNullOrBlank()) repo.expandBlob(sha)
                                }
                                .padding(horizontal = 8.dp, vertical = 4.dp)
                        ) {
                            Text(
                                text = c.displayTitle,
                                color = if (active) palette.textOnAccent else palette.text,
                                fontSize = 11.5.sp
                            )
                        }
                    }
                }
            }
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(palette.surface, RoundedCornerShape(4.dp))
                    .border(1.dp, palette.border, RoundedCornerShape(4.dp))
                    .padding(horizontal = 8.dp, vertical = 6.dp),
                verticalAlignment = Alignment.CenterVertically
            ) {
                Box(Modifier.weight(1f)) {
                    if (initialUrl.isEmpty()) {
                        Text("https://... (Browser URL)", color = palette.faint, fontFamily = LilexMonoFamily, fontSize = 11.5.sp)
                    }
                    BasicTextField(
                        value = initialUrl,
                        onValueChange = onUrlChange,
                        singleLine = true,
                        textStyle = TextStyle(color = palette.text, fontFamily = LilexMonoFamily, fontSize = 11.5.sp),
                        cursorBrush = SolidColor(palette.blue),
                        modifier = Modifier.fillMaxWidth()
                    )
                }
                if (initialUrl.isNotEmpty()) {
                    Text(
                        text = "Clear",
                        color = palette.muted,
                        fontSize = 11.sp,
                        modifier = Modifier.clickable { onUrlChange("") }.padding(start = 8.dp)
                    )
                }
            }
        }
        Box(Modifier.fillMaxWidth().height(1.dp).background(palette.borderSoft))

        AndroidView(
            factory = { ctx ->
                WebView(ctx).apply {
                    settings.javaScriptEnabled = true
                    settings.allowFileAccess = false
                    settings.allowContentAccess = false
                    webViewClient = object : WebViewClient() {
                        override fun shouldOverrideUrlLoading(view: WebView?, request: WebResourceRequest?): Boolean {
                            val target = request?.url?.toString()
                            return !UrlPolicy.isAllowedHttpUrl(target)
                        }
                    }
                }
            },
            update = { webView ->
                if (lastLoadedKey != contentKey) {
                    lastLoadedKey = contentKey
                    if (urlValid) {
                        webView.loadUrl(trimmedUrl)
                    } else {
                        webView.loadDataWithBaseURL(null, htmlPayload, "text/html", "utf-8", null)
                    }
                }
            },
            modifier = Modifier.fillMaxSize()
        )
    }
}

@Composable
fun NewChatModal(
    snap: EngineSnapshotUi,
    palette: ZedPalette,
    onDismiss: () -> Unit,
    onCreate: (title: String, backend: String, folder: String, cwd: String, model: String, effort: String) -> Unit
) {
    val initialBackend = snap.health?.defaultBackend?.takeIf { it.isNotBlank() } ?: "claude"
    val initialCatalog = snap.runtimeCatalog.forBackend(initialBackend)
    var title by remember { mutableStateOf("") }
    var backend by remember { mutableStateOf(initialBackend) }
    var folder by remember { mutableStateOf("General") }
    var cwd by remember { mutableStateOf(snap.health?.defaultCwd ?: "") }
    var model by remember { mutableStateOf(initialCatalog?.defaultModel ?: "") }
    var effort by remember { mutableStateOf(initialCatalog?.defaultEffort?.ifBlank { "high" } ?: "high") }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = palette.background,
        title = { Text("New Agent Chat", color = palette.text, fontFamily = IbmPlexSansFamily) },
        text = {
            Column(
                modifier = Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(6.dp)
                ) {
                    listOf("claude", "codex", "cursor", "gemini", "opencode").forEach { b ->
                        Box(
                            modifier = Modifier
                                .background(if (backend == b) palette.blue else palette.surface, RoundedCornerShape(4.dp))
                                .clickable {
                                    backend = b
                                    val cat = snap.runtimeCatalog.forBackend(b)
                                    model = cat?.defaultModel ?: ""
                                    effort = cat?.defaultEffort?.ifBlank { "high" } ?: "high"
                                }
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
                OutlinedTextField(value = cwd, onValueChange = { cwd = it }, label = { Text("Working Directory (optional)") })
                OutlinedTextField(value = model, onValueChange = { model = it }, label = { Text("Model (server default if blank)") })
                OutlinedTextField(value = effort, onValueChange = { effort = it }, label = { Text("Effort") })
            }
        },
        confirmButton = {
            TextButton(onClick = { onCreate(title, backend, folder, cwd, model, effort) }) {
                Text("Create", color = palette.blue)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text("Cancel", color = palette.muted) }
        }
    )
}

@Composable
fun SettingsModal(
    snap: EngineSnapshotUi,
    palette: ZedPalette,
    onDismiss: () -> Unit,
    repo: AgentsDockRepository
) {
    val activeProf = snap.activeProfile
    val profKey = snap.activeProfileId ?: activeProf?.id ?: "default"
    var name by remember(profKey) { mutableStateOf(activeProf?.name ?: "Local Hub") }
    var url by remember(profKey) { mutableStateOf(activeProf?.serverUrl ?: "http://127.0.0.1:7850") }
    var quic by remember(profKey) { mutableStateOf(activeProf?.quicAddr ?: "") }
    var fingerprint by remember(profKey) { mutableStateOf(activeProf?.certFingerprintSha256 ?: "") }
    var token by remember(profKey) { mutableStateOf(repo.readStoredToken(profKey)) }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = palette.background,
        title = { Text("Settings · Hub & Bandwidth", color = palette.text) },
        text = {
            Column(
                modifier = Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                OutlinedTextField(value = name, onValueChange = { name = it }, label = { Text("Profile Name") })
                OutlinedTextField(value = url, onValueChange = { url = it }, label = { Text("HTTP URL") })
                OutlinedTextField(value = quic, onValueChange = { quic = it }, label = { Text("QUIC Addr (optional)") })
                OutlinedTextField(
                    value = token,
                    onValueChange = { token = it },
                    label = { Text("Access Token (Keystore)") },
                    visualTransformation = PasswordVisualTransformation()
                )
                OutlinedTextField(
                    value = fingerprint,
                    onValueChange = { fingerprint = it },
                    label = { Text("QUIC Cert SHA-256 (optional)") }
                )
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
                val trimmedQuic = quic.trim().ifBlank { null }
                val trimmedFp = fingerprint.trim().ifBlank { null }
                val trimmedName = name.trim().ifBlank { activeProf?.name ?: "Local Hub" }
                val updated = ServerProfileUi(
                    id = profKey,
                    name = trimmedName,
                    serverUrl = url.trim().ifBlank { "http://127.0.0.1:7850" },
                    quicAddr = trimmedQuic,
                    certFingerprintSha256 = trimmedFp,
                    accessToken = "",
                    serverIdentity = activeProf?.serverIdentity,
                    sshHost = activeProf?.sshHost,
                    hidden = activeProf?.hidden ?: false,
                    preferredTransport = if (trimmedQuic != null) "adk2quic" else "legacyhttpws",
                    bandwidthMode = snap.bandwidthMode
                )
                repo.saveProfile(updated, accessToken = token, select = false)
                onDismiss()
            }) { Text("Save & Sync", color = palette.blue) }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text("Close", color = palette.muted) }
        }
    )
}

private fun escapeHtml(text: String): String =
    text.replace("&", "&amp;")
        .replace("<", "&lt;")
        .replace(">", "&gt;")
        .replace("\"", "&quot;")
