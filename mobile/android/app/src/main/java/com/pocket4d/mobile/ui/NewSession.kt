@file:OptIn(
    androidx.compose.material3.ExperimentalMaterial3Api::class,
)

package com.pocket4d.mobile.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.data.RemoteCapabilities
import com.pocket4d.mobile.data.RemoteSharedWorkspaceInfo
import com.pocket4d.mobile.ui.theme.P4dSpace
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors
import java.util.Locale

private enum class NewSessionSubPicker {
    Workspace,
    Harness,
    Model,
}

/**
 * Shared compact refresh action button with live spinning indicator (`WO-206`).
 */
@Composable
internal fun PickerRefreshButton(
    isRefreshing: Boolean,
    enabled: Boolean = true,
    contentDescription: String = "刷新引擎与模型目录",
    onClick: () -> Unit,
) {
    val p4d = p4dColors()
    Box(
        modifier = Modifier
            .size(P4dSpace.touchMin)
            .clip(CircleShape)
            .clickable(enabled = enabled && !isRefreshing, role = Role.Button, onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        if (isRefreshing) {
            DeliveryLoadingMark(size = 18, color = p4d.accent)
        } else {
            Box(
                modifier = Modifier
                    .size(30.dp)
                    .clip(CircleShape)
                    .background(p4d.fill2),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = P4dIcons.Rotate,
                    contentDescription = contentDescription,
                    modifier = Modifier.size(16.dp),
                    tint = if (enabled) p4d.t2 else p4d.t4,
                )
            }
        }
    }
}

/**
 * WO-206 Redesigned NewSessionSheet:
 * - Compact grouped selector rows for Workspace, Harness, and Model (zero FlowRow pill walls, zero emojis)
 * - Secondary scrollable LazyColumn picker sheets with search (> 5 items), full model names/IDs, and provider subtitles
 * - Live Refresh button in main header & secondary Harness/Model picker headers
 * - Preserves typed prompt & valid selections seamlessly across asynchronous capability refreshes
 */
@Composable
internal fun NewSessionSheet(
    workspaces: List<RemoteSharedWorkspaceInfo>,
    initialWorkspaceId: String?,
    capabilities: RemoteCapabilities?,
    isCreating: Boolean,
    isRefreshingCapabilities: Boolean = false,
    errorMessage: String?,
    onRefreshCapabilities: (workspaceId: String) -> Unit = {},
    onDismiss: () -> Unit,
    onCreate: (workspaceId: String, harness: String, modelId: String?, thinkingLevel: String?, prompt: String) -> Unit,
) {
    val p4d = p4dColors()
    var selectedWorkspaceId by remember {
        mutableStateOf(
            initialWorkspaceId?.takeIf { id -> workspaces.any { it.sharedWorkspaceId == id } }
                ?: workspaces.firstOrNull()?.sharedWorkspaceId
                ?: ""
        )
    }
    LaunchedEffect(workspaces) {
        if (selectedWorkspaceId.isBlank() || workspaces.none { it.sharedWorkspaceId == selectedWorkspaceId }) {
            selectedWorkspaceId = initialWorkspaceId?.takeIf { id -> workspaces.any { it.sharedWorkspaceId == id } }
                ?: workspaces.firstOrNull()?.sharedWorkspaceId
                ?: ""
        }
    }

    var pickerState by remember {
        mutableStateOf(
            ModelCatalogEngine.initialState(
                capabilities = capabilities,
                currentHarness = capabilities?.harnesses?.firstOrNull(),
                currentModelId = null,
                currentThinkingLevel = null,
            )
        )
    }
    LaunchedEffect(capabilities) {
        pickerState = ModelCatalogEngine.reconcileCatalog(pickerState, capabilities)
    }

    var prompt by remember { mutableStateOf("") }
    var activeSubPicker by remember { mutableStateOf<NewSessionSubPicker?>(null) }

    val selectedWorkspace = remember(workspaces, selectedWorkspaceId) {
        workspaces.firstOrNull { it.sharedWorkspaceId == selectedWorkspaceId }
    }
    val activeHarness = pickerState.activeHarness
    val activeModel = pickerState.activeModel

    // Map normalized harness id back to host's preferred wire name (e.g. "Codex" / "Pi" / "Agy" / "OpenCode")
    val wireHarnessName = remember(capabilities, pickerState.selectedHarnessId) {
        capabilities?.harnesses?.firstOrNull { normalizeHarnessKey(it) == pickerState.selectedHarnessId }
            ?: pickerState.selectedHarnessId
    }

    val hasCreateAndSendPerm = capabilities?.canCreateAndSend == true
    val canCreate = hasCreateAndSendPerm && selectedWorkspaceId.isNotBlank() && prompt.isNotBlank() && !isCreating

    P4dSheet(
        dismiss = onDismiss,
        containerColor = p4d.elev,
        canDismiss = !isCreating,
    ) {
        SheetHeader(
            title = "新建会话",
            dismiss = onDismiss,
            enabled = !isCreating,
            action = {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    PickerRefreshButton(
                        isRefreshing = isRefreshingCapabilities,
                        enabled = !isCreating,
                        onClick = { onRefreshCapabilities(selectedWorkspaceId) },
                    )
                    P4dCloseCircleButton(
                        onClick = onDismiss,
                        enabled = !isCreating,
                    )
                }
            },
        )

        Column(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f, fill = false)
                .verticalScroll(rememberScrollState())
                .navigationBarsPadding()
                .imePadding()
                .padding(horizontal = 16.dp, vertical = 4.dp),
        ) {
            if (isCreating) {
                LinearProgressIndicator(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(bottom = 10.dp)
                        .height(3.dp),
                    color = p4d.accent,
                    trackColor = p4d.fill2,
                )
            }

            if (!hasCreateAndSendPerm) {
                Text(
                    text = "当前主机未授予新建会话与发送消息权限",
                    modifier = Modifier.padding(bottom = 8.dp),
                    fontSize = P4dTypeScale.secondary,
                    color = p4d.red,
                )
            }
            errorMessage?.let { err ->
                Text(
                    text = err,
                    modifier = Modifier.padding(bottom = 8.dp),
                    fontSize = P4dTypeScale.secondary,
                    color = p4d.red,
                )
            }

            // Compact 3-row grouped selector: Workspace, Harness, Model
            InsetCard {
                NewSessionSelectorRow(
                    label = "工作区",
                    value = selectedWorkspace?.name ?: "暂无可用工作区",
                    subtitle = selectedWorkspace?.sharedWorkspaceId,
                    countBadge = if (workspaces.size > 1) "${workspaces.size}" else null,
                    enabled = !isCreating && workspaces.isNotEmpty(),
                    leading = {
                        Box(
                            modifier = Modifier
                                .size(28.dp)
                                .clip(RoundedCornerShape(8.dp))
                                .background(p4d.fill),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                imageVector = P4dIcons.Folder,
                                contentDescription = null,
                                modifier = Modifier.size(16.dp),
                                tint = p4d.t2,
                            )
                        }
                    },
                    onClick = { activeSubPicker = NewSessionSubPicker.Workspace },
                )

                P4dHairline(modifier = Modifier.padding(start = 56.dp), color = p4d.sep)

                NewSessionSelectorRow(
                    label = "Harness",
                    value = activeHarness.label,
                    subtitle = "${activeHarness.models.size} 个可用模型",
                    countBadge = if (pickerState.catalog.size > 1) "${pickerState.catalog.size}" else null,
                    enabled = !isCreating && pickerState.catalog.isNotEmpty(),
                    leading = {
                        Box(
                            modifier = Modifier
                                .size(28.dp)
                                .clip(RoundedCornerShape(8.dp))
                                .background(p4d.avatar),
                            contentAlignment = Alignment.Center,
                        ) {
                            AgentLogo(harness = activeHarness.id, size = 18)
                        }
                    },
                    onClick = { activeSubPicker = NewSessionSubPicker.Harness },
                )

                P4dHairline(modifier = Modifier.padding(start = 56.dp), color = p4d.sep)

                val modelSubtitle = buildModelRowSubtitle(activeModel)
                NewSessionSelectorRow(
                    label = "模型",
                    value = activeModel.name,
                    subtitle = modelSubtitle,
                    countBadge = if (activeHarness.models.size > 1) "${activeHarness.models.size}" else null,
                    enabled = !isCreating && activeHarness.models.isNotEmpty(),
                    valueMonospace = activeModel.name == activeModel.id && activeModel.id.contains('/'),
                    leading = {
                        Box(
                            modifier = Modifier
                                .size(28.dp)
                                .clip(RoundedCornerShape(8.dp))
                                .background(p4d.fill),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                imageVector = P4dIcons.Sliders,
                                contentDescription = null,
                                modifier = Modifier.size(16.dp),
                                tint = p4d.accent,
                            )
                        }
                    },
                    onClick = { activeSubPicker = NewSessionSubPicker.Model },
                )
            }

            // Thinking Effort segmented control directly under Model row
            if (activeHarness.models.isNotEmpty()) {
                SectionLabel("思考强度", top = 14)
                val legalEfforts = pickerState.legalEfforts
                val effortIdx = legalEfforts.indexOfFirst { it.id == pickerState.selectedEffortId }.coerceAtLeast(0)
                P4dSegmentedControl(
                    count = legalEfforts.size,
                    selectedIndex = effortIdx,
                    onSelect = { idx ->
                        if (!isCreating) {
                            pickerState = ModelCatalogEngine.selectEffort(pickerState, legalEfforts[idx].id)
                        }
                    },
                    modifier = Modifier.fillMaxWidth(),
                    itemHeight = 34.dp,
                ) { idx, selected ->
                    Text(
                        text = legalEfforts[idx].label,
                        fontSize = 13.sp,
                        fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                        color = if (selected) p4d.t1 else p4d.t2,
                    )
                }

                pickerState.clampNote?.let { note ->
                    Row(
                        modifier = Modifier.padding(top = 8.dp, start = 4.dp, end = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Icon(P4dIcons.Info, contentDescription = null, modifier = Modifier.size(15.dp), tint = p4d.accent)
                        Text(text = note, fontSize = 13.sp, color = p4d.accent)
                    }
                }
            }

            // Task prompt textarea
            SectionLabel("任务", top = 16)
            BasicTextField(
                value = prompt,
                onValueChange = { prompt = it },
                enabled = !isCreating,
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(bottom = 16.dp),
                textStyle = TextStyle(fontSize = P4dTypeScale.primary, lineHeight = 24.sp, color = p4d.t1),
                minLines = 4,
                maxLines = 8,
                cursorBrush = SolidColor(p4d.accent),
                decorationBox = { inner ->
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 104.dp)
                            .clip(RoundedCornerShape(12.dp))
                            .background(p4d.group)
                            .padding(horizontal = 14.dp, vertical = 12.dp),
                    ) {
                        if (prompt.isEmpty()) {
                            Text(
                                text = "例如：检查暗色模式下的对比度与间距",
                                fontSize = P4dTypeScale.primary,
                                color = p4d.t3,
                            )
                        }
                        inner()
                    }
                },
            )

            // Primary full-width 50dp Start button
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(50.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(if (canCreate) p4d.accent else p4d.fill2)
                    .clickable(enabled = canCreate, role = Role.Button) {
                        onCreate(
                            selectedWorkspaceId,
                            wireHarnessName,
                            pickerState.selectedModelId.takeIf { it.isNotBlank() },
                            pickerState.selectedEffortId.takeIf { it.isNotBlank() },
                            prompt.trim(),
                        )
                    },
                contentAlignment = Alignment.Center,
            ) {
                if (isCreating) {
                    DeliveryLoadingMark(18, p4d.onAccent)
                } else {
                    Text(
                        text = "开始",
                        fontSize = P4dTypeScale.primary,
                        fontWeight = FontWeight.SemiBold,
                        color = if (canCreate) p4d.onAccent else p4d.t3,
                    )
                }
            }

            Spacer(Modifier.height(16.dp))
        }
    }

    // Secondary Scrollable Picker Sheets
    when (activeSubPicker) {
        NewSessionSubPicker.Workspace -> {
            WorkspaceSecondaryPickerSheet(
                workspaces = workspaces,
                selectedWorkspaceId = selectedWorkspaceId,
                onSelect = { wsId ->
                    selectedWorkspaceId = wsId
                    activeSubPicker = null
                },
                onDismiss = { activeSubPicker = null },
            )
        }
        NewSessionSubPicker.Harness -> {
            HarnessSecondaryPickerSheet(
                catalog = pickerState.catalog,
                selectedHarnessId = pickerState.selectedHarnessId,
                isRefreshing = isRefreshingCapabilities,
                onRefresh = { onRefreshCapabilities(selectedWorkspaceId) },
                onSelect = { harnessId ->
                    pickerState = ModelCatalogEngine.selectHarness(pickerState, harnessId)
                    activeSubPicker = null
                },
                onDismiss = { activeSubPicker = null },
            )
        }
        NewSessionSubPicker.Model -> {
            ModelSecondaryPickerSheet(
                harnessLabel = activeHarness.label,
                models = activeHarness.models,
                selectedModelId = pickerState.selectedModelId,
                isRefreshing = isRefreshingCapabilities,
                onRefresh = { onRefreshCapabilities(selectedWorkspaceId) },
                onSelect = { modelId ->
                    pickerState = ModelCatalogEngine.selectModel(pickerState, modelId)
                    activeSubPicker = null
                },
                onDismiss = { activeSubPicker = null },
            )
        }
        null -> Unit
    }
}

@Composable
private fun NewSessionSelectorRow(
    label: String,
    value: String,
    subtitle: String? = null,
    countBadge: String? = null,
    enabled: Boolean = true,
    valueMonospace: Boolean = false,
    leading: @Composable () -> Unit,
    onClick: () -> Unit,
) {
    val p4d = p4dColors()
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = 58.dp)
            .clickable(enabled = enabled, role = Role.Button, onClick = onClick)
            .padding(horizontal = 14.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        leading()
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = label,
                fontSize = 12.sp,
                fontWeight = FontWeight.Medium,
                color = p4d.t3,
                maxLines = 1,
            )
            Text(
                text = value,
                fontSize = P4dTypeScale.primary,
                fontWeight = FontWeight.Medium,
                fontFamily = if (valueMonospace) FontFamily.Monospace else FontFamily.Default,
                color = if (enabled) p4d.t1 else p4d.t4,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
            )
            if (!subtitle.isNullOrBlank()) {
                Text(
                    text = subtitle,
                    fontSize = 12.sp,
                    color = p4d.t3,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        if (!countBadge.isNullOrBlank()) {
            P4dEngineTag(text = countBadge)
        }
        Icon(
            imageVector = P4dIcons.ChevronRight,
            contentDescription = null,
            modifier = Modifier.size(18.dp),
            tint = if (enabled) p4d.t4 else p4d.t4.copy(alpha = 0.4f),
        )
    }
}

@Composable
private fun WorkspaceSecondaryPickerSheet(
    workspaces: List<RemoteSharedWorkspaceInfo>,
    selectedWorkspaceId: String,
    onSelect: (String) -> Unit,
    onDismiss: () -> Unit,
) {
    val p4d = p4dColors()
    var query by remember { mutableStateOf("") }
    val showSearch = workspaces.size > 5
    val filtered = remember(workspaces, query) {
        val q = query.trim().lowercase(Locale.ROOT)
        if (q.isEmpty()) workspaces
        else workspaces.filter { ws ->
            ws.name.lowercase(Locale.ROOT).contains(q) ||
                ws.sharedWorkspaceId.lowercase(Locale.ROOT).contains(q)
        }
    }

    P4dSheet(dismiss = onDismiss, containerColor = p4d.elev) {
        SheetHeader(
            title = "选择工作区",
            countBadge = "${workspaces.size}",
            dismiss = onDismiss,
        )
        if (showSearch) {
            OpusSearchField(
                value = query,
                placeholder = "搜索工作区名称或 ID",
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp, vertical = 6.dp),
                onValueChange = { query = it },
                onClear = { query = "" },
            )
        }
        LazyColumn(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f, fill = false)
                .navigationBarsPadding()
                .imePadding(),
            contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
        ) {
            if (filtered.isEmpty()) {
                item("empty-ws") {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 32.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = if (query.isNotBlank()) "没有匹配的工作区" else "暂无可用工作区",
                            fontSize = P4dTypeScale.secondary,
                            color = p4d.t3,
                        )
                    }
                }
            } else {
                itemsIndexed(
                    items = filtered,
                    key = { _, ws -> ws.sharedWorkspaceId },
                ) { idx, ws ->
                    val active = ws.sharedWorkspaceId == selectedWorkspaceId
                    val isFirst = idx == 0
                    val isLast = idx == filtered.lastIndex
                    val shape = RoundedCornerShape(
                        topStart = if (isFirst) 14.dp else 0.dp,
                        topEnd = if (isFirst) 14.dp else 0.dp,
                        bottomStart = if (isLast) 14.dp else 0.dp,
                        bottomEnd = if (isLast) 14.dp else 0.dp,
                    )
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(shape)
                            .background(p4d.group),
                    ) {
                        if (!isFirst) {
                            P4dHairline(modifier = Modifier.padding(start = 52.dp), color = p4d.sep)
                        }
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 56.dp)
                                .clickable(role = Role.Button) { onSelect(ws.sharedWorkspaceId) }
                                .padding(horizontal = 14.dp, vertical = 10.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(12.dp),
                        ) {
                            Icon(
                                imageVector = P4dIcons.Folder,
                                contentDescription = null,
                                modifier = Modifier.size(20.dp),
                                tint = if (active) p4d.accent else p4d.t2,
                            )
                            Column(
                                modifier = Modifier.weight(1f),
                                verticalArrangement = Arrangement.spacedBy(2.dp),
                            ) {
                                Text(
                                    text = ws.name,
                                    fontSize = P4dTypeScale.primary,
                                    fontWeight = if (active) FontWeight.SemiBold else FontWeight.Medium,
                                    color = if (active) p4d.accent else p4d.t1,
                                    maxLines = 2,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                Text(
                                    text = ws.sharedWorkspaceId,
                                    fontFamily = FontFamily.Monospace,
                                    fontSize = 12.sp,
                                    color = p4d.t3,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                            if (active) {
                                Icon(
                                    imageVector = P4dIcons.Check,
                                    contentDescription = "已选工作区",
                                    modifier = Modifier.size(20.dp),
                                    tint = p4d.accent,
                                )
                            }
                        }
                    }
                }
            }
            item("bottom-space") { Spacer(Modifier.height(16.dp)) }
        }
    }
}

@Composable
private fun HarnessSecondaryPickerSheet(
    catalog: List<HarnessCatalogEntry>,
    selectedHarnessId: String,
    isRefreshing: Boolean,
    onRefresh: () -> Unit,
    onSelect: (String) -> Unit,
    onDismiss: () -> Unit,
) {
    val p4d = p4dColors()
    var query by remember { mutableStateOf("") }
    val showSearch = catalog.size > 5
    val filtered = remember(catalog, query) {
        val q = query.trim().lowercase(Locale.ROOT)
        if (q.isEmpty()) catalog
        else catalog.filter { h ->
            h.label.lowercase(Locale.ROOT).contains(q) ||
                h.id.lowercase(Locale.ROOT).contains(q)
        }
    }

    P4dSheet(dismiss = onDismiss, containerColor = p4d.elev) {
        SheetHeader(
            title = "选择 Harness",
            countBadge = "${catalog.size}",
            dismiss = onDismiss,
            action = {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    PickerRefreshButton(
                        isRefreshing = isRefreshing,
                        onClick = onRefresh,
                    )
                    P4dCloseCircleButton(onClick = onDismiss)
                }
            },
        )
        if (showSearch) {
            OpusSearchField(
                value = query,
                placeholder = "搜索 Harness 名称",
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp, vertical = 6.dp),
                onValueChange = { query = it },
                onClear = { query = "" },
            )
        }
        LazyColumn(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f, fill = false)
                .navigationBarsPadding()
                .imePadding(),
            contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
        ) {
            if (filtered.isEmpty()) {
                item("empty-harness") {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 32.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = if (query.isNotBlank()) "没有匹配的 Harness" else "暂无可用 Harness",
                            fontSize = P4dTypeScale.secondary,
                            color = p4d.t3,
                        )
                    }
                }
            } else {
                itemsIndexed(
                    items = filtered,
                    key = { _, h -> h.id },
                ) { idx, harness ->
                    val active = harness.id == selectedHarnessId
                    val isFirst = idx == 0
                    val isLast = idx == filtered.lastIndex
                    val shape = RoundedCornerShape(
                        topStart = if (isFirst) 14.dp else 0.dp,
                        topEnd = if (isFirst) 14.dp else 0.dp,
                        bottomStart = if (isLast) 14.dp else 0.dp,
                        bottomEnd = if (isLast) 14.dp else 0.dp,
                    )
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(shape)
                            .background(p4d.group),
                    ) {
                        if (!isFirst) {
                            P4dHairline(modifier = Modifier.padding(start = 58.dp), color = p4d.sep)
                        }
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 58.dp)
                                .clickable(role = Role.Button) { onSelect(harness.id) }
                                .padding(horizontal = 14.dp, vertical = 10.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(12.dp),
                        ) {
                            Box(
                                modifier = Modifier
                                    .size(32.dp)
                                    .clip(CircleShape)
                                    .background(p4d.avatar),
                                contentAlignment = Alignment.Center,
                            ) {
                                AgentLogo(harness = harness.id, size = 20)
                            }
                            Column(
                                modifier = Modifier.weight(1f),
                                verticalArrangement = Arrangement.spacedBy(2.dp),
                            ) {
                                Text(
                                    text = harness.label,
                                    fontSize = P4dTypeScale.primary,
                                    fontWeight = if (active) FontWeight.SemiBold else FontWeight.Medium,
                                    color = if (active) p4d.accent else p4d.t1,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                Text(
                                    text = "${harness.models.size} 个可用模型",
                                    fontSize = P4dTypeScale.secondary,
                                    color = p4d.t3,
                                    maxLines = 1,
                                )
                            }
                            if (active) {
                                Icon(
                                    imageVector = P4dIcons.Check,
                                    contentDescription = "已选引擎",
                                    modifier = Modifier.size(20.dp),
                                    tint = p4d.accent,
                                )
                            }
                        }
                    }
                }
            }
            item("bottom-space") { Spacer(Modifier.height(16.dp)) }
        }
    }
}

@Composable
private fun ModelSecondaryPickerSheet(
    harnessLabel: String,
    models: List<ModelOptionSpec>,
    selectedModelId: String,
    isRefreshing: Boolean,
    onRefresh: () -> Unit,
    onSelect: (String) -> Unit,
    onDismiss: () -> Unit,
) {
    val p4d = p4dColors()
    var query by remember { mutableStateOf("") }
    val showSearch = models.size > 5
    val filtered = remember(models, query) {
        ModelCatalogEngine.filterModels(models, query)
    }

    P4dSheet(dismiss = onDismiss, containerColor = p4d.elev) {
        SheetHeader(
            title = "选择模型",
            subtitle = harnessLabel,
            countBadge = "${models.size}",
            dismiss = onDismiss,
            action = {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    PickerRefreshButton(
                        isRefreshing = isRefreshing,
                        onClick = onRefresh,
                    )
                    P4dCloseCircleButton(onClick = onDismiss)
                }
            },
        )
        if (showSearch) {
            OpusSearchField(
                value = query,
                placeholder = "搜索模型名称或 Provider",
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp, vertical = 6.dp),
                onValueChange = { query = it },
                onClear = { query = "" },
            )
        }
        LazyColumn(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f, fill = false)
                .navigationBarsPadding()
                .imePadding(),
            contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
        ) {
            if (filtered.isEmpty()) {
                item("empty-models") {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 32.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = if (query.isNotBlank()) "没有匹配的模型" else "暂无可用模型",
                            fontSize = P4dTypeScale.secondary,
                            color = p4d.t3,
                        )
                    }
                }
            } else {
                itemsIndexed(
                    items = filtered,
                    key = { _, m -> m.id },
                ) { idx, model ->
                    val active = model.id.equals(selectedModelId, ignoreCase = true)
                    val isFirst = idx == 0
                    val isLast = idx == filtered.lastIndex
                    val shape = RoundedCornerShape(
                        topStart = if (isFirst) 14.dp else 0.dp,
                        topEnd = if (isFirst) 14.dp else 0.dp,
                        bottomStart = if (isLast) 14.dp else 0.dp,
                        bottomEnd = if (isLast) 14.dp else 0.dp,
                    )
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(shape)
                            .background(p4d.group),
                    ) {
                        if (!isFirst) {
                            P4dHairline(modifier = Modifier.padding(start = 16.dp), color = p4d.sep)
                        }
                        ModelPickerOptionRow(
                            model = model,
                            selected = active,
                            enabled = true,
                            onClick = { onSelect(model.id) },
                        )
                    }
                }
            }
            item("bottom-space") { Spacer(Modifier.height(16.dp)) }
        }
    }
}

internal fun buildModelRowSubtitle(model: ModelOptionSpec): String {
    val parts = mutableListOf<String>()
    if (!model.provider.isNullOrBlank()) {
        parts.add(model.provider)
    }
    if (!model.name.equals(model.id, ignoreCase = true)) {
        parts.add(model.id)
    }
    if (parts.isEmpty() && model.description.isNotBlank()) {
        parts.add(model.description)
    } else if (model.description.isNotBlank() &&
        !model.description.startsWith(model.provider ?: "\u0000")
    ) {
        parts.add(model.description)
    }
    return parts.joinToString(" · ")
}

@Composable
internal fun ModelPickerOptionRow(
    model: ModelOptionSpec,
    selected: Boolean,
    enabled: Boolean,
    onClick: () -> Unit,
) {
    val p4d = p4dColors()
    val subtitle = remember(model) { buildModelRowSubtitle(model) }
    val useMonoPrimary = model.name == model.id && model.id.contains('/')
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = 56.dp)
            .clickable(enabled = enabled, role = Role.Button, onClick = onClick)
            .padding(horizontal = 16.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = model.name,
                fontSize = P4dTypeScale.primary,
                fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                fontFamily = if (useMonoPrimary) FontFamily.Monospace else FontFamily.Default,
                color = when {
                    !enabled -> p4d.t4
                    selected -> p4d.accent
                    else -> p4d.t1
                },
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
            )
            if (subtitle.isNotBlank()) {
                Text(
                    text = subtitle,
                    fontSize = 12.sp,
                    color = p4d.t3,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        if (selected) {
            Icon(
                imageVector = P4dIcons.Check,
                contentDescription = "已选模型",
                modifier = Modifier.size(20.dp),
                tint = p4d.accent,
            )
        }
    }
}
