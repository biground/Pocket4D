package com.pocket4d.mobile.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.detectTransformGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.IntrinsicSize
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.requiredSize
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.ClipboardManager
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.LinkAnnotation
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextLinkStyles
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.BaselineShift
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withLink
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.TextUnit
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import com.pocket4d.mobile.data.RemoteFileTransfer
import com.pocket4d.mobile.ui.theme.P4dColors
import com.pocket4d.mobile.ui.theme.P4dSpace
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors
import kotlinx.coroutines.delay
import java.util.Locale
import kotlin.math.min

private const val MAX_MD_CODE_LINES_PER_BLOCK = 100
private const val MAX_MD_CODE_CHARS_PER_BLOCK = 6_000
private const val MAX_MD_LANGUAGE_CHARS = 64
private const val MAX_MD_PARAGRAPH_CHARS_PER_BLOCK = 2_400
private const val MAX_MD_TABLE_ROWS_PER_BLOCK = 24
private const val MAX_MD_TABLE_RAW_ROWS = 48
private const val MAX_MD_TABLE_CELLS_PER_BLOCK = 120
private const val MAX_MD_FALLBACK_CHUNK_LINES = 48
private const val MAX_MD_FALLBACK_CHUNK_CHARS = 3_200
private const val MAX_MD_SINGLE_LINE_CHARS = 1_500

/**
 * Unified bounded clipboard copy (`P1-R2-10`) preventing Binder `TransactionTooLargeException`.
 */
internal fun copyBoundedToClipboard(clipboard: ClipboardManager, rawText: String): Boolean {
    return if (rawText.length > RemoteFileTransfer.MAX_CLIPBOARD_CHARS) {
        clipboard.setText(AnnotatedString(rawText.substring(0, RemoteFileTransfer.MAX_CLIPBOARD_CHARS)))
        true
    } else {
        clipboard.setText(AnnotatedString(rawText))
        false
    }
}

private object OpusReaderType {
    val bodySize = 16.sp
    val bodyLineHeight = 26.4.sp // exact 1.65 line-height from wo188-mobile-redesign-opus.html
    val blockGap = 12.dp
    val beforeH1 = 24.dp
    val beforeH2 = 28.dp
    val beforeH3 = 24.dp
    val afterHeading = 8.dp
}

data class MarkdownBlock(
    val kind: String,
    val text: String,
    val language: String = "",
)

// ---------------------------------------------------------------------------
// Pure-Kotlin Inline Markdown Tokenizer (Unit-Testable, Single-Tilde Safe!)
// ---------------------------------------------------------------------------

internal sealed interface InlineMdSpan {
    data class Plain(val text: String) : InlineMdSpan
    data class Bold(val text: String) : InlineMdSpan
    data class Italic(val text: String) : InlineMdSpan
    data class Strike(val text: String) : InlineMdSpan
    data class Code(val text: String) : InlineMdSpan
    data class Link(val label: String, val url: String) : InlineMdSpan
    data class Image(val alt: String, val url: String) : InlineMdSpan
    data class InlineMath(val latex: String) : InlineMdSpan
    data class SkillChip(val name: String) : InlineMdSpan
}

/**
 * Strict GFM inline parser:
 * - Strikethrough requires DOUBLE tilde `~~text~~` with non-whitespace inner boundaries and
 *   NEVER matches single-tilde numeric/Chinese ranges (`每 2~3 天带 4~6 份`, `~100ms`, `2~3`)
 *   or triple tilde fences (`~~~`).
 * - Parses links, inline code, `**bold**`, `__bold__`, `*italic*`, `$math$`, and optional `/skill`.
 */
internal fun parseInlineMarkdownSpans(
    text: String,
    highlightSkills: Boolean = false,
): List<InlineMdSpan> {
    if (text.isEmpty()) return emptyList()
    val spans = mutableListOf<InlineMdSpan>()
    val pattern = if (highlightSkills) {
        Regex(
            """!?\[([^\]]*)]\(([^)]+)\)|`([^`]+)`|\*\*([^*]+)\*\*|__([^_]+)__|(?<!~)~~(?!~)(?=\S)(.+?)(?<=\S)(?<!~)~~(?!~)|\*([^*\s](?:[^*]*[^*\s])?)\*|\$([^$\n]+)\$|(?<=^|\s)(/[a-z][a-z0-9-]{2,})"""
        )
    } else {
        Regex(
            """!?\[([^\]]*)]\(([^)]+)\)|`([^`]+)`|\*\*([^*]+)\*\*|__([^_]+)__|(?<!~)~~(?!~)(?=\S)(.+?)(?<=\S)(?<!~)~~(?!~)|\*([^*\s](?:[^*]*[^*\s])?)\*|\$([^$\n]+)\$"""
        )
    }
    var from = 0
    for (match in pattern.findAll(text)) {
        if (match.range.first > from) {
            spans.add(InlineMdSpan.Plain(text.substring(from, match.range.first)))
        }
        when {
            match.groups[1] != null -> {
                val label = match.groupValues[1]
                val url = match.groupValues[2]
                if (match.value.startsWith('!')) {
                    spans.add(InlineMdSpan.Image(label, url))
                } else if (label.isEmpty()) {
                    spans.add(InlineMdSpan.Plain(match.value))
                } else {
                    spans.add(InlineMdSpan.Link(label, url))
                }
            }
            match.groups[3] != null -> spans.add(InlineMdSpan.Code(match.groupValues[3]))
            match.groups[4] != null -> spans.add(InlineMdSpan.Bold(match.groupValues[4]))
            match.groups[5] != null -> spans.add(InlineMdSpan.Bold(match.groupValues[5]))
            match.groups[6] != null -> spans.add(InlineMdSpan.Strike(match.groupValues[6]))
            match.groups[7] != null -> spans.add(InlineMdSpan.Italic(match.groupValues[7]))
            match.groups[8] != null -> spans.add(InlineMdSpan.InlineMath(match.groupValues[8]))
            highlightSkills && match.groups.size > 9 && match.groups[9] != null ->
                spans.add(InlineMdSpan.SkillChip(match.groupValues[9]))
        }
        from = match.range.last + 1
    }
    if (from < text.length) {
        spans.add(InlineMdSpan.Plain(text.substring(from)))
    }
    return spans
}

internal fun prettyFormatLatex(raw: String): String {
    var out = raw.trim()
    out = out.replace(Regex("""\\text\{([^}]*)\}"""), "$1")
    out = out.replace(Regex("""\\frac\{([^}]*)\}\{([^}]*)\}"""), "($1) / ($2)")
    out = out.replace(Regex("""\\sqrt\{([^}]*)\}"""), "√($1)")
    out = out.replace("\\sum_{i=1}^{n}", "∑ᵢ₌₁ⁿ")
    out = out.replace("\\sum", "∑")
    out = out.replace("\\prod", "∏")
    out = out.replace("\\int", "∫")
    out = out.replace("\\le", "≤")
    out = out.replace("\\ge", "≥")
    out = out.replace("\\ne", "≠")
    out = out.replace("\\approx", "≈")
    out = out.replace("\\cdot", "·")
    out = out.replace("\\times", "×")
    out = out.replace("\\alpha", "α")
    out = out.replace("\\beta", "β")
    out = out.replace("\\gamma", "γ")
    out = out.replace("\\delta", "δ")
    out = out.replace("\\lambda", "λ")
    out = out.replace("\\pi", "π")
    out = out.replace("\\sigma", "σ")
    out = out.replace("\\infty", "∞")
    out = out.replace("\\to", "→")
    out = out.replace("^{2}", "²")
    out = out.replace("^2", "²")
    out = out.replace("^{3}", "³")
    out = out.replace("_{i}", "ᵢ")
    out = out.replace("_i", "ᵢ")
    out = out.replace(Regex("""_\{([^}]*)\}"""), "_$1")
    out = out.replace(Regex("""\^\{([^}]*)\}"""), "^$1")
    return out
}

// ---------------------------------------------------------------------------
// Block Parser (1:1 Opus Markdown Elements)
// ---------------------------------------------------------------------------

private val TASK_LINE_REGEX = Regex("""^(\s*)[-*+]\s+\[([ xX])]\s+(.*)$""")
private val ULIST_LINE_REGEX = Regex("""^(\s*)[-*+]\s+(.*)$""")
private val OLIST_LINE_REGEX = Regex("""^(\s*)(\d+)\.\s+(.*)$""")
private val FIGURE_LINE_REGEX = Regex("""^!\[([^]]*)]\(([^)]+)\)\s*$""")
private val TABLE_SEP_REGEX = Regex("""^\s*\|?[\s:|\-]+\|?\s*$""")

internal fun parseMarkdownBlocks(text: String): List<MarkdownBlock> {
    val result = mutableListOf<MarkdownBlock>()
    val lines = text.lines()
    var i = 0
    while (i < lines.size) {
        val line = lines[i]
        val trimmed = line.trim()
        when {
            trimmed.startsWith("```") || trimmed.startsWith("~~~") -> {
                val marker = trimmed.take(3)
                val language = trimmed.drop(3).trim()
                i++
                val code = mutableListOf<String>()
                while (i < lines.size && !lines[i].trim().startsWith(marker)) {
                    code.add(lines[i])
                    i++
                }
                emitBoundedCodeBlocks(code, language, result)
            }
            trimmed.startsWith("$$") -> {
                if (trimmed.length > 4 && trimmed.endsWith("$$")) {
                    result.add(MarkdownBlock("math", trimmed.removePrefix("$$").removeSuffix("$$").trim()))
                } else {
                    val mathLines = mutableListOf<String>()
                    val firstBody = trimmed.removePrefix("$$").trim()
                    if (firstBody.isNotEmpty()) mathLines.add(firstBody)
                    i++
                    while (i < lines.size && !lines[i].trim().endsWith("$$")) {
                        mathLines.add(lines[i])
                        i++
                    }
                    if (i < lines.size) {
                        val lastBody = lines[i].trim().removeSuffix("$$").trim()
                        if (lastBody.isNotEmpty()) mathLines.add(lastBody)
                    }
                    result.add(MarkdownBlock("math", mathLines.joinToString("\n").trim()))
                }
            }
            trimmed.isEmpty() -> Unit
            trimmed.matches(Regex("([-*_])(?:\\s*\\1){2,}")) -> result.add(MarkdownBlock("rule", ""))
            FIGURE_LINE_REGEX.matches(trimmed) -> {
                val m = FIGURE_LINE_REGEX.matchEntire(trimmed)!!
                result.add(MarkdownBlock("figure", m.groupValues[1], m.groupValues[2]))
            }
            line.matches(Regex("^#{1,6} .*")) -> {
                val level = line.takeWhile { it == '#' }.length.toString()
                val headingText = line.substringAfter(' ')
                if (headingText.length <= MAX_MD_PARAGRAPH_CHARS_PER_BLOCK) {
                    result.add(MarkdownBlock(level, headingText))
                } else {
                    emitBoundedPlainChunks(listOf(headingText), "plain_text", "", result)
                }
            }
            line.contains('|') && i + 1 < lines.size && TABLE_SEP_REGEX.matches(lines[i + 1]) && lines[i + 1].contains('-') -> {
                val rows = mutableListOf(line)
                i++
                while (i < lines.size && lines[i].contains('|')) {
                    rows.add(lines[i])
                    i++
                }
                i--
                emitBoundedTableBlocks(rows, result)
            }
            line.startsWith(">") -> {
                val quoteLines = mutableListOf(line.removePrefix(">").trimStart())
                while (i + 1 < lines.size && lines[i + 1].startsWith(">")) {
                    i++
                    quoteLines.add(lines[i].removePrefix(">").trimStart())
                }
                val joined = quoteLines.joinToString("\n")
                if (joined.length <= MAX_MD_PARAGRAPH_CHARS_PER_BLOCK) {
                    result.add(MarkdownBlock("quote", joined))
                } else {
                    emitBoundedPlainChunks(quoteLines, "plain_text", "", result)
                }
            }
            TASK_LINE_REGEX.matches(line) -> {
                val tasks = mutableListOf(line)
                while (i + 1 < lines.size && TASK_LINE_REGEX.matches(lines[i + 1])) {
                    i++
                    tasks.add(lines[i])
                }
                result.add(MarkdownBlock("tasks", tasks.joinToString("\n")))
            }
            ULIST_LINE_REGEX.matches(line) || OLIST_LINE_REGEX.matches(line) -> {
                val listLines = mutableListOf(line)
                while (
                    i + 1 < lines.size &&
                    (ULIST_LINE_REGEX.matches(lines[i + 1]) || OLIST_LINE_REGEX.matches(lines[i + 1])) &&
                    !TASK_LINE_REGEX.matches(lines[i + 1])
                ) {
                    i++
                    listLines.add(lines[i])
                }
                result.add(MarkdownBlock("list", listLines.joinToString("\n")))
            }
            else -> {
                val paragraph = mutableListOf(line)
                while (
                    i + 1 < lines.size &&
                    lines[i + 1].isNotBlank() &&
                    !lines[i + 1].trim().startsWith("```") &&
                    !lines[i + 1].trim().startsWith("~~~") &&
                    !lines[i + 1].trim().startsWith("$$") &&
                    !lines[i + 1].matches(Regex("^(?:#{1,6} |>).*")) &&
                    !TASK_LINE_REGEX.matches(lines[i + 1]) &&
                    !ULIST_LINE_REGEX.matches(lines[i + 1]) &&
                    !OLIST_LINE_REGEX.matches(lines[i + 1]) &&
                    !FIGURE_LINE_REGEX.matches(lines[i + 1].trim()) &&
                    !(lines[i + 1].contains('|') && i + 2 < lines.size && TABLE_SEP_REGEX.matches(lines[i + 2]))
                ) {
                    i++
                    paragraph.add(lines[i])
                }
                val joined = paragraph.joinToString("\n")
                if (joined.length <= MAX_MD_PARAGRAPH_CHARS_PER_BLOCK && paragraph.size <= MAX_MD_FALLBACK_CHUNK_LINES) {
                    result.add(MarkdownBlock("text", joined))
                } else {
                    emitBoundedPlainChunks(paragraph, "plain_text", "", result)
                }
            }
        }
        i++
    }
    return result
}

private fun emitBoundedCodeBlocks(
    codeLines: List<String>,
    language: String,
    out: MutableList<MarkdownBlock>,
) {
    val totalChars = codeLines.sumOf { it.length + 1 }
    val hasUltraLongLine = codeLines.any { it.length > MAX_MD_SINGLE_LINE_CHARS }
    val languageWithinBudget = language.length <= MAX_MD_LANGUAGE_CHARS
    if (
        languageWithinBudget &&
        codeLines.size <= MAX_MD_CODE_LINES_PER_BLOCK &&
        totalChars <= MAX_MD_CODE_CHARS_PER_BLOCK &&
        !hasUltraLongLine
    ) {
        out.add(MarkdownBlock("code", codeLines.joinToString("\n"), language))
        return
    }
    val safeLabel = when {
        language.isBlank() -> "code"
        language.length > MAX_MD_LANGUAGE_CHARS -> "${language.take(32)}…"
        else -> language
    }
    emitBoundedPlainChunks(
        lines = codeLines,
        kind = "plain_code",
        firstHeader = "$safeLabel · 超长代码块分段展示",
        out = out,
    )
}

private fun emitBoundedTableBlocks(
    rawRows: List<String>,
    out: MutableList<MarkdownBlock>,
) {
    val rawTotalChars = rawRows.sumOf { it.length + 1 }
    val hasWideRawLine = rawRows.any { it.length > MAX_MD_SINGLE_LINE_CHARS }
    val contentRows = rawRows.filterNot { TABLE_SEP_REGEX.matches(it) && it.contains('-') }
    var totalCells = 0
    var contentChars = 0
    for (row in contentRows) {
        contentChars += row.length + 1
        totalCells += row.trim().trim('|').split('|').size
    }
    if (
        rawRows.size <= MAX_MD_TABLE_RAW_ROWS &&
        rawTotalChars <= MAX_MD_CODE_CHARS_PER_BLOCK &&
        !hasWideRawLine &&
        contentRows.size <= MAX_MD_TABLE_ROWS_PER_BLOCK &&
        totalCells <= MAX_MD_TABLE_CELLS_PER_BLOCK &&
        contentChars <= MAX_MD_CODE_CHARS_PER_BLOCK
    ) {
        out.add(MarkdownBlock("table", contentRows.joinToString("\n")))
        return
    }
    emitBoundedPlainChunks(
        lines = rawRows,
        kind = "plain_code",
        firstHeader = "table · ${contentRows.size} 行 / $totalCells 格分段展示",
        out = out,
    )
}

private fun emitBoundedPlainChunks(
    lines: List<String>,
    kind: String,
    firstHeader: String,
    out: MutableList<MarkdownBlock>,
) {
    val normalized = ArrayList<String>(lines.size)
    for (raw in lines) {
        if (raw.length <= MAX_MD_SINGLE_LINE_CHARS) {
            normalized.add(raw)
        } else {
            var pos = 0
            while (pos < raw.length) {
                val end = min(pos + MAX_MD_SINGLE_LINE_CHARS, raw.length)
                normalized.add(raw.substring(pos, end))
                pos = end
            }
        }
    }
    if (normalized.isEmpty()) {
        out.add(MarkdownBlock(kind, "", firstHeader))
        return
    }
    val chunk = ArrayList<String>()
    var chunkChars = 0
    var chunkIndex = 0
    fun flushChunk() {
        if (chunk.isEmpty()) return
        out.add(MarkdownBlock(kind, chunk.joinToString("\n"), if (chunkIndex == 0) firstHeader else ""))
        chunk.clear()
        chunkChars = 0
        chunkIndex++
    }
    for (line in normalized) {
        val nextChars = chunkChars + line.length + 1
        if (chunk.isNotEmpty() && (chunk.size >= MAX_MD_FALLBACK_CHUNK_LINES || nextChars > MAX_MD_FALLBACK_CHUNK_CHARS)) {
            flushChunk()
        }
        chunk.add(line)
        chunkChars += line.length + 1
    }
    flushChunk()
}

// ---------------------------------------------------------------------------
// Composable Full Markdown Renderer
// ---------------------------------------------------------------------------

internal fun localizeBlockSearchHighlights(
    blocks: List<MarkdownBlock>,
    entryHighlight: EntrySearchHighlight?,
): List<EntrySearchHighlight?> {
    val needle = entryHighlight?.query?.trim().orEmpty()
    if (needle.isEmpty()) return List(blocks.size) { null }
    var runningOffset = 0
    val targetOcc = entryHighlight?.activeOccurrenceInEntry
    return blocks.map { block ->
        val plainCount = ThreadSearchEngine.findMatchRanges(block.text, needle).size
        val localActive = if (targetOcc != null && targetOcc >= runningOffset && targetOcc < runningOffset + plainCount) {
            targetOcc - runningOffset
        } else {
            null
        }
        runningOffset += plainCount
        EntrySearchHighlight(query = needle, activeOccurrenceInEntry = localActive)
    }
}

@Composable
internal fun MarkdownContent(
    text: String,
    compact: Boolean = false,
    selectable: Boolean = true,
    searchHighlight: EntrySearchHighlight? = null,
    imageContext: MarkdownImageLoadContext? = null,
    onOpenImagePath: ((String) -> Unit)? = null,
    onOpenRemoteFile: ((String) -> Unit)? = null,
) {
    val blocks = remember(text) { parseMarkdownBlocks(text) }
    val blockHighlights = remember(blocks, searchHighlight) {
        localizeBlockSearchHighlights(blocks, searchHighlight)
    }
    var lightboxTable by remember { mutableStateOf<List<List<String>>?>(null) }
    var lightboxFigure by remember { mutableStateOf<Pair<String, String>?>(null) }

    Column(Modifier.fillMaxWidth()) {
        blocks.forEachIndexed { index, block ->
            if (index > 0) {
                val headingLevel = block.kind.toIntOrNull()
                val prevHeading = blocks[index - 1].kind.toIntOrNull()
                Spacer(
                    Modifier.height(
                        when {
                            compact -> 6.dp
                            headingLevel == 1 -> OpusReaderType.beforeH1
                            headingLevel == 2 -> OpusReaderType.beforeH2
                            headingLevel != null -> OpusReaderType.beforeH3
                            prevHeading != null -> OpusReaderType.afterHeading
                            block.kind in setOf("code", "table", "quote", "math", "figure") -> 16.dp
                            else -> OpusReaderType.blockGap
                        }
                    )
                )
            }
            MarkdownBlockItem(
                block = block,
                compact = compact,
                selectable = selectable,
                searchHighlight = blockHighlights.getOrNull(index),
                imageContext = imageContext,
                onExpandTable = { rows -> lightboxTable = rows },
                onExpandFigure = { caption, src ->
                    when {
                        onOpenRemoteFile != null && isRemoteFileLinkCandidate(src) -> onOpenRemoteFile(src)
                        onOpenImagePath != null && RemoteFileTransfer.validateRelativePath(src) != null -> onOpenImagePath(src)
                        else -> lightboxFigure = caption to src
                    }
                },
                onOpenImagePath = onOpenImagePath,
                onOpenRemoteFile = onOpenRemoteFile,
            )
        }
    }

    lightboxTable?.let { rows ->
        TableLightboxDialog(
            rows = rows,
            onOpenRemoteFile = onOpenRemoteFile,
            onDismiss = { lightboxTable = null },
        )
    }

    lightboxFigure?.let { (caption, src) ->
        FigureLightboxDialog(
            title = caption.ifBlank { extractFileNameFromLink(src).ifBlank { src.substringAfterLast('/') } },
            sourcePath = src,
            onDismiss = { lightboxFigure = null },
        )
    }
}

@Composable
internal fun MarkdownBlockItem(
    block: MarkdownBlock,
    compact: Boolean = false,
    selectable: Boolean = true,
    searchHighlight: EntrySearchHighlight? = null,
    imageContext: MarkdownImageLoadContext? = null,
    onExpandTable: ((List<List<String>>) -> Unit)? = null,
    onExpandFigure: ((caption: String, src: String) -> Unit)? = null,
    onOpenImagePath: ((String) -> Unit)? = null,
    onOpenRemoteFile: ((String) -> Unit)? = null,
) {
    val p4d = p4dColors()
    when (block.kind) {
        "code" -> MarkdownCodeBlock(block.text, block.language, searchHighlight)
        "plain_code" -> MarkdownCodeBlock(block.text, block.language, searchHighlight)
        "plain_text" -> {
            Text(
                text = applySearchHighlight(AnnotatedString(block.text), searchHighlight, p4d),
                fontSize = if (compact) 14.sp else OpusReaderType.bodySize,
                lineHeight = if (compact) 22.sp else OpusReaderType.bodyLineHeight,
                color = p4d.t1,
            )
        }
        "table" -> {
            val rows = remember(block.text) { parseTableRows(block.text) }
            MarkdownTableCard(
                rows = rows,
                searchHighlight = searchHighlight,
                onExpand = { onExpandTable?.invoke(rows) },
                onOpenRemoteFile = onOpenRemoteFile,
            )
        }
        "quote" -> {
            // Warm amber vertical border blockquote (`3dp` `p4d.accent`)
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .drawBehind {
                        drawRoundRect(
                            color = p4d.accent,
                            topLeft = Offset.Zero,
                            size = Size(3.dp.toPx(), size.height),
                            cornerRadius = CornerRadius(1.5.dp.toPx(), 1.5.dp.toPx()),
                        )
                    }
                    .padding(start = 14.dp, top = 2.dp, bottom = 2.dp),
            ) {
                Text(
                    text = buildInlineMarkdownString(
                        block.text,
                        p4d,
                        searchHighlight = searchHighlight,
                        onOpenRemoteFile = onOpenRemoteFile,
                    ),
                    fontSize = if (compact) 14.sp else OpusReaderType.bodySize,
                    lineHeight = if (compact) 22.sp else OpusReaderType.bodyLineHeight,
                    color = p4d.t2,
                )
            }
        }
        "tasks" -> MarkdownTaskList(block.text, searchHighlight, onOpenRemoteFile = onOpenRemoteFile)
        "list" -> MarkdownMultiLevelList(block.text, compact, searchHighlight, onOpenRemoteFile = onOpenRemoteFile)
        "math" -> MarkdownMathBlock(block.text)
        "figure" -> MarkdownFigureCard(
            caption = block.text,
            src = block.language,
            imageContext = imageContext,
            onClick = { onExpandFigure?.invoke(block.text, block.language) },
        )
        "rule" -> P4dHairline(color = p4d.sepStrong)
        else -> {
            val heading = block.kind.toIntOrNull()
            val inlineImages = remember(block.text, imageContext) {
                if (heading != null || imageContext == null || !imageContext.canLoadWorkspaceImages || !block.text.contains("![")) {
                    emptyList()
                } else {
                    extractInlineMarkdownImages(
                        markdown = block.text,
                        workspaceRootPath = imageContext.workspaceRootPath,
                        workspaceName = imageContext.workspaceName,
                    ).filter { it.isRaster }
                }
            }
            val paragraph: @Composable () -> Unit = {
                Text(
                    text = buildInlineMarkdownString(
                        block.text,
                        p4d,
                        searchHighlight = searchHighlight,
                        onOpenRemoteFile = onOpenRemoteFile,
                    ),
                    fontSize = when (heading) {
                        1 -> 22.sp
                        2 -> 18.sp
                        3 -> 16.sp
                        else -> if (compact) 14.sp else OpusReaderType.bodySize
                    },
                    lineHeight = if (compact) 22.sp else when (heading) {
                        1 -> 28.6.sp
                        2 -> 24.3.sp
                        3 -> 22.4.sp
                        else -> OpusReaderType.bodyLineHeight
                    },
                    letterSpacing = when (heading) {
                        1 -> (-0.44).sp
                        2 -> (-0.27).sp
                        else -> TextUnit.Unspecified
                    },
                    fontWeight = when (heading) {
                        1 -> FontWeight.Bold
                        2, 3, 4, 5, 6 -> FontWeight.SemiBold
                        else -> FontWeight.Normal
                    },
                    color = p4d.t1,
                )
            }
            Column(
                modifier = Modifier.fillMaxWidth(),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (selectable) SelectionContainer { paragraph() } else paragraph()
                if (inlineImages.isNotEmpty() && imageContext != null) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        inlineImages.take(4).forEach { imgRef ->
                            val label = imgRef.alt.ifBlank { imgRef.resolvedRelativePath.substringAfterLast('/') }
                            RemoteChatImageThumbnail(
                                hostId = imageContext.hostId,
                                sharedWorkspaceId = imageContext.sharedWorkspaceId,
                                primaryPath = imgRef.resolvedRelativePath,
                                displayName = label,
                                maxWidthDp = if (inlineImages.size == 1) 204f else 156f,
                                maxHeightDp = if (inlineImages.size == 1) 180f else 136f,
                                enabled = imageContext.canLoadWorkspaceImages,
                                onClick = {
                                    when {
                                        onOpenImagePath != null -> onOpenImagePath(imgRef.resolvedRelativePath)
                                        onOpenRemoteFile != null -> onOpenRemoteFile(imgRef.rawUrl)
                                    }
                                },
                            )
                        }
                    }
                }
            }
        }
    }
}

private fun parseTableRows(raw: String): List<List<String>> {
    val parsed = raw.lines()
        .filter { it.isNotBlank() }
        .filterNot { TABLE_SEP_REGEX.matches(it) && it.contains('-') }
        .map { line -> line.trim().trim('|').split('|').map(String::trim) }
    val cols = parsed.maxOfOrNull { it.size } ?: 0
    if (cols == 0) return emptyList()
    return parsed.map { row ->
        if (row.size >= cols) row else row + List(cols - row.size) { "" }
    }
}

/**
 * 1:1 with `.tbl-card` + `.tbl-scroll-wrap` + `.tbl-expand` in `wo188-mobile-redesign-opus.html`:
 * Horizontally scrollable wide GFM table with column width consistency, right fade gradient hint,
 * and top-right fullscreen expand button.
 */
@Composable
private fun MarkdownTableCard(
    rows: List<List<String>>,
    searchHighlight: EntrySearchHighlight?,
    onExpand: () -> Unit,
    onOpenRemoteFile: ((String) -> Unit)? = null,
) {
    if (rows.isEmpty()) return
    val p4d = p4dColors()
    val shape = RoundedCornerShape(12.dp)
    val scrollState = rememberScrollState()
    val atEnd by remember {
        derivedStateOf { scrollState.maxValue <= 4 || scrollState.value >= scrollState.maxValue - 4 }
    }
    val fadeAlpha by animateFloatAsState(if (atEnd) 0f else 1f, tween(200), label = "tbl-fade")
    val colWidths = remember(rows) { computeTableColumnWidthsDp(rows) }

    Box(
        modifier = Modifier
            .fillMaxWidth()
            .clip(shape)
            .border(P4dSpace.hairline, p4d.sep, shape)
            .background(p4d.bg),
    ) {
        Box(modifier = Modifier.fillMaxWidth()) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(scrollState),
            ) {
                GfmTableGrid(
                    rows = rows,
                    colWidthsDp = colWidths,
                    extraEndHeaderPadding = true,
                    searchHighlight = searchHighlight,
                    onOpenRemoteFile = onOpenRemoteFile,
                )
            }

            // Right-edge fade indicator when table can scroll horizontally
            if (fadeAlpha > 0.01f) {
                Box(
                    modifier = Modifier
                        .align(Alignment.CenterEnd)
                        .width(32.dp)
                        .matchParentSize()
                        .alpha(fadeAlpha)
                        .background(
                            Brush.horizontalGradient(
                                colors = listOf(Color.Transparent, p4d.bg.copy(alpha = 0.92f)),
                            )
                        ),
                )
            }
        }

        // Top-right expand button launching Fullscreen/Landscape Table Lightbox (40dp hit target)
        Box(
            modifier = Modifier
                .align(Alignment.TopEnd)
                .padding(top = 2.dp, end = 2.dp)
                .size(40.dp)
                .clip(RoundedCornerShape(9.dp))
                .background(p4d.tblHead)
                .clickable(role = Role.Button, onClick = onExpand),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = P4dIcons.Maximize,
                contentDescription = "全屏查看表格",
                modifier = Modifier.size(18.dp),
                tint = p4d.t2,
            )
        }
    }
}

private fun computeTableColumnWidthsDp(rows: List<List<String>>): List<Int> {
    val cols = rows.firstOrNull()?.size ?: return emptyList()
    return List(cols) { c ->
        var maxLen = 4
        for (row in rows) {
            val cell = row.getOrElse(c) { "" }
            var units = 0
            for (ch in cell) {
                units += if (ch.code > 127) 2 else 1
            }
            if (units > maxLen) maxLen = units
        }
        (maxLen * 8 + 32).coerceIn(76, 220)
    }
}

@Composable
private fun GfmTableGrid(
    rows: List<List<String>>,
    colWidthsDp: List<Int>,
    extraEndHeaderPadding: Boolean,
    searchHighlight: EntrySearchHighlight?,
    onOpenRemoteFile: ((String) -> Unit)? = null,
) {
    val p4d = p4dColors()
    rows.forEachIndexed { rowIdx, row ->
        val isHeader = rowIdx == 0
        Row(
            modifier = Modifier
                .background(if (isHeader) p4d.tblHead else p4d.bg),
        ) {
            row.forEachIndexed { colIdx, cell ->
                val isLastCol = colIdx == row.lastIndex
                val colW = colWidthsDp.getOrElse(colIdx) { 100 }
                val semanticColor = when {
                    isHeader -> p4d.t2
                    cell == "达标" || cell == "通过" -> p4d.green
                    cell.contains("需") || cell.contains("警告") -> p4d.accent
                    else -> p4d.t1
                }
                Box(
                    modifier = Modifier
                        .width(if (isHeader && isLastCol && extraEndHeaderPadding) (colW + 32).dp else colW.dp)
                        .padding(
                            start = 14.dp,
                            end = if (isHeader && isLastCol && extraEndHeaderPadding) 46.dp else 14.dp,
                            top = 10.dp,
                            bottom = 10.dp,
                        ),
                ) {
                    Text(
                        text = buildInlineMarkdownString(
                            cell,
                            p4d,
                            searchHighlight = searchHighlight,
                            onOpenRemoteFile = onOpenRemoteFile,
                        ),
                        fontSize = if (isHeader) 13.sp else P4dTypeScale.secondary,
                        lineHeight = 20.sp,
                        fontWeight = if (isHeader) FontWeight.SemiBold else FontWeight.Normal,
                        color = semanticColor,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                        style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                    )
                }
            }
        }
        if (rowIdx < rows.lastIndex) {
            P4dHairline(color = p4d.sep)
        }
    }
}

/**
 * 1:1 with `#tableLightbox` in `wo188-mobile-redesign-opus.html`:
 * Pure black chrome, close button, and 90° rotate button for landscape wide-table reading.
 */
@Composable
internal fun TableLightboxDialog(
    rows: List<List<String>>,
    onOpenRemoteFile: ((String) -> Unit)? = null,
    onDismiss: () -> Unit,
) {
    val p4d = p4dColors()
    var rotated by remember { mutableStateOf(false) }
    val colWidths = remember(rows) { computeTableColumnWidthsDp(rows) }

    Dialog(
        onDismissRequest = onDismiss,
        properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false),
    ) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .background(Color.Black)
                .statusBarsPadding()
                .navigationBarsPadding(),
        ) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(52.dp)
                    .padding(horizontal = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                P4dIconButton(
                    icon = P4dIcons.X,
                    contentDescription = "关闭",
                    tint = Color(0xFFF5F5F5),
                    iconSize = 24.dp,
                    onClick = onDismiss,
                )
                Text(
                    text = "表格全屏查看",
                    modifier = Modifier.weight(1f),
                    textAlign = TextAlign.Center,
                    fontSize = 15.sp,
                    fontWeight = FontWeight.SemiBold,
                    color = Color(0xFFF5F5F5),
                    maxLines = 1,
                )
                P4dIconButton(
                    icon = if (rotated) P4dIcons.RotateBack else P4dIcons.Rotate,
                    contentDescription = if (rotated) "还原竖屏" else "横屏查看",
                    tint = Color(0xFFF5F5F5),
                    iconSize = 22.dp,
                    onClick = { rotated = !rotated },
                )
            }

            BoxWithConstraints(
                modifier = Modifier
                    .fillMaxWidth()
                    .weight(1f)
                    .padding(horizontal = 16.dp, vertical = 10.dp),
                contentAlignment = if (rotated) Alignment.Center else Alignment.TopStart,
            ) {
                val rotModifier = if (rotated) {
                    Modifier
                        .requiredSize(width = maxHeight, height = maxWidth)
                        .graphicsLayer { rotationZ = 90f }
                } else {
                    Modifier.fillMaxWidth()
                }
                Box(
                    modifier = rotModifier
                        .clip(RoundedCornerShape(12.dp))
                        .background(p4d.bg)
                        .verticalScroll(rememberScrollState())
                        .horizontalScroll(rememberScrollState()),
                ) {
                    Column {
                        GfmTableGrid(
                            rows = rows,
                            colWidthsDp = colWidths,
                            extraEndHeaderPadding = false,
                            searchHighlight = null,
                            onOpenRemoteFile = onOpenRemoteFile,
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun MarkdownTaskList(
    raw: String,
    searchHighlight: EntrySearchHighlight?,
    onOpenRemoteFile: ((String) -> Unit)? = null,
) {
    val p4d = p4dColors()
    val parsed = remember(raw) {
        raw.lines().mapNotNull { line ->
            val m = TASK_LINE_REGEX.matchEntire(line) ?: return@mapNotNull null
            (m.groupValues[2].equals("x", ignoreCase = true)) to m.groupValues[3]
        }
    }
    val overrides = remember(raw) { mutableStateMapOf<Int, Boolean>() }

    Column(
        modifier = Modifier.fillMaxWidth(),
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        parsed.forEachIndexed { idx, (initialChecked, label) ->
            val checked = overrides[idx] ?: initialChecked
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clickable(role = Role.Checkbox) { overrides[idx] = !checked }
                    .padding(vertical = 6.dp),
                verticalAlignment = Alignment.Top,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Box(
                    modifier = Modifier
                        .padding(top = 2.dp)
                        .size(22.dp)
                        .clip(CircleShape)
                        .background(if (checked) p4d.accent else Color.Transparent)
                        .border(1.75.dp, if (checked) p4d.accent else p4d.t4, CircleShape),
                    contentAlignment = Alignment.Center,
                ) {
                    if (checked) {
                        Icon(
                            imageVector = P4dIcons.Check,
                            contentDescription = "已完成",
                            modifier = Modifier.size(14.dp),
                            tint = p4d.onAccent,
                        )
                    }
                }
                Text(
                    text = buildInlineMarkdownString(
                        label,
                        p4d,
                        searchHighlight = searchHighlight,
                        onOpenRemoteFile = onOpenRemoteFile,
                    ),
                    modifier = Modifier.weight(1f),
                    fontSize = OpusReaderType.bodySize,
                    lineHeight = OpusReaderType.bodyLineHeight,
                    color = if (checked) p4d.t3 else p4d.t1,
                    textDecoration = if (checked) TextDecoration.LineThrough else TextDecoration.None,
                )
            }
        }
    }
}

@Composable
private fun MarkdownMultiLevelList(
    raw: String,
    compact: Boolean,
    searchHighlight: EntrySearchHighlight?,
    onOpenRemoteFile: ((String) -> Unit)? = null,
) {
    val p4d = p4dColors()
    Column(
        modifier = Modifier.fillMaxWidth(),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        raw.lines().forEach { line ->
            val oMatch = OLIST_LINE_REGEX.matchEntire(line)
            val uMatch = if (oMatch == null) ULIST_LINE_REGEX.matchEntire(line) else null
            val indentSpaces = oMatch?.groupValues?.get(1)?.length ?: uMatch?.groupValues?.get(1)?.length ?: 0
            val level = (indentSpaces / 2).coerceIn(0, 3)
            val marker = when {
                oMatch != null -> "${oMatch.groupValues[2]}."
                level == 0 -> "•"
                else -> "◦"
            }
            val body = oMatch?.groupValues?.get(3) ?: uMatch?.groupValues?.get(2) ?: line.trim()

            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(start = (level * 18).dp),
                verticalAlignment = Alignment.Top,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(
                    text = marker,
                    fontSize = if (compact) 14.sp else OpusReaderType.bodySize,
                    lineHeight = if (compact) 22.sp else OpusReaderType.bodyLineHeight,
                    fontWeight = if (oMatch != null) FontWeight.Medium else FontWeight.Normal,
                    color = if (oMatch != null) p4d.t2 else p4d.t3,
                    style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                )
                Text(
                    text = buildInlineMarkdownString(
                        body,
                        p4d,
                        searchHighlight = searchHighlight,
                        onOpenRemoteFile = onOpenRemoteFile,
                    ),
                    modifier = Modifier.weight(1f),
                    fontSize = if (compact) 14.sp else OpusReaderType.bodySize,
                    lineHeight = if (compact) 22.sp else OpusReaderType.bodyLineHeight,
                    color = p4d.t1,
                )
            }
        }
    }
}

@Composable
private fun MarkdownMathBlock(rawLatex: String) {
    val p4d = p4dColors()
    val formatted = remember(rawLatex) { prettyFormatLatex(rawLatex) }
    Box(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(p4d.fill)
            .horizontalScroll(rememberScrollState())
            .padding(horizontal = 16.dp, vertical = 18.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = formatted,
            fontFamily = FontFamily.Serif,
            fontStyle = FontStyle.Italic,
            fontSize = 17.sp,
            lineHeight = 25.sp,
            color = p4d.t1,
            textAlign = TextAlign.Center,
        )
    }
}

@Composable
private fun MarkdownFigureCard(
    caption: String,
    src: String,
    imageContext: MarkdownImageLoadContext? = null,
    onClick: () -> Unit,
) {
    val p4d = p4dColors()
    val resolvedRelPath = remember(src, imageContext) {
        if (imageContext == null || !imageContext.canLoadWorkspaceImages || isWebOrExternalLink(src)) {
            null
        } else {
            val resolved = resolveRemoteFileLink(
                rawUrl = src,
                workspaceRootPath = imageContext.workspaceRootPath,
                workspaceName = imageContext.workspaceName,
            ) ?: if (!imageContext.workspaceRootPath.isNullOrBlank() && !imageContext.workspaceName.isNullOrBlank()) {
                resolveRemoteFileLink(
                    rawUrl = src,
                    workspaceRootPath = null,
                    workspaceName = imageContext.workspaceName,
                )
            } else {
                null
            }
            resolved?.takeIf { isRasterImagePath(it) }
        }
    }

    if (resolvedRelPath != null && imageContext != null) {
        val label = caption.ifBlank { extractFileNameFromLink(src).ifBlank { resolvedRelPath.substringAfterLast('/') } }
        Column(
            modifier = Modifier.fillMaxWidth(),
            horizontalAlignment = Alignment.Start,
        ) {
            RemoteChatImageThumbnail(
                hostId = imageContext.hostId,
                sharedWorkspaceId = imageContext.sharedWorkspaceId,
                primaryPath = resolvedRelPath,
                displayName = label,
                maxWidthDp = 216f,
                maxHeightDp = 192f,
                enabled = imageContext.canLoadWorkspaceImages,
                onClick = onClick,
            )
            if (caption.isNotBlank()) {
                Text(
                    text = caption,
                    modifier = Modifier.padding(top = 6.dp),
                    fontSize = 13.sp,
                    color = p4d.t3,
                )
            }
        }
        return
    }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(role = Role.Button, onClick = onClick),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .height(132.dp)
                .clip(RoundedCornerShape(12.dp))
                .background(p4d.codeBg)
                .border(P4dSpace.hairline, p4d.sep, RoundedCornerShape(12.dp)),
        ) {
            Column(
                modifier = Modifier
                    .align(Alignment.Center)
                    .padding(horizontal = 20.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Icon(
                    imageVector = P4dIcons.Image,
                    contentDescription = null,
                    modifier = Modifier.size(28.dp),
                    tint = p4d.accent,
                )
                Text(
                    text = extractFileNameFromLink(src).ifBlank { src.substringAfterLast('/') },
                    fontSize = P4dTypeScale.secondary,
                    fontFamily = FontFamily.Monospace,
                    color = p4d.codeT,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Box(
                modifier = Modifier
                    .align(Alignment.BottomEnd)
                    .padding(8.dp)
                    .size(30.dp)
                    .clip(CircleShape)
                    .background(Color.Black.copy(alpha = 0.5f)),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = P4dIcons.Maximize,
                    contentDescription = "查看图片",
                    modifier = Modifier.size(16.dp),
                    tint = Color.White,
                )
            }
        }
        if (caption.isNotBlank()) {
            Text(
                text = caption,
                modifier = Modifier.padding(top = 8.dp),
                fontSize = 13.sp,
                color = p4d.t3,
                textAlign = TextAlign.Center,
            )
        }
    }
}

@Composable
internal fun FigureLightboxDialog(
    title: String,
    sourcePath: String,
    onDismiss: () -> Unit,
) {
    var scale by remember { mutableFloatStateOf(1f) }
    Dialog(
        onDismissRequest = onDismiss,
        properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false),
    ) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .background(Color.Black)
                .statusBarsPadding()
                .navigationBarsPadding(),
        ) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(52.dp)
                    .padding(horizontal = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                P4dIconButton(
                    icon = P4dIcons.X,
                    contentDescription = "关闭",
                    tint = Color(0xFFF5F5F5),
                    iconSize = 24.dp,
                    onClick = onDismiss,
                )
                Text(
                    text = title,
                    modifier = Modifier.weight(1f),
                    textAlign = TextAlign.Center,
                    fontSize = 15.sp,
                    fontWeight = FontWeight.SemiBold,
                    color = Color(0xFFF5F5F5),
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Spacer(Modifier.size(44.dp))
            }
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .weight(1f)
                    .pointerInput(Unit) {
                        detectTransformGestures { _, _, zoom, _ ->
                            scale = (scale * zoom).coerceIn(1f, 3f)
                        }
                    }
                    .pointerInput(Unit) {
                        detectTapGestures(onDoubleTap = { scale = if (scale > 1.1f) 1f else 2f })
                    },
                contentAlignment = Alignment.Center,
            ) {
                Column(
                    modifier = Modifier
                        .graphicsLayer {
                            scaleX = scale
                            scaleY = scale
                        }
                        .padding(24.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Icon(P4dIcons.Image, contentDescription = null, modifier = Modifier.size(48.dp), tint = Color(0xFFF0B672))
                    Text(
                        text = sourcePath,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 14.sp,
                        color = Color(0xFFE3E5EA),
                        textAlign = TextAlign.Center,
                    )
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Inline AnnotatedString Builder + Search Highlighting
// ---------------------------------------------------------------------------

internal fun buildInlineMarkdownString(
    text: String,
    p4d: P4dColors,
    highlightSkills: Boolean = false,
    searchHighlight: EntrySearchHighlight? = null,
    onOpenRemoteFile: ((String) -> Unit)? = null,
): AnnotatedString {
    val spans = parseInlineMarkdownSpans(text, highlightSkills = highlightSkills)
    val base = buildAnnotatedString {
        for (span in spans) {
            when (span) {
                is InlineMdSpan.Plain -> append(span.text)
                is InlineMdSpan.Bold -> withStyle(SpanStyle(fontWeight = FontWeight.SemiBold)) {
                    append(span.text)
                }
                is InlineMdSpan.Italic -> withStyle(SpanStyle(fontStyle = FontStyle.Italic)) {
                    append(span.text)
                }
                is InlineMdSpan.Strike -> withStyle(
                    SpanStyle(color = p4d.t3, textDecoration = TextDecoration.LineThrough)
                ) {
                    append(span.text)
                }
                is InlineMdSpan.Code -> withStyle(
                    SpanStyle(
                        fontFamily = FontFamily.Monospace,
                        fontSize = 14.sp,
                        background = p4d.fill,
                        color = p4d.t1,
                    )
                ) {
                    append(" ${span.text} ")
                }
                is InlineMdSpan.Link -> {
                    val style = SpanStyle(
                        color = p4d.accent,
                        textDecoration = TextDecoration.Underline,
                    )
                    when {
                        isWebOrExternalLink(span.url) -> {
                            withLink(LinkAnnotation.Url(span.url, TextLinkStyles(style))) {
                                append(span.label)
                            }
                        }
                        onOpenRemoteFile != null && isRemoteFileLinkCandidate(span.url) -> {
                            withLink(
                                LinkAnnotation.Clickable(
                                    tag = "remote_file",
                                    styles = TextLinkStyles(style),
                                    linkInteractionListener = { onOpenRemoteFile(span.url) },
                                )
                            ) {
                                append(span.label)
                            }
                        }
                        else -> withStyle(style) { append(span.label) }
                    }
                }
                is InlineMdSpan.Image -> {
                    val displayLabel = span.alt.trim()
                        .ifEmpty { extractFileNameFromLink(span.url) }
                        .ifEmpty { "图片" }
                    val chipText = " [图片: $displayLabel] "
                    val chipStyle = SpanStyle(
                        color = p4d.accent,
                        background = p4d.accentTint,
                        fontWeight = FontWeight.Medium,
                        textDecoration = TextDecoration.Underline,
                    )
                    when {
                        onOpenRemoteFile != null && isRemoteFileLinkCandidate(span.url) -> {
                            withLink(
                                LinkAnnotation.Clickable(
                                    tag = "remote_image",
                                    styles = TextLinkStyles(chipStyle),
                                    linkInteractionListener = { onOpenRemoteFile(span.url) },
                                )
                            ) {
                                append(chipText)
                            }
                        }
                        isWebOrExternalLink(span.url) -> {
                            withLink(LinkAnnotation.Url(span.url, TextLinkStyles(chipStyle))) {
                                append(chipText)
                            }
                        }
                        else -> withStyle(chipStyle) { append(chipText) }
                    }
                }
                is InlineMdSpan.InlineMath -> withStyle(
                    SpanStyle(
                        fontFamily = FontFamily.Serif,
                        fontStyle = FontStyle.Italic,
                        fontSize = 16.5.sp,
                    )
                ) {
                    append(prettyFormatLatex(span.latex))
                }
                is InlineMdSpan.SkillChip -> withStyle(
                    SpanStyle(
                        fontFamily = FontFamily.Monospace,
                        fontSize = 14.sp,
                        fontWeight = FontWeight.Medium,
                        color = p4d.teal,
                        background = p4d.tealTint,
                    )
                ) {
                    append(" ${span.name} ")
                }
            }
        }
    }
    return applySearchHighlight(base, searchHighlight, p4d)
}

internal fun applySearchHighlight(
    source: AnnotatedString,
    highlight: EntrySearchHighlight?,
    p4d: P4dColors,
): AnnotatedString {
    val needle = highlight?.query?.trim().orEmpty()
    if (needle.isEmpty() || source.text.isEmpty()) return source
    val ranges = ThreadSearchEngine.findMatchRanges(source.text, needle)
    if (ranges.isEmpty()) return source
    return buildAnnotatedString {
        append(source)
        ranges.forEachIndexed { idx, range ->
            val isActive = highlight?.activeOccurrenceInEntry == idx
            addStyle(
                style = if (isActive) {
                    SpanStyle(background = p4d.accent, color = p4d.onAccent, fontWeight = FontWeight.SemiBold)
                } else {
                    SpanStyle(background = p4d.hit)
                },
                start = range.first,
                end = range.last + 1,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Dark Horizontally Scrollable Code Block with Syntax Highlighting & Copy Feedback
// ---------------------------------------------------------------------------

private val CODE_KEYWORDS = setOf(
    "fun", "val", "var", "class", "object", "interface", "data", "sealed", "enum", "override",
    "private", "internal", "public", "return", "if", "else", "when", "for", "while", "in", "is",
    "pub", "fn", "let", "mut", "struct", "impl", "match", "use", "mod", "async", "await", "const",
    "function", "export", "import", "from", "type", "def", "lambda", "try", "catch", "throw",
    "true", "false", "null", "None", "Some", "Ok", "Err",
)

private val SYNTAX_REGEX = Regex(
    """(//[^\n]*|#[^\n]*)|("([^"\\]|\\.)*"|'([^'\\]|\\.)*')|\b(\d+(?:\.\d+)?(?:usize|u32|u64|i32|i64|f|L)?)\b|\b([A-Z][A-Za-z0-9_]*)\b|\b([a-z_][A-Za-z0-9_]*)(?=\s*\()|\b([a-z_][A-Za-z0-9_]*)\b"""
)

private fun highlightCodeBlock(code: String, p4d: P4dColors): AnnotatedString = buildAnnotatedString {
    var cursor = 0
    for (m in SYNTAX_REGEX.findAll(code)) {
        if (m.range.first > cursor) {
            append(code.substring(cursor, m.range.first))
        }
        val color = when {
            m.groups[1] != null -> p4d.synCmt
            m.groups[2] != null -> p4d.synStr
            m.groups[5] != null -> p4d.synNum
            m.groups[6] != null -> p4d.synType
            m.groups[7] != null -> p4d.synFn
            m.groups[8] != null && m.groupValues[8] in CODE_KEYWORDS -> p4d.synKw
            else -> p4d.codeT
        }
        val fontStyle = if (m.groups[1] != null) FontStyle.Italic else FontStyle.Normal
        withStyle(SpanStyle(color = color, fontStyle = fontStyle)) {
            append(m.value)
        }
        cursor = m.range.last + 1
    }
    if (cursor < code.length) {
        append(code.substring(cursor))
    }
}

/**
 * 1:1 with `.code` in `wo188-mobile-redesign-opus.html`:
 * Always-dark `#141518`/`#1D1E22` container, 12dp radius, 36dp header bar with monospace lang +
 * one-tap copy button turning into a teal checkmark (`#79C9B8`) for 1.6s, horizontally scrollable code body.
 */
@Composable
internal fun MarkdownCodeBlock(
    text: String,
    language: String = "",
    searchHighlight: EntrySearchHighlight? = null,
) {
    val p4d = p4dColors()
    val clipboard = LocalClipboardManager.current
    var copied by remember { mutableStateOf(false) }
    LaunchedEffect(copied) {
        if (copied) {
            delay(1_600L)
            copied = false
        }
    }
    val shape = RoundedCornerShape(12.dp)
    val highlighted = remember(text, p4d, searchHighlight) {
        applySearchHighlight(highlightCodeBlock(text, p4d), searchHighlight, p4d)
    }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(shape)
            .background(p4d.codeBg),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .height(36.dp)
                .background(p4d.codeBar)
                .padding(start = 14.dp, end = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = language.ifBlank { "code" }.take(MAX_MD_LANGUAGE_CHARS),
                modifier = Modifier.weight(1f),
                fontSize = 12.5.sp,
                fontFamily = FontFamily.Monospace,
                color = p4d.codeMute,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Box(
                modifier = Modifier
                    .size(40.dp)
                    .clip(RoundedCornerShape(8.dp))
                    .clickable(role = Role.Button) {
                        copyBoundedToClipboard(clipboard, text)
                        copied = true
                    },
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = if (copied) P4dIcons.Check else P4dIcons.Copy,
                    contentDescription = if (copied) "已复制" else "复制代码",
                    modifier = Modifier.size(18.dp),
                    tint = if (copied) Color(0xFF79C9B8) else p4d.codeMute,
                )
            }
        }
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .height(P4dSpace.hairline)
                .background(p4d.codeSep),
        )
        SelectionContainer {
            Text(
                text = highlighted,
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState())
                    .padding(horizontal = 16.dp, vertical = 12.dp),
                fontFamily = FontFamily.Monospace,
                fontSize = 13.sp,
                lineHeight = 20.8.sp,
                color = p4d.codeT,
                softWrap = false,
            )
        }
    }
}
