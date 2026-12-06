package com.agentsdock.v2.core

import java.net.URI

data class TerminalStyleRun(
    val startCol: Int,
    val endCol: Int,
    val fgCode: Int,
    val bgCode: Int,
    val bold: Boolean
)

/**
 * Parses Rust `TerminalRowDiff.attrs` (`"col:fg:bg:bold;..."`) and maps xterm-256 codes (`1..=256`, `0` = default)
 * to ARGB colors for direct Compose/Android Canvas rendering.
 */
object TerminalAttrParser {
    private val darkAnsi16 = intArrayOf(
        0xFF282C34.toInt(), 0xFFD07277.toInt(), 0xFFA1C181.toInt(), 0xFFDEC184.toInt(),
        0xFF74ADE8.toInt(), 0xFFC678DD.toInt(), 0xFF56B6C2.toInt(), 0xFFDCE0E5.toInt(),
        0xFF5C6370.toInt(), 0xFFE06C75.toInt(), 0xFF98C379.toInt(), 0xFFE5C07B.toInt(),
        0xFF61AFEF.toInt(), 0xFFD58AEB.toInt(), 0xFF66C8D4.toInt(), 0xFFFFFFFF.toInt()
    )

    private val lightAnsi16 = intArrayOf(
        0xFF242529.toInt(), 0xFFD36151.toInt(), 0xFF669F59.toInt(), 0xFFA48819.toInt(),
        0xFF5C78E2.toInt(), 0xFFA626A4.toInt(), 0xFF0184BC.toInt(), 0xFF8B8B8D.toInt(),
        0xFF58585A.toInt(), 0xFFE45649.toInt(), 0xFF50A14F.toInt(), 0xFFC18401.toInt(),
        0xFF4078F2.toInt(), 0xFFB43BB2.toInt(), 0xFF0997B3.toInt(), 0xFF242529.toInt()
    )

    private val cubeLevels = intArrayOf(0, 95, 135, 175, 215, 255)

    fun parseRuns(attrs: String, lineLength: Int): List<TerminalStyleRun> {
        if (lineLength <= 0) return emptyList()
        if (attrs.isEmpty()) {
            return listOf(TerminalStyleRun(0, lineLength, 0, 0, false))
        }
        data class Transition(val col: Int, val fg: Int, val bg: Int, val bold: Boolean)
        val transitions = attrs.split(';').mapNotNull { token ->
            val parts = token.split(':')
            if (parts.size < 4) return@mapNotNull null
            val col = parts[0].toIntOrNull() ?: return@mapNotNull null
            val fg = parts[1].toIntOrNull() ?: return@mapNotNull null
            val bg = parts[2].toIntOrNull() ?: return@mapNotNull null
            val bold = (parts[3].toIntOrNull() ?: 0) != 0
            Transition(col.coerceAtLeast(0), fg, bg, bold)
        }.sortedBy { it.col }

        if (transitions.isEmpty()) {
            return listOf(TerminalStyleRun(0, lineLength, 0, 0, false))
        }

        val runs = ArrayList<TerminalStyleRun>(transitions.size + 1)
        if (transitions[0].col > 0) {
            val end = transitions[0].col.coerceAtMost(lineLength)
            if (end > 0) runs.add(TerminalStyleRun(0, end, 0, 0, false))
        }
        for (i in transitions.indices) {
            val start = transitions[i].col
            if (start >= lineLength) break
            val nextStart = if (i + 1 < transitions.size) transitions[i + 1].col else lineLength
            val end = nextStart.coerceAtLeast(start).coerceAtMost(lineLength)
            if (end > start) {
                runs.add(
                    TerminalStyleRun(
                        startCol = start,
                        endCol = end,
                        fgCode = transitions[i].fg,
                        bgCode = transitions[i].bg,
                        bold = transitions[i].bold
                    )
                )
            }
        }
        return if (runs.isEmpty()) listOf(TerminalStyleRun(0, lineLength, 0, 0, false)) else runs
    }

    fun argbOrNull(code: Int, isLight: Boolean): Int? {
        if (code < 1 || code > 256) return null
        val idx = code - 1
        if (idx < 16) {
            return if (isLight) lightAnsi16[idx] else darkAnsi16[idx]
        }
        if (idx < 232) {
            val cube = idx - 16
            val r = cubeLevels[cube / 36]
            val g = cubeLevels[(cube % 36) / 6]
            val b = cubeLevels[cube % 6]
            return (0xFF shl 24) or (r shl 16) or (g shl 8) or b
        }
        val gray = (8 + (idx - 232) * 10).coerceIn(0, 255)
        return (0xFF shl 24) or (gray shl 16) or (gray shl 8) or gray
    }
}

/**
 * Stateful terminal screen buffer preserving unchanged rows & ANSI attrs across
 * incremental (`fullRefresh == false`) Mosh diffs, and resetting cleanly on session switches or null.
 */
class TerminalScreenBuffer {
    var sessionId: String? = null
        private set
    var cols: Int = 80
        private set
    var rows: Int = 24
        private set
    var cursorRow: Int = 0
        private set
    var cursorCol: Int = 0
        private set
    var cursorVisible: Boolean = false
        private set

    private val _lines = mutableListOf<String>()
    private val _rowAttrs = mutableListOf<String>()

    val lines: List<String> get() = _lines
    val rowAttrs: List<String> get() = _rowAttrs

    fun apply(snapshot: TerminalSnapshotUi?) {
        if (snapshot == null) {
            sessionId = null
            _lines.clear()
            _rowAttrs.clear()
            cursorRow = 0
            cursorCol = 0
            cursorVisible = false
            return
        }

        val targetRows = snapshot.rows.coerceAtLeast(1)
        val sessionChanged = sessionId != snapshot.sessionId
        if (sessionChanged || snapshot.fullRefresh) {
            _lines.clear()
            _rowAttrs.clear()
            repeat(targetRows) {
                _lines.add("")
                _rowAttrs.add("")
            }
        } else if (_lines.size != targetRows) {
            while (_lines.size < targetRows) {
                _lines.add("")
                _rowAttrs.add("")
            }
            while (_lines.size > targetRows) {
                _lines.removeAt(_lines.lastIndex)
                _rowAttrs.removeAt(_rowAttrs.lastIndex)
            }
        }

        sessionId = snapshot.sessionId
        cols = snapshot.cols.coerceAtLeast(1)
        rows = targetRows

        for (diff in snapshot.changedRows) {
            if (diff.row in 0 until _lines.size) {
                _lines[diff.row] = diff.text
                _rowAttrs[diff.row] = diff.attrs
            }
        }

        cursorRow = snapshot.cursorRow.coerceIn(0, targetRows - 1)
        cursorCol = snapshot.cursorCol.coerceAtLeast(0)
        cursorVisible = snapshot.cursorVisible
    }
}

object UrlPolicy {
    fun isAllowedHttpUrl(raw: String?): Boolean {
        if (raw.isNullOrBlank()) return false
        return try {
            val uri = URI(raw.trim())
            val scheme = uri.scheme?.lowercase() ?: return false
            (scheme == "http" || scheme == "https") && !uri.host.isNullOrBlank()
        } catch (_: Throwable) {
            false
        }
    }

    fun isAllowedMarkdownLink(raw: String?): Boolean {
        if (raw.isNullOrBlank()) return false
        return try {
            val uri = URI(raw.trim())
            when (uri.scheme?.lowercase()) {
                "http", "https" -> !uri.host.isNullOrBlank()
                "mailto" -> !uri.schemeSpecificPart.isNullOrBlank()
                else -> false
            }
        } catch (_: Throwable) {
            false
        }
    }
}
