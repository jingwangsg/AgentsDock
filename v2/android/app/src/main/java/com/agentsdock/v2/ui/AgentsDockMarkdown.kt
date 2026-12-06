package com.agentsdock.v2.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.agentsdock.v2.core.CachedMarkdownBlockUi
import com.agentsdock.v2.core.RenderBlockUi
import com.agentsdock.v2.core.RenderInlineUi
import com.agentsdock.v2.core.UrlPolicy

@Composable
fun RenderedMarkdownBlocks(
    blocks: List<CachedMarkdownBlockUi>,
    fallbackText: String,
    palette: ZedPalette
) {
    if (blocks.isEmpty()) {
        Text(
            text = fallbackText,
            color = palette.text,
            fontFamily = IbmPlexSansFamily,
            fontSize = 14.sp,
            lineHeight = 21.sp,
            modifier = Modifier.padding(horizontal = 4.dp, vertical = 4.dp)
        )
        return
    }
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 4.dp, vertical = 4.dp),
        verticalArrangement = Arrangement.spacedBy(6.dp)
    ) {
        blocks.forEach { item ->
            RenderMarkdownBlock(item.block, palette)
        }
    }
}

@Composable
private fun RenderMarkdownBlock(block: RenderBlockUi, palette: ZedPalette) {
    when (block.kind) {
        "heading" -> {
            val size = when (block.level) {
                1 -> 18.sp
                2 -> 16.sp
                else -> 14.5.sp
            }
            Text(
                text = buildInlineAnnotatedString(block.inlines, palette),
                color = palette.text,
                fontFamily = IbmPlexSansFamily,
                fontWeight = FontWeight.SemiBold,
                fontSize = size
            )
        }
        "paragraph" -> {
            Text(
                text = buildInlineAnnotatedString(block.inlines, palette),
                color = palette.text,
                fontFamily = IbmPlexSansFamily,
                fontSize = 14.sp,
                lineHeight = 21.sp
            )
        }
        "code_block" -> {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
                    .border(1.dp, palette.border, RoundedCornerShape(ZedRadii.compact))
            ) {
                Text(
                    text = block.language.ifBlank { "code" }.lowercase(),
                    color = palette.faint,
                    fontFamily = LilexMonoFamily,
                    fontSize = 10.5.sp,
                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp)
                )
                Box(Modifier.fillMaxWidth().height(1.dp).background(palette.borderSoft))
                Row(modifier = Modifier.horizontalScroll(rememberScrollState()).padding(10.dp)) {
                    Text(
                        text = block.code,
                        color = palette.text,
                        fontFamily = LilexMonoFamily,
                        fontSize = 12.sp,
                        lineHeight = 18.sp
                    )
                }
            }
        }
        "list" -> {
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                block.items.forEachIndexed { idx, inlines ->
                    Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text(
                            text = if (block.ordered) "${idx + 1}." else "•",
                            color = palette.faint,
                            fontFamily = IbmPlexSansFamily,
                            fontSize = 13.sp
                        )
                        Text(
                            text = buildInlineAnnotatedString(inlines, palette),
                            color = palette.text,
                            fontFamily = IbmPlexSansFamily,
                            fontSize = 14.sp,
                            lineHeight = 20.sp
                        )
                    }
                }
            }
        }
        "block_quote" -> {
            Row(Modifier.padding(start = 6.dp)) {
                Box(Modifier.width(2.dp).heightIn(min = 20.dp).background(palette.border))
                Spacer(Modifier.width(10.dp))
                Text(
                    text = block.text,
                    color = palette.muted,
                    fontFamily = IbmPlexSansFamily,
                    fontSize = 13.5.sp
                )
            }
        }
        "table" -> {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
                    .border(1.dp, palette.border, RoundedCornerShape(ZedRadii.compact))
            ) {
                if (block.headers.isNotEmpty()) {
                    Row(Modifier.fillMaxWidth().background(palette.raised).padding(6.dp)) {
                        block.headers.forEach { h ->
                            Text(
                                text = h,
                                color = palette.text,
                                fontWeight = FontWeight.SemiBold,
                                fontSize = 12.sp,
                                modifier = Modifier.weight(1f)
                            )
                        }
                    }
                }
                block.rows.forEach { cols ->
                    Box(Modifier.fillMaxWidth().height(1.dp).background(palette.borderSoft))
                    Row(Modifier.fillMaxWidth().padding(6.dp)) {
                        cols.forEach { cell ->
                            Text(
                                text = cell,
                                color = palette.muted,
                                fontSize = 12.sp,
                                modifier = Modifier.weight(1f)
                            )
                        }
                    }
                }
            }
        }
        "math_block" -> {
            Text(
                text = block.latex,
                color = palette.blue,
                fontFamily = LilexMonoFamily,
                fontSize = 13.sp,
                modifier = Modifier
                    .fillMaxWidth()
                    .background(palette.surface, RoundedCornerShape(ZedRadii.compact))
                    .padding(10.dp)
            )
        }
        "thematic_break" -> {
            Box(Modifier.fillMaxWidth().padding(vertical = 4.dp).height(1.dp).background(palette.borderSoft))
        }
    }
}

private fun buildInlineAnnotatedString(inlines: List<RenderInlineUi>, palette: ZedPalette): AnnotatedString =
    buildAnnotatedString {
        for (item in inlines) {
            when (item.kind) {
                "bold" -> withStyle(SpanStyle(fontWeight = FontWeight.Bold, color = palette.text)) {
                    append(item.text)
                }
                "italic" -> withStyle(SpanStyle(fontStyle = FontStyle.Italic, color = palette.text)) {
                    append(item.text)
                }
                "code" -> withStyle(SpanStyle(fontFamily = LilexMonoFamily, color = palette.blue)) {
                    append(" ${item.code} ")
                }
                "math_inline" -> withStyle(SpanStyle(fontFamily = LilexMonoFamily, color = palette.blue)) {
                    append(item.latex.ifBlank { item.text })
                }
                "mention" -> withStyle(SpanStyle(fontFamily = LilexMonoFamily, fontWeight = FontWeight.Bold, color = palette.blue)) {
                    append("${item.prefix.ifBlank { "@" }}${item.target}")
                }
                "link" -> {
                    val label = item.label.ifBlank { item.url }
                    val valid = UrlPolicy.isAllowedMarkdownLink(item.url)
                    withStyle(
                        SpanStyle(
                            color = if (valid) palette.blue else palette.muted,
                            textDecoration = if (valid) TextDecoration.Underline else TextDecoration.None
                        )
                    ) {
                        append(label)
                    }
                }
                else -> append(item.text)
            }
        }
    }
