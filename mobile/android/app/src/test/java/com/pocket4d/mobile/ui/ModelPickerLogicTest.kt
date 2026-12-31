package com.pocket4d.mobile.ui

import com.pocket4d.mobile.data.RemoteCapabilities
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ModelPickerLogicTest {

    @Test
    fun `switching harness immediately syncs models and clamps unsupported effort`() {
        val init = ModelCatalogEngine.initialState(
            capabilities = null,
            currentHarness = "agy",
            currentModelId = "gemini-neon",
            currentThinkingLevel = "xhigh",
        )
        assertEquals("agy", init.selectedHarnessId)
        assertEquals("gemini-neon", init.selectedModelId)
        assertEquals("xhigh", init.selectedEffortId)
        assertNull(init.clampNote)

        // Switch from agy (xhigh) to pi -> defaults to DeepSeek Flash (supports only off/low/medium)
        val afterPi = ModelCatalogEngine.selectHarness(init, "pi")
        assertEquals("pi", afterPi.selectedHarnessId)
        assertEquals("deepseek-flash", afterPi.selectedModelId)
        assertEquals("medium", afterPi.selectedEffortId)
        assertNotNull(afterPi.clampNote)
        assertTrue(afterPi.clampNote!!.contains("超高"))
        assertTrue(afterPi.clampNote!!.contains("中"))
    }

    @Test
    fun `switching model within same harness clamps effort when unsupported and preserves when supported`() {
        val init = ModelCatalogEngine.initialState(
            capabilities = null,
            currentHarness = "codex",
            currentModelId = "gpt-6.3-astra",
            currentThinkingLevel = "xhigh",
        )
        assertEquals("xhigh", init.selectedEffortId)

        // o4-mini supports low/medium/high -> xhigh clamps to high
        val onMini = ModelCatalogEngine.selectModel(init, "o4-mini")
        assertEquals("o4-mini", onMini.selectedModelId)
        assertEquals("high", onMini.selectedEffortId)
        assertNotNull(onMini.clampNote)

        // Selecting a legal effort clears the clamp note
        val manualMed = ModelCatalogEngine.selectEffort(onMini, "medium")
        assertEquals("medium", manualMed.selectedEffortId)
        assertNull(manualMed.clampNote)

        // Switching back to gpt-6.3-astra preserves medium without clamping
        val backToAstra = ModelCatalogEngine.selectModel(manualMed, "gpt-6.3-astra")
        assertEquals("medium", backToAstra.selectedEffortId)
        assertNull(backToAstra.clampNote)
    }

    @Test
    fun `selecting unsupported effort directly is ignored`() {
        val init = ModelCatalogEngine.initialState(
            capabilities = null,
            currentHarness = "pi",
            currentModelId = "deepseek-flash",
            currentThinkingLevel = "medium",
        )
        val attempted = ModelCatalogEngine.selectEffort(init, "xhigh")
        assertEquals("medium", attempted.selectedEffortId)
    }

    @Test
    fun `buildCatalog integrates live remote capabilities per harness`() {
        val caps = RemoteCapabilities(
            hostId = "win-main",
            sharedWorkspaceId = "ws-1",
            harnesses = listOf("Codex", "Agy", "Pi"),
            modelsByHarness = mapOf(
                "Codex" to listOf("gpt-5.3-codex", "custom-codex-mini"),
                "Agy" to listOf("gemini-neon", "gemini-flash"),
                "Pi" to listOf("deepseek-flash"),
            ),
        )
        val catalog = ModelCatalogEngine.buildCatalog(caps)
        assertEquals(listOf("agy", "codex", "pi"), catalog.map { it.id })
        val codexModels = catalog.first { it.id == "codex" }.models.map { it.id }
        assertEquals(listOf("gpt-5.3-codex", "custom-codex-mini"), codexModels)
    }

    @Test
    fun `opencode harness normalizes cleanly and integrates with remote capabilities`() {
        assertEquals("opencode", normalizeHarnessKey("OpenCode"))
        assertEquals("opencode", normalizeHarnessKey("opencode"))
        assertEquals("opencode", normalizeHarnessKey("opencode2"))
        assertEquals("OpenCode", harnessDisplayName("OpenCode"))

        val caps = RemoteCapabilities(
            hostId = "win-main",
            sharedWorkspaceId = "ws-1",
            harnesses = listOf("Codex", "Agy", "Pi", "OpenCode"),
            modelsByHarness = mapOf(
                "Codex" to listOf("gpt-5.3-codex"),
                "OpenCode" to listOf("magpie/group/deepseek-flash", "openai/gpt-5.4"),
            ),
        )
        val catalog = ModelCatalogEngine.buildCatalog(caps)
        assertEquals(listOf("agy", "codex", "pi", "opencode"), catalog.map { it.id })
        val ocEntry = catalog.first { it.id == "opencode" }
        assertEquals("OpenCode", ocEntry.label)
        assertEquals(
            listOf("magpie/group/deepseek-flash", "openai/gpt-5.4"),
            ocEntry.models.map { it.id },
        )

        val init = ModelCatalogEngine.initialState(
            capabilities = caps,
            currentHarness = "OpenCode",
            currentModelId = "magpie/group/deepseek-flash",
            currentThinkingLevel = "medium",
        )
        assertEquals("opencode", init.selectedHarnessId)
        assertEquals("magpie/group/deepseek-flash", init.selectedModelId)
    }

    @Test
    fun `wo205 qwen kilo omp cline normalize cleanly with badges and integrate with remote capabilities`() {
        assertEquals("qwen", normalizeHarnessKey("qwen"))
        assertEquals("qwen", normalizeHarnessKey("qwen-code"))
        assertEquals("qwen", normalizeHarnessKey("QwenCode"))
        assertEquals("Qwen Code", harnessDisplayName("QwenCode"))
        assertEquals("QW", acpHarnessShortBadge("QwenCode"))
        assertNull(resolveAgentMark("QwenCode"))

        assertEquals("kilo", normalizeHarnessKey("kilo"))
        assertEquals("kilo", normalizeHarnessKey("kilo-code"))
        assertEquals("kilo", normalizeHarnessKey("KiloCode"))
        assertEquals("Kilo", harnessDisplayName("Kilo"))
        assertEquals("KL", acpHarnessShortBadge("kilo"))
        assertNull(resolveAgentMark("kilo"))

        assertEquals("omp", normalizeHarnessKey("omp"))
        assertEquals("omp", normalizeHarnessKey("oh-my-pi"))
        assertEquals("OMP", harnessDisplayName("Omp"))
        assertEquals("OM", acpHarnessShortBadge("oh-my-pi"))
        assertNull(resolveAgentMark("omp"))

        assertEquals("cline", normalizeHarnessKey("cline"))
        assertEquals("cline", normalizeHarnessKey("Cline"))
        assertEquals("Cline", harnessDisplayName("Cline"))
        assertEquals("CL", acpHarnessShortBadge("cline"))
        assertNull(resolveAgentMark("cline"))

        val caps = RemoteCapabilities(
            hostId = "win-main",
            sharedWorkspaceId = "ws-1",
            harnesses = listOf("Codex", "Agy", "Pi", "OpenCode", "QwenCode", "Kilo", "Omp", "Cline"),
            modelsByHarness = mapOf(
                "QwenCode" to listOf("group/deepseek-flash"),
                "Kilo" to listOf("magpie/group/deepseek-flash"),
                "Omp" to listOf("magpie/group/deepseek-flash"),
                "Cline" to listOf("group/deepseek-flash"),
            ),
        )
        val catalog = ModelCatalogEngine.buildCatalog(caps)
        assertEquals(
            listOf("agy", "codex", "pi", "opencode", "qwen", "kilo", "omp", "cline"),
            catalog.map { it.id },
        )
        assertEquals("Qwen Code", catalog.first { it.id == "qwen" }.label)
        assertEquals("Kilo", catalog.first { it.id == "kilo" }.label)
        assertEquals("OMP", catalog.first { it.id == "omp" }.label)
        assertEquals("Cline", catalog.first { it.id == "cline" }.label)

        val initCline = ModelCatalogEngine.initialState(
            capabilities = caps,
            currentHarness = "Cline",
            currentModelId = "group/deepseek-flash",
            currentThinkingLevel = "medium",
        )
        assertEquals("cline", initCline.selectedHarnessId)
        assertEquals("group/deepseek-flash", initCline.selectedModelId)
    }

    @Test
    fun `markdown quick symbols insert and wrap selection accurately`() {
        val boldEmpty = applyMarkdownQuickSymbol("", 0, 0, WriterQuickSymbol.Bold)
        assertEquals("**加粗**", boldEmpty.text)
        assertEquals(2, boldEmpty.selectionStart)
        assertEquals(4, boldEmpty.selectionEnd)

        val boldWrapped = applyMarkdownQuickSymbol("hello world", 6, 11, WriterQuickSymbol.Bold)
        assertEquals("hello **world**", boldWrapped.text)
        assertEquals(8, boldWrapped.selectionStart)
        assertEquals(13, boldWrapped.selectionEnd)

        val heading = applyMarkdownQuickSymbol("first\nsecond", 8, 8, WriterQuickSymbol.H2)
        assertEquals("first\n## second", heading.text)
        assertEquals(11, heading.selectionStart)

        val task = applyMarkdownQuickSymbol("check apk", 3, 3, WriterQuickSymbol.Task)
        assertEquals("- [ ] check apk", task.text)

        val fence = applyMarkdownQuickSymbol("abc", 3, 3, WriterQuickSymbol.CodeFence)
        assertTrue(fence.text.contains("```\n代码\n```"))
    }

    @Test
    fun `all 46 unified vector icons are registered and distinct`() {
        assertEquals(46, P4dIcons.all.size)
        val uniqueNames = P4dIcons.all.map { it.name }.toSet()
        assertEquals(46, uniqueNames.size)
        assertFalse(P4dIcons.all.any { it.viewportWidth != 24f || it.viewportHeight != 24f })
    }

    @Test
    fun `telegram swipe rubber-band damping and snap thresholds match opus spec`() {
        val maxW = 216f
        assertEquals(-100f, dampedSwipeOffset(-100f, maxW), 0.001f)
        // Beyond -216 -> 0.25 damping
        assertEquals(-226f, dampedSwipeOffset(-256f, maxW), 0.001f)
        // Positive over-drag -> 0.20 damping
        assertEquals(10f, dampedSwipeOffset(50f, maxW), 0.001f)

        // Snap open if past 38% or fast left fling
        assertTrue(shouldSnapSwipeOpen(-90f, 0f, maxW, 1f))
        assertFalse(shouldSnapSwipeOpen(-50f, 0f, maxW, 1f))
        assertTrue(shouldSnapSwipeOpen(-20f, -500f, maxW, 1f))
        assertFalse(shouldSnapSwipeOpen(-180f, 500f, maxW, 1f))
    }
}
