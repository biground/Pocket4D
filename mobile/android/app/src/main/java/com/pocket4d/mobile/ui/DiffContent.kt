package com.pocket4d.mobile.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.expandVertically
import androidx.compose.animation.shrinkVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.data.UnifiedDiffFile
import com.pocket4d.mobile.ui.theme.P4dSpace
import com.pocket4d.mobile.ui.theme.p4dColors

private data class RenderedDiffRow(
    val isHeader: Boolean,
    val oldLine: Int?,
    val newLine: Int?,
    val prefix: String,
    val text: String,
)

/**
 * 1:1 with `.diff` in `wo188-mobile-redesign-opus.html`:
 * Compact collapsible mobile red/green diff card inside process disclosure steps.
 */
@Composable
internal fun CompactMobileDiffCard(
    file: UnifiedDiffFile,
    onInspectFull: (() -> Unit)? = null,
) {
    val p4d = p4dColors()
    var open by remember(file.path) { mutableStateOf(false) }
    val chevronAngle by animateFloatAsState(if (open) 180f else 0f, tween(280), label = "diff-chev")
    val shape = RoundedCornerShape(10.dp)
    val previewLines = remember(file) {
        file.hunks.flatMap { it.lines }.take(24)
    }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(top = 8.dp)
            .clip(shape)
            .border(P4dSpace.hairline, p4d.sep, shape)
            .background(p4d.bg),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .height(40.dp)
                .clickable(role = Role.Button) { open = !open }
                .padding(start = 12.dp, end = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Text(
                text = file.path,
                modifier = Modifier.weight(1f),
                fontFamily = FontFamily.Monospace,
                fontSize = 13.sp,
                color = p4d.t1,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            FileChangeCounts(file.additions, file.deletions)
            Icon(
                imageVector = P4dIcons.ChevronDown,
                contentDescription = if (open) "收起改动" else "展开改动",
                modifier = Modifier
                    .size(16.dp)
                    .rotate(chevronAngle),
                tint = p4d.t3,
            )
        }

        AnimatedVisibility(
            visible = open,
            enter = expandVertically(tween(280)),
            exit = shrinkVertically(tween(220)),
        ) {
            Column(Modifier.fillMaxWidth()) {
                P4dHairline(color = p4d.sep)
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .horizontalScroll(rememberScrollState())
                        .padding(vertical = 6.dp),
                ) {
                    previewLines.forEach { line ->
                        val isAdd = line.kind.equals("Added", ignoreCase = true) ||
                            line.kind.equals("Add", ignoreCase = true) ||
                            line.kind == "+"
                        val isDel = line.kind.equals("Removed", ignoreCase = true) ||
                            line.kind.equals("Remove", ignoreCase = true) ||
                            line.kind.equals("Delete", ignoreCase = true) ||
                            line.kind == "-"
                        val bg = when {
                            isAdd -> p4d.diffAddBg
                            isDel -> p4d.diffDelBg
                            else -> Color.Transparent
                        }
                        val fg = when {
                            isAdd -> p4d.diffAddText
                            isDel -> p4d.diffDelText
                            else -> p4d.t3
                        }
                        val prefix = when {
                            isAdd -> "+ "
                            isDel -> "- "
                            else -> "  "
                        }
                        val ln = (line.newLine ?: line.oldLine)?.toString().orEmpty()
                        Row(
                            modifier = Modifier
                                .background(bg)
                                .padding(horizontal = 12.dp, vertical = 1.dp),
                        ) {
                            Text(
                                text = ln,
                                modifier = Modifier.width(30.dp),
                                fontFamily = FontFamily.Monospace,
                                fontSize = 12.sp,
                                lineHeight = 19.sp,
                                color = fg.copy(alpha = 0.55f),
                                style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                            )
                            Text(
                                text = "$prefix${line.content.replace("\t", "  ")}",
                                fontFamily = FontFamily.Monospace,
                                fontSize = 12.sp,
                                lineHeight = 19.sp,
                                color = fg,
                                softWrap = false,
                            )
                        }
                    }
                }
                if (onInspectFull != null && file.hunks.sumOf { it.lines.size } > previewLines.size) {
                    P4dHairline(color = p4d.sep)
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(38.dp)
                            .clickable(role = Role.Button, onClick = onInspectFull)
                            .padding(horizontal = 12.dp),
                        contentAlignment = Alignment.CenterStart,
                    ) {
                        Text(
                            text = "查看完整 Diff",
                            fontSize = 13.sp,
                            fontWeight = FontWeight.Medium,
                            color = p4d.accent,
                        )
                    }
                }
            }
        }
    }
}

@Composable
internal fun UnifiedDiffViewer(
    file: UnifiedDiffFile,
    modifier: Modifier = Modifier,
) {
    val rows = remember(file) {
        file.hunks.flatMap { hunk ->
            val header = listOf(RenderedDiffRow(true, null, null, "", hunk.header))
            val body = hunk.lines.map { line ->
                val prefix = when {
                    line.kind.equals("Added", ignoreCase = true) ||
                        line.kind.equals("Add", ignoreCase = true) ||
                        line.kind == "+" -> "+"
                    line.kind.equals("Removed", ignoreCase = true) ||
                        line.kind.equals("Remove", ignoreCase = true) ||
                        line.kind.equals("Delete", ignoreCase = true) ||
                        line.kind == "-" -> "-"
                    else -> " "
                }
                RenderedDiffRow(
                    isHeader = false,
                    oldLine = line.oldLine,
                    newLine = line.newLine,
                    prefix = prefix,
                    text = line.content.replace("\t", "    "),
                )
            }
            header + body
        }
    }
    DiffRowsLazyList(rows = rows, modifier = modifier)
}

@Composable
internal fun RawDiffViewer(
    diffText: String,
    modifier: Modifier = Modifier,
) {
    val rows = remember(diffText) {
        val result = mutableListOf<RenderedDiffRow>()
        var oldNum = 0
        var newNum = 0
        val hunkRegex = Regex("^@@\\s*-(\\d+)(?:,\\d+)?\\s+\\+(\\d+)(?:,\\d+)?\\s*@@.*")
        for (rawLine in diffText.lines()) {
            val clean = rawLine.replace("\t", "    ")
            val match = hunkRegex.matchEntire(clean)
            when {
                match != null -> {
                    oldNum = match.groupValues[1].toIntOrNull() ?: 1
                    newNum = match.groupValues[2].toIntOrNull() ?: 1
                    result.add(RenderedDiffRow(true, null, null, "", clean))
                }
                clean.startsWith("+++") || clean.startsWith("---") || clean.startsWith("diff ") -> {
                    result.add(RenderedDiffRow(true, null, null, "", clean))
                }
                clean.startsWith("+") -> {
                    result.add(RenderedDiffRow(false, null, newNum++, "+", clean.drop(1)))
                }
                clean.startsWith("-") -> {
                    result.add(RenderedDiffRow(false, oldNum++, null, "-", clean.drop(1)))
                }
                else -> {
                    val o = if (oldNum > 0) oldNum++ else null
                    val n = if (newNum > 0) newNum++ else null
                    result.add(RenderedDiffRow(false, o, n, " ", clean.removePrefix(" ")))
                }
            }
        }
        result
    }
    DiffRowsLazyList(rows = rows, modifier = modifier)
}

@Composable
private fun DiffRowsLazyList(
    rows: List<RenderedDiffRow>,
    modifier: Modifier = Modifier,
) {
    val p4d = p4dColors()
    val style = TextStyle(fontFamily = FontFamily.Monospace, fontSize = 12.sp, lineHeight = 19.sp, fontFeatureSettings = "tnum")
    val measurer = rememberTextMeasurer()
    val density = LocalDensity.current
    val largest = remember(rows) { rows.maxOfOrNull { maxOf(it.oldLine ?: 0, it.newLine ?: 0) } ?: 0 }
    val numberWidth = with(density) {
        maxOf(24.dp, measurer.measure(largest.toString(), style).size.width.toDp() + 6.dp)
    }

    LazyColumn(
        modifier = modifier
            .fillMaxSize()
            .background(p4d.bg),
        contentPadding = PaddingValues(12.dp),
    ) {
        if (rows.isEmpty()) {
            item {
                Text(
                    text = "暂无差异内容",
                    modifier = Modifier.padding(16.dp),
                    fontSize = 14.sp,
                    color = p4d.t3,
                )
            }
        }
        items(rows) { row ->
            SelectionContainer {
                if (row.isHeader) {
                    Text(
                        text = row.text,
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 28.dp)
                            .padding(vertical = 6.dp),
                        style = style,
                        color = p4d.t3,
                    )
                } else {
                    val bg = when (row.prefix) {
                        "+" -> p4d.diffAddBg
                        "-" -> p4d.diffDelBg
                        else -> Color.Transparent
                    }
                    val textColor = when (row.prefix) {
                        "-" -> p4d.diffDelText
                        "+" -> p4d.diffAddText
                        else -> p4d.t1
                    }
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .background(bg)
                            .padding(vertical = 2.dp, horizontal = 4.dp),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Text(
                            text = row.oldLine?.toString().orEmpty(),
                            modifier = Modifier.width(numberWidth),
                            style = style,
                            textAlign = TextAlign.End,
                            color = p4d.t4,
                        )
                        Text(
                            text = row.newLine?.toString().orEmpty(),
                            modifier = Modifier.width(numberWidth),
                            style = style,
                            textAlign = TextAlign.End,
                            color = p4d.t4,
                        )
                        Text(
                            text = "${row.prefix}${row.text}",
                            modifier = Modifier
                                .weight(1f)
                                .horizontalScroll(rememberScrollState()),
                            style = style,
                            color = textColor,
                            softWrap = false,
                        )
                    }
                }
            }
        }
    }
}

@Composable
internal fun FileChangeCounts(added: Int, deleted: Int) {
    val p4d = p4dColors()
    Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        Text(
            text = "+$added",
            fontSize = 12.5.sp,
            lineHeight = 16.sp,
            fontFamily = FontFamily.Monospace,
            fontWeight = FontWeight.Medium,
            color = p4d.green,
            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
        )
        Text(
            text = "−$deleted",
            fontSize = 12.5.sp,
            lineHeight = 16.sp,
            fontFamily = FontFamily.Monospace,
            fontWeight = FontWeight.Medium,
            color = p4d.red,
            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
        )
    }
}
