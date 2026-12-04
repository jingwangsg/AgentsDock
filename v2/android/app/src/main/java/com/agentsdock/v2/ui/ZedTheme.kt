package com.agentsdock.v2.ui

import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.Font
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.agentsdock.v2.R

/**
 * Pixel-exact Zed One Dark / One Light palette matching `mobile-react/src/theme.ts`
 * and `electron/src/renderer/src/zed-skin.css`.
 */
data class ZedPalette(
    val isLight: Boolean,
    val background: Color,     // panel.background (--surface): #2f343e / #ebebec
    val surface: Color,        // editor.background (--bg): #282c33 / #fafafa
    val raised: Color,         // #363c46 / #dfdfe0
    val selected: Color,       // #454a56 / #cacaca
    val border: Color,         // #464b57 / #c9c9ca
    val borderSoft: Color,     // #363c46 / #dfdfe0
    val borderFocused: Color,  // #47679e / #7d82e8
    val text: Color,           // #dce0e5 / #242529
    val muted: Color,          // #a9afbc / #58585a
    val faint: Color,          // #7c8290 / #8b8b8d
    val blue: Color,           // #74ade8 / #5c78e2
    val textOnAccent: Color,   // #1b1f26 / #ffffff
    val green: Color,          // #a1c181 / #669f59
    val greenSurface: Color,   // #303b32 / #e4efe0
    val red: Color,            // #d07277 / #d36151
    val dangerSurface: Color,  // #43333a / #f8e4e0
    val amber: Color,          // #dec184 / #a48819
    val amberSurface: Color    // #3f3a2f / #f5efd9
)

val ZedOneDark = ZedPalette(
    isLight = false,
    background = Color(0xFF2F343E),
    surface = Color(0xFF282C33),
    raised = Color(0xFF363C46),
    selected = Color(0xFF454A56),
    border = Color(0xFF464B57),
    borderSoft = Color(0xFF363C46),
    borderFocused = Color(0xFF47679E),
    text = Color(0xFFDCE0E5),
    muted = Color(0xFFA9AFBC),
    faint = Color(0xFF7C8290),
    blue = Color(0xFF74ADE8),
    textOnAccent = Color(0xFF1B1F26),
    green = Color(0xFFA1C181),
    greenSurface = Color(0xFF303B32),
    red = Color(0xFFD07277),
    dangerSurface = Color(0xFF43333A),
    amber = Color(0xFFDEC184),
    amberSurface = Color(0xFF3F3A2F)
)

val ZedOneLight = ZedPalette(
    isLight = true,
    background = Color(0xFFEBEBEC),
    surface = Color(0xFFFAFAFA),
    raised = Color(0xFFDFDFE0),
    selected = Color(0xFFCACACA),
    border = Color(0xFFC9C9CA),
    borderSoft = Color(0xFFDFDFE0),
    borderFocused = Color(0xFF7D82E8),
    text = Color(0xFF242529),
    muted = Color(0xFF58585A),
    faint = Color(0xFF8B8B8D),
    blue = Color(0xFF5C78E2),
    textOnAccent = Color(0xFFFFFFFF),
    green = Color(0xFF669F59),
    greenSurface = Color(0xFFE4EFE0),
    red = Color(0xFFD36151),
    dangerSurface = Color(0xFFF8E4E0),
    amber = Color(0xFFA48819),
    amberSurface = Color(0xFFF5EFD9)
)

object ZedRadii {
    val compact = 4.dp
    val control = 4.dp
    val popover = 6.dp
    val dialog = 8.dp
}

val IbmPlexSansFamily = FontFamily(
    Font(R.font.ibm_plex_sans_regular, FontWeight.Normal),
    Font(R.font.ibm_plex_sans_italic, FontWeight.Normal, FontStyle.Italic),
    Font(R.font.ibm_plex_sans_semibold, FontWeight.SemiBold),
    Font(R.font.ibm_plex_sans_semibold, FontWeight.Medium)
)

val LilexMonoFamily = FontFamily(
    Font(R.font.lilex_regular, FontWeight.Normal),
    Font(R.font.lilex_bold, FontWeight.Bold)
)

fun backendDrawable(backend: String): Int = when (backend.lowercase()) {
    "claude" -> R.drawable.backend_claude
    "codex" -> R.drawable.backend_codex
    "cursor" -> R.drawable.backend_cursor
    "gemini" -> R.drawable.backend_gemini
    else -> R.drawable.agentsdock_icon
}
