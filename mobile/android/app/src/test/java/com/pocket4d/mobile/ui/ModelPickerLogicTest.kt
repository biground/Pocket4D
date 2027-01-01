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

    @Test
    fun `wo206 shortModelLabel produces unique readable labels without 12-char truncation or Neon collisions`() {
        val geminiVariants = listOf(
            "gemini-4-neon",
            "gemini-4-neon-xhigh",
            "gemini-4-carbon",
            "gemini-4-hydrogen",
            "gemini-4-helium",
            "gemini-helium",
        )
        val geminiLabels = geminiVariants.map { ModelCatalogEngine.shortModelLabel(it) }
        // Zero duplicate labels and zero ugly 12-char stubs
        assertEquals(geminiVariants.size, geminiLabels.toSet().size)
        assertEquals("Gemini 4 Neon", ModelCatalogEngine.shortModelLabel("gemini-4-neon"))
        assertEquals("Gemini 4 Neon XHigh", ModelCatalogEngine.shortModelLabel("gemini-4-neon-xhigh"))
        assertEquals("Gemini 4 Carbon", ModelCatalogEngine.shortModelLabel("gemini-4-carbon"))
        assertEquals("Gemini 4 Hydrogen", ModelCatalogEngine.shortModelLabel("gemini-4-hydrogen"))
        assertEquals("Gemini 4 Helium", ModelCatalogEngine.shortModelLabel("gemini-4-helium"))
        assertEquals("Gemini Helium", ModelCatalogEngine.shortModelLabel("gemini-helium"))
        assertFalse(geminiLabels.any { it.contains("gemini-4-car") || it.contains("gemini-4-hyd") || it.contains("gemini-heliu") })

        // OpenCode / Kilo / Qwen / Cline / Pi provider-prefixed models keep distinct readable labels
        assertEquals("Big Pickle", ModelCatalogEngine.shortModelLabel("opencode/big-pickle"))
        assertEquals("Qwen3 Coder 480b", ModelCatalogEngine.shortModelLabel("qwen3-coder-480b"))
        assertEquals("DeepSeek V4.1 Flash FREE", ModelCatalogEngine.shortModelLabel("magpie/birdman/deepseek-v4.1-flash-FREE"))
        assertEquals("GPT-6.1 Sol", ModelCatalogEngine.shortModelLabel("cpa/gpt-6.1-sol"))
        assertEquals("GPT-6.1 Terra", ModelCatalogEngine.shortModelLabel("cpa/gpt-6.1-terra"))

        // Provider extraction preserves provider paths cleanly
        assertEquals("magpie/group", ModelCatalogEngine.extractModelProvider("magpie/group/deepseek-flash"))
        assertEquals("openai", ModelCatalogEngine.extractModelProvider("openai/gpt-5.4"))
        assertEquals("Google", ModelCatalogEngine.extractModelProvider("gemini-4-carbon"))
        assertEquals("Anthropic", ModelCatalogEngine.extractModelProvider("claude-opus-4-6"))
        assertEquals("Qwen", ModelCatalogEngine.extractModelProvider("qwen3-coder-plus"))

        // Same leaf model across two providers in one harness is disambiguated automatically
        val caps = RemoteCapabilities(
            hostId = "win-main",
            sharedWorkspaceId = "ws-1",
            harnesses = listOf("OpenCode", "Kilo", "QwenCode", "Cline"),
            modelsByHarness = mapOf(
                "OpenCode" to listOf("magpie/deepseek-flash", "openrouter/deepseek-flash"),
                "Kilo" to listOf("anthropic/claude-opus-4-6", "anthropic/claude-sonnet-4-5"),
                "QwenCode" to listOf("qwen3-coder-plus", "qwen3-coder-480b"),
                "Cline" to listOf("group/deepseek-flash", "openai/gpt-5.4"),
            ),
        )
        val catalog = ModelCatalogEngine.buildCatalog(caps)
        val ocModels = catalog.first { it.id == "opencode" }.models
        assertEquals(2, ocModels.map { it.shortName }.toSet().size)
        assertTrue(ocModels.all { it.name == it.id })
        assertTrue(ocModels.any { it.shortName.contains("magpie") })
        assertTrue(ocModels.any { it.shortName.contains("openrouter") })

        // Search filtering works across full ID, provider, and readable label
        val filtered = ModelCatalogEngine.filterModels(ocModels, "openrouter flash")
        assertEquals(listOf("openrouter/deepseek-flash"), filtered.map { it.id })
    }

    @Test
    fun `wo206 reconcileCatalog preserves user selection when capabilities refresh asynchronously`() {
        val initialCaps = RemoteCapabilities(
            hostId = "win-main",
            sharedWorkspaceId = "ws-1",
            harnesses = listOf("Codex", "Agy"),
            modelsByHarness = mapOf(
                "Codex" to listOf("gpt-5.4", "gpt-5.3-codex"),
                "Agy" to listOf("gemini-4-neon", "gemini-4-carbon"),
            ),
        )
        val start = ModelCatalogEngine.initialState(
            capabilities = initialCaps,
            currentHarness = "Agy",
            currentModelId = "gemini-4-carbon",
            currentThinkingLevel = "high",
        )
        assertEquals("agy", start.selectedHarnessId)
        assertEquals("gemini-4-carbon", start.selectedModelId)
        assertEquals("high", start.selectedEffortId)

        // Background refresh adds OpenCode, QwenCode, and newer Gemini models while keeping gemini-4-carbon
        val refreshedCaps = RemoteCapabilities(
            hostId = "win-main",
            sharedWorkspaceId = "ws-1",
            harnesses = listOf("Codex", "Agy", "OpenCode", "QwenCode"),
            modelsByHarness = mapOf(
                "Codex" to listOf("gpt-6.4-live", "gpt-5.4"),
                "Agy" to listOf("gemini-4-hydrogen", "gemini-4-carbon", "gemini-4-neon"),
                "OpenCode" to listOf("magpie/group/deepseek-flash"),
                "QwenCode" to listOf("qwen3-coder-plus"),
            ),
        )
        val preserved = ModelCatalogEngine.reconcileCatalog(start, refreshedCaps)
        assertEquals("agy", preserved.selectedHarnessId)
        assertEquals("gemini-4-carbon", preserved.selectedModelId)
        assertEquals("high", preserved.selectedEffortId)
        assertNull(preserved.clampNote)
        assertEquals(listOf("agy", "codex", "opencode", "qwen"), preserved.catalog.map { it.id })

        // If a previously selected model disappears on refresh, falls back cleanly to first model in same harness
        val shrunkCaps = RemoteCapabilities(
            hostId = "win-main",
            sharedWorkspaceId = "ws-1",
            harnesses = listOf("Agy", "OpenCode"),
            modelsByHarness = mapOf(
                "Agy" to listOf("gemini-4-hydrogen"),
                "OpenCode" to listOf("magpie/group/deepseek-flash"),
            ),
        )
        val fallback = ModelCatalogEngine.reconcileCatalog(preserved, shrunkCaps)
        assertEquals("agy", fallback.selectedHarnessId)
        assertEquals("gemini-4-hydrogen", fallback.selectedModelId)
        assertEquals("high", fallback.selectedEffortId)
    }

    @Test
    fun `wo206 RemoteCapabilities advertises supportsLiveCatalogRefresh feature flag cleanly`() {
        val legacyHost = RemoteCapabilities(
            hostId = "old-host",
            sharedWorkspaceId = "ws-1",
            harnesses = listOf("Codex"),
            modelsByHarness = mapOf("Codex" to listOf("gpt-5.4")),
            features = setOf(RemoteCapabilities.FEATURE_THREAD_INDEX_V1),
        )
        assertFalse(legacyHost.supportsLiveCatalogRefresh)

        val modernHost = legacyHost.copy(
            features = legacyHost.features + RemoteCapabilities.FEATURE_LIVE_CATALOG_REFRESH_V1,
        )
        assertTrue(modernHost.supportsLiveCatalogRefresh)
    }
}
