package com.pocket4d.mobile.ui

import com.pocket4d.mobile.applyReasoningDelta
import com.pocket4d.mobile.applyStreamTextDelta
import com.pocket4d.mobile.applyToolOutputDelta
import com.pocket4d.mobile.data.SequencedTranscriptItem
import com.pocket4d.mobile.data.ToolCallRecord
import com.pocket4d.mobile.data.ToolPayload
import com.pocket4d.mobile.data.TranscriptItem
import com.pocket4d.mobile.firstRealSeqOrNull
import com.pocket4d.mobile.lastRealSeqOrNull
import com.pocket4d.mobile.putRealTranscriptItem
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.TreeMap

class Wo202RemoteStreamingTest {

    private fun sampleThought(status: String, detail: String = "分析中"): ToolCallRecord =
        ToolCallRecord(
            id = "thought-1",
            category = "Agent",
            toolName = "reasoning",
            summary = "agy 思考过程",
            status = status,
            lineCount = 1,
            durationMs = null,
            payload = ToolPayload.Text(detail),
            expanded = false,
        )

    @Test
    fun `wo202 completed thinking tool while thread is running does not label 正在思考`() {
        val completedThought = sampleThought(status = "Succeeded")
        val title = formatProcessGroupHeaderTitle(
            records = listOf(completedThought),
            threadIsRunning = true,
        )
        assertNotEquals("正在思考", title)
        assertEquals("思考完成 · 生成中", title)

        val completedVariant = sampleThought(status = "Completed")
        assertEquals(
            "思考完成 · 生成中",
            formatProcessGroupHeaderTitle(listOf(completedVariant), threadIsRunning = true),
        )

        val runningThought = sampleThought(status = "Running")
        assertEquals(
            "正在思考",
            formatProcessGroupHeaderTitle(listOf(runningThought), threadIsRunning = true),
        )

        val finishedThreadTitle = formatProcessGroupHeaderTitle(
            records = listOf(completedThought),
            threadIsRunning = false,
        )
        assertEquals("已完成 1 个步骤", finishedThreadTitle)
    }

    @Test
    fun `wo202 completed non-thinking tool while thread is running does not label 正在运行命令`() {
        val doneCmd = ToolCallRecord(
            id = "cmd-1",
            category = "Exec",
            toolName = "bash",
            summary = "cargo test",
            status = "Succeeded",
            lineCount = 1,
            durationMs = 120L,
            payload = ToolPayload.Command("cargo test", "ok", 0, "."),
            expanded = false,
        )
        val title = formatProcessGroupHeaderTitle(listOf(doneCmd), threadIsRunning = true)
        assertNotEquals("正在运行命令", title)
        assertEquals("已完成 1 个步骤 · 生成中", title)

        val runningCmd = doneCmd.copy(status = "Running")
        assertEquals(
            "正在运行命令",
            formatProcessGroupHeaderTitle(listOf(runningCmd), threadIsRunning = true),
        )
    }

    @Test
    fun `wo202 live tool detail lookup tracks streaming delta and completion updates`() {
        val initialItems = listOf(
            SequencedTranscriptItem(
                itemSeq = 2L,
                item = TranscriptItem.ToolCall(sampleThought(status = "Running", detail = "阶段一")),
            ),
        )
        val initialRecord = resolveLiveToolCallRecord(initialItems, "thought-1")
        assertEquals("阶段一", (initialRecord?.payload as? ToolPayload.Text)?.detail)
        assertEquals("Running", initialRecord?.status)

        val updatedItems = listOf(
            SequencedTranscriptItem(
                itemSeq = 2L,
                item = TranscriptItem.ToolCall(sampleThought(status = "Succeeded", detail = "阶段一\n阶段二")),
            ),
        )
        val liveRecord = resolveLiveToolCallRecord(updatedItems, "thought-1")
        assertEquals("阶段一\n阶段二", (liveRecord?.payload as? ToolPayload.Text)?.detail)
        assertEquals("Succeeded", liveRecord?.status)
    }

    @Test
    fun `wo202 android transcript auto-creates orphan deltas and replaces them cleanly on final upsert`() {
        val map = TreeMap<Long, SequencedTranscriptItem>()
        map.putRealTranscriptItem(
            SequencedTranscriptItem(
                itemSeq = 1L,
                item = TranscriptItem.UserMessage("u-1", "hi", "刚刚"),
            ),
        )

        assertTrue(map.applyReasoningDelta("agy-thought-1", "思考A", isSummary = false))
        assertTrue(map.applyReasoningDelta("agy-thought-1", "思考B", isSummary = false))
        assertTrue(map.applyStreamTextDelta("agy-msg-1", "你好"))
        assertTrue(map.applyStreamTextDelta("agy-msg-1", "世界"))
        assertTrue(map.applyToolOutputDelta("tool-1", "stdout"))

        // Provisional keys never pollute real seq cursors used for after_seq / before_seq.
        assertEquals(1L, map.firstRealSeqOrNull())
        assertEquals(1L, map.lastRealSeqOrNull())
        assertEquals(4, map.size)

        val streamingThought = map.values.elementAt(1).item as TranscriptItem.ToolCall
        assertEquals("Running", streamingThought.record.status)
        assertEquals("思考A思考B", (streamingThought.record.payload as ToolPayload.Text).detail)

        val streamingMsg = map.values.elementAt(2).item as TranscriptItem.AssistantMessage
        assertTrue(streamingMsg.isStreaming)
        assertEquals("你好世界", streamingMsg.content)

        // Final upserts with real itemSeqs replace provisional entries without duplication.
        map.putRealTranscriptItem(
            SequencedTranscriptItem(
                itemSeq = 2L,
                item = TranscriptItem.ToolCall(sampleThought(status = "Succeeded", detail = "思考A思考B").copy(id = "agy-thought-1")),
            ),
        )
        map.putRealTranscriptItem(
            SequencedTranscriptItem(
                itemSeq = 3L,
                item = TranscriptItem.AssistantMessage("agy-msg-1", "你好世界", "刚刚", isStreaming = false),
            ),
        )
        map.putRealTranscriptItem(
            SequencedTranscriptItem(
                itemSeq = 4L,
                item = TranscriptItem.ToolCall(
                    ToolCallRecord(
                        id = "tool-1",
                        category = "Exec",
                        toolName = "shell",
                        summary = "命令",
                        status = "Succeeded",
                        lineCount = 1,
                        durationMs = 5L,
                        payload = ToolPayload.Text("stdout"),
                        expanded = false,
                    ),
                ),
            ),
        )

        assertEquals(listOf(1L, 2L, 3L, 4L), map.keys.toList())
        assertEquals(4L, map.lastRealSeqOrNull())
        assertEquals(4, map.size)
    }
}
