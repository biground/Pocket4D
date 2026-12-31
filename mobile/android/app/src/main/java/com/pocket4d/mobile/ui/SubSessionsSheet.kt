@file:OptIn(androidx.compose.material3.ExperimentalMaterial3Api::class)

package com.pocket4d.mobile.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.FilesDrawerState
import com.pocket4d.mobile.SubSessionFilterMode
import com.pocket4d.mobile.SubSessionsState
import com.pocket4d.mobile.data.RemoteSharedWorkspaceInfo
import com.pocket4d.mobile.data.RemoteThreadIndexRow
import com.pocket4d.mobile.data.ThreadRef
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors

private sealed interface FlatSubTreeEntry {
    val key: String

    data class Node(
        val row: RemoteThreadIndexRow,
        val depth: Int,
        val pathToRow: List<ThreadRef>,
        val hasExpandableChildren: Boolean,
        val isExpanded: Boolean,
    ) : FlatSubTreeEntry {
        override val key: String get() = "node-${row.summary.hostId}-${row.summary.threadId}"
    }

    data class Loading(val parentId: String, val depth: Int) : FlatSubTreeEntry {
        override val key: String get() = "loading-$parentId"
    }

    data class Error(val parentId: String, val depth: Int, val message: String) : FlatSubTreeEntry {
        override val key: String get() = "err-$parentId"
    }

    data class LoadMore(val parentId: String, val depth: Int) : FlatSubTreeEntry {
        override val key: String get() = "more-$parentId"
    }
}

/**
 * 1:1 with `#subSheetBackdrop` in `wo188-mobile-redesign-opus.html`:
 * Half-screen sheet with sliding segmented control (`子会话 N` | `文件 M`),
 * iOS grouped cards (`p4d.group`, `14dp` radius, inset `0.5dp` hairlines),
 * circular 32dp Harness avatars, and clickable file diff/viewer entries.
 */
@Composable
internal fun SubSessionsSheet(
    state: SubSessionsState,
    filesState: FilesDrawerState = FilesDrawerState(),
    activeThreadId: String,
    rootSummarySubtitle: String,
    workspaces: List<RemoteSharedWorkspaceInfo> = emptyList(),
    initialSheetTab: Int = 0,
    canReadFiles: Boolean = true,
    onSelectFilter: (SubSessionFilterMode) -> Unit,
    onToggleExpand: (String) -> Unit,
    onLoadMore: (String) -> Unit,
    onLoadMoreAutomation: () -> Unit,
    onLoadMoreLegacy: () -> Unit,
    onRefresh: () -> Unit,
    onOpenRoot: () -> Unit,
    onOpenChild: (RemoteThreadIndexRow, List<ThreadRef>) -> Unit,
    onOpenFile: (String) -> Unit = {},
    onOpenFullFilesDrawer: (() -> Unit)? = null,
    onDismiss: () -> Unit,
) {
    val p4d = p4dColors()
    var sheetTab by remember(initialSheetTab) { mutableIntStateOf(initialSheetTab) }

    val rootRef = remember(state.rootHostId, state.rootThreadId, state.rootWorkspaceId, state.rootTitle) {
        ThreadRef(
            hostId = state.rootHostId,
            threadId = state.rootThreadId,
            sharedWorkspaceId = state.rootWorkspaceId,
            title = state.rootTitle,
        )
    }

    val flatTree = remember(state.childrenByParent, state.expandedParents, state.rootThreadId, rootRef) {
        val out = mutableListOf<FlatSubTreeEntry>()
        val visited = hashSetOf(state.rootThreadId)

        fun visit(parentId: String, depth: Int, ancestorPath: List<ThreadRef>) {
            val page = state.childrenByParent[parentId] ?: return
            if (page.isLoading && page.rows.isEmpty()) {
                out.add(FlatSubTreeEntry.Loading(parentId, depth))
                return
            }
            if (page.errorMessage != null && page.rows.isEmpty()) {
                out.add(FlatSubTreeEntry.Error(parentId, depth, page.errorMessage))
                return
            }
            for (row in page.rows) {
                val tid = row.summary.threadId
                if (!visited.add(tid)) continue
                val ref = ThreadRef(
                    hostId = row.summary.hostId,
                    threadId = tid,
                    sharedWorkspaceId = row.summary.sharedWorkspaceId,
                    title = row.summary.title,
                )
                val nextPath = ancestorPath + ref
                val expandable = (row.directChildCount ?: 0) > 0 || (row.childCount ?: 0) > 0
                val expanded = tid in state.expandedParents
                out.add(
                    FlatSubTreeEntry.Node(
                        row = row,
                        depth = depth,
                        pathToRow = nextPath,
                        hasExpandableChildren = expandable,
                        isExpanded = expanded,
                    )
                )
                if (expandable && expanded) {
                    visit(tid, (depth + 1).coerceAtMost(3), nextPath)
                }
            }
            if (page.isLoading && page.rows.isNotEmpty()) {
                out.add(FlatSubTreeEntry.Loading(parentId, depth))
            } else if (page.hasMore) {
                out.add(FlatSubTreeEntry.LoadMore(parentId, depth))
            }
        }

        visit(state.rootThreadId, 1, listOf(rootRef))
        out
    }

    val rootPage = state.childrenByParent[state.rootThreadId]
    val subCount = rootPage?.rows?.sumOf { 1 + (it.childCount ?: 0) } ?: 0
    val fileCount = filesState.changes.size

    P4dSheet(dismiss = onDismiss, containerColor = p4d.elev) {
        SheetHeader(
            title = "子会话与文件",
            dismiss = onDismiss,
        )

        // Sliding segmented control matching `#subSeg`: 子会话 N | 文件 M
        P4dSegmentedControl(
            count = 2,
            selectedIndex = sheetTab,
            onSelect = { sheetTab = it },
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 16.dp)
                .padding(bottom = 12.dp),
            itemHeight = 32.dp,
        ) { idx, selected ->
            val label = if (idx == 0) {
                if (subCount > 0) "子会话 $subCount" else "子会话"
            } else {
                if (fileCount > 0) "文件 $fileCount" else "文件"
            }
            Text(
                text = label,
                fontSize = P4dTypeScale.secondary,
                fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                color = if (selected) p4d.t1 else p4d.t2,
                maxLines = 1,
            )
        }

        val listState = rememberLazyListState()
        val latestSubState by rememberUpdatedState(state)
        val programmaticScrolling = remember { java.util.concurrent.atomic.AtomicBoolean(false) }

        LaunchedEffect(listState, state.filterMode) {
            if (state.filterMode != SubSessionFilterMode.AUTOMATION) return@LaunchedEffect
            var prevDragging: Boolean? = null
            snapshotFlow {
                val cur = latestSubState
                val idx = listState.firstVisibleItemIndex
                val off = listState.firstVisibleItemScrollOffset
                val dragging = listState.isScrollInProgress
                val restoring = cur.pendingAutomationAnchorThreadId != null
                val row = if (!restoring && cur.automationError == null) {
                    cur.automationRows.getOrNull(idx)?.summary
                } else null
                listOf<Any?>(idx, off, dragging, restoring, row?.threadId, row?.updatedAtMs)
            }.collect { snap ->
                val idx = snap[0] as Int
                val off = snap[1] as Int
                val dragging = snap[2] as Boolean
                val restoring = snap[3] as Boolean
                val tid = snap[4] as String?
                val ts = snap[5] as Long?
                val sink = latestSubState.automationAnchorSink
                val userDragging = dragging && !programmaticScrolling.get()
                if (prevDragging != userDragging) {
                    prevDragging = userDragging
                    sink?.onUserScrollStateChanged(userDragging)
                }
                if (!restoring && tid != null) {
                    sink?.onVisible(tid, ts, idx, off)
                }
            }
        }

        LaunchedEffect(
            state.filterMode,
            state.pendingAutomationAnchorThreadId,
            state.pendingAutomationAnchorOffset,
            state.automationRows,
        ) {
            if (state.filterMode != SubSessionFilterMode.AUTOMATION) return@LaunchedEffect
            val targetTid = state.pendingAutomationAnchorThreadId ?: return@LaunchedEffect
            val sink = state.automationAnchorSink
            if (listState.isScrollInProgress && !programmaticScrolling.get()) {
                sink?.onClearPendingAnchor()
                return@LaunchedEffect
            }
            val targetIdx = state.automationRows.indexOfFirst { it.summary.threadId == targetTid }
            if (targetIdx >= 0) {
                programmaticScrolling.set(true)
                try {
                    listState.scrollToItem(targetIdx, state.pendingAutomationAnchorOffset.coerceAtLeast(0))
                } finally {
                    programmaticScrolling.set(false)
                }
            }
            sink?.onClearPendingAnchor()
        }

        LazyColumn(
            state = listState,
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f, fill = false)
                .heightIn(min = 220.dp)
                .navigationBarsPadding()
                .padding(horizontal = 16.dp),
        ) {
            if (sheetTab == 0) {
                // Sub-sessions tab
                val nodes = flatTree.filterIsInstance<FlatSubTreeEntry.Node>()
                val isInitialLoading = flatTree.any { it is FlatSubTreeEntry.Loading } && nodes.isEmpty()
                val firstError = flatTree.filterIsInstance<FlatSubTreeEntry.Error>().firstOrNull()

                if (activeThreadId.isNotBlank() && activeThreadId != state.rootThreadId) {
                    item("root-return") {
                        InsetCard(modifier = Modifier.padding(bottom = 10.dp)) {
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .heightIn(min = 52.dp)
                                    .clickable(role = Role.Button, onClick = onOpenRoot)
                                    .padding(horizontal = 16.dp, vertical = 10.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(12.dp),
                            ) {
                                Icon(P4dIcons.ChevronLeft, contentDescription = null, modifier = Modifier.size(18.dp), tint = p4d.accent)
                                Column(Modifier.weight(1f)) {
                                    Text(
                                        text = state.rootTitle.ifBlank { "主会话" },
                                        fontSize = P4dTypeScale.primary,
                                        fontWeight = FontWeight.Medium,
                                        color = p4d.accent,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    if (rootSummarySubtitle.isNotBlank()) {
                                        Text(
                                            text = rootSummarySubtitle,
                                            fontSize = P4dTypeScale.secondary,
                                            color = p4d.t3,
                                            maxLines = 1,
                                            overflow = TextOverflow.Ellipsis,
                                        )
                                    }
                                }
                            }
                        }
                    }
                }

                when {
                    isInitialLoading -> item("subs-loading") {
                        Box(Modifier.fillMaxWidth().padding(vertical = 44.dp), contentAlignment = Alignment.Center) {
                            DeliveryLoadingMark(20)
                        }
                    }
                    firstError != null -> item("subs-err") {
                        InsetCard {
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(16.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                Text(firstError.message, modifier = Modifier.weight(1f), fontSize = P4dTypeScale.secondary, color = p4d.red)
                                TextButton(onClick = onRefresh) {
                                    Text("重试", color = p4d.accent, fontWeight = FontWeight.SemiBold)
                                }
                            }
                        }
                    }
                    nodes.isEmpty() -> item("subs-empty") {
                        Box(Modifier.fillMaxWidth().padding(vertical = 48.dp), contentAlignment = Alignment.Center) {
                            Text("没有子会话", fontSize = 15.sp, color = p4d.t3)
                        }
                    }
                    else -> {
                        item("subs-group") {
                            InsetCard {
                                nodes.forEachIndexed { idx, node ->
                                    if (idx > 0) {
                                        P4dHairline(modifier = Modifier.padding(start = 60.dp), color = p4d.sep)
                                    }
                                    val summary = node.row.summary
                                    val isCurrent = summary.threadId == activeThreadId
                                    val status = when {
                                        node.row.selfNeedsAttention -> HarnessAvatarStatus.Attention
                                        summary.state.isRunning -> HarnessAvatarStatus.Running
                                        else -> HarnessAvatarStatus.None
                                    }
                                    Row(
                                        modifier = Modifier
                                            .fillMaxWidth()
                                            .heightIn(min = 56.dp)
                                            .clickable(role = Role.Button) { onOpenChild(node.row, node.pathToRow) }
                                            .padding(
                                                start = (16 + (node.depth - 1).coerceAtLeast(0) * 14).dp,
                                                end = 16.dp,
                                                top = 10.dp,
                                                bottom = 10.dp,
                                            ),
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                                    ) {
                                        HarnessAvatar(
                                            harness = summary.harness,
                                            size = 32.dp,
                                            status = status,
                                            ringColor = p4d.group,
                                        )
                                        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                            Text(
                                                text = summary.title,
                                                fontSize = P4dTypeScale.primary,
                                                fontWeight = if (isCurrent) FontWeight.SemiBold else FontWeight.Medium,
                                                color = if (isCurrent) p4d.accent else p4d.t1,
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                            Text(
                                                text = summary.state.label(),
                                                fontSize = P4dTypeScale.secondary,
                                                color = p4d.t3,
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                        }
                                        Text(
                                            text = formatRelativeTime(summary.updatedAtMs, summary.updatedLabel),
                                            fontSize = 13.sp,
                                            color = p4d.t3,
                                            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                                        )
                                        if (node.hasExpandableChildren) {
                                            Box(
                                                modifier = Modifier
                                                    .size(32.dp)
                                                    .clip(RoundedCornerShape(8.dp))
                                                    .clickable(role = Role.Button) { onToggleExpand(summary.threadId) },
                                                contentAlignment = Alignment.Center,
                                            ) {
                                                Icon(
                                                    imageVector = if (node.isExpanded) P4dIcons.ChevronDown else P4dIcons.ChevronRight,
                                                    contentDescription = if (node.isExpanded) "收起" else "展开",
                                                    modifier = Modifier.size(16.dp),
                                                    tint = p4d.t3,
                                                )
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        flatTree.filterIsInstance<FlatSubTreeEntry.LoadMore>().forEach { more ->
                            item(more.key) {
                                Box(Modifier.fillMaxWidth().padding(vertical = 8.dp), contentAlignment = Alignment.Center) {
                                    TextButton(onClick = { onLoadMore(more.parentId) }) {
                                        Text("加载更多子会话", fontSize = P4dTypeScale.secondary, color = p4d.accent)
                                    }
                                }
                            }
                        }

                        if (state.isLegacyIncomplete && state.legacyHasMore) {
                            item("legacy-more") {
                                Box(Modifier.fillMaxWidth().padding(vertical = 8.dp), contentAlignment = Alignment.Center) {
                                    if (state.isLoadingMoreLegacy) {
                                        DeliveryLoadingMark(16)
                                    } else {
                                        TextButton(onClick = onLoadMoreLegacy) {
                                            Text("继续扫描历史会话", fontSize = P4dTypeScale.secondary, color = p4d.accent)
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                // Changed Files tab (1:1 `.file-list`)
                if (filesState.isLoadingChanges && filesState.changes.isEmpty()) {
                    item("files-loading") {
                        Box(Modifier.fillMaxWidth().padding(vertical = 44.dp), contentAlignment = Alignment.Center) {
                            DeliveryLoadingMark(20)
                        }
                    }
                } else if (filesState.changes.isEmpty()) {
                    item("files-empty") {
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(vertical = 40.dp),
                            horizontalAlignment = Alignment.CenterHorizontally,
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Text("当前会话暂无变更文件", fontSize = 15.sp, color = p4d.t3)
                            if (canReadFiles && onOpenFullFilesDrawer != null) {
                                TextButton(onClick = {
                                    onDismiss()
                                    onOpenFullFilesDrawer()
                                }) {
                                    Text("浏览工作区全部文件", fontSize = P4dTypeScale.secondary, color = p4d.accent, fontWeight = FontWeight.Medium)
                                }
                            }
                        }
                    }
                } else {
                    item("files-group") {
                        InsetCard {
                            filesState.changes.forEachIndexed { idx, change ->
                                if (idx > 0) {
                                    P4dHairline(modifier = Modifier.padding(start = 52.dp), color = p4d.sep)
                                }
                                val name = change.relativePath.substringAfterLast('/')
                                val dir = change.relativePath.substringBeforeLast('/', "")
                                Row(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .heightIn(min = 54.dp)
                                        .clickable(enabled = canReadFiles, role = Role.Button) {
                                            onDismiss()
                                            onOpenFile(change.relativePath)
                                        }
                                        .padding(horizontal = 16.dp, vertical = 10.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                                ) {
                                    Icon(
                                        imageVector = P4dIcons.File,
                                        contentDescription = null,
                                        modifier = Modifier.size(22.dp),
                                        tint = p4d.t3,
                                    )
                                    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                        Text(
                                            text = name,
                                            fontSize = P4dTypeScale.secondary,
                                            fontFamily = FontFamily.Monospace,
                                            fontWeight = FontWeight.Medium,
                                            color = p4d.t1,
                                            maxLines = 1,
                                            overflow = TextOverflow.Ellipsis,
                                        )
                                        if (dir.isNotBlank()) {
                                            Text(
                                                text = dir,
                                                fontSize = 13.sp,
                                                color = p4d.t3,
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                        }
                                    }
                                    FileChangeCounts(change.additions, change.deletions)
                                }
                            }
                        }
                    }
                    if (canReadFiles && onOpenFullFilesDrawer != null) {
                        item("browse-all-files") {
                            Box(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(top = 10.dp),
                                contentAlignment = Alignment.Center,
                            ) {
                                TextButton(onClick = {
                                    onDismiss()
                                    onOpenFullFilesDrawer()
                                }) {
                                    Text("浏览工作区全部文件", fontSize = P4dTypeScale.secondary, color = p4d.accent, fontWeight = FontWeight.Medium)
                                }
                            }
                        }
                    }
                }
            }

            item("bottom-pad") { Spacer(Modifier.height(16.dp)) }
        }
    }
}
