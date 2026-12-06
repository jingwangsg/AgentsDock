package com.agentsdock.v2.ui

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.nativeCanvas
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.agentsdock.v2.core.TerminalAttrParser
import com.agentsdock.v2.core.TerminalScreenBuffer
import com.agentsdock.v2.core.TerminalSnapshotUi
import kotlin.math.floor

/**
 * Pure Native Jetpack Compose Canvas VT100 Terminal renderer (ZERO WebView/xterm.js overhead).
 * Preserves unchanged rows across incremental (`fullRefresh == false`) Mosh diffs, renders ANSI
 * `TerminalRowDiff.attrs` colors/bold, honors `cursorVisible`, and dispatches `terminal_resize`
 * on viewport size changes.
 */
@Composable
fun NativeTerminalView(
    terminal: TerminalSnapshotUi?,
    palette: ZedPalette,
    bandwidthMode: String,
    onSendInput: (String) -> Unit,
    onResize: (Int, Int) -> Unit = { _, _ -> }
) {
    var cmdText by remember { mutableStateOf("") }
    val buffer = remember { TerminalScreenBuffer() }
    var lastReportedSize by remember { mutableStateOf(0 to 0) }
    var bufferVersion by remember { mutableIntStateOf(0) }

    LaunchedEffect(terminal) {
        buffer.apply(terminal)
        bufferVersion += 1
    }

    val lineHeightPx = 44f
    val textSizePx = 32f
    val regularPaint = remember(palette.isLight) {
        android.graphics.Paint().apply {
            color = if (palette.isLight) android.graphics.Color.rgb(0x24, 0x25, 0x29)
            else android.graphics.Color.rgb(0xDC, 0xE0, 0xE5)
            textSize = textSizePx
            isAntiAlias = true
            typeface = android.graphics.Typeface.MONOSPACE
        }
    }
    val boldPaint = remember(palette.isLight) {
        android.graphics.Paint(regularPaint).apply {
            typeface = android.graphics.Typeface.create(android.graphics.Typeface.MONOSPACE, android.graphics.Typeface.BOLD)
        }
    }
    val bgPaint = remember { android.graphics.Paint().apply { style = android.graphics.Paint.Style.FILL } }
    val charWidthPx = remember(regularPaint) { regularPaint.measureText("M").coerceAtLeast(10f) }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(palette.surface)
    ) {
        // Header strip
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .background(palette.background)
                .padding(horizontal = 12.dp, vertical = 6.dp),
            verticalAlignment = Alignment.CenterVertically
        ) {
            Text(
                text = "VT100 Native · Mosh Diff (${buffer.cols}x${buffer.rows})",
                color = palette.green,
                fontFamily = LilexMonoFamily,
                fontSize = 11.sp
            )
            Spacer(Modifier.weight(1f))
            Text(
                text = "BW: ${bandwidthMode.uppercase()}",
                color = palette.muted,
                fontFamily = LilexMonoFamily,
                fontSize = 10.sp
            )
        }
        Box(
            Modifier
                .fillMaxWidth()
                .height(1.dp)
                .background(palette.border)
        )

        // Direct GPU Canvas text rendering with incremental diff buffer & ANSI attrs
        val defaultFgArgb = if (palette.isLight) android.graphics.Color.rgb(0x24, 0x25, 0x29)
        else android.graphics.Color.rgb(0xDC, 0xE0, 0xE5)

        Canvas(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f)
                .background(palette.surface)
                .padding(10.dp)
                .onSizeChanged { sz ->
                    if (sz.width > 40 && sz.height > 44) {
                        val cols = floor(sz.width / charWidthPx).toInt().coerceIn(20, 400)
                        val rows = floor(sz.height / lineHeightPx).toInt().coerceIn(6, 160)
                        if (cols != lastReportedSize.first || rows != lastReportedSize.second) {
                            lastReportedSize = cols to rows
                            onResize(cols, rows)
                        }
                    }
                }
        ) {
            // Read bufferVersion so Compose invalidates draw pass when buffer mutates in-place.
            @Suppress("UNUSED_VARIABLE")
            val v = bufferVersion
            val renderedLines = buffer.lines
            if (renderedLines.isEmpty()) {
                regularPaint.color = defaultFgArgb
                drawContext.canvas.nativeCanvas.drawText(
                    "AgentsDock v2 Native Terminal (Rust VT100 Mosh-diff mode).",
                    0f,
                    lineHeightPx,
                    regularPaint
                )
            } else {
                val attrsList = buffer.rowAttrs
                renderedLines.forEachIndexed { idx, line ->
                    val baselineY = (idx + 1) * lineHeightPx
                    val topY = idx * lineHeightPx
                    if (baselineY <= size.height + lineHeightPx && line.isNotEmpty()) {
                        val rowAttr = attrsList.getOrNull(idx).orEmpty()
                        if (rowAttr.isEmpty()) {
                            regularPaint.color = defaultFgArgb
                            drawContext.canvas.nativeCanvas.drawText(line, 0f, baselineY, regularPaint)
                        } else {
                            val runs = TerminalAttrParser.parseRuns(rowAttr, line.length)
                            for (run in runs) {
                                val start = run.startCol.coerceIn(0, line.length)
                                val end = run.endCol.coerceIn(start, line.length)
                                if (end <= start) continue
                                val x = start * charWidthPx
                                val bgArgb = TerminalAttrParser.argbOrNull(run.bgCode, palette.isLight)
                                if (bgArgb != null) {
                                    bgPaint.color = bgArgb
                                    drawContext.canvas.nativeCanvas.drawRect(
                                        x,
                                        topY + 4f,
                                        x + (end - start) * charWidthPx,
                                        topY + lineHeightPx + 4f,
                                        bgPaint
                                    )
                                }
                                val paint = if (run.bold) boldPaint else regularPaint
                                paint.color = TerminalAttrParser.argbOrNull(run.fgCode, palette.isLight) ?: defaultFgArgb
                                drawContext.canvas.nativeCanvas.drawText(line, start, end, x, baselineY, paint)
                            }
                        }
                    }
                }
                if (buffer.cursorVisible) {
                    drawRect(
                        color = palette.blue.copy(alpha = 0.7f),
                        topLeft = Offset(buffer.cursorCol * charWidthPx, buffer.cursorRow * lineHeightPx + 6f),
                        size = Size(charWidthPx.coerceAtLeast(14f), lineHeightPx - 6f)
                    )
                }
            }
        }

        // Extra-key toolbar (Esc / Tab / Ctrl+C ETX / Up / Down / Left / Right / LS without literal "$ ")
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .background(palette.background)
                .horizontalScroll(rememberScrollState())
                .padding(horizontal = 8.dp, vertical = 6.dp),
            horizontalArrangement = Arrangement.spacedBy(6.dp)
        ) {
            listOf(
                "ESC" to "\u001b",
                "TAB" to "\t",
                "CTRL+C" to "\u0003",
                "UP" to "\u001b[A",
                "DOWN" to "\u001b[B",
                "LEFT" to "\u001b[D",
                "RIGHT" to "\u001b[C",
                "LS" to "ls -la\n"
            ).forEach { (label, seq) ->
                Box(
                    modifier = Modifier
                        .background(palette.raised, RoundedCornerShape(ZedRadii.compact))
                        .border(1.dp, palette.border, RoundedCornerShape(ZedRadii.compact))
                        .clickable { onSendInput(seq) }
                        .padding(horizontal = 10.dp, vertical = 5.dp)
                ) {
                    Text(
                        text = label,
                        color = if (label == "CTRL+C") palette.red else palette.text,
                        fontFamily = LilexMonoFamily,
                        fontSize = 11.sp
                    )
                }
            }
        }

        // Command input bar (sends raw command without prepending literal "$ ")
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .background(palette.background)
                .padding(horizontal = 10.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically
        ) {
            Text("$ ", color = palette.green, fontFamily = LilexMonoFamily, fontSize = 13.sp)
            BasicTextField(
                value = cmdText,
                onValueChange = { cmdText = it },
                textStyle = TextStyle(
                    color = palette.text,
                    fontFamily = LilexMonoFamily,
                    fontSize = 13.sp
                ),
                cursorBrush = SolidColor(palette.blue),
                modifier = Modifier
                    .weight(1f)
                    .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
                    .border(1.dp, palette.border, RoundedCornerShape(ZedRadii.compact))
                    .padding(horizontal = 8.dp, vertical = 6.dp)
            )
            Spacer(Modifier.width(8.dp))
            Box(
                modifier = Modifier
                    .background(palette.blue, RoundedCornerShape(ZedRadii.compact))
                    .clickable {
                        if (cmdText.isNotBlank()) {
                            onSendInput("$cmdText\n")
                            cmdText = ""
                        }
                    }
                    .padding(horizontal = 12.dp, vertical = 6.dp)
            ) {
                Text("Run", color = palette.textOnAccent, fontFamily = IbmPlexSansFamily, fontSize = 12.sp)
            }
        }
    }
}
