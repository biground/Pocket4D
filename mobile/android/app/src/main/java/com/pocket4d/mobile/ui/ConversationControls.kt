@file:OptIn(
    androidx.compose.material3.ExperimentalMaterial3Api::class,
)

package com.pocket4d.mobile.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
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
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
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
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.data.RemoteCapabilities
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors

/**
 * 3-Tier Linked Model Picker (`WO-188` / `WO-206`):
 * 1) Harness selector (segmented control up to 4; single-line horizontal scroll bar for 5+)
 * 2) Scrollable LazyColumn model list with search (> 5 models), full model names/IDs & provider subtitles
 * 3) Real-time synchronized legal thinking efforts (auto-clamps unsupported efforts)
 * 4) Crisp Refresh action in header wired to live host catalog refresh
 */
@Composable
internal fun ThreeTierModelPickerSheet(
    capabilities: RemoteCapabilities?,
    currentHarness: String?,
    currentModel: String?,
    currentThinking: String?,
    canChangeConfig: Boolean = true,
    isRefreshingCapabilities: Boolean = false,
    onRefreshCapabilities: () -> Unit = {},
    onApplySelection: (harnessId: String, modelId: String, thinkingLevel: String) -> Unit,
    onDismiss: () -> Unit,
) {
    val p4d = p4dColors()
    var pickerState by remember {
        mutableStateOf(
            ModelCatalogEngine.initialState(
                capabilities = capabilities,
                currentHarness = currentHarness,
                currentModelId = currentModel,
                currentThinkingLevel = currentThinking,
            )
        )
    }
    LaunchedEffect(capabilities) {
        pickerState = ModelCatalogEngine.reconcileCatalog(pickerState, capabilities)
    }
    var searchQuery by remember { mutableStateOf("") }
    LaunchedEffect(pickerState.selectedHarnessId) {
        searchQuery = ""
    }

    val harnesses = pickerState.catalog
    val activeHarnessIndex = harnesses.indexOfFirst { it.id == pickerState.selectedHarnessId }.coerceAtLeast(0)
    val allModels = pickerState.activeHarness.models
    val showSearch = allModels.size > 5
    val filteredModels = remember(allModels, searchQuery) {
        ModelCatalogEngine.filterModels(allModels, searchQuery)
    }
    val legalEfforts = pickerState.legalEfforts
    val activeEffortIndex = legalEfforts.indexOfFirst { it.id == pickerState.selectedEffortId }.coerceAtLeast(0)

    P4dSheet(dismiss = onDismiss, containerColor = p4d.elev) {
        SheetHeader(
            title = "模型",
            countBadge = "${allModels.size}",
            dismiss = onDismiss,
            action = {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    PickerRefreshButton(
                        isRefreshing = isRefreshingCapabilities,
                        onClick = onRefreshCapabilities,
                    )
                    Box(
                        modifier = Modifier
                            .height(44.dp)
                            .clickable(role = Role.Button) {
                                if (canChangeConfig) {
                                    onApplySelection(
                                        pickerState.selectedHarnessId,
                                        pickerState.selectedModelId,
                                        pickerState.selectedEffortId,
                                    )
                                }
                                onDismiss()
                            }
                            .padding(horizontal = 10.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = "完成",
                            fontSize = P4dTypeScale.primary,
                            fontWeight = FontWeight.SemiBold,
                            color = p4d.accent,
                        )
                    }
                }
            },
        )

        Column(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f, fill = false)
                .navigationBarsPadding()
                .imePadding()
                .padding(horizontal = 16.dp, vertical = 4.dp),
        ) {
            if (!canChangeConfig) {
                Text(
                    text = "当前设备授权不允许修改会话模型配置",
                    modifier = Modifier.padding(horizontal = 4.dp, vertical = 4.dp),
                    fontSize = 13.sp,
                    color = p4d.t3,
                )
            }

            // Tier 1: Harness selector (segmented control up to 4; compact horizontal strip for 5+)
            SectionLabel("Harness", top = 4)
            if (harnesses.size <= 4) {
                P4dSegmentedControl(
                    count = harnesses.size,
                    selectedIndex = activeHarnessIndex,
                    onSelect = { idx ->
                        val next = ModelCatalogEngine.selectHarness(pickerState, harnesses[idx].id)
                        pickerState = next
                        if (canChangeConfig) {
                            onApplySelection(next.selectedHarnessId, next.selectedModelId, next.selectedEffortId)
                        }
                    },
                    modifier = Modifier.fillMaxWidth(),
                    itemHeight = 38.dp,
                ) { idx, selected ->
                    val h = harnesses[idx]
                    AgentLogo(harness = h.id, size = 16)
                    Text(
                        text = h.label,
                        fontFamily = FontFamily.Monospace,
                        fontSize = P4dTypeScale.secondary,
                        fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                        color = if (selected) p4d.t1 else p4d.t2,
                        maxLines = 1,
                    )
                }
            } else {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    harnesses.forEach { h ->
                        val selected = h.id == pickerState.selectedHarnessId
                        Row(
                            modifier = Modifier
                                .height(34.dp)
                                .clip(RoundedCornerShape(17.dp))
                                .background(if (selected) p4d.accentTint2 else p4d.group)
                                .clickable(role = Role.Button) {
                                    val next = ModelCatalogEngine.selectHarness(pickerState, h.id)
                                    pickerState = next
                                    if (canChangeConfig) {
                                        onApplySelection(next.selectedHarnessId, next.selectedModelId, next.selectedEffortId)
                                    }
                                }
                                .padding(horizontal = 12.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                        ) {
                            AgentLogo(harness = h.id, size = 16)
                            Text(
                                text = h.label,
                                fontFamily = FontFamily.Monospace,
                                fontSize = P4dTypeScale.secondary,
                                fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                                color = if (selected) p4d.accent else p4d.t2,
                                maxLines = 1,
                            )
                        }
                    }
                }
            }

            // Tier 2: Scrollable LazyColumn model list with search (> 5 models) and full names/IDs
            SectionLabel(
                title = "模型",
                trailing = if (searchQuery.isNotBlank()) "${filteredModels.size}/${allModels.size}" else "${allModels.size}",
                top = 14,
            )
            if (showSearch) {
                OpusSearchField(
                    value = searchQuery,
                    placeholder = "搜索模型名称或 Provider",
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(bottom = 8.dp),
                    onValueChange = { searchQuery = it },
                    onClear = { searchQuery = "" },
                )
            }

            LazyColumn(
                modifier = Modifier
                    .fillMaxWidth()
                    .weight(1f, fill = false)
                    .heightIn(max = 320.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(p4d.group),
                contentPadding = PaddingValues(vertical = 2.dp),
            ) {
                if (filteredModels.isEmpty()) {
                    item("empty-models") {
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(vertical = 28.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = if (searchQuery.isNotBlank()) "没有匹配的模型" else "暂无可用模型",
                                fontSize = P4dTypeScale.secondary,
                                color = p4d.t3,
                            )
                        }
                    }
                } else {
                    itemsIndexed(
                        items = filteredModels,
                        key = { _, m -> m.id },
                    ) { idx, model ->
                        if (idx > 0) {
                            P4dHairline(modifier = Modifier.padding(start = 16.dp), color = p4d.sep)
                        }
                        val selected = model.id.equals(pickerState.selectedModelId, ignoreCase = true)
                        ModelPickerOptionRow(
                            model = model,
                            selected = selected,
                            enabled = canChangeConfig,
                            onClick = {
                                val next = ModelCatalogEngine.selectModel(pickerState, model.id)
                                pickerState = next
                                onApplySelection(next.selectedHarnessId, next.selectedModelId, next.selectedEffortId)
                            },
                        )
                    }
                }
            }

            // Tier 3: Legal thinking efforts for the selected Model (auto-clamped)
            SectionLabel("思考强度", top = 14)
            P4dSegmentedControl(
                count = legalEfforts.size,
                selectedIndex = activeEffortIndex,
                onSelect = { idx ->
                    if (!canChangeConfig) return@P4dSegmentedControl
                    val next = ModelCatalogEngine.selectEffort(pickerState, legalEfforts[idx].id)
                    pickerState = next
                    onApplySelection(next.selectedHarnessId, next.selectedModelId, next.selectedEffortId)
                },
                modifier = Modifier.fillMaxWidth(),
                itemHeight = 38.dp,
            ) { idx, selected ->
                Text(
                    text = legalEfforts[idx].label,
                    fontSize = P4dTypeScale.secondary,
                    fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                    color = if (selected) p4d.t1 else p4d.t2,
                    maxLines = 1,
                )
            }

            pickerState.clampNote?.let { note ->
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(top = 10.dp, start = 4.dp, end = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Icon(P4dIcons.Info, contentDescription = null, modifier = Modifier.size(16.dp), tint = p4d.accent)
                    Text(
                        text = note,
                        fontSize = 13.sp,
                        color = p4d.accent,
                    )
                }
            }

            Spacer(Modifier.height(16.dp))
        }
    }
}

/** Auxiliary session actions sheet (Files / Changes / Stop) styled cleanly in Opus iOS grouped style. */
@Composable
internal fun ConversationControlsSheet(
    isRunning: Boolean,
    canStop: Boolean = true,
    canReadFiles: Boolean,
    canReadDiff: Boolean = canReadFiles,
    onStop: () -> Unit,
    onOpenChanges: () -> Unit,
    onOpenFiles: () -> Unit,
    onDismiss: () -> Unit,
) {
    val p4d = p4dColors()
    P4dSheet(dismiss = onDismiss, containerColor = p4d.elev) {
        SheetHeader(title = "会话操作", dismiss = onDismiss)
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .navigationBarsPadding()
                .padding(horizontal = 16.dp, vertical = 4.dp),
        ) {
            InsetCard {
                ControlActionRow(
                    title = "查看本次变更 Diff",
                    icon = P4dIcons.File,
                    enabled = canReadDiff,
                    onClick = {
                        onDismiss()
                        onOpenChanges()
                    },
                )
                P4dHairline(modifier = Modifier.padding(start = 52.dp), color = p4d.sep)
                ControlActionRow(
                    title = "浏览工作区文件",
                    icon = P4dIcons.Folder,
                    enabled = canReadFiles,
                    onClick = {
                        onDismiss()
                        onOpenFiles()
                    },
                )
                if (isRunning && canStop) {
                    P4dHairline(modifier = Modifier.padding(start = 52.dp), color = p4d.sep)
                    ControlActionRow(
                        title = "停止当前运行",
                        icon = P4dIcons.Stop,
                        tint = p4d.red,
                        showChevron = false,
                        onClick = {
                            onDismiss()
                            onStop()
                        },
                    )
                }
            }
            Spacer(Modifier.height(16.dp))
        }
    }
}

@Composable
private fun ControlActionRow(
    title: String,
    icon: ImageVector,
    tint: Color = Color.Unspecified,
    showChevron: Boolean = true,
    enabled: Boolean = true,
    onClick: () -> Unit,
) {
    val p4d = p4dColors()
    val resolvedTint = when {
        tint != Color.Unspecified -> tint
        enabled -> p4d.t1
        else -> p4d.t4
    }
    Surface(
        onClick = onClick,
        enabled = enabled,
        modifier = Modifier.fillMaxWidth(),
        color = Color.Transparent,
    ) {
        Row(
            modifier = Modifier
                .height(52.dp)
                .padding(horizontal = 16.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Icon(icon, contentDescription = null, modifier = Modifier.size(20.dp), tint = resolvedTint)
            Text(
                text = title,
                modifier = Modifier.weight(1f),
                fontSize = P4dTypeScale.primary,
                color = resolvedTint,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            if (showChevron) {
                Icon(P4dIcons.ChevronRight, contentDescription = null, modifier = Modifier.size(18.dp), tint = p4d.t4)
            }
        }
    }
}
