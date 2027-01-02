@file:OptIn(
    androidx.compose.material3.ExperimentalMaterial3Api::class,
    androidx.compose.foundation.ExperimentalFoundationApi::class,
)

package com.pocket4d.mobile.ui

import androidx.activity.compose.BackHandler
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.CubicBezierEasing
import androidx.compose.animation.core.Spring
import androidx.compose.animation.core.animateDpAsState
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.shrinkVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.layout.positionInParent
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.AppUpdateUiState
import com.pocket4d.mobile.HomeBoardScope
import com.pocket4d.mobile.HomeScrollAnchor
import com.pocket4d.mobile.HomeUiState
import com.pocket4d.mobile.P4dViewModel
import com.pocket4d.mobile.SubSessionChildrenPage
import com.pocket4d.mobile.data.HostConnectionStatus
import com.pocket4d.mobile.data.P4dThemePreference
import com.pocket4d.mobile.data.PairedHostRecord
import com.pocket4d.mobile.data.RemoteThreadIndexRow
import com.pocket4d.mobile.data.RemoteThreadSummary
import com.pocket4d.mobile.data.ThreadRunState
import com.pocket4d.mobile.ui.theme.P4dSpace
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors
import com.pocket4d.mobile.ui.theme.p4dIsDark
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

private val OpusEaseCurve = CubicBezierEasing(0.32f, 0.72f, 0f, 1f)

private data class FolderTabSpec(
    val id: String,
    val label: String,
    val badgeCount: Int = 0,
    val badgeExact: Boolean = true,
)

@Composable
fun HomeScreen(viewModel: P4dViewModel) {
    val hosts by viewModel.hosts.collectAsState()
    val selectedHostId by viewModel.selectedHostId.collectAsState()
    val hostStatuses by viewModel.hostStatuses.collectAsState()
    val homeState by viewModel.homeState.collectAsState()
    val activeTab by viewModel.activeHomeTab.collectAsState()
    val pinnedIds by viewModel.pinnedThreadIds.collectAsState()
    val archivedIds by viewModel.archivedThreadIds.collectAsState()
    val manualUnreadIds by viewModel.manualUnreadThreadIds.collectAsState()
    val manualReadIds by viewModel.manualReadThreadIds.collectAsState()
    val inlineSubSessions by viewModel.inlineSubSessions.collectAsState()
    val subSessionsState by viewModel.subSessionsState.collectAsState()
    val filesState by viewModel.filesState.collectAsState()
    val themePref by viewModel.themePreference.collectAsState()
    val updateSource by viewModel.updateSource.collectAsState()
    val appUpdateState by viewModel.appUpdateState.collectAsState()
    val context = LocalContext.current

    val currentHost = hosts.firstOrNull { it.hostId == selectedHostId } ?: hosts.firstOrNull()
    val currentStatus = currentHost?.let { hostStatuses[it.hostId] }
    val hasAppUpdate = appUpdateState is AppUpdateUiState.Available ||
        appUpdateState is AppUpdateUiState.ReadyToInstall

    var showNewSessionSheet by remember { mutableStateOf(false) }

    val p4d = p4dColors()
    val isDark = p4dIsDark()

    BackHandler(activeTab != P4dHomeTab.Sessions) {
        viewModel.selectHomeTab(P4dHomeTab.Sessions)
    }

    Scaffold(
        containerColor = if (activeTab == P4dHomeTab.Hosts) p4d.bgGrouped else p4d.bg,
        contentWindowInsets = WindowInsets(0),
        bottomBar = {
            HomeTabBar(
                selection = activeTab,
                attentionCount = homeState.attentionThreadCount,
                attentionCountIsExact = homeState.attentionCountIsExact,
                hasAppUpdate = hasAppUpdate,
                onSelect = { viewModel.selectHomeTab(it) },
                onOpenReader = { viewModel.openLatestReadableThread() },
            )
        },
    ) { insets ->
        Box(
            modifier = Modifier
                .fillMaxSize()
                .padding(bottom = insets.calculateBottomPadding())
                .consumeWindowInsets(insets),
        ) {
            when (activeTab) {
                P4dHomeTab.Hosts -> ComputersTabScreen(
                    hosts = hosts,
                    selectedHostId = selectedHostId,
                    hostStatuses = hostStatuses,
                    capabilities = homeState.capabilities,
                    themePreference = themePref,
                    currentAppVersion = viewModel.currentAppVersion,
                    updateSource = updateSource,
                    appUpdateState = appUpdateState,
                    onSelectTheme = { viewModel.setThemePreference(it) },
                    onSelectUpdateSource = { viewModel.setUpdateSource(it) },
                    onSelectHost = { viewModel.selectHost(it) },
                    onReconnectHost = { viewModel.reconnectHost(it) },
                    onRemoveHost = { viewModel.removeHost(it) },
                    onAddHost = { viewModel.openPairing() },
                    onCheckForUpdate = { viewModel.checkForAppUpdate(manual = true) },
                    onDownloadUpdate = { viewModel.startAppUpdateDownload(it) },
                    onCancelUpdateDownload = { viewModel.cancelAppUpdateDownload() },
                    onInstallUpdate = { viewModel.installReadyApk(context) },
                    onRetryUpdate = { viewModel.retryAppUpdate() },
                )
                else -> TelegramSessionsPage(
                    hosts = hosts,
                    currentHost = currentHost,
                    currentStatus = currentStatus,
                    homeState = homeState,
                    isDark = isDark,
                    initialScrollAnchor = remember { viewModel.getHomeScrollAnchor() },
                    pinnedIds = pinnedIds,
                    archivedIds = archivedIds,
                    manualUnreadIds = manualUnreadIds,
                    manualReadIds = manualReadIds,
                    inlineSubSessions = inlineSubSessions,
                    isPinned = { hId, tId -> viewModel.isThreadPinned(hId, tId) },
                    onToggleTheme = {
                        viewModel.setThemePreference(if (isDark) P4dThemePreference.LIGHT else P4dThemePreference.DARK)
                    },
                    onSelectHost = { viewModel.selectHost(it) },
                    onSelectBoardScope = { viewModel.selectHomeBoardScope(it) },
                    onSaveScrollAnchor = { tid, idx, off -> viewModel.saveHomeScrollAnchor(tid, idx, off) },
                    onNotifyUserScrolled = { viewModel.notifyHomeUserScrolled() },
                    onClearHomeAnchorTarget = { viewModel.clearHomeAnchorTarget() },
                    onFlushScrollAnchor = { viewModel.flushPersistedScrollAnchors() },
                    onRefresh = { viewModel.refreshHome() },
                    onLoadMore = { viewModel.loadMoreHomeThreads() },
                    onRefreshAttention = { viewModel.refreshAttentionList() },
                    onLoadMoreAttention = { viewModel.loadMoreAttentionThreads() },
                    onReconnect = { currentHost?.let { viewModel.reconnectHost(it.hostId) } },
                    onTogglePin = { hId, tId -> viewModel.togglePinThread(hId, tId) },
                    onToggleRead = { hId, tId, unread -> viewModel.toggleThreadReadState(hId, tId, unread) },
                    onArchive = { hId, tId -> viewModel.archiveThread(hId, tId) },
                    onLoadInlineChildren = { hId, tid, wsId -> viewModel.loadInlineSubSessions(hId, tid, wsId) },
                    onOpenSubSheetForRow = { row -> viewModel.openSubSessionsSheetForRow(row) },
                    onOpenNewSession = {
                        showNewSessionSheet = true
                        viewModel.refreshCapabilities(
                            hostId = currentHost?.hostId,
                            sharedWorkspaceId = homeState.selectedWorkspaceId,
                            forceRefresh = true,
                            showFeedbackToast = false,
                        )
                    },
                    onOpenThread = { thread ->
                        viewModel.markThreadReadOnOpen(thread.hostId, thread.threadId)
                        viewModel.openThread(thread.hostId, thread.threadId, thread.sharedWorkspaceId, thread.title)
                    },
                )
            }
        }
    }

    if (showNewSessionSheet) {
        NewSessionSheet(
            workspaces = homeState.workspaces,
            initialWorkspaceId = homeState.selectedWorkspaceId,
            capabilities = homeState.capabilities,
            isCreating = homeState.isCreatingThread,
            isRefreshingCapabilities = homeState.isRefreshingCapabilities,
            errorMessage = homeState.errorMessage,
            onRefreshCapabilities = { wsId ->
                viewModel.refreshCapabilities(
                    hostId = currentHost?.hostId,
                    sharedWorkspaceId = wsId.takeIf { it.isNotBlank() } ?: homeState.selectedWorkspaceId,
                    forceRefresh = true,
                    showFeedbackToast = true,
                )
            },
            onDismiss = { showNewSessionSheet = false },
            onCreate = { wsId, harness, modelId, thinking, prompt ->
                showNewSessionSheet = false
                viewModel.createThread(wsId, harness, modelId, thinking, prompt)
            },
        )
    }

    if (subSessionsState.isOpen) {
        SubSessionsSheet(
            state = subSessionsState,
            filesState = filesState,
            activeThreadId = "",
            rootSummarySubtitle = "",
            workspaces = homeState.workspaces,
            onSelectFilter = { viewModel.setSubSessionFilterMode(it) },
            onToggleExpand = { viewModel.toggleSubSessionParentExpanded(it) },
            onLoadMore = { viewModel.loadMoreSubSessionChildren(it) },
            onLoadMoreAutomation = { viewModel.loadMoreAutomationSessionsForSheet() },
            onLoadMoreLegacy = { viewModel.loadMoreLegacySubSessions() },
            onRefresh = { viewModel.refreshOpenSubSessions() },
            onOpenRoot = {
                viewModel.closeSubSessionsSheet()
                viewModel.openThread(
                    subSessionsState.rootHostId,
                    subSessionsState.rootThreadId,
                    subSessionsState.rootWorkspaceId,
                    subSessionsState.rootTitle,
                )
            },
            onOpenChild = { row, _ ->
                viewModel.closeSubSessionsSheet()
                viewModel.openThread(
                    row.summary.hostId,
                    row.summary.threadId,
                    row.summary.sharedWorkspaceId,
                    row.summary.title,
                )
            },
            onOpenFile = { _ -> },
            onDismiss = { viewModel.closeSubSessionsSheet() },
        )
    }
}

@Composable
private fun TelegramSessionsPage(
    hosts: List<PairedHostRecord>,
    currentHost: PairedHostRecord?,
    currentStatus: HostConnectionStatus?,
    homeState: HomeUiState,
    isDark: Boolean,
    initialScrollAnchor: HomeScrollAnchor,
    pinnedIds: Set<String>,
    archivedIds: Set<String>,
    manualUnreadIds: Set<String>,
    manualReadIds: Set<String>,
    inlineSubSessions: Map<String, SubSessionChildrenPage>,
    isPinned: (hostId: String, threadId: String) -> Boolean,
    onToggleTheme: () -> Unit,
    onSelectHost: (String) -> Unit,
    onSelectBoardScope: (HomeBoardScope) -> Unit,
    onSaveScrollAnchor: (String?, Int, Int) -> Unit,
    onNotifyUserScrolled: () -> Unit,
    onClearHomeAnchorTarget: () -> Unit,
    onFlushScrollAnchor: () -> Unit,
    onRefresh: () -> Unit,
    onLoadMore: () -> Unit,
    onRefreshAttention: () -> Unit,
    onLoadMoreAttention: () -> Unit,
    onReconnect: () -> Unit,
    onTogglePin: (hostId: String, threadId: String) -> Unit,
    onToggleRead: (hostId: String, threadId: String, currentlyUnread: Boolean) -> Unit,
    onArchive: (hostId: String, threadId: String) -> Unit,
    onLoadInlineChildren: (hostId: String, threadId: String, wsId: String?) -> Unit,
    onOpenSubSheetForRow: (RemoteThreadIndexRow) -> Unit,
    onOpenNewSession: () -> Unit,
    onOpenThread: (RemoteThreadSummary) -> Unit,
) {
    val p4d = p4dColors()
    val scope = rememberCoroutineScope()
    val focusManager = LocalFocusManager.current
    val searchFocus = remember { FocusRequester() }

    var searchOpen by remember { mutableStateOf(false) }
    var searchQuery by remember { mutableStateOf("") }
    var revealedKey by remember { mutableStateOf<String?>(null) }
    var expandedSubIds by remember { mutableStateOf(setOf<String>()) }
    var pulled by remember { mutableStateOf(false) }
    var fabTucked by remember { mutableStateOf(false) }

    val boardScope = homeState.boardScope
    var activeFolderId by remember {
        mutableStateOf(
            when (boardScope) {
                HomeBoardScope.ATTENTION -> "pending"
                else -> "all"
            }
        )
    }
    LaunchedEffect(boardScope) {
        if (boardScope == HomeBoardScope.ATTENTION) {
            activeFolderId = "pending"
        } else if (activeFolderId == "pending") {
            activeFolderId = "all"
        }
    }

    LaunchedEffect(pulled, homeState.isRefreshing, homeState.attentionIsLoading) {
        if (pulled && !homeState.isRefreshing && !homeState.attentionIsLoading) pulled = false
    }

    LaunchedEffect(searchOpen) {
        if (searchOpen) {
            delay(120)
            runCatching { searchFocus.requestFocus() }
        } else {
            focusManager.clearFocus()
        }
    }

    val listState = rememberLazyListState(
        initialFirstVisibleItemIndex = initialScrollAnchor.firstVisibleIndex,
        initialFirstVisibleItemScrollOffset = initialScrollAnchor.firstVisibleOffset,
    )

    DisposableEffect(Unit) {
        onDispose { onFlushScrollAnchor() }
    }

    // Build Telegram Folder Tabs: 全部 · [Paired Hosts...] · 待处理
    val totalActiveUnread = remember(homeState.mainRows, archivedIds, manualUnreadIds, manualReadIds) {
        homeState.mainRows.count { row ->
            val key = "${row.summary.hostId}:${row.summary.threadId}"
            if (key in archivedIds) false
            else computeUnreadCount(row, manualUnreadIds, manualReadIds) > 0
        }
    }
    val folderTabs = remember(hosts, totalActiveUnread, homeState.attentionThreadCount, homeState.attentionCountIsExact, currentHost?.hostId) {
        buildList {
            add(FolderTabSpec(id = "all", label = "全部", badgeCount = totalActiveUnread))
            hosts.forEach { host ->
                val badge = if (host.hostId == currentHost?.hostId) totalActiveUnread else 0
                add(FolderTabSpec(id = "host:${host.hostId}", label = host.displayName, badgeCount = badge))
            }
            add(
                FolderTabSpec(
                    id = "pending",
                    label = "待处理",
                    badgeCount = homeState.attentionThreadCount,
                    badgeExact = homeState.attentionCountIsExact,
                )
            )
        }
    }

    val rawRows = when (boardScope) {
        HomeBoardScope.ATTENTION -> homeState.attentionRows
        else -> homeState.indexRows
    }

    // Filter out archived rows, apply inline search query, sort pinned rows directly to top!
    val visibleRows = remember(rawRows, archivedIds, pinnedIds, searchQuery) {
        val q = searchQuery.trim().lowercase()
        rawRows
            .filterNot { "${it.summary.hostId}:${it.summary.threadId}" in archivedIds }
            .filter { row ->
                if (q.isEmpty()) true
                else {
                    val s = row.summary
                    s.title.lowercase().contains(q) ||
                        s.harness.lowercase().contains(q) ||
                        s.state.label().lowercase().contains(q) ||
                        (s.modelId?.lowercase()?.contains(q) == true) ||
                        row.pendingInteractions.any { it.summary.lowercase().contains(q) }
                }
            }
            .sortedWith(
                compareByDescending<RemoteThreadIndexRow> { isPinned(it.summary.hostId, it.summary.threadId) }
            )
    }

    val isScopeLoading = if (boardScope == HomeBoardScope.ATTENTION) homeState.attentionIsLoading else homeState.isRefreshing
    val scopeError = if (boardScope == HomeBoardScope.ATTENTION) homeState.attentionError else homeState.errorMessage
    val scopeHasMore = if (boardScope == HomeBoardScope.ATTENTION) homeState.attentionHasMore else homeState.hasMore
    val scopeIsLoadingMore = if (boardScope == HomeBoardScope.ATTENTION) homeState.attentionIsLoadingMore else homeState.isLoadingMore
    val hostDisconnected = currentHost != null && currentStatus != null && !currentStatus.connected
    val canCreateSession = homeState.capabilities?.canCreateAndSend == true && homeState.workspaces.isNotEmpty()

    val latestHomeState by rememberUpdatedState(homeState)
    val latestVisibleRows by rememberUpdatedState(visibleRows)
    val latestIsScopeLoading by rememberUpdatedState(isScopeLoading)

    // Scroll-driven FAB auto-hide + swipe auto-close + scroll anchor preservation
    LaunchedEffect(listState) {
        var lastIndex = listState.firstVisibleItemIndex
        var lastOffset = listState.firstVisibleItemScrollOffset
        snapshotFlow {
            val cur = latestHomeState
            val hasPendingTarget = cur.pendingAnchorThreadId != null || cur.pendingAnchorIndex != null
            val coldOrExplicitRestoring = cur.isRestoringAnchor ||
                (hasPendingTarget && !cur.pendingAnchorIsBackgroundAdjust)
            val anyRestoring = cur.isRestoringAnchor || hasPendingTarget
            listOf(
                listState.firstVisibleItemIndex,
                listState.firstVisibleItemScrollOffset,
                listState.isScrollInProgress,
                latestIsScopeLoading,
                anyRestoring,
                coldOrExplicitRestoring,
            )
        }.collect { snap ->
            val idx = snap[0] as Int
            val off = snap[1] as Int
            val dragging = snap[2] as Boolean
            val loading = snap[3] as Boolean
            val anyRestoring = snap[4] as Boolean
            val coldOrExplicitRestoring = snap[5] as Boolean

            val scrollingDown = idx > lastIndex || (idx == lastIndex && off > lastOffset + 12)
            val scrollingUp = idx < lastIndex || (idx == lastIndex && off < lastOffset - 12)
            if (idx == 0 && off < 24) {
                fabTucked = false
            } else if (scrollingDown && (idx > 0 || off > 80)) {
                fabTucked = true
            } else if (scrollingUp) {
                fabTucked = false
            }

            if (dragging || idx != lastIndex || off != lastOffset) {
                revealedKey = null
            }
            if (!coldOrExplicitRestoring && dragging) {
                onNotifyUserScrolled()
            }
            lastIndex = idx
            lastOffset = off

            if (anyRestoring || loading || latestVisibleRows.isEmpty()) return@collect
            val anchorThreadId = latestVisibleRows.getOrNull(idx)?.summary?.threadId
            onSaveScrollAnchor(anchorThreadId, idx, off)
        }
    }

    LaunchedEffect(
        homeState.isRestoringAnchor,
        homeState.pendingAnchorThreadId,
        homeState.pendingAnchorIndex,
        homeState.pendingAnchorOffset,
        homeState.pendingAnchorIsBackgroundAdjust,
        isScopeLoading,
        visibleRows.size,
    ) {
        val targetThreadId = homeState.pendingAnchorThreadId
        val targetIndex = homeState.pendingAnchorIndex
        if (homeState.isRestoringAnchor || isScopeLoading || (targetThreadId == null && targetIndex == null)) {
            return@LaunchedEffect
        }
        if (homeState.pendingAnchorIsBackgroundAdjust && listState.isScrollInProgress) {
            onClearHomeAnchorTarget()
            return@LaunchedEffect
        }
        if (visibleRows.isEmpty()) {
            onClearHomeAnchorTarget()
            return@LaunchedEffect
        }
        val byThreadIdx = targetThreadId?.let { tid ->
            visibleRows.indexOfFirst { it.summary.threadId == tid }.takeIf { it >= 0 }
        }
        val resolvedIdx = byThreadIdx ?: (targetIndex ?: 0).coerceIn(0, visibleRows.lastIndex)
        listState.scrollToItem(resolvedIdx, homeState.pendingAnchorOffset.coerceAtLeast(0))
        onClearHomeAnchorTarget()
    }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(p4d.bg),
    ) {
        Column(modifier = Modifier.fillMaxSize()) {
            // Minimal Opus Header (`s-head`: 28sp Display Title + Theme Toggle + Search Toggle)
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(p4d.bg)
                    .statusBarsPadding(),
            ) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(52.dp)
                        .padding(start = 20.dp, end = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        text = "会话",
                        modifier = Modifier.weight(1f),
                        fontSize = P4dTypeScale.display,
                        fontWeight = FontWeight.Bold,
                        letterSpacing = (-0.6).sp,
                        color = p4d.t1,
                        maxLines = 1,
                    )
                    P4dIconButton(
                        icon = if (isDark) P4dIcons.Sun else P4dIcons.Moon,
                        contentDescription = if (isDark) "切换浅色模式" else "切换深色模式",
                        tint = p4d.t2,
                        iconSize = 20.dp,
                        onClick = onToggleTheme,
                    )
                    P4dIconButton(
                        icon = P4dIcons.Search,
                        contentDescription = "搜索会话",
                        tint = if (searchOpen) p4d.accent else p4d.t1,
                        iconSize = 22.dp,
                        onClick = {
                            if (searchOpen) {
                                searchOpen = false
                                searchQuery = ""
                            } else {
                                searchOpen = true
                            }
                        },
                    )
                }

                // Expandable inline search field (1:1 `.search-wrap`)
                AnimatedVisibility(
                    visible = searchOpen,
                    enter = expandVertically(tween(300, easing = OpusEaseCurve)) + fadeIn(tween(180)),
                    exit = shrinkVertically(tween(240, easing = OpusEaseCurve)) + fadeOut(tween(140)),
                ) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(start = 16.dp, end = 8.dp, bottom = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        OpusSearchField(
                            value = searchQuery,
                            placeholder = "搜索",
                            focusRequester = searchFocus,
                            modifier = Modifier.weight(1f),
                            onValueChange = { searchQuery = it },
                            onClear = { searchQuery = "" },
                            onSubmit = { focusManager.clearFocus() },
                        )
                        Box(
                            modifier = Modifier
                                .height(44.dp)
                                .clip(RoundedCornerShape(10.dp))
                                .clickable(role = Role.Button) {
                                    searchOpen = false
                                    searchQuery = ""
                                }
                                .padding(horizontal = 8.dp),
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

                // Telegram Folder Tabs with sliding ink bar & compact unread counters
                TelegramFolderTabsBar(
                    tabs = folderTabs,
                    activeTabId = activeFolderId,
                    onSelectTab = { tabId ->
                        if (activeFolderId == tabId) {
                            scope.launch { listState.animateScrollToItem(0) }
                        } else {
                            revealedKey = null
                            activeFolderId = tabId
                            when {
                                tabId == "pending" -> onSelectBoardScope(HomeBoardScope.ATTENTION)
                                tabId == "all" -> onSelectBoardScope(HomeBoardScope.ALL)
                                tabId.startsWith("host:") -> {
                                    val hostId = tabId.removePrefix("host:")
                                    if (hostId != currentHost?.hostId) {
                                        onSelectHost(hostId)
                                    }
                                    if (boardScope != HomeBoardScope.ALL) {
                                        onSelectBoardScope(HomeBoardScope.ALL)
                                    }
                                }
                            }
                        }
                    },
                )
            }

            if (hostDisconnected) {
                ReconnectStrip(
                    hostName = currentHost?.displayName ?: "电脑",
                    onReconnect = onReconnect,
                )
            }

            PullToRefreshBox(
                isRefreshing = pulled && isScopeLoading,
                onRefresh = {
                    pulled = true
                    if (boardScope == HomeBoardScope.ATTENTION) onRefreshAttention() else onRefresh()
                },
                modifier = Modifier
                    .fillMaxWidth()
                    .weight(1f),
            ) {
                LazyColumn(
                    modifier = Modifier.fillMaxSize(),
                    state = listState,
                    contentPadding = PaddingValues(bottom = 110.dp),
                ) {
                    scopeError?.let { err ->
                        item("error") {
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(horizontal = 16.dp, vertical = 10.dp)
                                    .clip(RoundedCornerShape(12.dp))
                                    .background(p4d.redTint)
                                    .padding(horizontal = 14.dp, vertical = 10.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Text(
                                    text = err,
                                    modifier = Modifier.weight(1f),
                                    fontSize = P4dTypeScale.secondary,
                                    color = p4d.red,
                                )
                                TextButton(onClick = {
                                    if (boardScope == HomeBoardScope.ATTENTION) onRefreshAttention() else onRefresh()
                                }) {
                                    Text("重试", fontSize = P4dTypeScale.secondary, fontWeight = FontWeight.SemiBold, color = p4d.accent)
                                }
                            }
                        }
                    }

                    if (isScopeLoading && visibleRows.isEmpty()) {
                        item("loading") {
                            Box(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(top = 72.dp),
                                contentAlignment = Alignment.Center,
                            ) {
                                DeliveryLoadingMark(22)
                            }
                        }
                    } else if (visibleRows.isEmpty()) {
                        item("empty") {
                            Column(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(horizontal = 24.dp, vertical = 72.dp),
                                horizontalAlignment = Alignment.CenterHorizontally,
                                verticalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                Text(
                                    text = when {
                                        searchQuery.isNotBlank() -> "没有匹配的会话"
                                        boardScope == HomeBoardScope.ATTENTION -> "当前没有待处理会话"
                                        else -> "这里还没有会话"
                                    },
                                    fontSize = P4dTypeScale.primary,
                                    color = p4d.t3,
                                    textAlign = TextAlign.Center,
                                )
                                if (scopeHasMore) {
                                    TextButton(onClick = {
                                        if (boardScope == HomeBoardScope.ATTENTION) onLoadMoreAttention() else onLoadMore()
                                    }) {
                                        Text("加载更多会话", fontSize = P4dTypeScale.secondary, color = p4d.accent, fontWeight = FontWeight.SemiBold)
                                    }
                                }
                            }
                        }
                    } else {
                        itemsIndexed(
                            items = visibleRows,
                            key = { _, row -> "${row.summary.hostId}:${row.summary.threadId}" },
                        ) { index, row ->
                            val thread = row.summary
                            val itemKey = "${thread.hostId}:${thread.threadId}"
                            val pinned = isPinned(thread.hostId, thread.threadId)
                            val unreadCount = computeUnreadCount(row, manualUnreadIds, manualReadIds)
                            val isUnread = unreadCount > 0
                            val subCount = row.childCount ?: row.directChildCount ?: 0
                            val subOpen = subCount > 0 && itemKey in expandedSubIds
                            val isLast = index == visibleRows.lastIndex

                            Column(Modifier.fillMaxWidth()) {
                                HomeSwipeRow(
                                    thread = thread,
                                    pinned = pinned,
                                    isUnread = isUnread,
                                    enabled = true,
                                    onPinToggle = { onTogglePin(thread.hostId, thread.threadId) },
                                    onToggleRead = { onToggleRead(thread.hostId, thread.threadId, isUnread) },
                                    onArchive = { onArchive(thread.hostId, thread.threadId) },
                                    revealed = revealedKey == itemKey,
                                    onReveal = { open ->
                                        if (open) revealedKey = itemKey
                                        else if (revealedKey == itemKey) revealedKey = null
                                    },
                                ) { closeSwipe ->
                                    FlatSessionRow(
                                        row = row,
                                        pinned = pinned,
                                        unreadCount = unreadCount,
                                        subCount = subCount,
                                        subOpen = subOpen,
                                        showBottomDivider = !isLast && !subOpen,
                                        highlight = searchQuery,
                                        onToggleSubTree = {
                                            if (subOpen) {
                                                expandedSubIds = expandedSubIds - itemKey
                                            } else {
                                                expandedSubIds = expandedSubIds + itemKey
                                                onLoadInlineChildren(thread.hostId, thread.threadId, thread.sharedWorkspaceId)
                                            }
                                        },
                                        onClick = {
                                            if (!closeSwipe()) {
                                                revealedKey = null
                                                onOpenThread(thread)
                                            }
                                        },
                                        onLongClick = { onTogglePin(thread.hostId, thread.threadId) },
                                    )
                                }

                                // In-place smooth sub-session expansion (1:1 `.subtree`)
                                AnimatedVisibility(
                                    visible = subOpen,
                                    enter = expandVertically(tween(340, easing = OpusEaseCurve)) + fadeIn(tween(180)),
                                    exit = shrinkVertically(tween(280, easing = OpusEaseCurve)) + fadeOut(tween(140)),
                                ) {
                                    InlineSubTreeBlock(
                                        page = inlineSubSessions[itemKey],
                                        onOpenChild = { child -> onOpenThread(child.summary) },
                                        onOpenAllSheet = { onOpenSubSheetForRow(row) },
                                    )
                                }
                            }
                        }

                        if (scopeHasMore) {
                            item("load-more") {
                                Box(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .padding(vertical = 14.dp),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    if (scopeIsLoadingMore) {
                                        DeliveryLoadingMark(18)
                                    } else {
                                        TextButton(onClick = {
                                            if (boardScope == HomeBoardScope.ATTENTION) onLoadMoreAttention() else onLoadMore()
                                        }) {
                                            Text("加载更多", fontSize = P4dTypeScale.secondary, color = p4d.accent, fontWeight = FontWeight.Medium)
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Auto-hiding Floating Compose FAB (`56dp` circle, 16dp right, 16dp above bottom bar)
        val fabScale by animateFloatAsState(
            targetValue = if (fabTucked) 0.6f else 1f,
            animationSpec = tween(320, easing = OpusEaseCurve),
            label = "fab-scale",
        )
        val fabAlpha by animateFloatAsState(
            targetValue = if (fabTucked) 0f else 1f,
            animationSpec = tween(220),
            label = "fab-alpha",
        )
        val fabOffsetY by animateDpAsState(
            targetValue = if (fabTucked) 16.dp else 0.dp,
            animationSpec = tween(320, easing = OpusEaseCurve),
            label = "fab-offset",
        )
        if (canCreateSession || fabAlpha > 0.02f) {
            Box(
                modifier = Modifier
                    .align(Alignment.BottomEnd)
                    .padding(end = 16.dp, bottom = 16.dp)
                    .offset(y = fabOffsetY)
                    .graphicsLayer {
                        scaleX = fabScale
                        scaleY = fabScale
                        alpha = if (canCreateSession) fabAlpha else fabAlpha * 0.4f
                    }
                    .size(56.dp)
                    .shadow(
                        elevation = 10.dp,
                        shape = CircleShape,
                        ambientColor = Color.Black.copy(alpha = 0.45f),
                        spotColor = Color.Black.copy(alpha = 0.45f),
                    )
                    .clip(CircleShape)
                    .background(p4d.accent)
                    .clickable(enabled = !fabTucked && canCreateSession, role = Role.Button, onClick = onOpenNewSession),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = P4dIcons.Compose,
                    contentDescription = "新建会话",
                    modifier = Modifier.size(24.dp),
                    tint = p4d.onAccent,
                )
            }
        }
    }
}

private fun computeUnreadCount(
    row: RemoteThreadIndexRow,
    manualUnreadIds: Set<String>,
    manualReadIds: Set<String>,
): Int {
    val key = "${row.summary.hostId}:${row.summary.threadId}"
    val pending = row.summary.pendingInteractionCount + (row.attentionChildCount ?: 0)
    if (pending > 0 && key !in manualReadIds) return pending
    if (row.selfNeedsAttention && key !in manualReadIds) return 1
    if (key in manualUnreadIds) return 1
    return 0
}

/**
 * 1:1 with `.tabs` + `.tab-ink` in `wo188-mobile-redesign-opus.html`:
 * Horizontally scrollable Telegram Folder Tabs with smooth animated sliding indicator
 * and compact unread badges.
 */
@Composable
private fun TelegramFolderTabsBar(
    tabs: List<FolderTabSpec>,
    activeTabId: String,
    onSelectTab: (String) -> Unit,
) {
    val p4d = p4dColors()
    val density = LocalDensity.current
    val scrollState = rememberScrollState()
    val tabBounds = remember { mutableStateMapOf<String, Pair<Float, Float>>() }

    val activeBounds = tabBounds[activeTabId]
    val targetLeftDp = with(density) { ((activeBounds?.first ?: 0f) + 12.dp.toPx()).toDp() }
    val targetWidthDp = with(density) { ((activeBounds?.second ?: 0f) - 24.dp.toPx()).coerceAtLeast(0f).toDp() }

    val animatedLeft by animateDpAsState(
        targetValue = targetLeftDp,
        animationSpec = spring(dampingRatio = Spring.DampingRatioNoBouncy, stiffness = Spring.StiffnessMediumLow),
        label = "tab-ink-left",
    )
    val animatedWidth by animateDpAsState(
        targetValue = targetWidthDp,
        animationSpec = spring(dampingRatio = Spring.DampingRatioNoBouncy, stiffness = Spring.StiffnessMediumLow),
        label = "tab-ink-width",
    )

    Column(Modifier.fillMaxWidth()) {
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .horizontalScroll(scrollState)
                .padding(horizontal = 8.dp),
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
            ) {
                tabs.forEach { tab ->
                    val active = tab.id == activeTabId
                    Row(
                        modifier = Modifier
                            .height(42.dp)
                            .onGloballyPositioned { coords ->
                                tabBounds[tab.id] = coords.positionInParent().x to coords.size.width.toFloat()
                            }
                            .clickable(
                                interactionSource = remember(tab.id) { MutableInteractionSource() },
                                indication = null,
                                role = Role.Tab,
                            ) { onSelectTab(tab.id) }
                            .padding(horizontal = 12.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Text(
                            text = tab.label,
                            fontSize = 15.sp,
                            fontWeight = if (active) FontWeight.SemiBold else FontWeight.Medium,
                            color = if (active) p4d.accent else p4d.t3,
                            maxLines = 1,
                        )
                        if (tab.badgeCount > 0) {
                            val badgeLabel = when {
                                tab.badgeCount > 99 -> "99+"
                                !tab.badgeExact -> "${tab.badgeCount}+"
                                else -> tab.badgeCount.toString()
                            }
                            Box(
                                modifier = Modifier
                                    .defaultMinSize(minWidth = 18.dp, minHeight = 18.dp)
                                    .clip(RoundedCornerShape(9.dp))
                                    .background(if (active) p4d.accent else p4d.fill2)
                                    .padding(horizontal = 5.dp),
                                contentAlignment = Alignment.Center,
                            ) {
                                Text(
                                    text = badgeLabel,
                                    fontSize = P4dTypeScale.badge,
                                    fontWeight = FontWeight.SemiBold,
                                    color = if (active) p4d.onAccent else p4d.t2,
                                    maxLines = 1,
                                    style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                                )
                            }
                        }
                    }
                }
            }

            if (animatedWidth > 0.dp) {
                Box(
                    modifier = Modifier
                        .align(Alignment.BottomStart)
                        .offset(x = animatedLeft)
                        .width(animatedWidth)
                        .height(3.dp)
                        .clip(RoundedCornerShape(topStart = 3.dp, topEnd = 3.dp))
                        .background(p4d.accent),
                )
            }
        }
        P4dHairline(color = p4d.sep)
    }
}

/**
 * 1:1 with `.row` in `wo188-mobile-redesign-opus.html` + WO-188 spec:
 * - Pure flat full-width row (zero card borders/boxes), `p4d.rowPinned` tint when pinned
 * - 44dp circular Harness avatar on left (16dp start pad + 44dp avatar + 10dp gap = 70dp inset hairline)
 * - Strictly 2 lines: Line 1 = Title (16sp SemiBold) + Time (14sp); Line 2 = 1-line summary + compact meta
 */
@Composable
internal fun FlatSessionRow(
    row: RemoteThreadIndexRow,
    pinned: Boolean,
    unreadCount: Int,
    subCount: Int,
    subOpen: Boolean,
    showBottomDivider: Boolean,
    highlight: String = "",
    onToggleSubTree: () -> Unit,
    onClick: () -> Unit,
    onLongClick: (() -> Unit)? = null,
) {
    val p4d = p4dColors()
    val thread = row.summary
    val interaction = remember { MutableInteractionSource() }
    val rowBg = if (pinned) p4d.rowPinned else p4d.bg
    val isUnread = unreadCount > 0
    val isApproval = row.hasAnyAttention
    val isRunning = !isApproval && row.hasAnyRunning
    val avatarStatus = when {
        isApproval -> HarnessAvatarStatus.Attention
        isRunning -> HarnessAvatarStatus.Running
        else -> HarnessAvatarStatus.None
    }
    val timeText = formatRelativeTime(thread.updatedAtMs, fallback = thread.updatedLabel)
    val subtitleText = remember(row) {
        when {
            row.pendingInteractions.isNotEmpty() -> {
                val first = row.pendingInteractions.first()
                if (first.kind.equals("question", ignoreCase = true)) {
                    first.summary.ifBlank { "等待回答提问" }
                } else {
                    "等待审批：${first.summary.ifBlank { "需要确认操作" }}"
                }
            }
            thread.state is ThreadRunState.Running -> thread.state.actionSummary.ifBlank { "正在执行任务" }
            else -> thread.state.label()
        }
    }

    val chevronAngle by animateFloatAsState(
        targetValue = if (subOpen) 180f else 0f,
        animationSpec = tween(280, easing = OpusEaseCurve),
        label = "sub-chevron",
    )

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .background(rowBg),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .height(74.dp)
                .combinedClickable(
                    interactionSource = interaction,
                    indication = null,
                    onClick = onClick,
                    onLongClick = onLongClick,
                )
                .pressShade(interaction)
                .padding(horizontal = 16.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            HarnessAvatar(
                harness = thread.harness,
                size = 44.dp,
                status = avatarStatus,
                ringColor = rowBg,
            )

            Column(
                modifier = Modifier.weight(1f),
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                // Line 1: Title + Timestamp
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Text(
                        text = highlightedText(thread.title, highlight),
                        modifier = Modifier.weight(1f),
                        fontSize = P4dTypeScale.primary,
                        fontWeight = FontWeight.SemiBold,
                        letterSpacing = (-0.2).sp,
                        color = p4d.t1,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    if (timeText.isNotEmpty()) {
                        Text(
                            text = timeText,
                            fontSize = P4dTypeScale.secondary,
                            color = if (isUnread) p4d.accent else p4d.t3,
                            maxLines = 1,
                            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                        )
                    }
                }

                // Line 2: 1-line Preview + Compact Sub-Session / Unread / Pin Meta
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Row(
                        modifier = Modifier.weight(1f),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        if (isRunning) {
                            P4dTypingDots(color = p4d.blue)
                        }
                        Text(
                            text = highlightedText(subtitleText, highlight),
                            fontSize = P4dTypeScale.secondary,
                            color = if (isApproval) p4d.accent else p4d.t2,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }

                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        if (subCount > 0) {
                            Box(
                                modifier = Modifier
                                    .defaultMinSize(minWidth = 40.dp, minHeight = 40.dp)
                                    .clickable(
                                        interactionSource = remember { MutableInteractionSource() },
                                        indication = null,
                                        role = Role.Button,
                                        onClick = onToggleSubTree,
                                    ),
                                contentAlignment = Alignment.Center,
                            ) {
                                Row(
                                    modifier = Modifier
                                        .height(22.dp)
                                        .clip(RoundedCornerShape(11.dp))
                                        .background(if (subOpen) p4d.fill2 else p4d.fill)
                                        .padding(start = 6.dp, end = 5.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(3.dp),
                                ) {
                                    Icon(
                                        imageVector = P4dIcons.Branch,
                                        contentDescription = null,
                                        modifier = Modifier.size(13.dp),
                                        tint = if (subOpen) p4d.t1 else p4d.t2,
                                    )
                                    Text(
                                        text = subCount.toString(),
                                        fontSize = P4dTypeScale.badge,
                                        fontWeight = FontWeight.Medium,
                                        color = if (subOpen) p4d.t1 else p4d.t2,
                                        style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                                    )
                                    Icon(
                                        imageVector = P4dIcons.ChevronDown,
                                        contentDescription = if (subOpen) "收起子会话" else "展开子会话",
                                        modifier = Modifier
                                            .size(13.dp)
                                            .rotate(chevronAngle),
                                        tint = if (subOpen) p4d.t1 else p4d.t2,
                                    )
                                }
                            }
                        }

                        if (isUnread) {
                            Box(
                                modifier = Modifier
                                    .defaultMinSize(minWidth = 20.dp, minHeight = 20.dp)
                                    .clip(RoundedCornerShape(10.dp))
                                    .background(p4d.accent)
                                    .padding(horizontal = 6.dp),
                                contentAlignment = Alignment.Center,
                            ) {
                                Text(
                                    text = if (unreadCount > 99) "99+" else unreadCount.toString(),
                                    fontSize = P4dTypeScale.badge,
                                    fontWeight = FontWeight.SemiBold,
                                    color = p4d.onAccent,
                                    style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                                )
                            }
                        } else if (pinned) {
                            Icon(
                                imageVector = P4dIcons.Pin,
                                contentDescription = "已置顶",
                                modifier = Modifier.size(15.dp),
                                tint = p4d.t4,
                            )
                        }
                    }
                }
            }
        }

        if (showBottomDivider) {
            // Indented 0.5dp hairline starting at 70dp (aligned with title left edge, never crossing 44dp avatar)
            P4dHairline(
                modifier = Modifier.padding(start = 70.dp),
                color = p4d.sep,
            )
        }
    }
}

/** 1:1 with `.subtree` in `wo188-mobile-redesign-opus.html`: indented inline sub-session rows. */
@Composable
private fun InlineSubTreeBlock(
    page: SubSessionChildrenPage?,
    onOpenChild: (RemoteThreadIndexRow) -> Unit,
    onOpenAllSheet: () -> Unit,
) {
    val p4d = p4dColors()
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .background(p4d.subBg),
    ) {
        P4dHairline(color = p4d.sep)
        when {
            page == null || (page.isLoading && page.rows.isEmpty()) -> {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(start = 70.dp, end = 16.dp, top = 14.dp, bottom = 14.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    DeliveryLoadingMark(16)
                    Text("加载子会话…", fontSize = P4dTypeScale.secondary, color = p4d.t3)
                }
            }
            page.rows.isEmpty() -> {
                Text(
                    text = page.errorMessage ?: "暂无子会话",
                    modifier = Modifier.padding(start = 70.dp, end = 16.dp, top = 12.dp, bottom = 12.dp),
                    fontSize = P4dTypeScale.secondary,
                    color = p4d.t3,
                )
            }
            else -> {
                page.rows.take(4).forEachIndexed { idx, child ->
                    if (idx > 0) {
                        P4dHairline(modifier = Modifier.padding(start = 104.dp), color = p4d.sep)
                    }
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 56.dp)
                            .clickable(role = Role.Button) { onOpenChild(child) }
                            .padding(start = 70.dp, end = 16.dp, top = 8.dp, bottom = 8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        HarnessAvatar(
                            harness = child.summary.harness,
                            size = 24.dp,
                            status = if (child.summary.state.isRunning) HarnessAvatarStatus.Running else HarnessAvatarStatus.None,
                            ringColor = p4d.subBg,
                        )
                        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            Text(
                                text = child.summary.title,
                                fontSize = 15.sp,
                                fontWeight = FontWeight.Medium,
                                color = p4d.t1,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                            Text(
                                text = child.summary.state.label(),
                                fontSize = 13.sp,
                                color = p4d.t3,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        Text(
                            text = formatRelativeTime(child.summary.updatedAtMs, child.summary.updatedLabel),
                            fontSize = 13.sp,
                            color = p4d.t3,
                            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                        )
                    }
                }
            }
        }
        P4dHairline(modifier = Modifier.padding(start = 104.dp), color = p4d.sep)
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .height(44.dp)
                .clickable(role = Role.Button, onClick = onOpenAllSheet)
                .padding(start = 104.dp, end = 16.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            Text(
                text = "全部子会话与文件",
                fontSize = P4dTypeScale.secondary,
                fontWeight = FontWeight.Medium,
                color = p4d.accent,
            )
            Icon(
                imageVector = P4dIcons.ChevronRight,
                contentDescription = null,
                modifier = Modifier.size(16.dp),
                tint = p4d.accent,
            )
        }
        P4dHairline(color = p4d.sep)
    }
}

@Composable
internal fun OpusSearchField(
    value: String,
    placeholder: String,
    modifier: Modifier = Modifier,
    focusRequester: FocusRequester? = null,
    onValueChange: (String) -> Unit,
    onClear: () -> Unit,
    onSubmit: () -> Unit = {},
) {
    val p4d = p4dColors()
    val shape = RoundedCornerShape(10.dp)
    BasicTextField(
        value = value,
        onValueChange = onValueChange,
        modifier = modifier.then(if (focusRequester != null) Modifier.focusRequester(focusRequester) else Modifier),
        singleLine = true,
        textStyle = TextStyle(fontSize = P4dTypeScale.primary, color = p4d.t1),
        cursorBrush = SolidColor(p4d.accent),
        keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
        keyboardActions = KeyboardActions(onSearch = { onSubmit() }),
        decorationBox = { inner ->
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = 36.dp)
                    .clip(shape)
                    .background(p4d.field)
                    .padding(start = 10.dp, end = 6.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Icon(
                    imageVector = P4dIcons.Search,
                    contentDescription = null,
                    modifier = Modifier.size(18.dp),
                    tint = p4d.t3,
                )
                Box(
                    Modifier
                        .weight(1f)
                        .padding(vertical = 4.dp),
                    contentAlignment = Alignment.CenterStart,
                ) {
                    if (value.isEmpty()) {
                        Text(
                            text = placeholder,
                            fontSize = P4dTypeScale.primary,
                            color = p4d.t3,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    inner()
                }
                if (value.isNotEmpty()) {
                    Box(
                        modifier = Modifier
                            .size(40.dp)
                            .clickable(role = Role.Button, onClick = onClear),
                        contentAlignment = Alignment.Center,
                    ) {
                        Box(
                            modifier = Modifier
                                .size(18.dp)
                                .clip(CircleShape)
                                .background(p4d.t4),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                imageVector = P4dIcons.X,
                                contentDescription = "清除",
                                modifier = Modifier.size(12.dp),
                                tint = p4d.bg,
                            )
                        }
                    }
                }
            }
        },
    )
}

@Composable
private fun ReconnectStrip(hostName: String, onReconnect: () -> Unit) {
    val p4d = p4dColors()
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .background(p4d.redTint)
            .clickable(role = Role.Button, onClick = onReconnect)
            .padding(horizontal = 16.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Icon(P4dIcons.Info, contentDescription = null, modifier = Modifier.size(16.dp), tint = p4d.red)
        Text(
            text = "$hostName 未连接，轻点重连",
            modifier = Modifier.weight(1f),
            fontSize = P4dTypeScale.secondary,
            color = p4d.t1,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        Text("重连", fontSize = P4dTypeScale.secondary, fontWeight = FontWeight.SemiBold, color = p4d.red)
    }
}

/** Compatibility entry point used by `SearchScreen.kt` (styled identically to FlatSessionRow). */
@Composable
internal fun ConversationRow(
    row: RemoteThreadIndexRow,
    workspaceName: String? = null,
    highlight: String = "",
    showOriginBadge: Boolean = false,
    onClick: () -> Unit,
    onLongClick: (() -> Unit)? = null,
) {
    FlatSessionRow(
        row = row,
        pinned = false,
        unreadCount = row.summary.pendingInteractionCount,
        subCount = row.childCount ?: row.directChildCount ?: 0,
        subOpen = false,
        showBottomDivider = true,
        highlight = highlight,
        onToggleSubTree = onClick,
        onClick = onClick,
        onLongClick = onLongClick,
    )
}
