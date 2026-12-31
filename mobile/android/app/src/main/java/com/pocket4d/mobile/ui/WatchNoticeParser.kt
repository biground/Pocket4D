package com.pocket4d.mobile.ui

const val WORKBENCH_WATCH_WAKE_PREFIX = "[workbench thread watch]"
const val WORKBENCH_CHILD_STALL_CHECK_PREFIX = "[workbench child stall check]"
const val WORKBENCH_TIMER_WAKE_PREFIX = "[workbench timer wake]"

/**
 * Terminal / notification outcome parsed from one `[workbench thread watch]` bullet line,
 * mirroring Desktop `crates/app/src/thread/watch_notice.rs` (`WO-198`).
 */
enum class WatchNoticeOutcome(
    val label: String,
    val isAttention: Boolean,
) {
    SUCCEEDED("已完成", false),
    COMPLETED("已完成", false),
    FAILED("失败", true),
    CANCELLED("已取消", false),
    TIMED_OUT("超时", true),
    NEEDS_INPUT("等待输入", true),
    DISCONNECTED("已断开", true);

    companion object {
        fun fromCode(raw: String): WatchNoticeOutcome? = when (raw.trim().lowercase()) {
            "succeeded" -> SUCCEEDED
            "completed" -> COMPLETED
            "failed" -> FAILED
            "cancelled", "canceled", "interrupted" -> CANCELLED
            "timed_out", "timeout" -> TIMED_OUT
            "needs_input" -> NEEDS_INPUT
            "disconnected" -> DISCONNECTED
            else -> null
        }
    }
}

/** One settled child-thread entry parsed from `[workbench thread watch]`. */
data class WatchNoticeEntry(
    val title: String,
    val uri: String,
    val threadId: String?,
    val remoteHostId: String?,
    val outcome: WatchNoticeOutcome,
    val resultCursorSeq: Long?,
    val reason: String? = null,
) {
    /** Strips lightweight Markdown bold markers (`**`) matching Desktop `clean_watch_display_title`. */
    val displayTitle: String
        get() = title.replace("**", "").trim().ifEmpty { threadId ?: uri }
}

/** One stalled child-thread entry parsed from `[workbench child stall check]`. */
data class StallCheckEntry(
    val title: String,
    val uri: String,
    val threadId: String?,
    val remoteHostId: String?,
    val stalledSeconds: Long?,
) {
    val displayTitle: String
        get() = title.replace("**", "").trim().ifEmpty { threadId ?: uri }
}

/** One due timer entry parsed from `[workbench timer wake]`. */
data class TimerWakeEntry(
    val timerId: String?,
    val scheduledFor: String?,
    val epochMs: Long?,
    val message: String,
)

/** Structured system-generated workbench notice embedded as a user transcript message (`WO-198`). */
sealed interface WorkbenchSystemNotice {
    val searchableText: String
}

/** Parsed `[workbench thread watch]` child-completion notice. */
data class WatchWakeNotice(
    val entries: List<WatchNoticeEntry>,
) : WorkbenchSystemNotice {
    val attentionCount: Int
        get() = entries.count { it.outcome.isAttention }

    val hasError: Boolean
        get() = entries.any {
            it.outcome == WatchNoticeOutcome.FAILED || it.outcome == WatchNoticeOutcome.DISCONNECTED
        }

    val hasWarning: Boolean
        get() = entries.any {
            it.outcome == WatchNoticeOutcome.TIMED_OUT || it.outcome == WatchNoticeOutcome.NEEDS_INPUT
        }

    val headline: String
        get() = if (entries.size == 1) {
            when (entries[0].outcome) {
                WatchNoticeOutcome.SUCCEEDED, WatchNoticeOutcome.COMPLETED -> "子会话已完成"
                WatchNoticeOutcome.FAILED -> "子会话执行失败"
                WatchNoticeOutcome.TIMED_OUT -> "子会话监听超时"
                WatchNoticeOutcome.NEEDS_INPUT -> "子会话等待输入"
                WatchNoticeOutcome.CANCELLED -> "子会话已取消"
                WatchNoticeOutcome.DISCONNECTED -> "子会话已断开"
            }
        } else {
            "子会话回传 · ${entries.size} 项"
        }

    val attentionSuffix: String?
        get() = if (entries.size > 1 && attentionCount > 0) "${attentionCount} 项异常" else null

    override val searchableText: String
        get() = buildString {
            append(headline)
            entries.forEach { entry ->
                append(' ').append(entry.displayTitle).append(' ').append(entry.outcome.label)
                if (!entry.reason.isNullOrBlank()) append(' ').append(entry.reason)
            }
        }
}

/** Parsed `[workbench child stall check]` notice. */
data class ChildStallCheckNotice(
    val entries: List<StallCheckEntry>,
) : WorkbenchSystemNotice {
    val headline: String
        get() = if (entries.size <= 1) "子会话巡检" else "子会话巡检 · ${entries.size} 项"

    override val searchableText: String
        get() = buildString {
            append(headline)
            entries.forEach { entry ->
                append(' ').append(entry.displayTitle)
                entry.stalledSeconds?.let { append(" 已静默 ").append(it).append('s') }
            }
        }
}

/** Parsed `[workbench timer wake]` notice. */
data class TimerWakeNotice(
    val entries: List<TimerWakeEntry>,
) : WorkbenchSystemNotice {
    val headline: String
        get() = if (entries.size <= 1) "定时唤醒" else "定时唤醒 · ${entries.size} 项"

    override val searchableText: String
        get() = buildString {
            append(headline)
            entries.forEach { entry ->
                if (!entry.scheduledFor.isNullOrBlank()) append(' ').append(entry.scheduledFor)
                if (entry.message.isNotBlank()) append(' ').append(entry.message)
            }
        }
}

object WatchNoticeParser {

    fun parseWatchWakeNotice(raw: String): WatchWakeNotice? {
        val trimmedStart = raw.trimStart()
        if (!trimmedStart.startsWith(WORKBENCH_WATCH_WAKE_PREFIX, ignoreCase = true)) {
            return null
        }
        val lines = trimmedStart.lineSequence().iterator()
        if (!lines.hasNext()) return null
        // Consume the `[workbench thread watch]` intro header line.
        lines.next()

        val entries = mutableListOf<WatchNoticeEntry>()
        while (lines.hasNext()) {
            val line = lines.next().trim()
            if (line.isEmpty()) continue
            parseWatchNoticeBullet(line)?.let { entries.add(it) }
        }
        if (entries.isEmpty()) return null
        return WatchWakeNotice(entries)
    }

    fun parseChildStallCheckNotice(raw: String): ChildStallCheckNotice? {
        val trimmedStart = raw.trimStart()
        if (!trimmedStart.startsWith(WORKBENCH_CHILD_STALL_CHECK_PREFIX, ignoreCase = true)) {
            return null
        }
        val remainder = trimmedStart.substring(WORKBENCH_CHILD_STALL_CHECK_PREFIX.length)
        val entries = mutableListOf<StallCheckEntry>()
        for (line in remainder.lineSequence()) {
            parseStallCheckLine(line)?.let { entries.add(it) }
        }
        if (entries.isEmpty()) return null
        return ChildStallCheckNotice(entries)
    }

    fun parseTimerWakeNotice(raw: String): TimerWakeNotice? {
        val trimmedStart = raw.trimStart()
        if (!trimmedStart.startsWith(WORKBENCH_TIMER_WAKE_PREFIX, ignoreCase = true)) {
            return null
        }
        val lines = trimmedStart.lines()
        val entries = mutableListOf<TimerWakeEntry>()
        var currentTimerId: String? = null
        var currentScheduledFor: String? = null
        var currentEpochMs: Long? = null
        val currentMessageLines = mutableListOf<String>()

        fun flushCurrent() {
            if (currentTimerId != null || currentScheduledFor != null || currentMessageLines.isNotEmpty()) {
                entries.add(
                    TimerWakeEntry(
                        timerId = currentTimerId,
                        scheduledFor = currentScheduledFor,
                        epochMs = currentEpochMs,
                        message = currentMessageLines.joinToString("\n").trim(),
                    ),
                )
                currentTimerId = null
                currentScheduledFor = null
                currentEpochMs = null
                currentMessageLines.clear()
            }
        }

        for (i in 1 until lines.size) {
            val rawLine = lines[i]
            val trimmed = rawLine.trim()
            if (trimmed.isEmpty()) continue
            val bulletMeta = parseTimerWakeBulletHeader(trimmed)
            if (bulletMeta != null) {
                flushCurrent()
                currentTimerId = bulletMeta.timerId
                currentScheduledFor = bulletMeta.scheduledFor
                currentEpochMs = bulletMeta.epochMs
                if (bulletMeta.inlineMessage.isNotBlank()) {
                    currentMessageLines.add(bulletMeta.inlineMessage)
                }
            } else if (currentTimerId != null || currentScheduledFor != null) {
                currentMessageLines.add(trimmed)
            } else {
                currentMessageLines.add(trimmed)
            }
        }
        flushCurrent()

        if (entries.isEmpty()) {
            val headerTail = lines.firstOrNull()
                ?.trimStart()
                ?.removePrefix(WORKBENCH_TIMER_WAKE_PREFIX)
                ?.trim()
                .orEmpty()
            val fallbackMsg = headerTail.ifEmpty { "定时唤醒已触发" }
            entries.add(
                TimerWakeEntry(
                    timerId = null,
                    scheduledFor = null,
                    epochMs = null,
                    message = fallbackMsg,
                ),
            )
        }
        return TimerWakeNotice(entries)
    }

    fun parseSystemNotice(raw: String): WorkbenchSystemNotice? {
        return parseWatchWakeNotice(raw)
            ?: parseChildStallCheckNotice(raw)
            ?: parseTimerWakeNotice(raw)
    }

    private fun parseWatchNoticeBullet(line: String): WatchNoticeEntry? {
        if (!line.startsWith("-")) return null
        val afterDash = line.substring(1).trimStart()
        if (!afterDash.startsWith("[")) return null
        val afterOpen = afterDash.substring(1)

        var searchOffset = 0
        while (searchOffset < afterOpen.length) {
            val mid = afterOpen.indexOf("](", searchOffset)
            if (mid < 0) break
            val label = afterOpen.substring(0, mid).trim()
            val afterMid = afterOpen.substring(mid + 2)
            val closePos = afterMid.indexOf("):")
            if (closePos >= 0) {
                val uri = afterMid.substring(0, closePos).trim()
                val tail = afterMid.substring(closePos + 2).trim()
                if (label.isNotEmpty() && uri.isNotEmpty() && uri.none { it.isWhitespace() }) {
                    val parsedTail = parseOutcomeTail(tail)
                    if (parsedTail != null) {
                        val target = parseNoticeUriTarget(uri)
                        return WatchNoticeEntry(
                            title = label,
                            uri = uri,
                            threadId = target.threadId,
                            remoteHostId = target.remoteHostId,
                            outcome = parsedTail.outcome,
                            resultCursorSeq = parsedTail.resultCursorSeq,
                            reason = parsedTail.reason,
                        )
                    }
                }
            }
            searchOffset = mid + 2
        }
        return null
    }

    private data class ParsedOutcomeTail(
        val outcome: WatchNoticeOutcome,
        val resultCursorSeq: Long?,
        val reason: String?,
    )

    private fun parseOutcomeTail(tail: String): ParsedOutcomeTail? {
        var tokenLen = 0
        while (tokenLen < tail.length) {
            val ch = tail[tokenLen]
            if (ch.isLetterOrDigit() || ch == '_' || ch == '-') {
                tokenLen++
            } else {
                break
            }
        }
        if (tokenLen == 0) return null
        val outcome = WatchNoticeOutcome.fromCode(tail.substring(0, tokenLen)) ?: return null
        var rest = tail.substring(tokenLen).trimStart()

        var resultCursorSeq: Long? = null
        val seqPrefix = "(result_cursor_seq="
        if (rest.startsWith(seqPrefix)) {
            val afterPrefix = rest.substring(seqPrefix.length)
            val closeParen = afterPrefix.indexOf(')')
            if (closeParen < 0) return null
            val seqRaw = afterPrefix.substring(0, closeParen).trim()
            resultCursorSeq = seqRaw.toLongOrNull() ?: return null
            rest = afterPrefix.substring(closeParen + 1).trimStart()
        }

        val reason: String? = when {
            rest.isEmpty() -> null
            rest.startsWith(".") -> rest.substring(1).trim().takeIf { it.isNotEmpty() }
            else -> return null
        }

        return ParsedOutcomeTail(
            outcome = outcome,
            resultCursorSeq = resultCursorSeq,
            reason = reason,
        )
    }

    private fun parseStallCheckLine(line: String): StallCheckEntry? {
        val openBracket = line.indexOf('[')
        if (openBracket < 0) return null
        val link = line.substring(openBracket + 1)
        val mid = link.lastIndexOf("](")
        if (mid < 0) return null
        val title = link.substring(0, mid).trim()
        val targetAndTail = link.substring(mid + 2)
        val closeParen = targetAndTail.indexOf(')')
        if (closeParen < 0) return null
        val uri = targetAndTail.substring(0, closeParen).trim()
        val tail = targetAndTail.substring(closeParen + 1)
        if (uri.isEmpty() || uri.any { it.isWhitespace() }) return null
        val parsedUri = parseNoticeUriTarget(uri)
        if (parsedUri.threadId == null) return null

        val seconds = tail.trimStart()
            .takeIf { it.startsWith("已超过") }
            ?.removePrefix("已超过")
            ?.trimStart()
            ?.let { after ->
                val sIdx = after.indexOf('s', ignoreCase = true)
                if (sIdx > 0) after.substring(0, sIdx).trim().toLongOrNull() else null
            }

        return StallCheckEntry(
            title = title,
            uri = uri,
            threadId = parsedUri.threadId,
            remoteHostId = parsedUri.remoteHostId,
            stalledSeconds = seconds,
        )
    }

    private data class ParsedTimerBulletHeader(
        val timerId: String?,
        val scheduledFor: String?,
        val epochMs: Long?,
        val inlineMessage: String,
    )

    private fun parseTimerWakeBulletHeader(line: String): ParsedTimerBulletHeader? {
        if (!line.startsWith("-")) return null
        val rest = line.substring(1).trimStart()
        if (!rest.startsWith("timer_id=")) return null

        val afterTimerId = rest.removePrefix("timer_id=")
        val pipeIdx = afterTimerId.indexOf('|')
        val timerId = (if (pipeIdx >= 0) afterTimerId.substring(0, pipeIdx) else afterTimerId)
            .trim()
            .takeIf { it.isNotEmpty() }

        var scheduledFor: String? = null
        var epochMs: Long? = null
        var inlineMessage = ""
        if (pipeIdx >= 0) {
            val right = afterTimerId.substring(pipeIdx + 1).trim()
            if (right.startsWith("scheduled_for=")) {
                val afterSched = right.removePrefix("scheduled_for=")
                val epochMarker = "(epoch_ms="
                val epochIdx = afterSched.indexOf(epochMarker)
                if (epochIdx >= 0) {
                    scheduledFor = afterSched.substring(0, epochIdx).trim().takeIf { it.isNotEmpty() }
                    val afterEpoch = afterSched.substring(epochIdx + epochMarker.length)
                    val closeParen = afterEpoch.indexOf(')')
                    if (closeParen >= 0) {
                        epochMs = afterEpoch.substring(0, closeParen).trim().toLongOrNull()
                        inlineMessage = afterEpoch.substring(closeParen + 1).trim()
                    }
                } else {
                    scheduledFor = afterSched.trim().takeIf { it.isNotEmpty() }
                }
            } else {
                inlineMessage = right
            }
        }
        return ParsedTimerBulletHeader(
            timerId = timerId,
            scheduledFor = scheduledFor,
            epochMs = epochMs,
            inlineMessage = inlineMessage,
        )
    }

    internal data class ParsedNoticeUriTarget(
        val threadId: String?,
        val remoteHostId: String?,
    )

    internal fun parseNoticeUriTarget(uri: String): ParsedNoticeUriTarget {
        val trimmed = uri.trim()
        if (trimmed.startsWith("thread://")) {
            val rest = trimmed.removePrefix("thread://").trim().trim('/')
            if (rest.isEmpty()) return ParsedNoticeUriTarget(null, null)
            val slash = rest.indexOf('/')
            if (slash >= 0) {
                val host = rest.substring(0, slash).trim()
                val tid = rest.substring(slash + 1).trim()
                if (host.isEmpty() || tid.isEmpty() || '/' in tid) {
                    return ParsedNoticeUriTarget(null, null)
                }
                return if (host.equals("local", ignoreCase = true)) {
                    ParsedNoticeUriTarget(threadId = tid, remoteHostId = null)
                } else {
                    ParsedNoticeUriTarget(threadId = tid, remoteHostId = host)
                }
            }
            return ParsedNoticeUriTarget(threadId = rest, remoteHostId = null)
        }

        val schemeRest = when {
            trimmed.startsWith("p4d://") -> trimmed.removePrefix("p4d://")
            trimmed.startsWith("sb://") -> trimmed.removePrefix("sb://")
            trimmed.startsWith("workbench://") -> trimmed.removePrefix("workbench://")
            else -> null
        }
        if (schemeRest != null) {
            val clean = schemeRest.trim().trim('/')
            val marker = "/threads/"
            val idx = clean.indexOf(marker)
            if (idx > 0) {
                val host = clean.substring(0, idx).trim()
                val tid = clean.substring(idx + marker.length).trim().trim('/')
                if (host.isEmpty() || tid.isEmpty() || '/' in tid) {
                    return ParsedNoticeUriTarget(null, null)
                }
                return if (host.equals("local", ignoreCase = true)) {
                    ParsedNoticeUriTarget(threadId = tid, remoteHostId = null)
                } else {
                    ParsedNoticeUriTarget(threadId = tid, remoteHostId = host)
                }
            }
        }
        return ParsedNoticeUriTarget(null, null)
    }
}

fun parseWatchWakeNotice(raw: String): WatchWakeNotice? = WatchNoticeParser.parseWatchWakeNotice(raw)

fun parseChildStallCheckNotice(raw: String): ChildStallCheckNotice? =
    WatchNoticeParser.parseChildStallCheckNotice(raw)

fun parseTimerWakeNotice(raw: String): TimerWakeNotice? = WatchNoticeParser.parseTimerWakeNotice(raw)

fun parseWorkbenchSystemNotice(raw: String): WorkbenchSystemNotice? =
    WatchNoticeParser.parseSystemNotice(raw)
