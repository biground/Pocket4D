package com.pocket4d.mobile.ui

import java.util.Locale

/**
 * Pure Kotlin Telegram-style in-thread search engine (`WO-188`).
 * Matches across user & assistant transcript entries, supports `仅我的提问` (`userOnly`) scope,
 * exact per-item occurrence indexing for active-hit highlighting, and wrap-around `↑/↓` stepping.
 */
data class SearchableMessage(
    val entryKey: String,
    val itemIndex: Int,
    val isUser: Boolean,
    val text: String,
)

data class ThreadSearchHit(
    val entryKey: String,
    val itemIndex: Int,
    val occurrenceInEntry: Int,
    val start: Int,
    val endExclusive: Int,
)

data class ThreadSearchResult(
    val query: String,
    val userOnly: Boolean,
    val hits: List<ThreadSearchHit>,
    val activeIndex: Int,
) {
    val totalCount: Int get() = hits.size
    val activeHit: ThreadSearchHit? get() = hits.getOrNull(activeIndex)

    val countLabel: String
        get() = when {
            query.trim().isEmpty() -> ""
            hits.isEmpty() -> "无结果"
            else -> "${activeIndex + 1} / ${hits.size}"
        }

    fun step(delta: Int): ThreadSearchResult {
        if (hits.isEmpty()) return this
        val next = ((activeIndex + delta) % hits.size + hits.size) % hits.size
        return copy(activeIndex = next)
    }

    fun cleared(): ThreadSearchResult = ThreadSearchResult(
        query = "",
        userOnly = false,
        hits = emptyList(),
        activeIndex = -1,
    )
}

internal object ThreadSearchEngine {

    fun findMatchRanges(text: String, query: String): List<IntRange> {
        val needle = query.trim()
        if (needle.isEmpty() || text.isEmpty()) return emptyList()
        val lowerText = text.lowercase(Locale.ROOT)
        val lowerNeedle = needle.lowercase(Locale.ROOT)
        val ranges = mutableListOf<IntRange>()
        var from = 0
        while (true) {
            val idx = lowerText.indexOf(lowerNeedle, from)
            if (idx < 0) break
            ranges.add(idx until (idx + lowerNeedle.length))
            from = idx + lowerNeedle.length
        }
        return ranges
    }

    fun search(
        messages: List<SearchableMessage>,
        query: String,
        userOnly: Boolean,
    ): ThreadSearchResult {
        val trimmed = query.trim()
        if (trimmed.isEmpty()) {
            return ThreadSearchResult(query = query, userOnly = userOnly, hits = emptyList(), activeIndex = -1)
        }
        val hits = mutableListOf<ThreadSearchHit>()
        for (msg in messages) {
            if (userOnly && !msg.isUser) continue
            val ranges = findMatchRanges(msg.text, trimmed)
            ranges.forEachIndexed { occIdx, r ->
                hits.add(
                    ThreadSearchHit(
                        entryKey = msg.entryKey,
                        itemIndex = msg.itemIndex,
                        occurrenceInEntry = occIdx,
                        start = r.first,
                        endExclusive = r.last + 1,
                    )
                )
            }
        }
        return ThreadSearchResult(
            query = query,
            userOnly = userOnly,
            hits = hits,
            activeIndex = if (hits.isNotEmpty()) 0 else -1,
        )
    }
}

/** Passed into message renderers so every hit is tinted (`p4d.hit`) and the active hit stands out (`p4d.accent`). */
data class EntrySearchHighlight(
    val query: String,
    val activeOccurrenceInEntry: Int? = null,
)
