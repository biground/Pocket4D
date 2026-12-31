@file:OptIn(
    androidx.compose.material3.ExperimentalMaterial3Api::class,
    androidx.compose.foundation.layout.ExperimentalLayoutApi::class,
)

package com.pocket4d.mobile.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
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
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors

/**
 * 1:1 with `#newSessionBackdrop` in `wo188-mobile-redesign-opus.html`:
 * Clean pill chips for Workspace + 3-tier Harness → Model → Thinking sync + grouped prompt textarea + 50dp primary CTA.
 */
@Composable
internal fun NewSessionSheet(
    workspaces: List<RemoteSharedWorkspaceInfo>,
    initialWorkspaceId: String?,
    capabilities: RemoteCapabilities?,
    isCreating: Boolean,
    errorMessage: String?,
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

    var pickerState by remember(capabilities) {
        mutableStateOf(
            ModelCatalogEngine.initialState(
                capabilities = capabilities,
                currentHarness = capabilities?.harnesses?.firstOrNull(),
                currentModelId = null,
                currentThinkingLevel = null,
            )
        )
    }
    var prompt by remember { mutableStateOf("") }

    // Map normalized harness id back to host's preferred wire name (e.g. "Codex" / "Pi" / "Agy")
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

            // Workspaces chips
            if (workspaces.isNotEmpty()) {
                SectionLabel("工作区", top = 4)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    workspaces.forEach { ws ->
                        val active = ws.sharedWorkspaceId == selectedWorkspaceId
                        Box(
                            modifier = Modifier
                                .height(34.dp)
                                .clip(RoundedCornerShape(17.dp))
                                .background(if (active) p4d.accentTint2 else p4d.group)
                                .clickable(enabled = !isCreating, role = Role.Button) {
                                    selectedWorkspaceId = ws.sharedWorkspaceId
                                }
                                .padding(horizontal = 14.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = ws.name,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 13.sp,
                                fontWeight = if (active) FontWeight.SemiBold else FontWeight.Medium,
                                color = if (active) p4d.accent else p4d.t2,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                }
            }

            // 3-tier Harness chips (`agy` / `codex` / `pi`)
            SectionLabel("Harness", top = 16)
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                pickerState.catalog.forEach { h ->
                    val active = h.id == pickerState.selectedHarnessId
                    Row(
                        modifier = Modifier
                            .height(34.dp)
                            .clip(RoundedCornerShape(17.dp))
                            .background(if (active) p4d.accentTint2 else p4d.group)
                            .clickable(enabled = !isCreating, role = Role.Button) {
                                pickerState = ModelCatalogEngine.selectHarness(pickerState, h.id)
                            }
                            .padding(horizontal = 14.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        AgentLogo(harness = h.id, size = 16)
                        Text(
                            text = h.label,
                            fontFamily = FontFamily.Monospace,
                            fontSize = P4dTypeScale.secondary,
                            fontWeight = if (active) FontWeight.SemiBold else FontWeight.Medium,
                            color = if (active) p4d.accent else p4d.t2,
                        )
                    }
                }
            }

            // Linked model chips + legal thinking efforts
            if (pickerState.activeHarness.models.isNotEmpty()) {
                SectionLabel("模型与思考强度", top = 16)
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    pickerState.activeHarness.models.forEach { m ->
                        val active = m.id == pickerState.selectedModelId
                        Box(
                            modifier = Modifier
                                .height(32.dp)
                                .clip(RoundedCornerShape(16.dp))
                                .background(if (active) p4d.accentTint2 else p4d.group)
                                .clickable(enabled = !isCreating, role = Role.Button) {
                                    pickerState = ModelCatalogEngine.selectModel(pickerState, m.id)
                                }
                                .padding(horizontal = 12.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = m.shortName,
                                fontSize = 13.sp,
                                fontWeight = if (active) FontWeight.SemiBold else FontWeight.Medium,
                                color = if (active) p4d.accent else p4d.t2,
                                maxLines = 1,
                            )
                        }
                    }
                }

                Spacer(Modifier.height(10.dp))
                val legalEfforts = pickerState.legalEfforts
                val effortIdx = legalEfforts.indexOfFirst { it.id == pickerState.selectedEffortId }.coerceAtLeast(0)
                P4dSegmentedControl(
                    count = legalEfforts.size,
                    selectedIndex = effortIdx,
                    onSelect = { idx ->
                        pickerState = ModelCatalogEngine.selectEffort(pickerState, legalEfforts[idx].id)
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
                        modifier = Modifier.padding(top = 8.dp),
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
}
