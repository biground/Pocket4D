package com.pocket4d.mobile.ui

import com.pocket4d.mobile.data.ModelParsers
import com.pocket4d.mobile.data.RemoteCapabilities
import com.pocket4d.mobile.data.RemotePinnedOutput
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class Wo209PinnedOutputsTest {

    @Test
    fun `RemotePinnedOutput and response envelope parse cleanly from JSON`() {
        val singleJson = """
            {
              "thread_id": "thr-209",
              "item_id": "asst-msg-12",
              "item_seq": 42,
              "preview_text": "架构设计总结",
              "pinned_at_ms": 1750000001234
            }
        """.trimIndent()

        val parsedSingle = ModelParsers.parsePinnedOutputJson(singleJson)
        assertEquals("asst-msg-12", parsedSingle.itemId)
        assertEquals(42L, parsedSingle.itemSeq)
        assertEquals("架构设计总结", parsedSingle.previewText)
        assertEquals(1750000001234L, parsedSingle.pinnedAtMs)

        val listJson = """
            {
              "host_id": "wb-desktop-1",
              "thread_id": "thr-209",
              "pinned_outputs": [
                $singleJson,
                {
                  "thread_id": "thr-209",
                  "item_id": "user-msg-15",
                  "item_seq": 55,
                  "preview_text": "补充移动端胶囊需求",
                  "pinned_at_ms": 1750000005678
                }
              ]
            }
        """.trimIndent()

        val parsedResp = ModelParsers.parsePinnedOutputsResultJson(listJson)
        assertEquals("wb-desktop-1", parsedResp.hostId)
        assertEquals("thr-209", parsedResp.threadId)
        assertEquals(2, parsedResp.pinnedOutputs.size)
        assertEquals("asst-msg-12", parsedResp.pinnedOutputs[0].itemId)
        assertEquals(42L, parsedResp.pinnedOutputs[0].itemSeq)
        assertEquals("user-msg-15", parsedResp.pinnedOutputs[1].itemId)
        assertEquals(55L, parsedResp.pinnedOutputs[1].itemSeq)

        val emptyResp = ModelParsers.parsePinnedOutputsResultJson(
            """{"host_id":"wb-desktop-1","thread_id":"thr-209","pinned_outputs":[]}"""
        )
        assertTrue(emptyResp.pinnedOutputs.isEmpty())
    }

    @Test
    fun `RemoteCapabilities parses supportsPinnedOutputs feature flag cleanly`() {
        assertEquals("pinned_outputs_v1", RemoteCapabilities.FEATURE_PINNED_OUTPUTS_V1)

        val newHostJson = """
            {
              "host_id": "wb-new",
              "shared_workspace_id": "sws-1",
              "harnesses": ["Codex"],
              "models_by_harness": { "Codex": ["gpt-5.4"] },
              "capabilities": {
                "allow_read_thread": true,
                "allow_send": true
              },
              "features": ["thread_index_v1", "context_proposals_v1", "pinned_outputs_v1"]
            }
        """.trimIndent()
        val newCaps = ModelParsers.parseCapabilitiesJson(newHostJson)
        assertTrue(newCaps.supportsPinnedOutputs)
        assertTrue(newCaps.supportsContextProposals)
        assertTrue(newCaps.canSendMessage)

        val legacyHostJson = """
            {
              "host_id": "wb-old",
              "harnesses": ["Codex"],
              "models_by_harness": { "Codex": ["gpt-5.3"] },
              "capabilities": {
                "allow_read_thread": true,
                "allow_send": true
              },
              "features": ["thread_index_v1", "context_proposals_v1"]
            }
        """.trimIndent()
        val legacyCaps = ModelParsers.parseCapabilitiesJson(legacyHostJson)
        assertFalse(legacyCaps.supportsPinnedOutputs)
        assertTrue(legacyCaps.supportsContextProposals)
    }

    @Test
    fun `extractPinnedMessagePreview strips markdown formatting and clamps length`() {
        val headingMd = """
            ```rust
            fn ignored() {}
            ```
            ---
            ## **WO-209** `pinned_outputs_v1` 方案
            详细正文不应该覆盖标题。
        """.trimIndent()
        assertEquals("WO-209 pinned_outputs_v1 方案", extractPinnedMessagePreview(headingMd))

        val sentenceMd = "第一步已完成验证。第二步将在后续合并。"
        assertEquals("第一步已完成验证。", extractPinnedMessagePreview(sentenceMd))

        val decimalSentence = "版本号从 0.1.9 升级到 0.2.0 没问题。下一句忽略。"
        assertEquals("版本号从 0.1.9 升级到 0.2.0 没问题。", extractPinnedMessagePreview(decimalSentence))

        val longText = "甲".repeat(200)
        val clamped = extractPinnedMessagePreview(longText)
        assertTrue(clamped.length <= MAX_PINNED_PREVIEW_CHARS)
        assertTrue(clamped.endsWith("…"))

        val emptyDecor = "   \n```\n```\n---\n  "
        assertEquals("AI 回复", extractPinnedMessagePreview(emptyDecor))
        assertEquals("我的提问", extractPinnedMessagePreview(emptyDecor, fallback = "我的提问"))
    }

    @Test
    fun `pin toggle helper and capsule display state behave consistently`() {
        val pin1 = RemotePinnedOutput(
            itemId = "msg-10",
            itemSeq = 10L,
            previewText = "核心结论一",
            pinnedAtMs = 1000L,
        )
        val pin2 = RemotePinnedOutput(
            itemId = "msg-20",
            itemSeq = 20L,
            previewText = "核心结论二",
            pinnedAtMs = 2000L,
        )

        // Empty capsule is hidden (0dp footprint)
        val emptyCap = resolvePinnedCapsuleDisplay(emptyList())
        assertFalse(emptyCap.visible)
        assertEquals(0, emptyCap.count)
        assertNull(emptyCap.latest)
        assertNull(emptyCap.countBadge)

        // Single pin shows preview with no plural badge
        val singleCap = resolvePinnedCapsuleDisplay(listOf(pin1))
        assertTrue(singleCap.visible)
        assertEquals(1, singleCap.count)
        assertEquals("核心结论一", singleCap.previewText)
        assertNull(singleCap.countBadge)

        // Multiple pins show latest item by itemSeq and count badge
        val multiCap = resolvePinnedCapsuleDisplay(listOf(pin1, pin2))
        assertTrue(multiCap.visible)
        assertEquals(2, multiCap.count)
        assertEquals(pin2, multiCap.latest)
        assertEquals("核心结论二", multiCap.previewText)
        assertEquals("2 条置顶", multiCap.countBadge)

        // Pin / Unpin toggle helper
        assertTrue(isMessagePinned(listOf(pin1, pin2), "msg-10", 10L))
        assertFalse(isMessagePinned(listOf(pin1, pin2), "msg-30", 30L))

        val unpinAction = nextPinToggleAction(
            pinnedOutputs = listOf(pin1, pin2),
            itemId = "msg-10",
            itemSeq = 10L,
            rawContent = "核心结论一",
        )
        assertEquals(PinToggleAction.Unpin("msg-10"), unpinAction)

        val pinAction = nextPinToggleAction(
            pinnedOutputs = listOf(pin1, pin2),
            itemId = "msg-30",
            itemSeq = 30L,
            rawContent = "## 新置顶标题\n正文内容",
        )
        assertEquals(
            PinToggleAction.Pin(
                itemId = "msg-30",
                itemSeq = 30L,
                previewText = "新置顶标题",
            ),
            pinAction,
        )
    }
}
