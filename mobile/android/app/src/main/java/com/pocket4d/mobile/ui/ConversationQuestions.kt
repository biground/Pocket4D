@file:OptIn(androidx.compose.material3.ExperimentalMaterial3Api::class)

package com.pocket4d.mobile.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.data.ApprovalDetail
import com.pocket4d.mobile.data.ContextFactKind
import com.pocket4d.mobile.data.ContextFactScope
import com.pocket4d.mobile.data.InteractionCard
import com.pocket4d.mobile.data.InteractionPayload
import com.pocket4d.mobile.data.QuestionDetail
import com.pocket4d.mobile.data.QuestionOption
import com.pocket4d.mobile.data.RemoteContextProposal
import com.pocket4d.mobile.data.RemoteContextProposalPayload
import com.pocket4d.mobile.data.UnifiedDiffFile
import com.pocket4d.mobile.ui.theme.P4dSpace
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors

// ---------------------------------------------------------------------------
// Pure-Kotlin Testable State Logic for Pending Strip & Multi-Question Stepper
// ---------------------------------------------------------------------------

data class PendingStripState(
    val visible: Boolean,
    val totalPendingCount: Int,
    val pendingApprovalsCount: Int,
    val pendingQuestionsCount: Int,
    val pendingProposalsCount: Int = 0,
    val summaryText: String,
)

internal fun computePendingStripState(
    pendingApprovalsCount: Int,
    pendingQuestionsCount: Int,
    questionPromptCount: Int = pendingQuestionsCount,
    pendingProposalsCount: Int = 0,
): PendingStripState {
    val approvals = pendingApprovalsCount.coerceAtLeast(0)
    val questions = pendingQuestionsCount.coerceAtLeast(0)
    val proposals = pendingProposalsCount.coerceAtLeast(0)
    val total = approvals + questions + proposals
    if (total == 0) {
        return PendingStripState(
            visible = false,
            totalPendingCount = 0,
            pendingApprovalsCount = 0,
            pendingQuestionsCount = 0,
            pendingProposalsCount = 0,
            summaryText = "",
        )
    }
    val qPrompts = questionPromptCount.coerceAtLeast(questions)
    val parts = buildList {
        if (approvals > 0) {
            if (questions > 0 && approvals == 1) {
                add("命令待批准")
            } else {
                add("$approvals 条命令待批准")
            }
        }
        if (questions > 0) {
            add("$qPrompts 个问题待回答")
        }
        if (proposals > 0) {
            add("$proposals 条事实待审批")
        }
    }
    return PendingStripState(
        visible = true,
        totalPendingCount = total,
        pendingApprovalsCount = approvals,
        pendingQuestionsCount = questions,
        pendingProposalsCount = proposals,
        summaryText = parts.joinToString(" · "),
    )
}

internal data class NormalizedQuestion(
    val id: String,
    val header: String,
    val prompt: String,
    val multiSelect: Boolean,
    val options: List<QuestionOption>,
    val allowFreeText: Boolean,
    val placeholder: String?,
)

internal fun normalizeQuestionDetail(card: InteractionCard, detail: QuestionDetail): List<NormalizedQuestion> {
    return if (detail.prompts.isNotEmpty()) {
        detail.prompts.map {
            NormalizedQuestion(
                id = it.id,
                header = it.header.ifBlank { card.title },
                prompt = it.question,
                multiSelect = it.isMultiSelect,
                options = it.options,
                allowFreeText = it.allowFreeText,
                placeholder = it.freeTextPlaceholder,
            )
        }
    } else {
        listOf(
            NormalizedQuestion(
                id = "single",
                header = card.title,
                prompt = detail.prompt.ifBlank { card.summary },
                multiSelect = detail.multiSelect,
                options = detail.options,
                allowFreeText = detail.allowFreeText,
                placeholder = detail.freeTextPlaceholder,
            )
        )
    }
}

internal object MultiQuestionProgress {
    fun isAnswered(
        questionId: String,
        selectedMap: Map<String, Set<String>>,
        customMap: Map<String, String>,
    ): Boolean {
        return selectedMap[questionId].orEmpty().isNotEmpty() || !customMap[questionId].isNullOrBlank()
    }

    fun firstUnansweredIndex(
        questions: List<NormalizedQuestion>,
        selectedMap: Map<String, Set<String>>,
        customMap: Map<String, String>,
    ): Int = questions.indexOfFirst { !isAnswered(it.id, selectedMap, customMap) }

    fun answeredCount(
        questions: List<NormalizedQuestion>,
        selectedMap: Map<String, Set<String>>,
        customMap: Map<String, String>,
    ): Int = questions.count { isAnswered(it.id, selectedMap, customMap) }
}

/** Tracks auto-opened interaction batches per thread so manual collapse never fights the user. */
internal object PendingSheetAutoOpenTracker {
    private val claimed = ArrayDeque<String>()

    fun claim(batchKey: String): Boolean {
        if (batchKey in claimed) return false
        claimed.addLast(batchKey)
        while (claimed.size > 120) claimed.removeFirst()
        return true
    }
}

// ---------------------------------------------------------------------------
// Collapsed Bottom Dock Amber Strip (STRICTLY 0dp when totalPendingCount == 0!)
// ---------------------------------------------------------------------------

/**
 * 1:1 with `.pending` + `.pending-btn` in `wo188-mobile-redesign-opus.html`:
 * Compact 44dp warm amber capsule above composer when pending items exist and sheet is collapsed.
 * Emits ZERO layout footprint (0dp) the instant `stripState.visible == false`.
 */
@Composable
internal fun PendingInteractionDockStrip(
    stripState: PendingStripState,
    onExpand: () -> Unit,
    modifier: Modifier = Modifier,
) {
    if (!stripState.visible) return
    val p4d = p4dColors()
    Row(
        modifier = modifier
            .fillMaxWidth()
            .padding(bottom = 8.dp)
            .height(44.dp)
            .clip(RoundedCornerShape(14.dp))
            .background(p4d.accentTint)
            .clickable(role = Role.Button, onClick = onExpand)
            .padding(start = 14.dp, end = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        P4dStatusDot(color = p4d.accent, pulse = true, size = 8.dp)
        Text(
            text = stripState.summaryText,
            modifier = Modifier.weight(1f),
            fontSize = 15.sp,
            fontWeight = FontWeight.Medium,
            color = p4d.t1,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = "处理",
                fontSize = 15.sp,
                fontWeight = FontWeight.SemiBold,
                color = p4d.accent,
            )
            Icon(
                imageVector = P4dIcons.ChevronUp,
                contentDescription = null,
                modifier = Modifier.size(16.dp),
                tint = p4d.accent,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Collapsible Slide-Up Approval & Multi-Question Bottom Sheet
// ---------------------------------------------------------------------------

private enum class PendingSheetTab(val label: String) {
    APPROVAL("命令"),
    QUESTION("提问"),
    PROPOSAL("事实提案"),
}

/**
 * Unified collapsible Pending Approval Center BottomSheet (`WO-188` / `WO-207`):
 * - Auto slides up when entering a thread with pending approval, question, or context proposal cards
 * - Collapsible via drag handle, top-right chevron-down circle button, or light scrim tap
 * - Dynamically renders segmented tabs (`命令` / `提问` / `事实提案`) for whichever categories have pending items
 * - High-contrast approval form + top-stepper multi-question form + context retention proposal form
 */
@Composable
internal fun PendingInteractionBottomSheet(
    pendingApprovals: List<InteractionCard>,
    pendingQuestions: List<InteractionCard>,
    pendingProposals: List<RemoteContextProposal> = emptyList(),
    resolvingInteractionId: String?,
    resolvingProposalId: String? = null,
    canResolveApproval: Boolean,
    canAnswerQuestion: Boolean,
    onResolveApproval: (interactionId: String, approved: Boolean, forSession: Boolean) -> Unit,
    onResolveSingleQuestion: (interactionId: String, selectedOptions: List<String>, freeText: String?, cancel: Boolean) -> Unit,
    onResolveMultiQuestion: (interactionId: String, answers: List<Triple<String, List<String>, String?>>, cancel: Boolean) -> Unit,
    onApproveFactProposal: (
        proposalId: String,
        scope: ContextFactScope,
        topicKey: String,
        factKind: ContextFactKind,
        content: String,
    ) -> Unit = { _, _, _, _, _ -> },
    onApproveCredentialGuideProposal: (
        proposalId: String,
        alias: String,
        purpose: String,
        allowedActions: List<String>,
        usageHint: String,
        requireApproval: Boolean,
    ) -> Unit = { _, _, _, _, _, _ -> },
    onIgnoreProposal: (proposalId: String) -> Unit = {},
    onCollapse: () -> Unit,
) {
    val p4d = p4dColors()
    val totalPending = pendingApprovals.size + pendingQuestions.size + pendingProposals.size
    if (totalPending == 0) return

    val visibleTabs = buildList {
        if (pendingApprovals.isNotEmpty()) add(PendingSheetTab.APPROVAL)
        if (pendingQuestions.isNotEmpty()) add(PendingSheetTab.QUESTION)
        if (pendingProposals.isNotEmpty()) add(PendingSheetTab.PROPOSAL)
    }
    var selectedTab by remember(visibleTabs) {
        mutableStateOf(visibleTabs.first())
    }
    val effectiveTab = if (selectedTab in visibleTabs) selectedTab else visibleTabs.first()
    val selectedTabIndex = visibleTabs.indexOf(effectiveTab).coerceAtLeast(0)

    val activeApproval = pendingApprovals.firstOrNull()
    val activeQuestion = pendingQuestions.firstOrNull()
    var diffSheetFiles by remember { mutableStateOf<List<UnifiedDiffFile>?>(null) }
    val isBusy = resolvingInteractionId != null || resolvingProposalId != null

    P4dSheet(
        dismiss = onCollapse,
        containerColor = p4d.elev,
        scrimColor = p4d.scrimLight,
        canDismiss = !isBusy,
    ) {
        SheetHeader(
            title = "待处理",
            countBadge = totalPending.toString(),
            dismiss = onCollapse,
            dismissIcon = P4dIcons.ChevronDown,
            enabled = !isBusy,
        )

        if (visibleTabs.size > 1) {
            P4dSegmentedControl(
                count = visibleTabs.size,
                selectedIndex = selectedTabIndex,
                onSelect = { idx ->
                    visibleTabs.getOrNull(idx)?.let { selectedTab = it }
                },
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp)
                    .padding(bottom = 10.dp),
                itemHeight = 32.dp,
            ) { idx, selected ->
                val tab = visibleTabs[idx]
                val count = when (tab) {
                    PendingSheetTab.APPROVAL -> pendingApprovals.size
                    PendingSheetTab.QUESTION -> pendingQuestions.size
                    PendingSheetTab.PROPOSAL -> pendingProposals.size
                }
                Text(
                    text = if (count > 1) "${tab.label} ($count)" else tab.label,
                    fontSize = P4dTypeScale.secondary,
                    fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                    color = if (selected) p4d.t1 else p4d.t2,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Box(
                    modifier = Modifier
                        .size(6.dp)
                        .clip(CircleShape)
                        .background(p4d.accent),
                )
            }
        }

        Column(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f, fill = false)
                .verticalScroll(rememberScrollState())
                .navigationBarsPadding()
                .imePadding()
                .padding(horizontal = 16.dp, vertical = 4.dp),
        ) {
            when (effectiveTab) {
                PendingSheetTab.APPROVAL -> {
                    if (activeApproval != null) {
                        val detail = (activeApproval.payload as InteractionPayload.Approval).detail
                        OpusApprovalPanel(
                            card = activeApproval,
                            detail = detail,
                            isResolving = resolvingInteractionId == activeApproval.id,
                            canResolveApproval = canResolveApproval,
                            onInspectDiff = { diffSheetFiles = detail.diffFiles },
                            onResolve = { approved, forSession ->
                                onResolveApproval(activeApproval.id, approved, forSession)
                            },
                        )
                    }
                }
                PendingSheetTab.QUESTION -> {
                    if (activeQuestion != null) {
                        val detail = (activeQuestion.payload as InteractionPayload.Question).detail
                        OpusMultiQuestionPanel(
                            card = activeQuestion,
                            detail = detail,
                            isResolving = resolvingInteractionId == activeQuestion.id,
                            canAnswerQuestion = canAnswerQuestion,
                            onResolveSingle = { opts, freeText, cancel ->
                                onResolveSingleQuestion(activeQuestion.id, opts, freeText, cancel)
                            },
                            onResolveMulti = { answers, cancel ->
                                onResolveMultiQuestion(activeQuestion.id, answers, cancel)
                            },
                        )
                    }
                }
                PendingSheetTab.PROPOSAL -> {
                    if (pendingProposals.isNotEmpty()) {
                        OpusContextProposalPanel(
                            proposals = pendingProposals,
                            resolvingProposalId = resolvingProposalId,
                            canResolveApproval = canResolveApproval,
                            onApproveFact = onApproveFactProposal,
                            onApproveCredentialGuide = onApproveCredentialGuideProposal,
                            onIgnore = onIgnoreProposal,
                        )
                    }
                }
            }
            Spacer(Modifier.height(14.dp))
        }
    }

    diffSheetFiles?.takeIf { it.isNotEmpty() }?.let { files ->
        MultiFileDiffSheet(
            files = files,
            dismiss = { diffSheetFiles = null },
        )
    }
}

@Composable
private fun OpusApprovalPanel(
    card: InteractionCard,
    detail: ApprovalDetail,
    isResolving: Boolean,
    canResolveApproval: Boolean,
    onInspectDiff: () -> Unit,
    onResolve: (approved: Boolean, forSession: Boolean) -> Unit,
) {
    val p4d = p4dColors()
    val contextLine = listOfNotNull(
        detail.cwd?.takeIf { it.isNotBlank() },
        detail.target.takeIf { it.isNotBlank() },
        detail.reason?.takeIf { it.isNotBlank() },
    ).joinToString(" · ")

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .alpha(if (isResolving) 0.72f else 1f),
    ) {
        Text(
            text = card.title.ifBlank { "等待你批准操作" },
            modifier = Modifier.padding(top = 6.dp, bottom = 12.dp),
            fontSize = P4dTypeScale.nav,
            lineHeight = 24.sp,
            fontWeight = FontWeight.SemiBold,
            color = p4d.t1,
        )

        val cmd = detail.command?.takeIf { it.isNotBlank() } ?: card.summary.takeIf { it.isNotBlank() && it != card.title }
        if (!cmd.isNullOrBlank()) {
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(12.dp))
                    .background(p4d.codeBg)
                    .horizontalScroll(rememberScrollState())
                    .padding(horizontal = 16.dp, vertical = 14.dp),
            ) {
                Text(
                    text = buildAnnotatedString {
                        if (!detail.command.isNullOrBlank()) {
                            withStyle(SpanStyle(color = p4d.codeMute)) { append("$ ") }
                        }
                        append(cmd)
                    },
                    fontFamily = FontFamily.Monospace,
                    fontSize = 13.5.sp,
                    lineHeight = 21.sp,
                    color = p4d.codeT,
                    softWrap = false,
                )
            }
        }

        if (contextLine.isNotBlank() || detail.diffFiles.isNotEmpty()) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(top = 10.dp, bottom = 18.dp, start = 2.dp, end = 2.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Icon(P4dIcons.Folder, contentDescription = null, modifier = Modifier.size(14.dp), tint = p4d.t3)
                Text(
                    text = contextLine.ifBlank { "工作区变更" },
                    modifier = Modifier.weight(1f),
                    fontSize = 13.sp,
                    color = p4d.t3,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                if (detail.diffFiles.isNotEmpty()) {
                    Row(
                        modifier = Modifier
                            .clip(RoundedCornerShape(6.dp))
                            .clickable(role = Role.Button, onClick = onInspectDiff)
                            .padding(horizontal = 6.dp, vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(2.dp),
                    ) {
                        Text("查看 Diff", fontSize = 13.sp, fontWeight = FontWeight.Medium, color = p4d.accent)
                        Icon(P4dIcons.ChevronRight, contentDescription = null, modifier = Modifier.size(14.dp), tint = p4d.accent)
                    }
                }
            }
        } else {
            Spacer(Modifier.height(18.dp))
        }

        if (!canResolveApproval) {
            Text(
                text = "当前设备授权未开启远程审批权限，仅可查看",
                modifier = Modifier.padding(bottom = 12.dp),
                fontSize = 13.sp,
                color = p4d.t3,
            )
        }

        // High-contrast 50dp touch buttons (`1fr : 1.5fr`, 14dp radius)
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Box(
                modifier = Modifier
                    .weight(1f)
                    .height(50.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(p4d.redTint)
                    .clickable(enabled = !isResolving && canResolveApproval, role = Role.Button) {
                        onResolve(false, false)
                    },
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = "拒绝",
                    fontSize = P4dTypeScale.primary,
                    fontWeight = FontWeight.SemiBold,
                    color = if (canResolveApproval) p4d.red else p4d.t4,
                )
            }

            Row(
                modifier = Modifier
                    .weight(1.5f)
                    .height(50.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(if (canResolveApproval) p4d.accent else p4d.fill2)
                    .clickable(enabled = !isResolving && canResolveApproval, role = Role.Button) {
                        onResolve(true, false)
                    },
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.CenterHorizontally),
            ) {
                if (isResolving) {
                    DeliveryLoadingMark(18, p4d.onAccent)
                } else {
                    Icon(
                        imageVector = P4dIcons.Check,
                        contentDescription = null,
                        modifier = Modifier.size(18.dp),
                        tint = if (canResolveApproval) p4d.onAccent else p4d.t4,
                    )
                    Text(
                        text = "批准",
                        fontSize = P4dTypeScale.primary,
                        fontWeight = FontWeight.SemiBold,
                        color = if (canResolveApproval) p4d.onAccent else p4d.t4,
                    )
                }
            }
        }

        // Secondary text button: approve for session (`44dp` touch target)
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .padding(top = 4.dp)
                .height(44.dp)
                .clip(RoundedCornerShape(10.dp))
                .clickable(enabled = !isResolving && canResolveApproval, role = Role.Button) {
                    onResolve(true, true)
                },
            contentAlignment = Alignment.Center,
        ) {
            Text(
                text = "本会话始终允许此类操作",
                fontSize = P4dTypeScale.secondary,
                fontWeight = FontWeight.Medium,
                color = if (canResolveApproval) p4d.t2 else p4d.t4,
            )
        }
    }
}

@Composable
private fun OpusMultiQuestionPanel(
    card: InteractionCard,
    detail: QuestionDetail,
    isResolving: Boolean,
    canAnswerQuestion: Boolean,
    onResolveSingle: (selectedOptions: List<String>, freeText: String?, cancel: Boolean) -> Unit,
    onResolveMulti: (answers: List<Triple<String, List<String>, String?>>, cancel: Boolean) -> Unit,
) {
    val p4d = p4dColors()
    val focus = LocalFocusManager.current
    val questions = remember(card.id, detail) { normalizeQuestionDetail(card, detail) }
    var step by remember(card.id) { mutableIntStateOf(0) }
    val selectedMap = remember(card.id) { mutableStateMapOf<String, Set<String>>() }
    val customMap = remember(card.id) { mutableStateMapOf<String, String>() }
    var validationError by remember(card.id) { mutableStateOf<String?>(null) }

    val safeStep = step.coerceIn(0, questions.lastIndex)
    val current = questions[safeStep]
    val isLastStep = safeStep == questions.lastIndex

    fun submitAll(cancel: Boolean) {
        if (detail.prompts.isNotEmpty()) {
            val answers = questions.map { q ->
                Triple(
                    q.id,
                    selectedMap[q.id].orEmpty().toList(),
                    customMap[q.id]?.trim()?.takeIf { it.isNotEmpty() },
                )
            }
            onResolveMulti(answers, cancel)
        } else {
            val q = questions.first()
            onResolveSingle(
                selectedMap[q.id].orEmpty().toList(),
                customMap[q.id]?.trim()?.takeIf { it.isNotEmpty() },
                cancel,
            )
        }
    }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .alpha(if (isResolving) 0.72f else 1f),
    ) {
        // Top thin segmented progress bar (1:1 `.stepper`)
        if (questions.size > 1) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(top = 2.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                questions.forEachIndexed { idx, q ->
                    val active = idx == safeStep
                    val answered = MultiQuestionProgress.isAnswered(q.id, selectedMap, customMap)
                    val barColor = when {
                        active -> p4d.accent
                        answered -> p4d.accent.copy(alpha = 0.55f)
                        else -> p4d.fill2
                    }
                    Box(
                        modifier = Modifier
                            .weight(1f)
                            .height(20.dp)
                            .clickable(role = Role.Tab) {
                                validationError = null
                                step = idx
                            },
                        contentAlignment = Alignment.Center,
                    ) {
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .height(4.dp)
                                .clip(RoundedCornerShape(2.dp))
                                .background(barColor),
                        )
                    }
                }
            }
        }

        // Kicker & question title
        Text(
            text = buildString {
                append("${safeStep + 1} / ${questions.size}")
                if (current.multiSelect) append(" · 可多选")
            },
            modifier = Modifier.padding(top = 8.dp),
            fontSize = 13.sp,
            color = p4d.t3,
            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
        )
        Text(
            text = current.prompt.ifBlank { current.header },
            modifier = Modifier.padding(top = 4.dp, bottom = 14.dp),
            fontSize = P4dTypeScale.nav,
            lineHeight = 24.sp,
            fontWeight = FontWeight.SemiBold,
            color = p4d.t1,
        )

        // iOS grouped option list (`p4d.group`, `14dp` radius, `50dp` inset dividers)
        if (current.options.isNotEmpty()) {
            InsetCard(modifier = Modifier.padding(bottom = 12.dp)) {
                current.options.forEachIndexed { idx, option ->
                    if (idx > 0) {
                        P4dHairline(modifier = Modifier.padding(start = 50.dp), color = p4d.sep)
                    }
                    val chosenSet = selectedMap[current.id].orEmpty()
                    val key = option.id.ifBlank { option.label }
                    val selected = option.id in chosenSet || option.label in chosenSet
                    val isRecommended = option.label.contains("推荐") || option.label.contains("(Recommended)", ignoreCase = true)
                    val displayLabel = option.label
                        .replace("(Recommended)", "", ignoreCase = true)
                        .trim()

                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .selectable(
                                selected = selected,
                                enabled = !isResolving && canAnswerQuestion,
                                role = if (current.multiSelect) Role.Checkbox else Role.RadioButton,
                            ) {
                                focus.clearFocus()
                                validationError = null
                                selectedMap[current.id] = if (current.multiSelect) {
                                    if (key in chosenSet) chosenSet - key else chosenSet + key
                                } else {
                                    setOf(key)
                                }
                            }
                            .padding(horizontal = 16.dp, vertical = 12.dp),
                        verticalAlignment = Alignment.Top,
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        val indShape = RoundedCornerShape(if (current.multiSelect) 7.dp else 11.dp)
                        Box(
                            modifier = Modifier
                                .padding(top = 1.dp)
                                .size(22.dp)
                                .clip(indShape)
                                .background(if (selected) p4d.accent else Color.Transparent)
                                .border(1.75.dp, if (selected) p4d.accent else p4d.t4, indShape),
                            contentAlignment = Alignment.Center,
                        ) {
                            if (selected) {
                                Icon(P4dIcons.Check, contentDescription = null, modifier = Modifier.size(14.dp), tint = p4d.onAccent)
                            }
                        }

                        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                            ) {
                                Text(
                                    text = displayLabel,
                                    fontSize = 15.sp,
                                    lineHeight = 20.sp,
                                    fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                                    color = p4d.t1,
                                )
                                if (isRecommended) {
                                    Text(
                                        text = "推荐",
                                        fontSize = 13.sp,
                                        fontWeight = FontWeight.Medium,
                                        color = p4d.teal,
                                    )
                                }
                            }
                            option.description?.takeIf { it.isNotBlank() }?.let { desc ->
                                Text(
                                    text = desc,
                                    fontSize = 13.sp,
                                    color = p4d.t3,
                                    maxLines = 2,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                    }
                }
            }
        }

        // Optional free-text input (`.q-note`)
        if (current.allowFreeText || current.options.isEmpty()) {
            val noteText = customMap[current.id].orEmpty()
            BasicTextField(
                value = noteText,
                onValueChange = {
                    customMap[current.id] = it
                    validationError = null
                },
                enabled = !isResolving && canAnswerQuestion,
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(bottom = 12.dp),
                textStyle = TextStyle(fontSize = 15.sp, color = p4d.t1),
                minLines = if (current.options.isEmpty()) 3 else 1,
                maxLines = 5,
                cursorBrush = SolidColor(p4d.accent),
                decorationBox = { inner ->
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = if (current.options.isEmpty()) 96.dp else 44.dp)
                            .clip(RoundedCornerShape(12.dp))
                            .background(p4d.group)
                            .padding(horizontal = 14.dp, vertical = 11.dp),
                        contentAlignment = if (current.options.isEmpty()) Alignment.TopStart else Alignment.CenterStart,
                    ) {
                        if (noteText.isEmpty()) {
                            Text(
                                text = current.placeholder?.takeIf { it.isNotBlank() } ?: "补充备注（可选）",
                                fontSize = 15.sp,
                                color = p4d.t3,
                            )
                        }
                        inner()
                    }
                },
            )
        }

        validationError?.let { err ->
            Text(
                text = err,
                modifier = Modifier.padding(bottom = 8.dp),
                fontSize = 13.sp,
                color = p4d.red,
            )
        }

        if (!canAnswerQuestion) {
            Text(
                text = "当前设备授权未开启回答提问权限",
                modifier = Modifier.padding(bottom = 8.dp),
                fontSize = 13.sp,
                color = p4d.t3,
            )
        }

        // Bottom footer (`50dp` back button + `1fr` primary Next/Submit All button)
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(top = 4.dp),
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Box(
                modifier = Modifier
                    .size(50.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(p4d.fill)
                    .alpha(if (safeStep > 0) 1f else 0.4f)
                    .clickable(enabled = safeStep > 0 && !isResolving, role = Role.Button) {
                        focus.clearFocus()
                        validationError = null
                        step = (safeStep - 1).coerceAtLeast(0)
                    },
                contentAlignment = Alignment.Center,
            ) {
                Icon(P4dIcons.ChevronLeft, contentDescription = "上一题", modifier = Modifier.size(22.dp), tint = p4d.t1)
            }

            Box(
                modifier = Modifier
                    .weight(1f)
                    .height(50.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(if (canAnswerQuestion) p4d.accent else p4d.fill2)
                    .clickable(enabled = !isResolving && canAnswerQuestion, role = Role.Button) {
                        focus.clearFocus()
                        if (!isLastStep) {
                            validationError = null
                            step = safeStep + 1
                        } else {
                            val missing = MultiQuestionProgress.firstUnansweredIndex(questions, selectedMap, customMap)
                            if (missing >= 0) {
                                step = missing
                                validationError = "第 ${missing + 1} 题还没回答"
                            } else {
                                validationError = null
                                submitAll(cancel = false)
                            }
                        }
                    },
                contentAlignment = Alignment.Center,
            ) {
                if (isResolving) {
                    DeliveryLoadingMark(18, p4d.onAccent)
                } else {
                    Text(
                        text = if (isLastStep) {
                            if (questions.size > 1) "提交全部" else "提交回答"
                        } else {
                            "下一题"
                        },
                        fontSize = P4dTypeScale.primary,
                        fontWeight = FontWeight.SemiBold,
                        color = if (canAnswerQuestion) p4d.onAccent else p4d.t4,
                    )
                }
            }
        }

        Box(
            modifier = Modifier
                .fillMaxWidth()
                .padding(top = 4.dp)
                .height(44.dp)
                .clip(RoundedCornerShape(10.dp))
                .clickable(enabled = !isResolving && canAnswerQuestion, role = Role.Button) {
                    focus.clearFocus()
                    submitAll(cancel = true)
                },
            contentAlignment = Alignment.Center,
        ) {
            Text(
                text = if (questions.size > 1) "跳过全部" else "取消提问",
                fontSize = P4dTypeScale.secondary,
                fontWeight = FontWeight.Medium,
                color = p4d.t2,
            )
        }
    }
}

@Composable
private fun OpusContextProposalPanel(
    proposals: List<RemoteContextProposal>,
    resolvingProposalId: String?,
    canResolveApproval: Boolean,
    onApproveFact: (
        proposalId: String,
        scope: ContextFactScope,
        topicKey: String,
        factKind: ContextFactKind,
        content: String,
    ) -> Unit,
    onApproveCredentialGuide: (
        proposalId: String,
        alias: String,
        purpose: String,
        allowedActions: List<String>,
        usageHint: String,
        requireApproval: Boolean,
    ) -> Unit,
    onIgnore: (proposalId: String) -> Unit,
) {
    val p4d = p4dColors()
    val focus = LocalFocusManager.current
    if (proposals.isEmpty()) return

    var selectedProposalId by remember(proposals) {
        mutableStateOf(proposals.first().proposalId)
    }
    val currentIndex = proposals.indexOfFirst { it.proposalId == selectedProposalId }
        .takeIf { it >= 0 } ?: 0
    val current = proposals[currentIndex]
    val isResolving = resolvingProposalId == current.proposalId
    val anyResolving = resolvingProposalId != null

    var isEditing by remember(current.proposalId) { mutableStateOf(false) }
    var validationError by remember(current.proposalId) { mutableStateOf<String?>(null) }

    // Editable fields for Fact proposal
    val factPayload = current.payload as? RemoteContextProposalPayload.Fact
    var editScope by remember(current.proposalId, factPayload) {
        mutableStateOf(factPayload?.suggestedScope ?: ContextFactScope.THREAD)
    }
    var editContent by remember(current.proposalId, factPayload) {
        mutableStateOf(factPayload?.content.orEmpty())
    }

    // Editable fields for CredentialGuide proposal
    val credPayload = current.payload as? RemoteContextProposalPayload.CredentialGuide
    var editPurpose by remember(current.proposalId, credPayload) {
        mutableStateOf(credPayload?.purpose.orEmpty())
    }
    var editUsageHint by remember(current.proposalId, credPayload) {
        mutableStateOf(credPayload?.usageHint.orEmpty())
    }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .alpha(if (isResolving) 0.72f else 1f),
    ) {
        // Multi-proposal header selector (1 / N with step buttons)
        if (proposals.size > 1) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(top = 2.dp, bottom = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Row(
                    modifier = Modifier.weight(1f),
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    proposals.forEachIndexed { idx, prop ->
                        val active = idx == currentIndex
                        Box(
                            modifier = Modifier
                                .weight(1f)
                                .height(20.dp)
                                .clickable(enabled = !anyResolving, role = Role.Tab) {
                                    focus.clearFocus()
                                    selectedProposalId = prop.proposalId
                                },
                            contentAlignment = Alignment.Center,
                        ) {
                            Box(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .height(4.dp)
                                    .clip(RoundedCornerShape(2.dp))
                                    .background(if (active) p4d.accent else p4d.fill2),
                            )
                        }
                    }
                }
                Text(
                    text = "${currentIndex + 1} / ${proposals.size}",
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    color = p4d.t2,
                    style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                )
                Box(
                    modifier = Modifier
                        .size(32.dp)
                        .clip(RoundedCornerShape(8.dp))
                        .background(p4d.fill)
                        .alpha(if (currentIndex > 0 && !anyResolving) 1f else 0.4f)
                        .clickable(enabled = currentIndex > 0 && !anyResolving, role = Role.Button) {
                            focus.clearFocus()
                            selectedProposalId = proposals[currentIndex - 1].proposalId
                        },
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(P4dIcons.ChevronLeft, contentDescription = "上一条提案", modifier = Modifier.size(16.dp), tint = p4d.t1)
                }
                Box(
                    modifier = Modifier
                        .size(32.dp)
                        .clip(RoundedCornerShape(8.dp))
                        .background(p4d.fill)
                        .alpha(if (currentIndex < proposals.lastIndex && !anyResolving) 1f else 0.4f)
                        .clickable(enabled = currentIndex < proposals.lastIndex && !anyResolving, role = Role.Button) {
                            focus.clearFocus()
                            selectedProposalId = proposals[currentIndex + 1].proposalId
                        },
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(P4dIcons.ChevronRight, contentDescription = "下一条提案", modifier = Modifier.size(16.dp), tint = p4d.t1)
                }
            }
        }

        // Title + inline Edit toggle row
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(top = 4.dp, bottom = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Text(
                text = if (factPayload != null) "上下文保留提案 · 固定事实" else "上下文保留提案 · 凭证指引",
                modifier = Modifier.weight(1f),
                fontSize = P4dTypeScale.nav,
                lineHeight = 24.sp,
                fontWeight = FontWeight.SemiBold,
                color = p4d.t1,
            )
            if (canResolveApproval) {
                Row(
                    modifier = Modifier
                        .height(32.dp)
                        .clip(RoundedCornerShape(10.dp))
                        .background(if (isEditing) p4d.accentTint else p4d.fill)
                        .clickable(enabled = !anyResolving, role = Role.Button) {
                            focus.clearFocus()
                            validationError = null
                            isEditing = !isEditing
                        }
                        .padding(horizontal = 10.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Icon(
                        imageVector = if (isEditing) P4dIcons.Check else P4dIcons.Compose,
                        contentDescription = null,
                        modifier = Modifier.size(14.dp),
                        tint = if (isEditing) p4d.accent else p4d.t2,
                    )
                    Text(
                        text = if (isEditing) "完成" else "编辑",
                        fontSize = 13.sp,
                        fontWeight = FontWeight.Medium,
                        color = if (isEditing) p4d.accent else p4d.t2,
                    )
                }
            }
        }

        if (factPayload != null) {
            // Pill row: scope + fact_kind + topic_key
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState())
                    .padding(bottom = 12.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                ProposalMetaPill(
                    text = editScope.label,
                    bg = p4d.accentTint,
                    fg = p4d.accent,
                )
                ProposalMetaPill(
                    text = factPayload.factKind.label,
                    bg = p4d.fill,
                    fg = p4d.t1,
                )
                if (factPayload.topicKey.isNotBlank()) {
                    ProposalMetaPill(
                        text = factPayload.topicKey,
                        bg = p4d.codeBg,
                        fg = p4d.codeT,
                        monospace = true,
                    )
                }
            }

            if (isEditing) {
                Text(
                    text = "生效范围",
                    modifier = Modifier.padding(bottom = 6.dp),
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    color = p4d.t3,
                )
                P4dSegmentedControl(
                    count = 2,
                    selectedIndex = if (editScope == ContextFactScope.THREAD) 0 else 1,
                    onSelect = { idx ->
                        editScope = if (idx == 0) ContextFactScope.THREAD else ContextFactScope.PROJECT
                    },
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(bottom = 12.dp),
                    itemHeight = 32.dp,
                ) { idx, selected ->
                    Text(
                        text = if (idx == 0) "仅当前会话" else "整个项目",
                        fontSize = P4dTypeScale.secondary,
                        fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                        color = if (selected) p4d.t1 else p4d.t2,
                    )
                }

                Text(
                    text = "事实内容",
                    modifier = Modifier.padding(bottom = 6.dp),
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    color = p4d.t3,
                )
                BasicTextField(
                    value = editContent,
                    onValueChange = {
                        editContent = it
                        validationError = null
                    },
                    enabled = !anyResolving && canResolveApproval,
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(bottom = 14.dp),
                    textStyle = TextStyle(fontSize = 15.sp, lineHeight = 22.sp, color = p4d.t1),
                    minLines = 3,
                    maxLines = 8,
                    cursorBrush = SolidColor(p4d.accent),
                    decorationBox = { inner ->
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 88.dp)
                                .clip(RoundedCornerShape(12.dp))
                                .background(p4d.group)
                                .border(1.dp, p4d.sepStrong, RoundedCornerShape(12.dp))
                                .padding(horizontal = 14.dp, vertical = 12.dp),
                        ) {
                            if (editContent.isEmpty()) {
                                Text("输入要保留的事实内容", fontSize = 15.sp, color = p4d.t3)
                            }
                            inner()
                        }
                    },
                )
            } else {
                InsetCard(modifier = Modifier.padding(bottom = 14.dp)) {
                    Text(
                        text = editContent,
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 16.dp, vertical = 14.dp),
                        fontSize = 15.sp,
                        lineHeight = 22.sp,
                        color = p4d.t1,
                    )
                }
            }
        } else if (credPayload != null) {
            // Pill row: Credential Guide badge + alias + require_approval indicator
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState())
                    .padding(bottom = 12.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Row(
                    modifier = Modifier
                        .clip(RoundedCornerShape(8.dp))
                        .background(p4d.accentTint)
                        .padding(horizontal = 8.dp, vertical = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Icon(P4dIcons.Lock, contentDescription = null, modifier = Modifier.size(13.dp), tint = p4d.accent)
                    Text(
                        text = "凭证指引",
                        fontSize = 12.sp,
                        fontWeight = FontWeight.SemiBold,
                        color = p4d.accent,
                    )
                }
                if (credPayload.alias.isNotBlank()) {
                    ProposalMetaPill(
                        text = credPayload.alias,
                        bg = p4d.codeBg,
                        fg = p4d.codeT,
                        monospace = true,
                    )
                }
                ProposalMetaPill(
                    text = if (credPayload.requireApproval) "使用前需审批" else "免审批使用",
                    bg = p4d.fill,
                    fg = if (credPayload.requireApproval) p4d.teal else p4d.t2,
                )
            }

            if (isEditing) {
                Text(
                    text = "凭证用途",
                    modifier = Modifier.padding(bottom = 6.dp),
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    color = p4d.t3,
                )
                BasicTextField(
                    value = editPurpose,
                    onValueChange = {
                        editPurpose = it
                        validationError = null
                    },
                    enabled = !anyResolving && canResolveApproval,
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(bottom = 12.dp),
                    textStyle = TextStyle(fontSize = 15.sp, lineHeight = 21.sp, color = p4d.t1),
                    minLines = 2,
                    maxLines = 5,
                    cursorBrush = SolidColor(p4d.accent),
                    decorationBox = { inner ->
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 56.dp)
                                .clip(RoundedCornerShape(12.dp))
                                .background(p4d.group)
                                .border(1.dp, p4d.sepStrong, RoundedCornerShape(12.dp))
                                .padding(horizontal = 14.dp, vertical = 10.dp),
                        ) {
                            if (editPurpose.isEmpty()) {
                                Text("输入凭证用途说明（不含明文密钥）", fontSize = 15.sp, color = p4d.t3)
                            }
                            inner()
                        }
                    },
                )

                Text(
                    text = "使用方式指引",
                    modifier = Modifier.padding(bottom = 6.dp),
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    color = p4d.t3,
                )
                BasicTextField(
                    value = editUsageHint,
                    onValueChange = {
                        editUsageHint = it
                        validationError = null
                    },
                    enabled = !anyResolving && canResolveApproval,
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(bottom = 14.dp),
                    textStyle = TextStyle(fontSize = 15.sp, lineHeight = 21.sp, color = p4d.t1),
                    minLines = 2,
                    maxLines = 6,
                    cursorBrush = SolidColor(p4d.accent),
                    decorationBox = { inner ->
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 64.dp)
                                .clip(RoundedCornerShape(12.dp))
                                .background(p4d.group)
                                .border(1.dp, p4d.sepStrong, RoundedCornerShape(12.dp))
                                .padding(horizontal = 14.dp, vertical = 10.dp),
                        ) {
                            if (editUsageHint.isEmpty()) {
                                Text("输入环境变量或工具用法提示（可选）", fontSize = 15.sp, color = p4d.t3)
                            }
                            inner()
                        }
                    },
                )
            } else {
                InsetCard(modifier = Modifier.padding(bottom = 14.dp)) {
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 16.dp, vertical = 12.dp),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Text("用途", fontSize = 12.sp, fontWeight = FontWeight.Medium, color = p4d.t3)
                            Text(
                                text = editPurpose.ifBlank { "未填写用途" },
                                fontSize = 15.sp,
                                lineHeight = 21.sp,
                                color = p4d.t1,
                            )
                        }
                        if (credPayload.allowedActions.isNotEmpty()) {
                            P4dHairline(color = p4d.sep)
                            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                                Text("允许动作", fontSize = 12.sp, fontWeight = FontWeight.Medium, color = p4d.t3)
                                Row(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .horizontalScroll(rememberScrollState()),
                                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                                ) {
                                    credPayload.allowedActions.forEach { action ->
                                        ProposalMetaPill(
                                            text = action,
                                            bg = p4d.codeBg,
                                            fg = p4d.codeT,
                                            monospace = true,
                                        )
                                    }
                                }
                            }
                        }
                        if (editUsageHint.isNotBlank()) {
                            P4dHairline(color = p4d.sep)
                            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                Text("使用方式", fontSize = 12.sp, fontWeight = FontWeight.Medium, color = p4d.t3)
                                Text(
                                    text = editUsageHint,
                                    fontSize = 14.sp,
                                    lineHeight = 20.sp,
                                    color = p4d.t2,
                                )
                            }
                        }
                    }
                }
            }
        }

        validationError?.let { err ->
            Text(
                text = err,
                modifier = Modifier.padding(bottom = 8.dp),
                fontSize = 13.sp,
                color = p4d.red,
            )
        }

        if (!canResolveApproval) {
            Text(
                text = "当前设备授权未开启远程审批权限，仅可查看",
                modifier = Modifier.padding(bottom = 12.dp),
                fontSize = 13.sp,
                color = p4d.t3,
            )
        }

        // High-contrast 50dp touch buttons (`1fr : 1.5fr`, 14dp radius)
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Box(
                modifier = Modifier
                    .weight(1f)
                    .height(50.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(p4d.fill)
                    .clickable(enabled = !anyResolving && canResolveApproval, role = Role.Button) {
                        focus.clearFocus()
                        validationError = null
                        onIgnore(current.proposalId)
                    },
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = "忽略",
                    fontSize = P4dTypeScale.primary,
                    fontWeight = FontWeight.SemiBold,
                    color = if (canResolveApproval) p4d.t2 else p4d.t4,
                )
            }

            Row(
                modifier = Modifier
                    .weight(1.5f)
                    .height(50.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(if (canResolveApproval) p4d.accent else p4d.fill2)
                    .clickable(enabled = !anyResolving && canResolveApproval, role = Role.Button) {
                        focus.clearFocus()
                        if (factPayload != null) {
                            val trimmed = editContent.trim()
                            if (trimmed.isEmpty()) {
                                validationError = "固定事实内容不能为空"
                                return@clickable
                            }
                            validationError = null
                            onApproveFact(
                                current.proposalId,
                                editScope,
                                factPayload.topicKey,
                                factPayload.factKind,
                                trimmed,
                            )
                        } else if (credPayload != null) {
                            val trimmedPurpose = editPurpose.trim()
                            if (trimmedPurpose.isEmpty()) {
                                validationError = "凭证用途不能为空"
                                return@clickable
                            }
                            validationError = null
                            onApproveCredentialGuide(
                                current.proposalId,
                                credPayload.alias,
                                trimmedPurpose,
                                credPayload.allowedActions,
                                editUsageHint.trim(),
                                credPayload.requireApproval,
                            )
                        }
                    },
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.CenterHorizontally),
            ) {
                if (isResolving) {
                    DeliveryLoadingMark(18, p4d.onAccent)
                } else {
                    Icon(
                        imageVector = P4dIcons.Check,
                        contentDescription = null,
                        modifier = Modifier.size(18.dp),
                        tint = if (canResolveApproval) p4d.onAccent else p4d.t4,
                    )
                    Text(
                        text = "批准保留",
                        fontSize = P4dTypeScale.primary,
                        fontWeight = FontWeight.SemiBold,
                        color = if (canResolveApproval) p4d.onAccent else p4d.t4,
                    )
                }
            }
        }
    }
}

@Composable
private fun ProposalMetaPill(
    text: String,
    bg: Color,
    fg: Color,
    monospace: Boolean = false,
) {
    Box(
        modifier = Modifier
            .clip(RoundedCornerShape(8.dp))
            .background(bg)
            .padding(horizontal = 8.dp, vertical = 4.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = text,
            fontSize = 12.sp,
            fontWeight = FontWeight.Medium,
            fontFamily = if (monospace) FontFamily.Monospace else FontFamily.Default,
            color = fg,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
internal fun MultiFileDiffSheet(
    files: List<UnifiedDiffFile>,
    canReadFiles: Boolean = false,
    onOpenFile: ((String) -> Unit)? = null,
    dismiss: () -> Unit,
) {
    val p4d = p4dColors()
    var selectedIdx by remember(files) { mutableIntStateOf(0) }
    val current = files.getOrNull(selectedIdx) ?: files.first()
    P4dSheet(dismiss = dismiss, containerColor = p4d.elev) {
        SheetHeader(
            title = if (files.size > 1) "变更 Diff (${selectedIdx + 1}/${files.size})" else current.path.substringAfterLast('/'),
            subtitle = current.path,
            dismiss = dismiss,
            action = if (canReadFiles && onOpenFile != null && !current.path.startsWith("/") && !current.path.contains("..")) {
                {
                    TextButton(onClick = { onOpenFile(current.path) }) {
                        Text("查看原件", fontSize = P4dTypeScale.secondary, fontWeight = FontWeight.SemiBold, color = p4d.accent)
                    }
                }
            } else null,
        )
        if (files.size > 1) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState())
                    .padding(horizontal = 16.dp, vertical = 8.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                files.forEachIndexed { idx, file ->
                    val chosen = idx == selectedIdx
                    val shape = RoundedCornerShape(10.dp)
                    Row(
                        modifier = Modifier
                            .clip(shape)
                            .background(if (chosen) p4d.accentTint2 else p4d.group)
                            .clickable { selectedIdx = idx }
                            .padding(horizontal = 12.dp, vertical = 7.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Text(
                            text = file.path.substringAfterLast('/'),
                            fontSize = 13.sp,
                            fontWeight = if (chosen) FontWeight.SemiBold else FontWeight.Medium,
                            color = if (chosen) p4d.accent else p4d.t2,
                            maxLines = 1,
                        )
                        FileChangeCounts(file.additions, file.deletions)
                    }
                }
            }
        }
        Box(Modifier.fillMaxWidth().heightIn(min = 320.dp, max = 540.dp)) {
            UnifiedDiffViewer(current)
        }
    }
}
