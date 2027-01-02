@file:OptIn(androidx.compose.material3.ExperimentalMaterial3Api::class)

package com.pocket4d.mobile.ui

import androidx.activity.BackEventCompat
import androidx.activity.compose.BackHandler
import androidx.activity.compose.PredictiveBackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.interaction.DragInteraction
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.P4dViewModel
import com.pocket4d.mobile.PROVISIONAL_REMOTE_ITEM_SEQ_BASE
import com.pocket4d.mobile.ThreadDetailUiState
import com.pocket4d.mobile.data.InteractionPayload
import com.pocket4d.mobile.data.RemoteImageAttachment
import com.pocket4d.mobile.data.RemoteThreadReference
import com.pocket4d.mobile.data.RemoteUploadPurpose
import com.pocket4d.mobile.data.SequencedTranscriptItem
import com.pocket4d.mobile.data.ThreadKey
import com.pocket4d.mobile.data.ThreadRunState
import com.pocket4d.mobile.data.ToolCallRecord
import com.pocket4d.mobile.data.TranscriptItem
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.launch

private const val SCROLL_END_OFFSET = 1_000_000

private sealed interface DisplayTranscriptEntry {
    val key: String
    val anchorSeq: Long

    data class User(
        val seq: Long,
        val itemId: String,
        val content: String,
        val references: List<RemoteThreadReference> = emptyList(),
        val images: List<RemoteImageAttachment> = emptyList(),
    ) : DisplayTranscriptEntry {
        override val key: String get() = "u-$seq"
        override val anchorSeq: Long get() = seq
    }

    data class Assistant(
        val seq: Long,
        val itemId: String,
        val content: String,
        val timestamp: String,
        val isStreaming: Boolean,
    ) : DisplayTranscriptEntry {
        override val key: String get() = "a-$seq"
        override val anchorSeq: Long get() = seq
    }

    data class ProcessGroup(val firstSeq: Long, val records: List<ToolCallRecord>) : DisplayTranscriptEntry {
        override val key: String get() = "p-$firstSeq"
        override val anchorSeq: Long get() = firstSeq
    }

    data class ResolvedInteraction(val seq: Long, val item: TranscriptItem.Interaction) : DisplayTranscriptEntry {
        override val key: String get() = "i-$seq-${item.card.id}"
        override val anchorSeq: Long get() = seq
    }

    data class Notice(val seq: Long, val content: String) : DisplayTranscriptEntry {
        override val key: String get() = "n-$seq"
        override val anchorSeq: Long get() = seq
    }
}

private fun groupTranscriptItems(items: List<SequencedTranscriptItem>): List<DisplayTranscriptEntry> {
    val out = mutableListOf<DisplayTranscriptEntry>()
    val pendingTools = mutableListOf<ToolCallRecord>()
    var firstToolSeq = -1L

    fun flushTools() {
        if (pendingTools.isNotEmpty()) {
            out.add(DisplayTranscriptEntry.ProcessGroup(firstToolSeq, pendingTools.toList()))
            pendingTools.clear()
            firstToolSeq = -1L
        }
    }

    for (entry in items) {
        when (val item = entry.item) {
            is TranscriptItem.ToolCall -> {
                if (firstToolSeq < 0L) firstToolSeq = entry.itemSeq
                pendingTools.add(item.record)
            }
            is TranscriptItem.UserMessage -> {
                flushTools()
                out.add(DisplayTranscriptEntry.User(entry.itemSeq, item.id, item.content, item.references, item.images))
            }
            is TranscriptItem.AssistantMessage -> {
                flushTools()
                out.add(DisplayTranscriptEntry.Assistant(entry.itemSeq, item.id, item.content, item.timestamp, item.isStreaming))
            }
            is TranscriptItem.Interaction -> {
                // Pending approval/question forms are moved out of the chat stream into the collapsible BottomSheet!
                // Only resolved interaction records stay as sleek single-line audit pills in the stream.
                if (!item.card.isPending) {
                    flushTools()
                    out.add(DisplayTranscriptEntry.ResolvedInteraction(entry.itemSeq, item))
                }
            }
            is TranscriptItem.SystemNotice -> {
                flushTools()
                out.add(DisplayTranscriptEntry.Notice(entry.itemSeq, item.content))
            }
        }
    }
    flushTools()
    return out
}

/**
 * 1:1 with `#screen-thread` in `wo188-mobile-redesign-opus.html`:
 * - Minimal single-row translucent Top Bar (Back | clickable Title+Host/Workspace opening Sub-sessions & Files sheet | Model Capsule | Search)
 * - Scroll-triggered 0.5dp hairline divider on Top Bar
 * - Warm user bubbles, collapsed single-line process bars with inline red/green Diff cards, bubble-free full-width Markdown reader
 * - Auto-slide-up collapsible Approval & Multi-Question BottomSheet + 0dp-when-zero bottom amber strip
 * - Telegram-style In-Thread Search (top search bar + bottom count / `↑/↓` / `仅我的提问` bar + highlight + centered scroll)
 * - Bottom compact composer with restrained expand button ↔ zero-loss synced Fullscreen Markdown Writer
 */
@Composable
fun ThreadDetailScreen(viewModel: P4dViewModel) {
    val state by viewModel.threadState.collectAsState()
    val filesState by viewModel.filesState.collectAsState()
    val subSessionsState by viewModel.subSessionsState.collectAsState()
    val fileViewerState by viewModel.fileViewerState.collectAsState()
    val homeState by viewModel.homeState.collectAsState()
    val hosts by viewModel.hosts.collectAsState()
    val draftsByThread by viewModel.draftsByThread.collectAsState()
    val messageQueueState by viewModel.messageQueueState.collectAsState()
    val pendingAttachmentsByThread by viewModel.pendingAttachmentsByThread.collectAsState()
    val composerAttachmentErrorByThread by viewModel.composerAttachmentErrorByThread.collectAsState()

    val p4d = p4dColors()

    key(state.hostId, state.threadId, state.detailSessionRevision) {
        val threadKey = remember(state.hostId, state.threadId) { ThreadKey(state.hostId, state.threadId) }
        val savedAnchor = remember(state.hostId, state.threadId) {
            viewModel.getScrollAnchor(state.hostId, state.threadId)
        }
        val coroutine = rememberCoroutineScope()
        val focusManager = LocalFocusManager.current
        val searchFocus = remember { FocusRequester() }
        val listState = rememberLazyListState(
            initialFirstVisibleItemIndex = savedAnchor?.firstVisibleIndex ?: 0,
            initialFirstVisibleItemScrollOffset = savedAnchor?.firstVisibleOffset ?: 0,
        )
        val density = LocalDensity.current

        val draft = draftsByThread[threadKey].orEmpty()
        val queueKey = remember(state.hostId, state.threadId) { threadQueueKey(state.hostId, state.threadId) }
        val queuedMessages = messageQueueState.queueFor(queueKey)
        val autoDequeuePaused = messageQueueState.isAutoDequeuePaused(queueKey)
        val pendingAttachments = pendingAttachmentsByThread[threadKey].orEmpty()
        val attachmentError = composerAttachmentErrorByThread[threadKey]
        val imagePickerLauncher = rememberLauncherForActivityResult(
            contract = ActivityResultContracts.PickVisualMedia(),
        ) { uri ->
            if (uri != null) {
                viewModel.uploadLocalAttachment(uri, RemoteUploadPurpose.IMAGE)
            }
        }
        val filePickerLauncher = rememberLauncherForActivityResult(
            contract = ActivityResultContracts.OpenDocument(),
        ) { uri ->
            if (uri != null) {
                viewModel.uploadLocalAttachment(uri, RemoteUploadPurpose.FILE)
            }
        }
        var attachedSkills by remember(state.hostId, state.threadId) { mutableStateOf(emptyList<String>()) }
        var showModelSheet by remember { mutableStateOf(false) }
        var showControlsSheet by remember { mutableStateOf(false) }
        var showFilesSheet by remember { mutableStateOf(false) }
        var filesInitialTab by remember { mutableIntStateOf(1) }
        var inspectedToolId by remember(state.hostId, state.threadId) { mutableStateOf<String?>(null) }
        val inspectedTool = remember(state.items, inspectedToolId) {
            resolveLiveToolCallRecord(state.items, inspectedToolId)
        }
        var writerOpen by remember { mutableStateOf(false) }
        var pendingSheetOpen by remember { mutableStateOf(false) }
        var pinnedSheetOpen by remember { mutableStateOf(false) }

        // Telegram-style in-thread search state
        var searchOpen by remember { mutableStateOf(false) }
        var searchQuery by remember { mutableStateOf("") }
        var searchUserOnly by remember { mutableStateOf(false) }
        var searchActiveIndex by remember { mutableIntStateOf(0) }

        val summary = state.summary
        val isRunning = summary?.state?.isRunning == true
        val runActionSummary = (summary?.state as? ThreadRunState.Running)?.actionSummary.orEmpty()
        val runStartedAt = remember(state.hostId, state.threadId, isRunning) {
            if (isRunning) System.currentTimeMillis() else null
        }

        val hostName = remember(hosts, state.hostId) {
            hosts.firstOrNull { it.hostId == state.hostId }?.displayName ?: "电脑"
        }
        val workspaceName = remember(homeState.workspaces, state.sharedWorkspaceId, summary?.sharedWorkspaceId) {
            val wsId = state.sharedWorkspaceId ?: summary?.sharedWorkspaceId
            homeState.workspaces.firstOrNull { it.sharedWorkspaceId == wsId }?.name
        }
        val workspaceRootPath = remember(state.items, workspaceName) {
            inferWorkspaceRootPathFromTranscript(state.items, workspaceName)
        }

        fun openRemoteFileLink(
            rawUrl: String,
            siblings: List<String> = emptyList(),
            baseFilePath: String? = null,
        ) {
            val resolved = resolveRemoteFileLink(
                rawUrl = rawUrl,
                workspaceRootPath = workspaceRootPath,
                workspaceName = workspaceName,
                baseFilePath = baseFilePath,
            ) ?: if (!workspaceRootPath.isNullOrBlank() && !workspaceName.isNullOrBlank()) {
                resolveRemoteFileLink(
                    rawUrl = rawUrl,
                    workspaceRootPath = null,
                    workspaceName = workspaceName,
                    baseFilePath = baseFilePath,
                )
            } else {
                null
            }
            if (resolved != null) {
                viewModel.openNativeFileViewer(resolved, siblingPaths = siblings)
            } else {
                viewModel.showToast("无法解析或访问当前工作区之外的文件链接", P4dToastKind.Warning)
            }
        }

        // Collect all live pending Approval & Question cards from transcript
        val pendingCards = remember(state.items) {
            state.items.mapNotNull { (it.item as? TranscriptItem.Interaction)?.card }.filter { it.isPending }
        }
        val pendingApprovals = remember(pendingCards) {
            pendingCards.filter { it.payload is InteractionPayload.Approval }
        }
        val pendingQuestions = remember(pendingCards) {
            pendingCards.filter { it.payload is InteractionPayload.Question }
        }
        val pendingQuestionPromptCount = remember(pendingQuestions) {
            pendingQuestions.sumOf { card ->
                val q = (card.payload as InteractionPayload.Question).detail
                q.prompts.size.coerceAtLeast(1)
            }
        }
        val refApprovalsCount = remember(state.pendingInteractions) {
            state.pendingInteractions.count { !it.kind.equals("question", ignoreCase = true) }
        }
        val refQuestionsCount = remember(state.pendingInteractions) {
            state.pendingInteractions.count { it.kind.equals("question", ignoreCase = true) }
        }
        val pendingProposals = state.pendingContextProposals
        val pendingStripState = remember(
            pendingApprovals.size,
            pendingQuestions.size,
            pendingQuestionPromptCount,
            refApprovalsCount,
            refQuestionsCount,
            pendingProposals.size,
        ) {
            computePendingStripState(
                pendingApprovalsCount = maxOf(pendingApprovals.size, refApprovalsCount),
                pendingQuestionsCount = maxOf(pendingQuestions.size, refQuestionsCount),
                questionPromptCount = maxOf(pendingQuestionPromptCount, refQuestionsCount),
                pendingProposalsCount = pendingProposals.size,
            )
        }

        // Auto slide-up pending interaction sheet when entering a thread with pending items
        val pendingBatchKey = remember(state.hostId, state.threadId, pendingCards, pendingProposals) {
            if (pendingCards.isEmpty() && pendingProposals.isEmpty()) ""
            else buildString {
                append(state.hostId).append(':').append(state.threadId).append(':')
                append(pendingCards.joinToString(",") { it.id })
                if (pendingProposals.isNotEmpty()) {
                    append("|p:")
                    append(pendingProposals.joinToString(",") { "${it.proposalId}@${it.proposalSeq}" })
                }
            }
        }
        LaunchedEffect(pendingBatchKey) {
            if (pendingBatchKey.isNotEmpty() && PendingSheetAutoOpenTracker.claim(pendingBatchKey)) {
                delay(280)
                if (!searchOpen && !writerOpen) {
                    pendingSheetOpen = true
                }
            }
        }
        LaunchedEffect(pendingStripState.totalPendingCount) {
            if (pendingStripState.totalPendingCount == 0) {
                pendingSheetOpen = false
            }
        }

        val entries = remember(state.items) { groupTranscriptItems(state.items) }
        val lastEntryIndex = entries.size + (if (isRunning) 1 else 0) + (if (filesState.changes.isNotEmpty() && !isRunning) 1 else 0) - 1

        val canReadThread = state.capabilities?.canReadThread == true
        val canReadFiles = state.capabilities?.canReadFiles == true
        val canReadDiff = state.capabilities?.canReadDiff == true
        val canResolveApproval = state.capabilities?.canApprove == true
        val canAnswerQuestion = state.capabilities?.canAnswerQuestion == true
        val canSendMessage = state.capabilities?.canSendMessage == true
        val canMutatePins = state.capabilities?.supportsPinnedOutputs == true && canSendMessage
        val canSteer = state.capabilities?.canSteer == true
        val canStop = state.capabilities?.canStop == true
        val canChangeConfig = state.capabilities?.canChangeConfig == true
        val canFetchOriginal = state.capabilities?.supportsFileBytes == true
        val activeSharedWorkspaceId = state.sharedWorkspaceId ?: summary?.sharedWorkspaceId
        val markdownImageContext = remember(
            state.hostId,
            activeSharedWorkspaceId,
            workspaceRootPath,
            workspaceName,
            canReadFiles,
            canFetchOriginal,
        ) {
            activeSharedWorkspaceId?.takeIf { it.isNotBlank() && state.hostId.isNotBlank() }?.let { wsId ->
                MarkdownImageLoadContext(
                    hostId = state.hostId,
                    sharedWorkspaceId = wsId,
                    workspaceRootPath = workspaceRootPath,
                    workspaceName = workspaceName,
                    canLoadWorkspaceImages = canReadFiles && canFetchOriginal,
                )
            }
        }

        val showAnchorExhaustedBanner = state.anchorRestoreExhausted &&
            !state.isLocatingPending &&
            !state.pendingLocateExhausted
        val headerItemCount = (if (state.errorMessage != null) 1 else 0) +
            (if (state.isLocatingPending) 1 else 0) +
            (if (state.pendingLocateExhausted && !state.isLocatingPending) 1 else 0) +
            (if (showAnchorExhaustedBanner) 1 else 0)

        // Compute in-thread search matches
        val searchResult = remember(entries, headerItemCount, searchQuery, searchUserOnly, searchActiveIndex) {
            val searchable = entries.mapIndexedNotNull { idx, entry ->
                when (entry) {
                    is DisplayTranscriptEntry.User -> {
                        val sysNotice = parseWorkbenchSystemNotice(entry.content)
                        if (sysNotice != null) {
                            SearchableMessage(entry.key, headerItemCount + idx, false, sysNotice.searchableText)
                        } else {
                            SearchableMessage(entry.key, headerItemCount + idx, true, entry.content)
                        }
                    }
                    is DisplayTranscriptEntry.Assistant -> SearchableMessage(entry.key, headerItemCount + idx, false, entry.content)
                    is DisplayTranscriptEntry.Notice -> SearchableMessage(entry.key, headerItemCount + idx, false, entry.content)
                    else -> null
                }
            }
            val raw = ThreadSearchEngine.search(searchable, searchQuery, searchUserOnly)
            if (raw.hits.isEmpty()) raw
            else raw.copy(activeIndex = searchActiveIndex.coerceIn(0, raw.hits.lastIndex))
        }

        // Focus search input when opening search
        LaunchedEffect(searchOpen) {
            if (searchOpen) {
                delay(80)
                runCatching { searchFocus.requestFocus() }
            } else {
                focusManager.clearFocus()
            }
        }

        // Reset active hit index when query or scope changes
        LaunchedEffect(searchQuery, searchUserOnly) {
            searchActiveIndex = 0
        }

        // Smooth scroll to center the active hit whenever searchActiveIndex or hits change
        LaunchedEffect(searchOpen, searchResult.activeHit) {
            val hit = searchResult.activeHit ?: return@LaunchedEffect
            if (!searchOpen) return@LaunchedEffect
            val viewportH = listState.layoutInfo.viewportSize.height
            val centerOffset = if (viewportH > 0) -(viewportH * 0.35f).toInt() else 0
            listState.animateScrollToItem(hit.itemIndex, centerOffset)
        }

        val latestEntries by rememberUpdatedState(entries)
        val latestHeaderCount by rememberUpdatedState(headerItemCount)
        val latestState by rememberUpdatedState(state)

        var following by remember(state.hostId, state.threadId) {
            mutableStateOf(
                savedAnchor?.anchorItemSeq == null &&
                    !state.isRestoringAnchor &&
                    state.anchorTargetSeq == null &&
                    state.pendingLocateTargetSeq == null
            )
        }
        var dragging by remember(state.hostId, state.threadId) { mutableStateOf(false) }
        var landed by remember(state.hostId, state.threadId) { mutableStateOf(false) }

        DisposableEffect(state.hostId, state.threadId) {
            onDispose { viewModel.flushPersistedScrollAnchors() }
        }

        val headerScrolled by remember {
            derivedStateOf { listState.firstVisibleItemIndex > 0 || listState.firstVisibleItemScrollOffset > 4 }
        }
        val headerHairlineAlpha by animateFloatAsState(if (headerScrolled) 1f else 0f, tween(220), label = "hdr-sep")

        val awayFromEnd by remember {
            derivedStateOf {
                val info = listState.layoutInfo
                val last = info.visibleItemsInfo.lastOrNull()
                if (info.totalItemsCount == 0 || last == null) false
                else if (last.index != info.totalItemsCount - 1) true
                else last.offset + last.size + info.afterContentPadding - info.viewportEndOffset >
                    maxOf(with(density) { 120.dp.roundToPx() }, info.viewportSize.height / 10)
            }
        }

        LaunchedEffect(listState) {
            launch {
                listState.interactionSource.interactions.collect {
                    if (it is DragInteraction.Start) {
                        dragging = true
                        val cur = latestState
                        if (!landed && !cur.isLoading && !cur.isRestoringAnchor && !cur.isLocatingPending && latestEntries.isNotEmpty()) {
                            landed = true
                        }
                    }
                }
            }
            launch {
                snapshotFlow { listState.isScrollInProgress }.collect { if (!it) dragging = false }
            }
            launch {
                snapshotFlow { Triple(dragging, listState.isScrollInProgress, listState.canScrollForward) }
                    .collect { (byHand, moving, more) -> if (byHand && moving) following = !more }
            }
            launch {
                snapshotFlow { listState.firstVisibleItemIndex to listState.firstVisibleItemScrollOffset }
                    .distinctUntilChanged()
                    .collect { (idx, off) ->
                        val cur = latestState
                        val restoreInFlight = cur.isLoading ||
                            cur.isRestoringAnchor ||
                            cur.anchorTargetSeq != null ||
                            cur.isLocatingPending ||
                            cur.pendingLocateTargetSeq != null
                        if (!landed || restoreInFlight || latestEntries.isEmpty()) return@collect
                        val entryIdx = (idx - latestHeaderCount).coerceIn(0, latestEntries.lastIndex)
                        val anchorSeq = latestEntries[entryIdx].anchorSeq
                        viewModel.saveScrollAnchor(cur.hostId, cur.threadId, anchorSeq, idx, off)
                    }
            }
            snapshotFlow {
                val layout = listState.layoutInfo
                val last = layout.visibleItemsInfo.lastOrNull()
                Triple(following && !dragging && !listState.isScrollInProgress && listState.canScrollForward, layout.totalItemsCount, last?.size)
            }.distinctUntilChanged().collect { (shouldFollow, count, _) ->
                if (shouldFollow && count > 0) {
                    listState.scrollToItem(count - 1, SCROLL_END_OFFSET)
                }
            }
        }

        LaunchedEffect(state.hostId, state.threadId, state.anchorTargetSeq, state.pendingLocateTargetSeq, state.isLocatingPending, entries.size) {
            if (state.pendingLocateTargetSeq != null || state.isLocatingPending) return@LaunchedEffect
            val targetSeq = state.anchorTargetSeq ?: return@LaunchedEffect
            if (entries.isEmpty()) return@LaunchedEffect
            val entryIdx = entries.indexOfFirst { it.anchorSeq >= targetSeq }.takeIf { it >= 0 } ?: entries.lastIndex
            following = false
            listState.scrollToItem(headerItemCount + entryIdx, state.anchorTargetOffset)
            landed = true
            viewModel.clearAnchorTarget()
        }

        LaunchedEffect(state.hostId, state.threadId, state.pendingLocateTargetSeq, entries.size) {
            if (state.pendingLocateTargetSeq != null) {
                pendingSheetOpen = true
                landed = true
                viewModel.clearPendingLocateTarget()
            }
        }

        // Smooth scroll to jumped pinned message & briefly flash highlight (`WO-209`)
        LaunchedEffect(state.pinnedJumpRequestId, state.pinnedJumpTargetSeq, entries.size) {
            val targetSeq = state.pinnedJumpTargetSeq ?: return@LaunchedEffect
            if (entries.isEmpty()) return@LaunchedEffect
            val targetItemId = state.pinnedJumpHighlightItemId
            val entryIdx = entries.indexOfFirst { entry ->
                when (entry) {
                    is DisplayTranscriptEntry.Assistant ->
                        (!targetItemId.isNullOrBlank() && entry.itemId == targetItemId) || entry.seq == targetSeq
                    is DisplayTranscriptEntry.User ->
                        (!targetItemId.isNullOrBlank() && entry.itemId == targetItemId) || entry.seq == targetSeq
                    else -> entry.anchorSeq == targetSeq
                }
            }.takeIf { it >= 0 }
                ?: entries.indexOfFirst { it.anchorSeq >= targetSeq }.takeIf { it >= 0 }
                ?: entries.lastIndex
            following = false
            landed = true
            val viewportH = listState.layoutInfo.viewportSize.height
            val centerOffset = if (viewportH > 0) -(viewportH * 0.25f).toInt() else 0
            val scrollIndex = headerItemCount + entryIdx
            viewModel.clearPinnedJumpTarget()
            coroutine.launch {
                listState.animateScrollToItem(scrollIndex, centerOffset)
            }
        }

        LaunchedEffect(state.pinnedJumpRequestId, state.pinnedJumpHighlightItemId) {
            if (state.pinnedJumpHighlightItemId != null) {
                delay(1800)
                viewModel.clearPinnedJumpHighlight()
            }
        }

        LaunchedEffect(
            state.hostId,
            state.threadId,
            state.isLoading,
            state.isRestoringAnchor,
            entries.isNotEmpty(),
            state.anchorTargetSeq,
            state.anchorRestoreExhausted,
            state.pendingLocateTargetSeq,
            state.isLocatingPending,
            state.pendingLocateExhausted,
        ) {
            if (!landed &&
                !state.isLoading &&
                !state.isRestoringAnchor &&
                state.anchorTargetSeq == null &&
                !state.anchorRestoreExhausted &&
                state.pendingLocateTargetSeq == null &&
                !state.isLocatingPending &&
                !state.pendingLocateExhausted &&
                lastEntryIndex >= 0
            ) {
                listState.scrollToItem(headerItemCount + lastEntryIndex, SCROLL_END_OFFSET)
                landed = true
            }
        }

        LaunchedEffect(listState, state.hasMoreHistory, state.isLoadingOlder) {
            snapshotFlow { landed && listState.firstVisibleItemIndex == 0 }
                .distinctUntilChanged()
                .collect { atTop ->
                    if (atTop && state.hasMoreHistory && !state.isLoadingOlder) {
                        viewModel.loadOlderHistory()
                    }
                }
        }

        val currentHarness = summary?.harness ?: "agy"
        val currentModelShort = remember(summary?.modelId, currentHarness) {
            summary?.modelId?.takeIf { it.isNotBlank() }?.let { ModelCatalogEngine.shortModelLabel(it) }
                ?: harnessDisplayName(currentHarness)
        }
        val writerModelLabel = remember(summary?.modelId, summary?.thinkingLevel, currentHarness) {
            val m = summary?.modelId?.takeIf { it.isNotBlank() } ?: harnessDisplayName(currentHarness)
            val t = ModelCatalogEngine.effortLabel(summary?.thinkingLevel)
            "$m · $t"
        }

        fun exitSearch() {
            searchOpen = false
            searchQuery = ""
            searchUserOnly = false
            searchActiveIndex = 0
            focusManager.clearFocus()
        }

        fun sendCurrentMessage() {
            if (viewModel.sendOrEnqueueMessage(text = draft, skills = attachedSkills)) {
                following = true
                attachedSkills = emptyList()
                writerOpen = false
            }
        }

        BackHandler(enabled = searchOpen) { exitSearch() }

        val backProgress = remember { Animatable(0f) }
        var backFromLeft by remember { mutableStateOf(true) }
        val backMoving by remember { derivedStateOf { backProgress.value > 0f } }
        val backEnabled = !searchOpen && !writerOpen && !showModelSheet && !showControlsSheet &&
            !showFilesSheet && inspectedTool == null && !subSessionsState.isOpen &&
            !fileViewerState.isOpen && !pendingSheetOpen && !pinnedSheetOpen

        PredictiveBackHandler(enabled = backEnabled) { events ->
            var seen = false
            try {
                events.collect { event ->
                    seen = true
                    backFromLeft = event.swipeEdge == BackEventCompat.EDGE_LEFT
                    backProgress.snapTo(event.progress)
                }
                if (seen) backProgress.animateTo(1f, tween(110))
                viewModel.navigateBackInDetail()
            } catch (cancelled: CancellationException) {
                coroutine.launch { backProgress.animateTo(0f, tween(150)) }
                throw cancelled
            }
        }

        Box(
            modifier = Modifier
                .fillMaxSize()
                .background(p4d.bg)
                .then(
                    if (!backMoving) Modifier
                    else Modifier.graphicsLayer {
                        val p = backProgress.value.coerceIn(0f, 1f)
                        val scale = 1f - 0.08f * p
                        scaleX = scale
                        scaleY = scale
                        translationX = (if (backFromLeft) 1f else -1f) * p * size.width * 0.04f
                        alpha = if (p < 0.8f) 1f else 1f - (p - 0.8f) / 0.2f
                        shape = RoundedCornerShape(24.dp.toPx() * minOf(1f, p * 3f))
                        clip = true
                    }
                ),
        ) {
            Column(modifier = Modifier.fillMaxSize()) {
                // ---- Minimal Single-Row Translucent Top Bar (`.t-head`) ----
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .background(p4d.bar)
                        .statusBarsPadding(),
                ) {
                    if (!searchOpen) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 56.dp)
                                .padding(start = 2.dp, end = 6.dp, top = 4.dp, bottom = 4.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(2.dp),
                        ) {
                            P4dIconButton(
                                icon = P4dIcons.ChevronLeft,
                                contentDescription = "返回",
                                iconSize = 24.dp,
                                onClick = { viewModel.navigateBackInDetail() },
                            )

                            // Clickable Title + Host/Workspace subtitle -> opens Sub-sessions & Files half-sheet!
                            Column(
                                modifier = Modifier
                                    .weight(1f)
                                    .heightIn(min = 44.dp)
                                    .clip(RoundedCornerShape(10.dp))
                                    .clickable(role = Role.Button) {
                                        viewModel.openFilesDrawer()
                                        viewModel.openSubSessionsSheet()
                                    }
                                    .padding(horizontal = 6.dp, vertical = 2.dp),
                                verticalArrangement = Arrangement.Center,
                            ) {
                                Text(
                                    text = summary?.title ?: state.detailStack.lastOrNull()?.title ?: "会话",
                                    fontSize = P4dTypeScale.primary,
                                    lineHeight = 22.sp,
                                    fontWeight = FontWeight.SemiBold,
                                    letterSpacing = (-0.2).sp,
                                    color = p4d.t1,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                val subLine = listOfNotNull(hostName, workspaceName).joinToString(" · ")
                                if (subLine.isNotBlank()) {
                                    Text(
                                        text = subLine,
                                        fontSize = 13.sp,
                                        lineHeight = 17.sp,
                                        color = p4d.t3,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                            }

                            // Top Bar Model Capsule (`.model-chip`) -> opens 3-Tier Model Picker
                            Box(
                                modifier = Modifier
                                    .heightIn(min = 44.dp)
                                    .clickable(role = Role.Button) {
                        showModelSheet = true
                        viewModel.refreshCapabilities(
                            hostId = state.hostId,
                            sharedWorkspaceId = state.sharedWorkspaceId,
                            forceRefresh = true,
                            showFeedbackToast = false,
                        )
                    },
                                contentAlignment = Alignment.Center,
                            ) {
                                Row(
                                    modifier = Modifier
                                        .heightIn(min = 32.dp)
                                        .widthIn(max = 132.dp)
                                        .clip(RoundedCornerShape(16.dp))
                                        .background(p4d.fill)
                                        .padding(start = 4.dp, end = 8.dp, top = 4.dp, bottom = 4.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                                ) {
                                    HarnessAvatar(
                                        harness = currentHarness,
                                        size = 24.dp,
                                        ringColor = p4d.bg,
                                    )
                                    Text(
                                        text = currentModelShort,
                                        fontSize = 13.sp,
                                        lineHeight = 17.sp,
                                        fontWeight = FontWeight.SemiBold,
                                        color = p4d.t1,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    Icon(
                                        imageVector = P4dIcons.ChevronDown,
                                        contentDescription = "切换模型",
                                        modifier = Modifier.size(14.dp),
                                        tint = p4d.t3,
                                    )
                                }
                            }

                            // Search magnifying glass button
                            P4dIconButton(
                                icon = P4dIcons.Search,
                                contentDescription = "在对话中搜索",
                                iconSize = 22.dp,
                                onClick = { searchOpen = true },
                            )
                        }
                    } else {
                        // In-Thread Search Top Bar (`.t-search`)
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 56.dp)
                                .padding(start = 12.dp, end = 6.dp, top = 4.dp, bottom = 4.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                        ) {
                            OpusSearchField(
                                value = searchQuery,
                                placeholder = "在对话中搜索",
                                focusRequester = searchFocus,
                                modifier = Modifier.weight(1f),
                                onValueChange = { searchQuery = it },
                                onClear = { searchQuery = "" },
                                onSubmit = {
                                    if (searchResult.totalCount > 0) {
                                        searchActiveIndex = searchResult.step(1).activeIndex
                                    }
                                },
                            )
                            Box(
                                modifier = Modifier
                                    .heightIn(min = 44.dp)
                                    .clip(RoundedCornerShape(10.dp))
                                    .clickable(role = Role.Button, onClick = ::exitSearch)
                                    .padding(horizontal = 8.dp, vertical = 4.dp),
                                contentAlignment = Alignment.Center,
                            ) {
                                Text(
                                    text = "取消",
                                    fontSize = P4dTypeScale.primary,
                                    fontWeight = FontWeight.Medium,
                                    color = p4d.accent,
                                )
                            }
                        }
                    }

                    // 0.5dp hairline appears ONLY after scrolling!
                    P4dHairline(
                        modifier = Modifier.alpha(if (searchOpen) 1f else headerHairlineAlpha),
                        color = p4d.sep,
                    )
                }

                // Capability warning strip if permissions failed to load
                if (state.capabilities == null && !state.capabilitiesError.isNullOrBlank()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .background(p4d.redTint)
                            .padding(horizontal = 16.dp, vertical = 8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            text = "权限配置暂不可用，受限操作已锁定",
                            modifier = Modifier.weight(1f),
                            fontSize = 13.sp,
                            color = p4d.red,
                        )
                        Text(
                            text = "重试",
                            fontSize = 13.sp,
                            fontWeight = FontWeight.SemiBold,
                            color = p4d.accent,
                            modifier = Modifier.clickable { viewModel.retryDetailCapabilities() },
                        )
                    }
                    P4dHairline(color = p4d.sep)
                }

                // Compact Sub-session Return Banner when viewing a delegated child thread
                if (state.isSubSession || state.pathLoadFailed) {
                    AncestorReturnBanner(
                        state = state,
                        onJumpToAncestor = { idx -> viewModel.navigateToAncestor(idx) },
                        onRetryPath = { viewModel.retryCurrentThreadPath() },
                        onLoadMoreAncestors = { viewModel.loadMoreAncestors() },
                        onReturnMain = {
                            if (state.detailStack.size > 1) viewModel.popToRootThread()
                            else viewModel.navigateHome()
                        },
                    )
                }

                // Top Pinned Capsule Bar (strictly 0dp footprint when pinnedOutputs is empty, `WO-209`)
                if (!searchOpen && state.pinnedOutputs.isNotEmpty()) {
                    PinnedOutputsCapsuleBar(
                        pinnedOutputs = state.pinnedOutputs,
                        isLocating = state.isLocatingPinnedOutput,
                        onTapJumpLatest = { target -> viewModel.jumpToPinnedOutput(target) },
                        onOpenSheet = { pinnedSheetOpen = true },
                    )
                }

                // ---- Transcript Reader Stream ----
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .weight(1f),
                ) {
                    when {
                        state.isLoading && entries.isEmpty() -> {
                            Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                                DeliveryLoadingMark(24)
                            }
                        }
                        entries.isEmpty() && !isRunning && state.errorMessage != null -> {
                            Box(
                                modifier = Modifier
                                    .fillMaxSize()
                                    .padding(horizontal = 24.dp),
                                contentAlignment = Alignment.Center,
                            ) {
                                InsetCard {
                                    Column(
                                        modifier = Modifier.padding(20.dp),
                                        horizontalAlignment = Alignment.CenterHorizontally,
                                        verticalArrangement = Arrangement.spacedBy(12.dp),
                                    ) {
                                        Icon(P4dIcons.Info, contentDescription = null, modifier = Modifier.size(28.dp), tint = p4d.red)
                                        Text("会话加载失败", fontSize = P4dTypeScale.nav, fontWeight = FontWeight.SemiBold, color = p4d.t1)
                                        Text(state.errorMessage.orEmpty(), fontSize = P4dTypeScale.secondary, color = p4d.t2)
                                        Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                                            OutlinedButton(onClick = { viewModel.navigateBackInDetail() }) {
                                                Text("返回", color = p4d.t1)
                                            }
                                            Button(
                                                onClick = { viewModel.openThread(state.hostId, state.threadId, state.sharedWorkspaceId) },
                                                colors = ButtonDefaults.buttonColors(containerColor = p4d.accent, contentColor = p4d.onAccent),
                                            ) {
                                                Text("重试", fontWeight = FontWeight.SemiBold)
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        entries.isEmpty() && !isRunning -> {
                            Box(Modifier.fillMaxSize().padding(horizontal = 24.dp), contentAlignment = Alignment.Center) {
                                Text(
                                    text = if (canSendMessage) "在下方发消息开始对话" else "当前为只读模式",
                                    fontSize = P4dTypeScale.primary,
                                    color = p4d.t3,
                                )
                            }
                        }
                        else -> {
                            LazyColumn(
                                modifier = Modifier.fillMaxSize(),
                                state = listState,
                                contentPadding = PaddingValues(top = 20.dp, bottom = 24.dp),
                                verticalArrangement = Arrangement.spacedBy(20.dp),
                            ) {
                                state.errorMessage?.let { err ->
                                    item("error") {
                                        Text(
                                            text = err,
                                            modifier = Modifier.padding(horizontal = 20.dp),
                                            fontSize = P4dTypeScale.secondary,
                                            color = p4d.red,
                                        )
                                    }
                                }

                                if (state.isLocatingPending) {
                                    item("locating-pending") {
                                        Row(
                                            modifier = Modifier.fillMaxWidth(),
                                            horizontalArrangement = Arrangement.Center,
                                            verticalAlignment = Alignment.CenterVertically,
                                        ) {
                                            DeliveryLoadingMark(14, p4d.accent)
                                            Text("  正在加载待处理项…", fontSize = 13.sp, color = p4d.accent)
                                        }
                                    }
                                } else if (state.pendingLocateExhausted) {
                                    item("locate-pending-more") {
                                        Row(
                                            modifier = Modifier
                                                .fillMaxWidth()
                                                .padding(horizontal = 16.dp)
                                                .clip(RoundedCornerShape(12.dp))
                                                .background(p4d.accentTint)
                                                .clickable { viewModel.continueLocatingPendingInteractions() }
                                                .padding(horizontal = 14.dp, vertical = 10.dp),
                                            verticalAlignment = Alignment.CenterVertically,
                                            horizontalArrangement = Arrangement.SpaceBetween,
                                        ) {
                                            Text("待处理项位于更早历史中", fontSize = P4dTypeScale.secondary, color = p4d.t1)
                                            Text("继续查找", fontSize = P4dTypeScale.secondary, fontWeight = FontWeight.SemiBold, color = p4d.accent)
                                        }
                                    }
                                } else if (showAnchorExhaustedBanner) {
                                    item("restore-anchor-more") {
                                        Row(
                                            modifier = Modifier
                                                .fillMaxWidth()
                                                .padding(horizontal = 16.dp)
                                                .clip(RoundedCornerShape(12.dp))
                                                .background(p4d.fill)
                                                .clickable { viewModel.continueRestoringScrollAnchor() }
                                                .padding(horizontal = 14.dp, vertical = 10.dp),
                                            verticalAlignment = Alignment.CenterVertically,
                                            horizontalArrangement = Arrangement.SpaceBetween,
                                        ) {
                                            Text("上次阅读位置位于更早历史中", fontSize = P4dTypeScale.secondary, color = p4d.t2)
                                            Text("继续定位", fontSize = P4dTypeScale.secondary, fontWeight = FontWeight.SemiBold, color = p4d.accent)
                                        }
                                    }
                                }

                                items(entries, key = { it.key }) { entry ->
                                    val entryHighlight = remember(searchOpen, searchQuery, searchUserOnly, searchResult.activeHit, entry.key) {
                                        if (!searchOpen || searchQuery.isBlank()) null
                                        else if (searchUserOnly && entry !is DisplayTranscriptEntry.User) null
                                        else {
                                            val activeOcc = searchResult.activeHit
                                                ?.takeIf { it.entryKey == entry.key }
                                                ?.occurrenceInEntry
                                            EntrySearchHighlight(query = searchQuery, activeOccurrenceInEntry = activeOcc)
                                        }
                                    }

                                    when (entry) {
                                        is DisplayTranscriptEntry.User -> {
                                            val systemNotice = remember(entry.content) {
                                                parseWorkbenchSystemNotice(entry.content)
                                            }
                                            if (systemNotice != null && entry.images.isEmpty() && entry.references.isEmpty()) {
                                                WorkbenchSystemNoticeCard(
                                                    notice = systemNotice,
                                                    onOpenChild = { targetHostId, childThreadId, childTitle ->
                                                        viewModel.openThreadFromWatchNotice(
                                                            targetHostId = targetHostId,
                                                            threadId = childThreadId,
                                                            title = childTitle,
                                                        )
                                                    },
                                                )
                                            } else {
                                                val userPinned = isMessagePinned(state.pinnedOutputs, entry.itemId, entry.seq)
                                                val userPinHighlighted = state.pinnedJumpHighlightItemId != null &&
                                                    state.pinnedJumpHighlightItemId == entry.itemId
                                                val userCanPin = canMutatePins && !state.isUpdatingPin &&
                                                    entry.itemId.isNotBlank() &&
                                                    entry.seq > 0L &&
                                                    entry.seq < PROVISIONAL_REMOTE_ITEM_SEQ_BASE
                                                UserMessageBubble(
                                                    content = entry.content,
                                                    references = entry.references,
                                                    images = entry.images,
                                                    searchHighlight = entryHighlight,
                                                    hostId = state.hostId,
                                                    sharedWorkspaceId = activeSharedWorkspaceId,
                                                    threadId = state.threadId,
                                                    canReadThread = canReadThread,
                                                    canLoadWorkspaceImages = canReadFiles && canFetchOriginal,
                                                    workspaceRootPath = workspaceRootPath,
                                                    workspaceName = workspaceName,
                                                    onOpenAttachmentImage = { att, siblings ->
                                                        viewModel.openThreadImageAttachmentViewer(att, siblings)
                                                    },
                                                    onOpenFile = if (canReadFiles || canFetchOriginal) {
                                                        { path, siblings -> viewModel.openNativeFileViewer(path, siblingPaths = siblings) }
                                                    } else null,
                                                    onOpenRemoteFile = if (canReadFiles || canFetchOriginal) {
                                                        { rawUrl, siblings -> openRemoteFileLink(rawUrl, siblings = siblings) }
                                                    } else null,
                                                    isPinned = userPinned,
                                                    canPin = userCanPin,
                                                    isPinHighlighted = userPinHighlighted,
                                                    onTogglePin = if (userCanPin) {
                                                        {
                                                            viewModel.togglePinMessage(
                                                                itemId = entry.itemId,
                                                                itemSeq = entry.seq,
                                                                rawContent = entry.content,
                                                                fallbackPreview = if (entry.images.isNotEmpty()) "图片消息" else "我的提问",
                                                            )
                                                        }
                                                    } else null,
                                                )
                                            }
                                        }
                                        is DisplayTranscriptEntry.Assistant -> {
                                            val asstPinned = isMessagePinned(state.pinnedOutputs, entry.itemId, entry.seq)
                                            val asstPinHighlighted = state.pinnedJumpHighlightItemId != null &&
                                                state.pinnedJumpHighlightItemId == entry.itemId
                                            val asstCanPin = canMutatePins && !state.isUpdatingPin &&
                                                !entry.isStreaming &&
                                                entry.itemId.isNotBlank() &&
                                                entry.seq > 0L &&
                                                entry.seq < PROVISIONAL_REMOTE_ITEM_SEQ_BASE
                                            AssistantMessageRow(
                                                content = entry.content,
                                                isStreaming = entry.isStreaming,
                                                harness = summary?.harness,
                                                modelLabel = summary?.modelId?.takeIf { it.isNotBlank() },
                                                timestamp = entry.timestamp,
                                                searchHighlight = entryHighlight,
                                                workspaceRootPath = workspaceRootPath,
                                                workspaceName = workspaceName,
                                                imageContext = markdownImageContext,
                                                canOpenFiles = canReadFiles || canFetchOriginal,
                                                onOpenFile = { path, siblings ->
                                                    viewModel.openNativeFileViewer(path, siblingPaths = siblings)
                                                },
                                                onOpenRemoteFile = { rawUrl, siblings ->
                                                    openRemoteFileLink(rawUrl, siblings = siblings)
                                                },
                                                isPinned = asstPinned,
                                                canPin = asstCanPin,
                                                isPinHighlighted = asstPinHighlighted,
                                                onTogglePin = if (asstCanPin) {
                                                    {
                                                        viewModel.togglePinMessage(
                                                            itemId = entry.itemId,
                                                            itemSeq = entry.seq,
                                                            rawContent = entry.content,
                                                            fallbackPreview = "AI 回复",
                                                        )
                                                    }
                                                } else null,
                                                onCopyToast = {
                                                    viewModel.showToast("已复制消息", P4dToastKind.Success)
                                                },
                                            )
                                        }
                                        is DisplayTranscriptEntry.ProcessGroup -> ProcessGroupView(
                                            groupKey = entry.key,
                                            records = entry.records,
                                            isRunning = isRunning && entry == entries.lastOrNull(),
                                            onOpenTool = { inspectedToolId = it.id },
                                        )
                                        is DisplayTranscriptEntry.ResolvedInteraction -> ResolvedInteractionPill(entry.item.card)
                                        is DisplayTranscriptEntry.Notice -> SystemNoticeRow(entry.content)
                                    }
                                }

                                if (!isRunning && filesState.changes.isNotEmpty() && canReadDiff) {
                                    item("changes-card") {
                                        val totalAdd = filesState.changes.sumOf { it.additions }
                                        val totalDel = filesState.changes.sumOf { it.deletions }
                                        val singleName = filesState.changes.singleOrNull()?.relativePath?.substringAfterLast('/')
                                        TurnChangesSummaryCard(
                                            fileCount = filesState.changes.size,
                                            additions = totalAdd,
                                            deletions = totalDel,
                                            singleFileName = singleName,
                                            onOpen = {
                                                filesInitialTab = 0
                                                viewModel.openFilesDrawer()
                                                showFilesSheet = true
                                            },
                                        )
                                    }
                                }

                                if (isRunning) {
                                    item("running-status") {
                                        RunningStatusRow(
                                            actionSummary = runActionSummary,
                                            startedAtMs = runStartedAt,
                                        )
                                    }
                                }
                            }
                        }
                    }

                    if (state.isLoadingOlder) {
                        DeliveryLoadingMark(
                            size = 18,
                            color = p4d.t3,
                            modifier = Modifier
                                .align(Alignment.TopCenter)
                                .padding(top = 8.dp),
                        )
                    }

                    // Scroll-to-latest pill
                    val showLatest = awayFromEnd && !following && !searchOpen
                    val latestAlpha by animateFloatAsState(if (showLatest) 1f else 0f, tween(200), label = "latest")
                    if (latestAlpha > 0f) {
                        Surface(
                            onClick = {
                                coroutine.launch {
                                    following = true
                                    val count = listState.layoutInfo.totalItemsCount
                                    if (count > 0) listState.animateScrollToItem(count - 1, SCROLL_END_OFFSET)
                                }
                            },
                            enabled = showLatest,
                            modifier = Modifier
                                .align(Alignment.BottomCenter)
                                .padding(bottom = 12.dp)
                                .size(40.dp)
                                .graphicsLayer {
                                    alpha = latestAlpha
                                    scaleX = 0.85f + 0.15f * latestAlpha
                                    scaleY = 0.85f + 0.15f * latestAlpha
                                },
                            shape = CircleShape,
                            color = p4d.elev,
                            shadowElevation = 6.dp,
                            border = BorderStroke(0.5.dp, p4d.sepStrong),
                        ) {
                            Box(contentAlignment = Alignment.Center) {
                                Icon(P4dIcons.ChevronDown, contentDescription = "回到最新消息", modifier = Modifier.size(20.dp), tint = p4d.t1)
                            }
                        }
                    }
                }

                // ---- Bottom Bar: either Telegram In-Thread Search Bar OR Compact Dock ----
                if (searchOpen) {
                    InThreadSearchBottomBar(
                        userOnly = searchUserOnly,
                        countLabel = searchResult.countLabel,
                        hasHits = searchResult.totalCount > 0,
                        onToggleUserOnly = { searchUserOnly = !searchUserOnly },
                        onPrev = {
                            if (searchResult.totalCount > 0) {
                                searchActiveIndex = searchResult.step(-1).activeIndex
                            }
                        },
                        onNext = {
                            if (searchResult.totalCount > 0) {
                                searchActiveIndex = searchResult.step(1).activeIndex
                            }
                        },
                    )
                } else {
                    OpusComposerDock(
                        text = draft,
                        attachedSkills = attachedSkills,
                        pendingAttachments = pendingAttachments,
                        attachmentError = attachmentError,
                        pendingStripState = pendingStripState,
                        queuedMessages = queuedMessages,
                        autoDequeuePaused = autoDequeuePaused,
                        enabled = canSendMessage,
                        canSteer = canSteer,
                        canStop = canStop,
                        canReadFiles = canReadFiles,
                        isRunning = isRunning,
                        isSending = state.isSending,
                        placeholder = when {
                            state.capabilities == null -> "正在校准主机权限…"
                            !canSendMessage -> "当前为只读权限"
                            isRunning -> "运行中，发送将加入排队…"
                            else -> "给 $currentModelShort 发消息"
                        },
                        onTextChange = { viewModel.updateDraft(state.hostId, state.threadId, it) },
                        onAddSkill = { sk ->
                            if (sk !in attachedSkills) attachedSkills = attachedSkills + sk
                            else viewModel.showToast("$sk 已添加")
                        },
                        onRemoveSkill = { sk -> attachedSkills = attachedSkills - sk },
                        onSteerQueued = { msgId ->
                            following = true
                            viewModel.steerQueuedMessage(msgId)
                        },
                        onRemoveQueued = { msgId -> viewModel.removeQueuedMessage(msgId) },
                        onEditQueued = { msgId ->
                            val popped = viewModel.popQueuedMessageForEdit(msgId)
                            if (popped != null && popped.skills.isNotEmpty()) {
                                attachedSkills = (attachedSkills + popped.skills).distinct()
                            }
                        },
                        onPickImage = {
                            imagePickerLauncher.launch(
                                PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly)
                            )
                        },
                        onPickFile = {
                            filePickerLauncher.launch(arrayOf("*/*"))
                        },
                        onRemoveAttachment = { localId ->
                            viewModel.removePendingAttachment(state.hostId, state.threadId, localId)
                        },
                        onDismissAttachmentError = {
                            viewModel.dismissComposerAttachmentError(state.hostId, state.threadId)
                        },
                        onOpenPendingSheet = {
                            if (pendingCards.isNotEmpty() || pendingProposals.isNotEmpty()) pendingSheetOpen = true
                            else viewModel.continueLocatingPendingInteractions()
                        },
                        onOpenFiles = {
                            filesInitialTab = 1
                            viewModel.openFilesDrawer()
                            showFilesSheet = true
                        },
                        onOpenControls = { showControlsSheet = true },
                        onOpenExpandedWriter = { writerOpen = true },
                        onSend = ::sendCurrentMessage,
                        onStop = { viewModel.stopCurrentThread() },
                    )
                }
            }

            // Fullscreen Expanded Markdown Writer Overlay (zero-loss bidirectional draft & skill sync)
            FullscreenMarkdownWriterOverlay(
                visible = writerOpen,
                draftText = draft,
                attachedSkills = attachedSkills,
                pendingAttachments = pendingAttachments,
                harness = currentHarness,
                modelDisplayLabel = writerModelLabel,
                isRunning = isRunning,
                canSend = canSendMessage && (isRunning || !state.isSending),
                onDraftChange = { viewModel.updateDraft(state.hostId, state.threadId, it) },
                onAddSkill = { sk ->
                    if (sk !in attachedSkills) attachedSkills = attachedSkills + sk
                    else viewModel.showToast("$sk 已添加")
                },
                onRemoveSkill = { sk -> attachedSkills = attachedSkills - sk },
                onRemoveAttachment = { localId ->
                    viewModel.removePendingAttachment(state.hostId, state.threadId, localId)
                },
                onOpenModelPicker = {
                    showModelSheet = true
                    viewModel.refreshCapabilities(
                        hostId = state.hostId,
                        sharedWorkspaceId = state.sharedWorkspaceId,
                        forceRefresh = true,
                        showFeedbackToast = false,
                    )
                },
                onSend = ::sendCurrentMessage,
                onCollapse = { writerOpen = false },
            )
        }

        // ---- Secondary Sheets & Overlays ----

        if (pinnedSheetOpen) {
            PinnedOutputsBottomSheet(
                pinnedOutputs = state.pinnedOutputs,
                canMutatePins = canMutatePins,
                isUpdating = state.isUpdatingPin,
                onJump = { target -> viewModel.jumpToPinnedOutput(target) },
                onUnpin = { itemId -> viewModel.unpinMessage(itemId) },
                onClearAll = { viewModel.clearPinnedOutputs() },
                dismiss = { pinnedSheetOpen = false },
            )
        }

        if (pendingSheetOpen && (pendingCards.isNotEmpty() || pendingProposals.isNotEmpty())) {
            PendingInteractionBottomSheet(
                pendingApprovals = pendingApprovals,
                pendingQuestions = pendingQuestions,
                pendingProposals = pendingProposals,
                resolvingInteractionId = state.isResolvingInteractionId,
                resolvingProposalId = state.isResolvingProposalId,
                canResolveApproval = canResolveApproval,
                canAnswerQuestion = canAnswerQuestion,
                onResolveApproval = { id, approved, forSession ->
                    viewModel.resolveApproval(id, approved, forSession)
                },
                onResolveSingleQuestion = { id, opts, freeText, cancel ->
                    viewModel.resolveSingleQuestion(id, opts, freeText, cancel)
                },
                onResolveMultiQuestion = { id, answers, cancel ->
                    viewModel.resolveMultiQuestion(id, answers, cancel)
                },
                onApproveFactProposal = { proposalId, scope, topicKey, factKind, content ->
                    viewModel.resolveContextProposalApproveFact(
                        proposalId = proposalId,
                        scope = scope,
                        topicKey = topicKey,
                        factKind = factKind,
                        content = content,
                    )
                },
                onApproveCredentialGuideProposal = { proposalId, alias, purpose, allowedActions, usageHint, requireApproval ->
                    viewModel.resolveContextProposalApproveCredentialGuide(
                        proposalId = proposalId,
                        alias = alias,
                        purpose = purpose,
                        allowedActions = allowedActions,
                        usageHint = usageHint,
                        requireApproval = requireApproval,
                    )
                },
                onIgnoreProposal = { proposalId ->
                    viewModel.resolveContextProposalIgnore(proposalId)
                },
                onCollapse = { pendingSheetOpen = false },
            )
        }

        if (showModelSheet) {
            ThreeTierModelPickerSheet(
                capabilities = state.capabilities,
                currentHarness = summary?.harness,
                currentModel = summary?.modelId,
                currentThinking = summary?.thinkingLevel,
                canChangeConfig = canChangeConfig,
                isRefreshingCapabilities = state.isRefreshingCapabilities,
                onRefreshCapabilities = {
                    viewModel.refreshCapabilities(
                        hostId = state.hostId,
                        sharedWorkspaceId = state.sharedWorkspaceId,
                        forceRefresh = true,
                        showFeedbackToast = true,
                    )
                },
                onApplySelection = { harnessId, modelId, thinking ->
                    val currentNorm = normalizeHarnessKey(summary?.harness)
                    if (harnessId == currentNorm || summary?.harness.isNullOrBlank()) {
                        viewModel.updateThreadConfig(modelId, thinking)
                    } else {
                        viewModel.showToast("已切换预览至 $harnessId · $modelId（新建会话可切换 Harness）")
                    }
                },
                onDismiss = { showModelSheet = false },
            )
        }

        if (showControlsSheet) {
            ConversationControlsSheet(
                isRunning = isRunning,
                canStop = canStop,
                canReadFiles = canReadFiles,
                canReadDiff = canReadDiff,
                onStop = { viewModel.stopCurrentThread() },
                onOpenChanges = {
                    filesInitialTab = 0
                    viewModel.openFilesDrawer()
                    showFilesSheet = true
                },
                onOpenFiles = {
                    filesInitialTab = 1
                    viewModel.openFilesDrawer()
                    showFilesSheet = true
                },
                onDismiss = { showControlsSheet = false },
            )
        }

        if (showFilesSheet) {
            FilesAndChangesSheet(
                filesState = filesState,
                initialTab = filesInitialTab,
                canReadFiles = canReadFiles,
                canReadDiff = canReadDiff,
                onLoadDir = { viewModel.loadFilesDir(it) },
                onOpenFileViewer = { path, siblings ->
                    viewModel.openNativeFileViewer(path, siblingPaths = siblings)
                },
                onRefreshChanges = { viewModel.loadThreadChanges() },
                onDismiss = { showFilesSheet = false },
            )
        }

        inspectedTool?.let { record ->
            ToolDetailSheet(
                record = record,
                canReadFiles = canReadFiles || canFetchOriginal,
                onOpenFile = { path ->
                    inspectedToolId = null
                    viewModel.openNativeFileViewer(path)
                },
                dismiss = { inspectedToolId = null },
            )
        }

        if (subSessionsState.isOpen) {
            val rootSummary = state.rootRollup?.summary ?: summary
            val rootSub = listOfNotNull(
                rootSummary?.harness?.let(::harnessDisplayName),
                rootSummary?.modelId?.takeIf { it.isNotBlank() },
            ).joinToString(" · ")
            SubSessionsSheet(
                state = subSessionsState,
                filesState = filesState,
                activeThreadId = state.threadId,
                rootSummarySubtitle = rootSub,
                workspaces = homeState.workspaces,
                canReadFiles = canReadFiles || canFetchOriginal,
                onSelectFilter = { viewModel.setSubSessionFilterMode(it) },
                onToggleExpand = { viewModel.toggleSubSessionParentExpanded(it) },
                onLoadMore = { viewModel.loadMoreSubSessionChildren(it) },
                onLoadMoreAutomation = { viewModel.loadMoreAutomationSessionsForSheet() },
                onLoadMoreLegacy = { viewModel.loadMoreLegacySubSessions() },
                onRefresh = { viewModel.refreshOpenSubSessions() },
                onOpenRoot = {
                    viewModel.closeSubSessionsSheet()
                    viewModel.popToRootThread()
                },
                onOpenChild = { row, path -> viewModel.openChildFromSubSessionsSheet(row, path) },
                onOpenFile = { path ->
                    viewModel.openNativeFileViewer(path, siblingPaths = filesState.changes.map { it.relativePath })
                },
                onOpenFullFilesDrawer = {
                    filesInitialTab = 1
                    viewModel.openFilesDrawer()
                    showFilesSheet = true
                },
                onDismiss = { viewModel.closeSubSessionsSheet() },
            )
        }

        if (fileViewerState.isOpen) {
            NativeFileViewerOverlay(
                state = fileViewerState,
                canFetchOriginal = canFetchOriginal,
                onSwitchFile = { path ->
                    viewModel.openNativeFileViewer(path, siblingPaths = fileViewerState.siblingPaths)
                },
                onOpenRemoteFile = { rawUrl, baseFilePath ->
                    openRemoteFileLink(
                        rawUrl = rawUrl,
                        siblings = fileViewerState.siblingPaths,
                        baseFilePath = baseFilePath,
                    )
                },
                onRetryOriginal = {
                    viewModel.openNativeFileViewer(
                        relativePath = fileViewerState.relativePath,
                        forceRefresh = true,
                        preferFullOriginal = fileViewerState.cachedFile != null,
                        siblingPaths = fileViewerState.siblingPaths,
                    )
                },
                onFetchFullOriginal = { viewModel.fetchFullOriginalForCurrentViewer() },
                onExpandTextPreview = { viewModel.expandTextPreviewInViewer() },
                onLoadTextFallback = { viewModel.loadLegacyTextPreviewInViewer() },
                onCancelLoad = { viewModel.cancelFileViewerLoad() },
                onSaveDownloadsApi29Plus = { viewModel.saveCurrentViewerFileToDownloadsApi29Plus() },
                onSaveImageToGallery = { viewModel.saveCurrentViewerImageToGallery() },
                onPrepareSafExport = { viewModel.prepareSafExport() },
                onClearPendingSafExport = { viewModel.clearPendingSafExport() },
                onSaveSafUri = { uri -> viewModel.saveCurrentViewerFileToSafUri(uri) },
                onOpenWithSystem = { viewModel.openCurrentViewerFileExternally(shareMode = false) },
                onShareFile = { viewModel.openCurrentViewerFileExternally(shareMode = true) },
                onCopyToast = { msg -> viewModel.showToast(msg, P4dToastKind.Success) },
                onClose = { viewModel.closeFileViewer() },
            )
        }
    }
}

/**
 * 1:1 with `.searchbar` in `wo188-mobile-redesign-opus.html`:
 * Replaces bottom composer dock while in-thread search is active:
 * `仅我的提问` pill toggle | hit counter (`cur / total`) | `↑` & `↓` 44dp step buttons.
 */
@Composable
private fun InThreadSearchBottomBar(
    userOnly: Boolean,
    countLabel: String,
    hasHits: Boolean,
    onToggleUserOnly: () -> Unit,
    onPrev: () -> Unit,
    onNext: () -> Unit,
) {
    val p4d = p4dColors()
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .background(p4d.bar)
            .windowInsetsPadding(WindowInsets.navigationBars.union(WindowInsets.ime)),
    ) {
        P4dHairline(color = p4d.sep)
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .height(52.dp)
                .padding(start = 8.dp, end = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Row(
                modifier = Modifier
                    .height(36.dp)
                    .clip(RoundedCornerShape(18.dp))
                    .background(if (userOnly) p4d.accentTint else androidx.compose.ui.graphics.Color.Transparent)
                    .clickable(role = Role.Switch, onClick = onToggleUserOnly)
                    .padding(start = 8.dp, end = 12.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Icon(
                    imageVector = P4dIcons.Person,
                    contentDescription = null,
                    modifier = Modifier.size(18.dp),
                    tint = if (userOnly) p4d.accent else p4d.t2,
                )
                Text(
                    text = "仅我的提问",
                    fontSize = P4dTypeScale.secondary,
                    fontWeight = FontWeight.Medium,
                    color = if (userOnly) p4d.accent else p4d.t2,
                )
            }

            Text(
                text = countLabel,
                modifier = Modifier
                    .weight(1f)
                    .padding(end = 6.dp),
                textAlign = androidx.compose.ui.text.style.TextAlign.End,
                fontSize = P4dTypeScale.secondary,
                color = p4d.t2,
                style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
            )

            P4dIconButton(
                icon = P4dIcons.ChevronUp,
                contentDescription = "上一个",
                enabled = hasHits,
                iconSize = 22.dp,
                onClick = onPrev,
            )
            P4dIconButton(
                icon = P4dIcons.ChevronDown,
                contentDescription = "下一个",
                enabled = hasHits,
                iconSize = 22.dp,
                onClick = onNext,
            )
        }
    }
}

/** Clean Opus sub-session ancestry bar (zero unicode symbols; uses vector `P4dIcons.Branch`). */
@Composable
private fun AncestorReturnBanner(
    state: ThreadDetailUiState,
    onJumpToAncestor: (Int) -> Unit,
    onRetryPath: () -> Unit,
    onLoadMoreAncestors: () -> Unit,
    onReturnMain: () -> Unit,
) {
    val p4d = p4dColors()
    val stack = state.detailStack
    val returnLabel = when {
        state.pathLoadFailed && stack.size <= 1 -> "重试路径"
        state.pathComplete && stack.size > 1 -> "返回主会话"
        !state.pathComplete && stack.size > 1 -> "返回上级"
        else -> "返回列表"
    }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .background(p4d.accentTint),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 14.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Icon(P4dIcons.Branch, contentDescription = null, modifier = Modifier.size(16.dp), tint = p4d.accent)
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                if (stack.size > 1) {
                    Row(
                        modifier = Modifier.horizontalScroll(rememberScrollState()),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        stack.forEachIndexed { idx, node ->
                            val isCurrent = idx == stack.lastIndex
                            Text(
                                text = node.title?.takeIf { it.isNotBlank() } ?: if (idx == 0) "主会话" else "子会话",
                                fontSize = 13.sp,
                                fontWeight = if (isCurrent) FontWeight.SemiBold else FontWeight.Normal,
                                color = if (isCurrent) p4d.t1 else p4d.t2,
                                maxLines = 1,
                                modifier = Modifier.clickable(enabled = !isCurrent) { onJumpToAncestor(idx) },
                            )
                            if (!isCurrent) {
                                Icon(P4dIcons.ChevronRight, contentDescription = null, modifier = Modifier.size(12.dp), tint = p4d.t3)
                            }
                        }
                    }
                } else {
                    Text(
                        text = if (state.pathLoadFailed) "层级路径加载失败" else "子会话视图",
                        fontSize = 13.sp,
                        fontWeight = FontWeight.Medium,
                        color = p4d.accent,
                    )
                }
                if (state.pathTruncatedAtLimit) {
                    Text(
                        text = "向上续查更早层级",
                        fontSize = 12.sp,
                        color = p4d.accent,
                        modifier = Modifier.clickable(onClick = onLoadMoreAncestors),
                    )
                }
            }
            Box(
                modifier = Modifier
                    .height(28.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(p4d.accent)
                    .clickable(role = Role.Button, onClick = if (state.pathLoadFailed && stack.size <= 1) onRetryPath else onReturnMain)
                    .padding(horizontal = 10.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = returnLabel,
                    fontSize = 12.sp,
                    fontWeight = FontWeight.SemiBold,
                    color = p4d.onAccent,
                )
            }
        }
        P4dHairline(color = p4d.sep)
    }
}

internal fun resolveLiveToolCallRecord(
    items: List<SequencedTranscriptItem>,
    toolId: String?,
): ToolCallRecord? {
    if (toolId.isNullOrBlank()) return null
    return items.lastOrNull {
        val item = it.item
        item is TranscriptItem.ToolCall && item.record.id == toolId
    }?.let { (it.item as TranscriptItem.ToolCall).record }
}
