package com.pocket4d.mobile.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class WatchNoticeParserTest {

    @Test
    fun `parses single child thread watch wake notice with Chinese title and cursor seq`() {
        val raw = """
            [workbench thread watch] Watched child thread(s) reached terminal state. Read each thread's result via `thread_read` before continuing:
            - [修复登录鉴权与回退](thread://thr-child-001): succeeded (result_cursor_seq=42)
        """.trimIndent()

        val notice = parseWatchWakeNotice(raw)
        assertNotNull(notice)
        notice!!
        assertEquals(1, notice.entries.size)
        assertEquals("子会话已完成", notice.headline)
        assertNull(notice.attentionSuffix)
        assertEquals(0, notice.attentionCount)
        assertFalse(notice.hasError)
        assertFalse(notice.hasWarning)

        val entry = notice.entries[0]
        assertEquals("修复登录鉴权与回退", entry.title)
        assertEquals("修复登录鉴权与回退", entry.displayTitle)
        assertEquals("thread://thr-child-001", entry.uri)
        assertEquals("thr-child-001", entry.threadId)
        assertNull(entry.remoteHostId)
        assertEquals(WatchNoticeOutcome.SUCCEEDED, entry.outcome)
        assertEquals("已完成", entry.outcome.label)
        assertEquals(42L, entry.resultCursorSeq)
        assertNull(entry.reason)
    }

    @Test
    fun `parses multi-child watch wake notice across succeeded, failed, cancelled, timed_out, and disconnected`() {
        val raw = """
            [workbench thread watch] Watched child thread(s) reached terminal state:
            - [**后端接口联调**](thread://local/thr-api-1): succeeded (result_cursor_seq=108)
            - [[WO-198] 安卓端排队测试](thread://thr-android-2): failed (result_cursor_seq=19). 编译校验未通过
            - [清理过期缓存](p4d://host-mac/threads/thr-cache-3): cancelled
            - [长耗时基准回归](thread://host-linux/thr-bench-4): timed_out (result_cursor_seq=77)
            - [远端节点探测](sb://host-win/threads/thr-probe-5): disconnected. 节点连接中断
        """.trimIndent()

        val notice = parseWatchWakeNotice(raw)
        assertNotNull(notice)
        notice!!
        assertEquals(5, notice.entries.size)
        assertEquals("子会话回传 · 5 项", notice.headline)
        assertEquals(3, notice.attentionCount)
        assertEquals("3 项异常", notice.attentionSuffix)
        assertTrue(notice.hasError)
        assertTrue(notice.hasWarning)

        // Entry 0: bold markers cleaned for display, local prefix stripped
        assertEquals("后端接口联调", notice.entries[0].displayTitle)
        assertEquals("thr-api-1", notice.entries[0].threadId)
        assertNull(notice.entries[0].remoteHostId)
        assertEquals(WatchNoticeOutcome.SUCCEEDED, notice.entries[0].outcome)
        assertEquals(108L, notice.entries[0].resultCursorSeq)

        // Entry 1: nested brackets in title + failure reason
        assertEquals("[WO-198] 安卓端排队测试", notice.entries[1].title)
        assertEquals("thr-android-2", notice.entries[1].threadId)
        assertEquals(WatchNoticeOutcome.FAILED, notice.entries[1].outcome)
        assertEquals("失败", notice.entries[1].outcome.label)
        assertEquals(19L, notice.entries[1].resultCursorSeq)
        assertEquals("编译校验未通过", notice.entries[1].reason)

        // Entry 2: p4d:// cross-host URI, cancelled without cursor seq
        assertEquals("thr-cache-3", notice.entries[2].threadId)
        assertEquals("host-mac", notice.entries[2].remoteHostId)
        assertEquals(WatchNoticeOutcome.CANCELLED, notice.entries[2].outcome)
        assertEquals("已取消", notice.entries[2].outcome.label)
        assertNull(notice.entries[2].resultCursorSeq)

        // Entry 3: thread://<host>/<id> cross-host URI, timed_out
        assertEquals("thr-bench-4", notice.entries[3].threadId)
        assertEquals("host-linux", notice.entries[3].remoteHostId)
        assertEquals(WatchNoticeOutcome.TIMED_OUT, notice.entries[3].outcome)
        assertEquals("超时", notice.entries[3].outcome.label)

        // Entry 4: sb:// cross-host URI, disconnected + reason
        assertEquals("thr-probe-5", notice.entries[4].threadId)
        assertEquals("host-win", notice.entries[4].remoteHostId)
        assertEquals(WatchNoticeOutcome.DISCONNECTED, notice.entries[4].outcome)
        assertEquals("已断开", notice.entries[4].outcome.label)
        assertEquals("节点连接中断", notice.entries[4].reason)
    }

    @Test
    fun `parses child stall check single and batch messages`() {
        val single = "[workbench child stall check] 子会话 [构建 Android APK](thread://thr-build-9) 已超过 240s 无任何动作（非监听态），请通过 thread_read 检查其最新状态与进程。"
        val parsedSingle = parseWorkbenchSystemNotice(single)
        assertTrue(parsedSingle is ChildStallCheckNotice)
        val stallSingle = parsedSingle as ChildStallCheckNotice
        assertEquals("子会话巡检", stallSingle.headline)
        assertEquals(1, stallSingle.entries.size)
        assertEquals("构建 Android APK", stallSingle.entries[0].displayTitle)
        assertEquals("thr-build-9", stallSingle.entries[0].threadId)
        assertEquals(240L, stallSingle.entries[0].stalledSeconds)

        val batch = """
            [workbench child stall check] 以下子会话已长时间无任何动作（非监听态）：
            - [任务 A](thread://thr-a) 已超过 180s 无任何动作
            - [任务 B](thread://thr-b) 已超过 300s 无任何动作
        """.trimIndent()
        val parsedBatch = parseChildStallCheckNotice(batch)
        assertNotNull(parsedBatch)
        assertEquals("子会话巡检 · 2 项", parsedBatch!!.headline)
        assertEquals(listOf("thr-a", "thr-b"), parsedBatch.entries.map { it.threadId })
        assertEquals(listOf(180L, 300L), parsedBatch.entries.map { it.stalledSeconds })
    }

    @Test
    fun `parses timer wake messages cleanly`() {
        val raw = """
            [workbench timer wake] Scheduled wake timer(s) fired for this thread:
            - timer_id=tmr-01 | scheduled_for=2026-12-31 20:00:00 (epoch_ms=1798718400000)
              检查回归测试结果并整理摘要
        """.trimIndent()

        val parsed = parseWorkbenchSystemNotice(raw)
        assertTrue(parsed is TimerWakeNotice)
        val timerNotice = parsed as TimerWakeNotice
        assertEquals("定时唤醒", timerNotice.headline)
        assertEquals(1, timerNotice.entries.size)
        assertEquals("tmr-01", timerNotice.entries[0].timerId)
        assertEquals("2026-12-31 20:00:00", timerNotice.entries[0].scheduledFor)
        assertEquals(1798718400000L, timerNotice.entries[0].epochMs)
        assertEquals("检查回归测试结果并整理摘要", timerNotice.entries[0].message)
    }

    @Test
    fun `leaves ordinary user messages and malformed watch notices untouched as null`() {
        assertNull(parseWatchWakeNotice("请帮我把登录页面的排队逻辑也测一遍"))
        assertNull(parseWorkbenchSystemNotice("这里提到了 [workbench thread watch] 但不是开头前缀"))
        assertNull(parseWorkbenchSystemNotice(""))
        assertNull(
            parseWatchWakeNotice(
                "[workbench thread watch] malformed header with no valid bullet lines\njust plain text",
            ),
        )
    }

    @Test
    fun `extended watch card vector icons conform to 24dp viewport and distinct names`() {
        val icons = listOf(P4dIcons.XCircle, P4dIcons.SlashCircle, P4dIcons.Clock)
        assertEquals(3, icons.map { it.name }.toSet().size)
        assertTrue(icons.all { it.viewportWidth == 24f && it.viewportHeight == 24f })
    }
}
