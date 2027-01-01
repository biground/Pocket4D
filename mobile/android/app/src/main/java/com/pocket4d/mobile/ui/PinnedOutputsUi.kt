@file:OptIn(androidx.compose.material3.ExperimentalMaterial3Api::class)

package com.pocket4d.mobile.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.data.RemotePinnedOutput
import com.pocket4d.mobile.ui.theme.P4dSpace
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors

internal const val MAX_PINNED_PREVIEW_CHARS = 120

internal sealed interface PinToggleAction {
    data class Pin(
        val itemId: String,
        val itemSeq: Long,
        val previewText: String,
    ) : PinToggleAction

    data class Unpin(
        val itemId: String,
    ) : PinToggleAction
}

internal data class PinnedCapsuleDisplay(
    val visible: Boolean,
    val count: Int,
    val latest: RemotePinnedOutput?,
    val previewText: String,
    val countBadge: String?,
)

private val MARKDOWN_LINK_REGEX = Regex("""!?\[([^\]]*)]\([^)]*\)""")
private val INLINE_CODE_REGEX = Regex("""`([^`]+)`""")
private val INLINE_EMPHASIS_REGEX = Regex("""(\*\*|__|~~|\*)""")
private val MULTI_SPACE_REGEX = Regex("""\s+""")

private fun isMarkdownDecorativeLine(trimmed: String): Boolean {
    if (trimmed.isEmpty() || trimmed.startsWith("```") || trimmed.startsWith("~~~")) {
        return true
    }
    val nonSpace = trimmed.filterNot { it.isWhitespace() }
    if (nonSpace.length >= 3 && (nonSpace.all { it == '-' } || nonSpace.all { it == '*' } || nonSpace.all { it == '_' })) {
        return true
    }
    if ('|' in trimmed && nonSpace.all { it == '|' || it == '-' || it == ':' }) {
        return true
    }
    return false
}

private fun isAtxHeadingLine(trimmed: String): Boolean {
    var hashes = 0
    while (hashes < trimmed.length && trimmed[hashes] == '#') {
        hashes++
    }
    return hashes in 1..6 && hashes < trimmed.length && (trimmed[hashes] == ' ' || trimmed[hashes] == '\t')
}

private fun stripLineMarkdownPrefix(line: String): String {
    var s = line.trimStart()
    while (true) {
        if (s.startsWith(">")) {
            s = s.drop(1).trimStart()
            continue
        }
        var hashes = 0
        while (hashes < s.length && s[hashes] == '#') hashes++
        if (hashes in 1..6 && hashes < s.length && (s[hashes] == ' ' || s[hashes] == '\t')) {
            s = s.drop(hashes).trimStart()
            continue
        }
        if (s.length >= 2 && (s[0] == '-' || s[0] == '*' || s[0] == '+') && (s[1] == ' ' || s[1] == '\t')) {
            s = s.drop(2).trimStart()
            continue
        }
        val dotIdx = s.indexOf('.')
        if (dotIdx in 1..3 && s.substring(0, dotIdx).all { it.isDigit() } &&
            dotIdx + 1 < s.length && (s[dotIdx + 1] == ' ' || s[dotIdx + 1] == '\t')
        ) {
            s = s.drop(dotIdx + 2).trimStart()
            continue
        }
        break
    }
    return s.trimEnd('#').trim()
}

private fun cleanMarkdownLine(raw: String): String {
    var text = stripLineMarkdownPrefix(raw)
    text = MARKDOWN_LINK_REGEX.replace(text) { it.groupValues[1] }
    text = INLINE_CODE_REGEX.replace(text) { it.groupValues[1] }
    text = INLINE_EMPHASIS_REGEX.replace(text, "")
    text = MULTI_SPACE_REGEX.replace(text, " ").trim()
    return text
}

private fun extractFirstSentence(text: String): String {
    for (idx in text.indices) {
        val ch = text[idx]
        if (ch == '。' || ch == '！' || ch == '？') {
            return text.substring(0, idx + 1)
        }
        if (ch == '.' || ch == '!' || ch == '?') {
            val prevDigit = idx > 0 && text[idx - 1].isDigit()
            val nextChar = text.getOrNull(idx + 1)
            val nextDigit = nextChar?.isDigit() == true
            if (ch == '.' && prevDigit && nextDigit) continue
            if (nextChar == null || nextChar.isWhitespace()) {
                return text.substring(0, idx + 1)
            }
        }
    }
    return text
}

private fun clampPreviewChars(text: String, maxChars: Int = MAX_PINNED_PREVIEW_CHARS): String {
    if (text.length <= maxChars) return text
    return text.take((maxChars - 1).coerceAtLeast(1)).trimEnd() + "…"
}

/**
 * Mirrors desktop `extract_pinned_output_preview` (`WO-190`):
 * prefers the first Markdown heading line, otherwise the first core sentence/line,
 * stripping Markdown formatting symbols and clamping to 120 characters.
 */
internal fun extractPinnedMessagePreview(raw: String, fallback: String = "AI 回复"): String {
    var inCodeFence = false
    for (line in raw.lineSequence()) {
        val trimmed = line.trim()
        if (trimmed.startsWith("```") || trimmed.startsWith("~~~")) {
            inCodeFence = !inCodeFence
            continue
        }
        if (inCodeFence || isMarkdownDecorativeLine(trimmed)) continue
        val cleaned = cleanMarkdownLine(trimmed)
        if (cleaned.isEmpty()) continue
        return if (isAtxHeadingLine(trimmed)) {
            clampPreviewChars(cleaned)
        } else {
            val sentence = extractFirstSentence(cleaned).trim()
            clampPreviewChars(sentence.ifEmpty { cleaned })
        }
    }
    val whole = raw.lineSequence()
        .map { it.trim() }
        .filterNot { isMarkdownDecorativeLine(it) }
        .map { cleanMarkdownLine(it) }
        .filter { it.isNotEmpty() }
        .joinToString(" ")
    return if (whole.isEmpty()) fallback else clampPreviewChars(whole)
}

internal fun isMessagePinned(
    pinnedOutputs: List<RemotePinnedOutput>,
    itemId: String,
    itemSeq: Long? = null,
): Boolean {
    if (itemId.isNotBlank() && pinnedOutputs.any { it.itemId == itemId }) {
        return true
    }
    if (itemSeq != null && itemSeq > 0L && pinnedOutputs.any { it.itemSeq == itemSeq }) {
        return true
    }
    return false
}

internal fun nextPinToggleAction(
    pinnedOutputs: List<RemotePinnedOutput>,
    itemId: String,
    itemSeq: Long,
    rawContent: String,
    fallbackPreview: String = "AI 回复",
): PinToggleAction {
    val existing = pinnedOutputs.firstOrNull {
        (itemId.isNotBlank() && it.itemId == itemId) || (itemSeq > 0L && it.itemSeq == itemSeq)
    }
    return if (existing != null) {
        PinToggleAction.Unpin(existing.itemId)
    } else {
        PinToggleAction.Pin(
            itemId = itemId,
            itemSeq = itemSeq,
            previewText = extractPinnedMessagePreview(rawContent, fallback = fallbackPreview),
        )
    }
}

internal fun resolvePinnedCapsuleDisplay(pinnedOutputs: List<RemotePinnedOutput>): PinnedCapsuleDisplay {
    if (pinnedOutputs.isEmpty()) {
        return PinnedCapsuleDisplay(
            visible = false,
            count = 0,
            latest = null,
            previewText = "",
            countBadge = null,
        )
    }
    val latest = pinnedOutputs.maxByOrNull { it.itemSeq } ?: pinnedOutputs.last()
    val count = pinnedOutputs.size
    return PinnedCapsuleDisplay(
        visible = true,
        count = count,
        latest = latest,
        previewText = latest.previewText.ifBlank { "置顶消息" },
        countBadge = if (count > 1) "$count 条置顶" else null,
    )
}

/**
 * Top Pinned Capsule Bar placed directly below the thread top bar (`WO-209`).
 * Strictly 0dp footprint when [pinnedOutputs] is empty.
 */
@Composable
internal fun PinnedOutputsCapsuleBar(
    pinnedOutputs: List<RemotePinnedOutput>,
    isLocating: Boolean,
    onTapJumpLatest: (RemotePinnedOutput) -> Unit,
    onOpenSheet: () -> Unit,
) {
    val display = resolvePinnedCapsuleDisplay(pinnedOutputs)
    if (!display.visible) return
    val latest = display.latest ?: return
    val p4d = p4dColors()
    val shape = RoundedCornerShape(12.dp)

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .background(p4d.bar),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 12.dp, vertical = 6.dp)
                .height(38.dp)
                .clip(shape)
                .background(p4d.subBg)
                .border(P4dSpace.hairline, p4d.sep, shape)
                .clickable(role = Role.Button) {
                    if (display.count == 1) {
                        onTapJumpLatest(latest)
                    } else {
                        onOpenSheet()
                    }
                }
                .padding(start = 10.dp, end = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            if (isLocating) {
                DeliveryLoadingMark(size = 14, color = p4d.accent)
            } else {
                Icon(
                    imageVector = P4dIcons.Pin,
                    contentDescription = "置顶消息",
                    modifier = Modifier.size(15.dp),
                    tint = p4d.accent,
                )
            }
            Text(
                text = display.previewText,
                modifier = Modifier.weight(1f),
                fontSize = 13.sp,
                fontWeight = FontWeight.Medium,
                color = p4d.t1,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            display.countBadge?.let { badge ->
                Box(
                    modifier = Modifier
                        .clip(RoundedCornerShape(8.dp))
                        .background(p4d.accentTint)
                        .padding(horizontal = 7.dp, vertical = 2.dp),
                ) {
                    Text(
                        text = badge,
                        fontSize = 11.5.sp,
                        fontWeight = FontWeight.SemiBold,
                        color = p4d.accent,
                        maxLines = 1,
                        style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                    )
                }
            }
            Box(
                modifier = Modifier
                    .size(28.dp)
                    .clip(RoundedCornerShape(8.dp))
                    .clickable(role = Role.Button, onClick = onOpenSheet),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = P4dIcons.ChevronDown,
                    contentDescription = "管理置顶消息",
                    modifier = Modifier.size(16.dp),
                    tint = p4d.t3,
                )
            }
        }
        P4dHairline(color = p4d.sep)
    }
}

/**
 * BottomSheet listing every pinned message in ascending `item_seq` order with
 * one-tap Jump, single Unpin, and Clear All (`WO-209`).
 */
@Composable
internal fun PinnedOutputsBottomSheet(
    pinnedOutputs: List<RemotePinnedOutput>,
    canMutatePins: Boolean,
    isUpdating: Boolean,
    onJump: (RemotePinnedOutput) -> Unit,
    onUnpin: (itemId: String) -> Unit,
    onClearAll: () -> Unit,
    dismiss: () -> Unit,
) {
    val p4d = p4dColors()
    P4dSheet(dismiss = dismiss, containerColor = p4d.elev) {
        SheetHeader(
            title = "置顶消息（${pinnedOutputs.size}）",
            dismiss = dismiss,
            action = if (canMutatePins && pinnedOutputs.isNotEmpty()) {
                {
                    TextButton(
                        enabled = !isUpdating,
                        onClick = {
                            onClearAll()
                            dismiss()
                        },
                    ) {
                        Text(
                            text = "全部清空",
                            fontSize = P4dTypeScale.secondary,
                            fontWeight = FontWeight.SemiBold,
                            color = if (isUpdating) p4d.t3 else p4d.red,
                        )
                    }
                }
            } else null,
        )

        if (pinnedOutputs.isEmpty()) {
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 24.dp, vertical = 28.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = "暂无置顶消息",
                    fontSize = P4dTypeScale.secondary,
                    color = p4d.t3,
                )
            }
        } else {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 16.dp, vertical = 12.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                pinnedOutputs.forEachIndexed { idx, item ->
                    val cardShape = RoundedCornerShape(12.dp)
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 52.dp)
                            .clip(cardShape)
                            .background(p4d.subBg)
                            .border(P4dSpace.hairline, p4d.sep, cardShape)
                            .clickable(role = Role.Button) {
                                dismiss()
                                onJump(item)
                            }
                            .padding(start = 12.dp, end = 6.dp, top = 10.dp, bottom = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .clip(RoundedCornerShape(6.dp))
                                .background(p4d.accentTint)
                                .padding(horizontal = 6.dp, vertical = 2.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = "#${idx + 1}",
                                fontSize = 11.5.sp,
                                fontWeight = FontWeight.SemiBold,
                                color = p4d.accent,
                                style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                            )
                        }
                        Column(
                            modifier = Modifier.weight(1f),
                            verticalArrangement = Arrangement.spacedBy(2.dp),
                        ) {
                            Text(
                                text = item.previewText.ifBlank { "置顶消息" },
                                fontSize = P4dTypeScale.secondary,
                                fontWeight = FontWeight.Medium,
                                color = p4d.t1,
                                maxLines = 2,
                                overflow = TextOverflow.Ellipsis,
                            )
                            Text(
                                text = "点击跳转定位",
                                fontSize = 11.5.sp,
                                color = p4d.t3,
                            )
                        }
                        if (canMutatePins) {
                            Box(
                                modifier = Modifier
                                    .size(36.dp)
                                    .clip(RoundedCornerShape(10.dp))
                                    .clickable(enabled = !isUpdating, role = Role.Button) {
                                        onUnpin(item.itemId)
                                    },
                                contentAlignment = Alignment.Center,
                            ) {
                                Icon(
                                    imageVector = P4dIcons.Unpin,
                                    contentDescription = "取消置顶",
                                    modifier = Modifier.size(18.dp),
                                    tint = if (isUpdating) p4d.t3 else p4d.t2,
                                )
                            }
                        } else {
                            Icon(
                                imageVector = P4dIcons.ChevronRight,
                                contentDescription = "跳转",
                                modifier = Modifier.size(16.dp),
                                tint = p4d.t3,
                            )
                        }
                    }
                }
            }
        }
    }
}
