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
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.nativeCanvas
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.agentsdock.v2.core.TerminalSnapshotUi

/**
 * Pure Native Jetpack Compose Canvas VT100 Terminal renderer (ZERO WebView/xterm.js overhead).
 * Renders Rust `TerminalSnapshotUi` dirty-row screen diffs directly on `--bg` (#282c33)
 * with a native mobile extra-key bar (Esc / Tab / Ctrl+C / Up / Down / Clear).
 */
@Composable
fun NativeTerminalView(
    terminal: TerminalSnapshotUi?,
    palette: ZedPalette,
    bandwidthMode: String,
    onSendInput: (String) -> Unit
) {
    var cmdText by remember { mutableStateOf("") }
    val lines = terminal?.lines?.ifEmpty {
        listOf("AgentsDock v2 Native Terminal (Rust VT100 Mosh-diff mode).")
    } ?: listOf("AgentsDock v2 Native Terminal (Rust VT100 Mosh-diff mode).")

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
                text = "VT100 Native · Mosh Diff",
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

        // Direct GPU Canvas text rendering
        val fgArgb = if (palette.isLight) android.graphics.Color.rgb(0x24, 0x25, 0x29)
        else android.graphics.Color.rgb(0xDC, 0xE0, 0xE5)

        Canvas(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f)
                .background(palette.surface)
                .padding(10.dp)
        ) {
            val paint = android.graphics.Paint().apply {
                color = fgArgb
                textSize = 32f
                isAntiAlias = true
                typeface = android.graphics.Typeface.MONOSPACE
            }
            val lineHeight = 44f
            val charW = paint.measureText("M")
            lines.forEachIndexed { idx, line ->
                val y = (idx + 1) * lineHeight
                if (y <= size.height + lineHeight && line.isNotEmpty()) {
                    drawContext.canvas.nativeCanvas.drawText(line, 0f, y, paint)
                }
            }
            val cRow = terminal?.cursorRow ?: 0
            val cCol = terminal?.cursorCol ?: 0
            drawRect(
                color = palette.blue.copy(alpha = 0.7f),
                topLeft = Offset(cCol * charW, cRow * lineHeight + 6f),
                size = Size(charW.coerceAtLeast(14f), lineHeight - 6f)
            )
        }

        // Extra-key toolbar (Esc / Tab / Ctrl+C / Up / Down)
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
                "CTRL+C" to "^C\r\n",
                "UP" to "\u001b[A",
                "DOWN" to "\u001b[B",
                "LS" to "$ ls -la\r\n"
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

        // Command input bar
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
                            onSendInput("$ $cmdText\r\n")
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
