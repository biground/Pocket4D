package com.pocket4d.mobile.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class MarkdownAndSearchTest {

    @Test
    fun `single tilde numeric ranges are NEVER parsed as strikethrough`() {
        val text = "像 每 2~3 天带 4~6 份 或 ~100ms 与 a ~ b 必须保持原样"
        val spans = parseInlineMarkdownSpans(text)
        assertFalse(
            "Single-tilde ranges must not emit Strike spans",
            spans.any { it is InlineMdSpan.Strike },
        )
        val joined = spans.joinToString("") {
            when (it) {
                is InlineMdSpan.Plain -> it.text
                else -> ""
            }
        }
        assertEquals(text, joined)
    }

    @Test
    fun `double tilde strikethrough parses accurately alongside single tilde ranges`() {
        val text = "移除了~~灰蒙蒙的旧卡片~~，保留 每 2~3 天带 4~6 份 与 ~~双波浪删除~~"
        val spans = parseInlineMarkdownSpans(text)
        val strikes = spans.filterIsInstance<InlineMdSpan.Strike>().map { it.text }
        assertEquals(listOf("灰蒙蒙的旧卡片", "双波浪删除"), strikes)
        assertTrue(spans.filterIsInstance<InlineMdSpan.Plain>().any { it.text.contains("每 2~3 天带 4~6 份") })
    }

    @Test
    fun `triple tilde and whitespace-bounded double tilde do not trigger strikethrough`() {
        val spans = parseInlineMarkdownSpans("~~~not-strike~~~ and ~~ spaced ~~")
        assertTrue(spans.none { it is InlineMdSpan.Strike })
    }

    @Test
    fun `inline parser extracts skill pills, code, bold, italic, links, and inline math`() {
        val text = "请用 /systematic-debugging 检查 `Markdown.kt` 的 **加粗**、*斜体*、[规范](https://example.com) 与 \$T_{首屏} \\le 120ms\$"
        val spans = parseInlineMarkdownSpans(text, highlightSkills = true)
        assertEquals(listOf("/systematic-debugging"), spans.filterIsInstance<InlineMdSpan.SkillChip>().map { it.name })
        assertEquals(listOf("Markdown.kt"), spans.filterIsInstance<InlineMdSpan.Code>().map { it.text })
        assertEquals(listOf("加粗"), spans.filterIsInstance<InlineMdSpan.Bold>().map { it.text })
        assertEquals(listOf("斜体"), spans.filterIsInstance<InlineMdSpan.Italic>().map { it.text })
        assertEquals(listOf("规范" to "https://example.com"), spans.filterIsInstance<InlineMdSpan.Link>().map { it.label to it.url })
        assertEquals(1, spans.filterIsInstance<InlineMdSpan.InlineMath>().size)
    }

    @Test
    fun `block parser handles headings, code, wide tables, quotes, tasks, lists, math, and figures`() {
        val doc = """
            # Mobile 2.0 报告

            > 手机不是缩小的桌面端。

            ```rust
            pub fn test() {}
            ```

            | 模块 | 旧版 | 新版 |
            | --- | --- | --- |
            | 列表 | 46ms | 14ms |

            - [x] 修复单波浪号
            - [ ] 真机验收

            1. 第一项
              - 嵌套子项

            $$
            \sum_{i=1}^{n} w_i
            $$

            ![渲染管线](docs/pipeline.png)
        """.trimIndent()

        val blocks = parseMarkdownBlocks(doc)
        assertEquals(
            listOf("1", "quote", "code", "table", "tasks", "list", "math", "figure"),
            blocks.map { it.kind },
        )
        assertEquals("rust", blocks[2].language)
        assertEquals("渲染管线", blocks[7].text)
        assertEquals("docs/pipeline.png", blocks[7].language)
    }

    @Test
    fun `in-thread search supports userOnly toggle, case-insensitive matching, wrap-around stepping, and clear`() {
        val messages = listOf(
            SearchableMessage("u-1", 0, isUser = true, text = "请排查 Markdown 宽表格与单波浪号"),
            SearchableMessage("a-2", 1, isUser = false, text = "Markdown 表格已修复，支持 markdown 横滑与全屏查看"),
            SearchableMessage("u-3", 2, isUser = true, text = "再验证一下 markdown 删除线"),
        )

        val allHits = ThreadSearchEngine.search(messages, "markdown", userOnly = false)
        assertEquals(4, allHits.totalCount)
        assertEquals("1 / 4", allHits.countLabel)
        assertEquals("u-1", allHits.activeHit?.entryKey)

        val next1 = allHits.step(1)
        assertEquals("2 / 4", next1.countLabel)
        assertEquals("a-2", next1.activeHit?.entryKey)
        assertEquals(0, next1.activeHit?.occurrenceInEntry)

        val next2 = next1.step(1)
        assertEquals("3 / 4", next2.countLabel)
        assertEquals("a-2", next2.activeHit?.entryKey)
        assertEquals(1, next2.activeHit?.occurrenceInEntry)

        // Wrap backward from index 0 -> last hit
        val wrappedPrev = allHits.step(-1)
        assertEquals("4 / 4", wrappedPrev.countLabel)
        assertEquals("u-3", wrappedPrev.activeHit?.entryKey)

        // User-only mode excludes assistant hits
        val userOnlyHits = ThreadSearchEngine.search(messages, "markdown", userOnly = true)
        assertEquals(2, userOnlyHits.totalCount)
        assertTrue(userOnlyHits.hits.all { it.entryKey.startsWith("u-") })

        // No match
        val none = ThreadSearchEngine.search(messages, "不存在的关键词", userOnly = false)
        assertEquals(0, none.totalCount)
        assertEquals("无结果", none.countLabel)
        assertNull(none.activeHit)

        // Cleared state
        val cleared = userOnlyHits.cleared()
        assertEquals("", cleared.query)
        assertFalse(cleared.userOnly)
        assertEquals(0, cleared.totalCount)
        assertEquals("", cleared.countLabel)
    }

    @Test
    fun `cross-block markdown search localizes active occurrence to the exact block`() {
        val blocks = parseMarkdownBlocks("第一段包含 Markdown\n\n第二段有 Markdown 和 markdown")
        assertEquals(2, blocks.size)

        val localized = localizeBlockSearchHighlights(
            blocks = blocks,
            entryHighlight = EntrySearchHighlight(query = "markdown", activeOccurrenceInEntry = 2),
        )
        assertNull(localized[0]?.activeOccurrenceInEntry)
        assertEquals(1, localized[1]?.activeOccurrenceInEntry)
    }
}
