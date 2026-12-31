package com.pocket4d.mobile.ui

import com.pocket4d.mobile.data.RemoteCapabilities
import java.util.Locale
import kotlin.math.abs

/**
 * Pure-Kotlin 3-Tier Linked Model Picker Engine (`Harness → Model → Thinking Effort`)
 * and Markdown Quick-Symbol Insertion Engine (`WO-188`).
 * 1:1 with `HARNESS_CATALOG` / `clampEffortForModel` / `insertSym` in `wo188-mobile-redesign-opus.html`.
 */
data class EffortLevelSpec(
    val id: String,
    val label: String,
)

data class ModelOptionSpec(
    val id: String,
    val name: String,
    val shortName: String,
    val description: String,
    val supportedEfforts: List<String>,
)

data class HarnessCatalogEntry(
    val id: String,
    val label: String,
    val models: List<ModelOptionSpec>,
)

data class EffortClampResult(
    val effortId: String,
    val clampedFromId: String?,
    val note: String?,
)

data class ModelPickerState(
    val catalog: List<HarnessCatalogEntry>,
    val selectedHarnessId: String,
    val selectedModelId: String,
    val selectedEffortId: String,
    val clampNote: String? = null,
) {
    val activeHarness: HarnessCatalogEntry
        get() = catalog.firstOrNull { it.id == selectedHarnessId } ?: catalog.first()

    val activeModel: ModelOptionSpec
        get() = activeHarness.models.firstOrNull { it.id == selectedModelId } ?: activeHarness.models.first()

    val legalEfforts: List<EffortLevelSpec>
        get() = activeModel.supportedEfforts.mapNotNull { id -> ModelCatalogEngine.effortById(id) }
}

internal object ModelCatalogEngine {
    val EFFORT_LEVELS: List<EffortLevelSpec> = listOf(
        EffortLevelSpec("off", "关闭"),
        EffortLevelSpec("low", "低"),
        EffortLevelSpec("medium", "中"),
        EffortLevelSpec("high", "高"),
        EffortLevelSpec("xhigh", "超高"),
    )

    private val EFFORT_ORDER: List<String> = EFFORT_LEVELS.map { it.id }

    fun effortById(id: String): EffortLevelSpec? =
        EFFORT_LEVELS.firstOrNull { it.id.equals(id, ignoreCase = true) }

    fun effortLabel(id: String?): String =
        normalizeEffortId(id)?.let { effortById(it)?.label } ?: "中"

    fun normalizeEffortId(raw: String?): String? {
        val key = raw?.trim()?.lowercase(Locale.ROOT).orEmpty()
        return when (key) {
            "", "default" -> null
            "off", "none", "关闭" -> "off"
            "low", "低" -> "low"
            "medium", "med", "中" -> "medium"
            "high", "高" -> "high"
            "xhigh", "max", "ultra", "极高", "超高" -> "xhigh"
            else -> null
        }
    }

    val DEFAULT_CATALOG: List<HarnessCatalogEntry> = listOf(
        HarnessCatalogEntry(
            id = "agy",
            label = "agy",
            models = listOf(
                ModelOptionSpec("gemini-neon", "Gemini Neon", "Neon", "深度推理与复杂界面重构", listOf("low", "medium", "high", "xhigh")),
                ModelOptionSpec("claude-opus-5.5", "Claude Opus 5.5", "Opus 5.5", "架构设计与精准代码审校", listOf("off", "low", "medium", "high", "xhigh")),
                ModelOptionSpec("gemini-flash", "Gemini Flash", "Flash", "极速低延迟，轻量排障", listOf("off", "low", "medium", "high")),
            ),
        ),
        HarnessCatalogEntry(
            id = "codex",
            label = "codex",
            models = listOf(
                ModelOptionSpec("gpt-6.3-astra", "GPT-6.3 Astra", "GPT-6.3", "多文件工程落地与验证", listOf("low", "medium", "high", "xhigh")),
                ModelOptionSpec("gpt-5.3-codex", "GPT-5.3 Codex", "5.3 Codex", "稳健补丁与回归测试", listOf("low", "medium", "high")),
                ModelOptionSpec("o4-mini", "o4-mini", "o4-mini", "低延迟高频编译排障", listOf("low", "medium", "high")),
            ),
        ),
        HarnessCatalogEntry(
            id = "pi",
            label = "pi",
            models = listOf(
                ModelOptionSpec("deepseek-flash", "DeepSeek Flash", "DS Flash", "轻量高速日志速读", listOf("off", "low", "medium")),
                ModelOptionSpec("claude-sonnet", "Claude Sonnet", "Sonnet", "均衡交互与日常开发", listOf("off", "low", "medium", "high")),
                ModelOptionSpec("qwen-coder", "Qwen Coder", "Qwen Coder", "私有化补全与本地构建", listOf("off", "low", "medium", "high")),
            ),
        ),
        HarnessCatalogEntry(
            id = "opencode",
            label = "OpenCode",
            models = listOf(
                ModelOptionSpec("magpie/group/deepseek-flash", "DeepSeek Flash", "DS Flash", "OpenCode ACP 轻量快速编程", listOf("off", "low", "medium")),
                ModelOptionSpec("openai/gpt-5.4", "GPT-5.4", "GPT-5.4", "OpenCode ACP 多文件工程开发", listOf("low", "medium", "high", "xhigh")),
            ),
        ),
        HarnessCatalogEntry(
            id = "qwen",
            label = "Qwen Code",
            models = listOf(
                ModelOptionSpec("group/deepseek-flash", "DeepSeek Flash", "DS Flash", "Qwen Code ACP 轻量快速编程", listOf("off", "low", "medium")),
                ModelOptionSpec("qwen3-coder-plus", "Qwen3 Coder Plus", "Qwen3 Coder", "Qwen Code ACP 代码生成与重构", listOf("off", "low", "medium", "high")),
            ),
        ),
        HarnessCatalogEntry(
            id = "kilo",
            label = "Kilo",
            models = listOf(
                ModelOptionSpec("magpie/group/deepseek-flash", "DeepSeek Flash", "DS Flash", "Kilo ACP 轻量快速编程", listOf("off", "low", "medium")),
                ModelOptionSpec("anthropic/claude-sonnet-4", "Claude Sonnet 4", "Sonnet 4", "Kilo ACP 多模式协同开发", listOf("off", "low", "medium", "high")),
            ),
        ),
        HarnessCatalogEntry(
            id = "omp",
            label = "OMP",
            models = listOf(
                ModelOptionSpec("magpie/group/deepseek-flash", "DeepSeek Flash", "DS Flash", "OMP ACP 轻量快速编程", listOf("off", "low", "medium")),
            ),
        ),
        HarnessCatalogEntry(
            id = "cline",
            label = "Cline",
            models = listOf(
                ModelOptionSpec("group/deepseek-flash", "DeepSeek Flash", "DS Flash", "Cline ACP 轻量快速编程", listOf("off", "low", "medium")),
            ),
        ),
    )

    fun inferSupportedEfforts(modelId: String): List<String> {
        val lower = modelId.lowercase(Locale.ROOT)
        return when {
            lower.contains("deepseek") && lower.contains("flash") -> listOf("off", "low", "medium")
            lower.contains("flash-lite") || lower.contains("haiku") -> listOf("off", "low", "medium")
            lower.contains("flash") || lower.contains("sonnet") || lower.contains("qwen") -> listOf("off", "low", "medium", "high")
            lower.contains("o4-mini") || lower.contains("o3-mini") || lower.contains("5.3-codex") -> listOf("low", "medium", "high")
            lower.contains("opus") -> listOf("off", "low", "medium", "high", "xhigh")
            lower.contains("neon") || lower.contains("pro") || lower.contains("astra") || lower.contains("6.3") ->
                listOf("low", "medium", "high", "xhigh")
            else -> listOf("low", "medium", "high")
        }
    }

    fun shortModelLabel(modelId: String): String {
        val known = DEFAULT_CATALOG.flatMap { it.models }.firstOrNull {
            it.id.equals(modelId, ignoreCase = true) || it.name.equals(modelId, ignoreCase = true)
        }
        if (known != null) return known.shortName
        val cleaned = modelId.substringAfterLast('/').trim()
        return when {
            cleaned.length <= 12 -> cleaned
            cleaned.contains("neon", ignoreCase = true) -> "Neon"
            cleaned.contains("opus", ignoreCase = true) -> "Opus"
            cleaned.contains("sonnet", ignoreCase = true) -> "Sonnet"
            cleaned.contains("flash", ignoreCase = true) -> "Flash"
            cleaned.contains("codex", ignoreCase = true) -> "Codex"
            else -> cleaned.take(12)
        }
    }

    /**
     * Merges live host `RemoteCapabilities` models into the 3-tier Harness catalog while
     * preserving `agy` / `codex` / `pi` ordering and per-model legal effort boundaries.
     */
    fun buildCatalog(capabilities: RemoteCapabilities?): List<HarnessCatalogEntry> {
        if (capabilities == null || capabilities.modelsByHarness.isEmpty()) {
            return DEFAULT_CATALOG
        }
        val byNormHarness = linkedMapOf<String, MutableList<String>>()
        capabilities.harnesses.forEach { rawH ->
            val norm = normalizeHarnessKey(rawH)
            byNormHarness.getOrPut(norm) { mutableListOf() }
        }
        capabilities.modelsByHarness.forEach { (rawH, models) ->
            val norm = normalizeHarnessKey(rawH)
            val list = byNormHarness.getOrPut(norm) { mutableListOf() }
            models.forEach { m -> if (m !in list) list.add(m) }
        }

        val canonicalOrder = listOf("agy", "codex", "pi", "opencode", "qwen", "kilo", "omp", "cline")
        val canonicalSet = canonicalOrder.toSet()
        val orderedKeys = canonicalOrder.filter { it in byNormHarness } +
            byNormHarness.keys.filterNot { it in canonicalSet }

        val finalKeys = if (orderedKeys.isNotEmpty()) orderedKeys else canonicalOrder
        return finalKeys.map { hId ->
            val defaultEntry = DEFAULT_CATALOG.firstOrNull { it.id == hId }
            val remoteModels = byNormHarness[hId].orEmpty()
            val specs = if (remoteModels.isNotEmpty()) {
                remoteModels.map { rawModel ->
                    val matched = defaultEntry?.models?.firstOrNull {
                        it.id.equals(rawModel, ignoreCase = true) || it.name.equals(rawModel, ignoreCase = true)
                    }
                    matched?.copy(id = rawModel) ?: ModelOptionSpec(
                        id = rawModel,
                        name = rawModel,
                        shortName = shortModelLabel(rawModel),
                        description = "${defaultEntry?.label ?: hId} 可用模型",
                        supportedEfforts = inferSupportedEfforts(rawModel),
                    )
                }
            } else {
                defaultEntry?.models ?: DEFAULT_CATALOG.first().models
            }
            HarnessCatalogEntry(id = hId, label = defaultEntry?.label ?: hId, models = specs)
        }
    }

    /**
     * Exact nearest-rank clamping with lower-rank tie-breaking (1:1 with Opus HTML `clampEffortForModel`).
     */
    fun clampEffortForModel(model: ModelOptionSpec, desiredEffortId: String): EffortClampResult {
        val supported = model.supportedEfforts.ifEmpty { listOf("medium") }
        val normalizedDesired = normalizeEffortId(desiredEffortId) ?: supported.last()
        if (normalizedDesired in supported) {
            return EffortClampResult(effortId = normalizedDesired, clampedFromId = null, note = null)
        }
        val targetRank = EFFORT_ORDER.indexOf(normalizedDesired).takeIf { it >= 0 } ?: 2
        var best = supported.last()
        var bestDist = Int.MAX_VALUE
        for (candidate in supported) {
            val rank = EFFORT_ORDER.indexOf(candidate).takeIf { it >= 0 } ?: 2
            val bestRank = EFFORT_ORDER.indexOf(best).takeIf { it >= 0 } ?: 2
            val dist = abs(rank - targetRank)
            if (dist < bestDist || (dist == bestDist && rank < bestRank)) {
                bestDist = dist
                best = candidate
            }
        }
        val fromLabel = effortLabel(normalizedDesired)
        val toLabel = effortLabel(best)
        return EffortClampResult(
            effortId = best,
            clampedFromId = normalizedDesired,
            note = "${model.shortName} 不支持「$fromLabel」，已调整为「$toLabel」",
        )
    }

    fun initialState(
        capabilities: RemoteCapabilities?,
        currentHarness: String?,
        currentModelId: String?,
        currentThinkingLevel: String?,
    ): ModelPickerState {
        val catalog = buildCatalog(capabilities)
        val normH = normalizeHarnessKey(currentHarness)
        val harness = catalog.firstOrNull { it.id == normH } ?: catalog.first()
        val model = currentModelId?.let { id ->
            harness.models.firstOrNull { it.id.equals(id, ignoreCase = true) }
        } ?: harness.models.first()
        val desiredEffort = normalizeEffortId(currentThinkingLevel) ?: model.supportedEfforts.last()
        val clamped = clampEffortForModel(model, desiredEffort)
        return ModelPickerState(
            catalog = catalog,
            selectedHarnessId = harness.id,
            selectedModelId = model.id,
            selectedEffortId = clamped.effortId,
            clampNote = null,
        )
    }

    fun selectHarness(state: ModelPickerState, harnessId: String): ModelPickerState {
        val targetHarness = state.catalog.firstOrNull { it.id == harnessId } ?: return state
        if (targetHarness.id == state.selectedHarnessId) return state
        val nextModel = targetHarness.models.first()
        val clamped = clampEffortForModel(nextModel, state.selectedEffortId)
        return state.copy(
            selectedHarnessId = targetHarness.id,
            selectedModelId = nextModel.id,
            selectedEffortId = clamped.effortId,
            clampNote = clamped.note,
        )
    }

    fun selectModel(state: ModelPickerState, modelId: String): ModelPickerState {
        val nextModel = state.activeHarness.models.firstOrNull { it.id == modelId } ?: return state
        val clamped = clampEffortForModel(nextModel, state.selectedEffortId)
        return state.copy(
            selectedModelId = nextModel.id,
            selectedEffortId = clamped.effortId,
            clampNote = clamped.note,
        )
    }

    fun selectEffort(state: ModelPickerState, effortId: String): ModelPickerState {
        val norm = normalizeEffortId(effortId) ?: return state
        if (norm !in state.activeModel.supportedEfforts) return state
        return state.copy(
            selectedEffortId = norm,
            clampNote = null,
        )
    }
}

// ---------------------------------------------------------------------------
// Fullscreen Writer Markdown Quick-Symbol Insertion (Pure-Kotlin, Unit-Testable)
// ---------------------------------------------------------------------------

data class MarkdownEditResult(
    val text: String,
    val selectionStart: Int,
    val selectionEnd: Int,
)

internal enum class WriterQuickSymbol(val label: String, val isSkill: Boolean = false) {
    H1("#"),
    H2("##"),
    Bold("**"),
    InlineCode("`"),
    CodeFence("```"),
    Bullet("- "),
    Quote("> "),
    Task("[]"),
    Skill("/skill", isSkill = true),
}

internal fun applyMarkdownQuickSymbol(
    text: String,
    selectionStart: Int,
    selectionEnd: Int,
    symbol: WriterQuickSymbol,
): MarkdownEditResult {
    val s = selectionStart.coerceIn(0, text.length)
    val e = selectionEnd.coerceIn(s, text.length)
    val selected = text.substring(s, e)
    val lineStart = text.lastIndexOf('\n', (s - 1).coerceAtLeast(0)).let { idx ->
        if (s == 0 || idx < 0) 0 else idx + 1
    }

    fun wrap(left: String, right: String, placeholder: String): MarkdownEditResult {
        val body = selected.ifEmpty { placeholder }
        val next = text.substring(0, s) + left + body + right + text.substring(e)
        val cs = s + left.length
        return MarkdownEditResult(next, cs, cs + body.length)
    }

    fun prefix(p: String): MarkdownEditResult {
        val next = text.substring(0, lineStart) + p + text.substring(lineStart)
        return MarkdownEditResult(next, s + p.length, e + p.length)
    }

    return when (symbol) {
        WriterQuickSymbol.H1 -> prefix("# ")
        WriterQuickSymbol.H2 -> prefix("## ")
        WriterQuickSymbol.Bold -> wrap("**", "**", "加粗")
        WriterQuickSymbol.InlineCode -> wrap("`", "`", "code")
        WriterQuickSymbol.CodeFence -> {
            val leadNl = if (s > 0 && text[s - 1] != '\n') "\n" else ""
            wrap("${leadNl}```\n", "\n```\n", "代码")
        }
        WriterQuickSymbol.Bullet -> prefix("- ")
        WriterQuickSymbol.Quote -> prefix("> ")
        WriterQuickSymbol.Task -> prefix("- [ ] ")
        WriterQuickSymbol.Skill -> {
            val pad = if (s > 0 && !text[s - 1].isWhitespace()) " " else ""
            val token = "${pad}/systematic-debugging "
            val next = text.substring(0, s) + token + text.substring(e)
            val cursor = s + token.length
            MarkdownEditResult(next, cursor, cursor)
        }
    }
}
