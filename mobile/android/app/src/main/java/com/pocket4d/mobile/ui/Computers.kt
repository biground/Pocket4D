@file:OptIn(androidx.compose.material3.ExperimentalMaterial3Api::class)

package com.pocket4d.mobile.ui

import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.AppUpdateUiState
import com.pocket4d.mobile.data.AndroidReleaseInfo
import com.pocket4d.mobile.data.HostConnectionStatus
import com.pocket4d.mobile.data.P4dThemePreference
import com.pocket4d.mobile.data.PairedHostRecord
import com.pocket4d.mobile.data.RemoteCapabilities
import com.pocket4d.mobile.data.UpdateSource
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors
import com.pocket4d.mobile.ui.theme.p4dIsDark
import kotlinx.coroutines.delay
import java.util.Locale
import kotlin.math.roundToInt

private fun inferHostOsIcon(displayName: String): ImageVector {
    val lower = displayName.lowercase(Locale.ROOT)
    return when {
        lower.contains("mac") || lower.contains("book") || lower.contains("laptop") -> P4dIcons.Laptop
        lower.contains("ubuntu") || lower.contains("linux") || lower.contains("server") || lower.contains("build") -> P4dIcons.Server
        else -> P4dIcons.Monitor
    }
}

private fun formatMinimalHostStatus(host: PairedHostRecord, status: HostConnectionStatus?): String {
    val connected = status?.connected == true
    if (!connected) {
        return if ((status?.reconnectAttempts ?: 0) > 0) "离线 · 等待重连" else "离线"
    }
    val transport = status?.transport.orEmpty()
    val mode = when {
        transport.contains("relay", ignoreCase = true) -> "中继"
        transport.contains("direct", ignoreCase = true) -> "局域网"
        host.endpoints.isNotEmpty() -> "局域网"
        !host.relayUrl.isNullOrBlank() -> "中继"
        else -> "在线"
    }
    return "$mode · 在线"
}

/**
 * 1:1 with `#screen-hosts` in `wo188-mobile-redesign-opus.html`:
 * Minimal iOS grouped list (`p4d.bgGrouped` canvas, `p4d.group` 14dp cards, `68dp` inset hairlines):
 * - Header: 28sp `"电脑"` + right accent `P4dIcons.Scan` pairing button + scroll-triggered hairline
 * - Paired host cells: 40dp OS icon tile + Host Name + 1-line status (`局域网 · 在线` / `离线`) + Check / `切换` / `重连`
 * - End-to-end encryption footnote + clean `"配对新电脑"` action row + theme preference row
 */
@Composable
internal fun ComputersTabScreen(
    hosts: List<PairedHostRecord>,
    selectedHostId: String?,
    hostStatuses: Map<String, HostConnectionStatus>,
    capabilities: RemoteCapabilities?,
    themePreference: P4dThemePreference = P4dThemePreference.SYSTEM,
    currentAppVersion: String = "0.2.1",
    updateSource: UpdateSource = UpdateSource.AUTO,
    appUpdateState: AppUpdateUiState = AppUpdateUiState.Idle,
    onSelectTheme: (P4dThemePreference) -> Unit = {},
    onSelectUpdateSource: (UpdateSource) -> Unit = {},
    onSelectHost: (String) -> Unit,
    onReconnectHost: (String) -> Unit,
    onRemoveHost: (String) -> Unit,
    onAddHost: () -> Unit,
    onCheckForUpdate: () -> Unit = {},
    onDownloadUpdate: (AndroidReleaseInfo) -> Unit = {},
    onCancelUpdateDownload: () -> Unit = {},
    onInstallUpdate: () -> Unit = {},
    onRetryUpdate: () -> Unit = {},
) {
    val p4d = p4dColors()
    val isDark = p4dIsDark()
    var detailHostId by remember { mutableStateOf<String?>(null) }
    var showThemeSheet by remember { mutableStateOf(false) }
    var revealedHostId by remember { mutableStateOf<String?>(null) }
    var confirmRemove by remember { mutableStateOf<PairedHostRecord?>(null) }
    val scrollState = rememberScrollState()
    val scrolled by remember { derivedStateOf { scrollState.value > 4 } }
    val hairlineAlpha by animateFloatAsState(if (scrolled) 1f else 0f, tween(200), label = "hosts-sep")

    val detailHost = hosts.firstOrNull { it.hostId == detailHostId }
    if (detailHost != null) {
        HostDetailScreen(
            host = detailHost,
            active = detailHost.hostId == selectedHostId,
            status = hostStatuses[detailHost.hostId],
            capabilities = if (detailHost.hostId == selectedHostId) capabilities else null,
            onBack = { detailHostId = null },
            onReconnect = { onReconnectHost(detailHost.hostId) },
            onSwitchAndConnect = {
                onSelectHost(detailHost.hostId)
                onReconnectHost(detailHost.hostId)
            },
            onRemove = {
                detailHostId = null
                onRemoveHost(detailHost.hostId)
            },
        )
        return
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(p4d.bgGrouped),
    ) {
        // Minimal Opus Header (`h-head`: 28sp Display Title + right accent scan button)
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .background(p4d.bgGrouped)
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
                    text = "电脑",
                    modifier = Modifier.weight(1f),
                    fontSize = P4dTypeScale.display,
                    fontWeight = FontWeight.Bold,
                    letterSpacing = (-0.6).sp,
                    color = p4d.t1,
                    maxLines = 1,
                )
                P4dIconButton(
                    icon = P4dIcons.Scan,
                    contentDescription = "配对新电脑",
                    tint = p4d.accent,
                    iconSize = 22.dp,
                    onClick = onAddHost,
                )
            }
            P4dHairline(modifier = Modifier.alpha(hairlineAlpha), color = p4d.sep)
        }

        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(scrollState)
                .padding(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 100.dp),
        ) {
            SectionLabel("已配对", top = 4)

            if (hosts.isEmpty()) {
                InsetCard {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 20.dp, vertical = 28.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = "还没有已配对的电脑",
                            fontSize = P4dTypeScale.secondary,
                            color = p4d.t3,
                        )
                    }
                }
            } else {
                InsetCard {
                    hosts.forEachIndexed { idx, host ->
                        if (idx > 0) {
                            P4dHairline(modifier = Modifier.padding(start = 68.dp), color = p4d.sep)
                        }
                        val status = hostStatuses[host.hostId]
                        val online = status?.connected == true
                        val active = host.hostId == selectedHostId
                        val statusText = formatMinimalHostStatus(host, status)

                        SwipeMenuRow(
                            actions = listOf(
                                RowSwipeAction(
                                    title = "解绑",
                                    icon = P4dIcons.Trash,
                                    color = p4d.red,
                                    perform = {
                                        revealedHostId = null
                                        confirmRemove = host
                                    },
                                )
                            ),
                            enabled = true,
                            revealed = revealedHostId == host.hostId,
                            onReveal = { revealedHostId = if (it) host.hostId else null },
                        ) { closeSwipe ->
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .background(p4d.group)
                                    .heightIn(min = 64.dp)
                                    .clickable(role = Role.Button) {
                                        if (!closeSwipe()) {
                                            detailHostId = host.hostId
                                        }
                                    }
                                    .padding(horizontal = 16.dp, vertical = 10.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(12.dp),
                            ) {
                                // 40dp rounded-10dp OS icon tile (`.os-tile`)
                                Box(
                                    modifier = Modifier
                                        .size(40.dp)
                                        .clip(RoundedCornerShape(10.dp))
                                        .background(if (active) p4d.accentTint else p4d.fill),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Icon(
                                        imageVector = inferHostOsIcon(host.displayName),
                                        contentDescription = null,
                                        modifier = Modifier.size(22.dp),
                                        tint = if (active) p4d.accent else p4d.t1,
                                    )
                                }

                                // Host name + 1-line status (zero stat grids or badge clutter)
                                Column(
                                    modifier = Modifier.weight(1f),
                                    verticalArrangement = Arrangement.spacedBy(2.dp),
                                ) {
                                    Text(
                                        text = host.displayName,
                                        fontSize = P4dTypeScale.primary,
                                        fontWeight = FontWeight.Medium,
                                        color = p4d.t1,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    Row(
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                                    ) {
                                        Box(
                                            modifier = Modifier
                                                .size(7.dp)
                                                .clip(CircleShape)
                                                .background(if (online) p4d.green else p4d.t4),
                                        )
                                        Text(
                                            text = statusText,
                                            fontSize = P4dTypeScale.secondary,
                                            color = if (online) p4d.t2 else p4d.t3,
                                            maxLines = 1,
                                            overflow = TextOverflow.Ellipsis,
                                        )
                                    }
                                }

                                // Trailing check / Switch / Reconnect pill (`>= 44dp` tap area)
                                when {
                                    active -> {
                                        Box(
                                            modifier = Modifier.size(40.dp),
                                            contentAlignment = Alignment.CenterEnd,
                                        ) {
                                            Icon(
                                                imageVector = P4dIcons.Check,
                                                contentDescription = "当前电脑",
                                                modifier = Modifier.size(22.dp),
                                                tint = p4d.accent,
                                            )
                                        }
                                    }
                                    online -> {
                                        Box(
                                            modifier = Modifier
                                                .height(40.dp)
                                                .clickable(role = Role.Button) { onSelectHost(host.hostId) },
                                            contentAlignment = Alignment.Center,
                                        ) {
                                            Box(
                                                modifier = Modifier
                                                    .height(30.dp)
                                                    .clip(RoundedCornerShape(15.dp))
                                                    .background(p4d.fill2)
                                                    .padding(horizontal = 14.dp),
                                                contentAlignment = Alignment.Center,
                                            ) {
                                                Text(
                                                    text = "切换",
                                                    fontSize = P4dTypeScale.secondary,
                                                    fontWeight = FontWeight.SemiBold,
                                                    color = p4d.t1,
                                                )
                                            }
                                        }
                                    }
                                    else -> {
                                        Box(
                                            modifier = Modifier
                                                .height(40.dp)
                                                .clickable(role = Role.Button) { onReconnectHost(host.hostId) },
                                            contentAlignment = Alignment.Center,
                                        ) {
                                            Box(
                                                modifier = Modifier
                                                    .height(30.dp)
                                                    .clip(RoundedCornerShape(15.dp))
                                                    .background(p4d.accentTint)
                                                    .padding(horizontal = 14.dp),
                                                contentAlignment = Alignment.Center,
                                            ) {
                                                Text(
                                                    text = "重连",
                                                    fontSize = P4dTypeScale.secondary,
                                                    fontWeight = FontWeight.SemiBold,
                                                    color = p4d.accent,
                                                )
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            Text(
                text = "内容仅在手机与已配对电脑之间端到端加密传输，中继只转发密文。",
                modifier = Modifier.padding(start = 16.dp, end = 16.dp, top = 8.dp),
                fontSize = 13.sp,
                lineHeight = 19.sp,
                color = p4d.t3,
            )

            // Pair New Computer action group
            Spacer(Modifier.height(24.dp))
            InsetCard {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .heightIn(min = 52.dp)
                        .clickable(role = Role.Button, onClick = onAddHost)
                        .padding(horizontal = 16.dp, vertical = 10.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Icon(P4dIcons.PlusCircle, contentDescription = null, modifier = Modifier.size(22.dp), tint = p4d.accent)
                    Text(
                        text = "配对新电脑",
                        fontSize = P4dTypeScale.primary,
                        fontWeight = FontWeight.Medium,
                        color = p4d.accent,
                    )
                }
            }

            // Clean iOS grouped Theme appearance entry
            Spacer(Modifier.height(24.dp))
            InsetCard {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .heightIn(min = 52.dp)
                        .clickable(role = Role.Button) { showThemeSheet = true }
                        .padding(horizontal = 16.dp, vertical = 10.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Icon(
                        imageVector = if (isDark) P4dIcons.Moon else P4dIcons.Sun,
                        contentDescription = null,
                        modifier = Modifier.size(22.dp),
                        tint = p4d.t2,
                    )
                    Text(
                        text = "外观主题",
                        modifier = Modifier.weight(1f),
                        fontSize = P4dTypeScale.primary,
                        fontWeight = FontWeight.Medium,
                        color = p4d.t1,
                    )
                    Text(
                        text = when (themePreference) {
                            P4dThemePreference.SYSTEM -> "跟随系统"
                            P4dThemePreference.DARK -> "深色"
                            P4dThemePreference.LIGHT -> "浅色"
                        },
                        fontSize = P4dTypeScale.secondary,
                        color = p4d.t3,
                    )
                    Icon(P4dIcons.ChevronRight, contentDescription = null, modifier = Modifier.size(18.dp), tint = p4d.t4)
                }
            }

            // WO-199 / WO-203: Mobile 2.0 iOS-grouped App Self-Update card
            SectionLabel("应用更新", top = 24)
            AppUpdateCard(
                currentVersion = currentAppVersion,
                updateSource = updateSource,
                state = appUpdateState,
                onSelectUpdateSource = onSelectUpdateSource,
                onCheckForUpdate = onCheckForUpdate,
                onDownloadUpdate = onDownloadUpdate,
                onCancelDownload = onCancelUpdateDownload,
                onInstallUpdate = onInstallUpdate,
                onRetryUpdate = onRetryUpdate,
            )
        }
    }

    if (showThemeSheet) {
        P4dSheet(dismiss = { showThemeSheet = false }, containerColor = p4d.elev) {
            SheetHeader(title = "外观主题", dismiss = { showThemeSheet = false })
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .navigationBarsPadding()
                    .padding(horizontal = 16.dp, vertical = 4.dp),
            ) {
                InsetCard {
                    val opts = listOf(
                        Triple(P4dThemePreference.SYSTEM, "跟随系统", "自动匹配系统深浅色外观"),
                        Triple(P4dThemePreference.DARK, "深色", "暖黑曜石画布与琥珀强调"),
                        Triple(P4dThemePreference.LIGHT, "浅色", "温润纸瓷画布与铜棕强调"),
                    )
                    opts.forEachIndexed { idx, (pref, title, desc) ->
                        if (idx > 0) P4dHairline(modifier = Modifier.padding(start = 16.dp), color = p4d.sep)
                        OptionLine(
                            title = title,
                            detail = desc,
                            trailing = if (themePreference == pref) {
                                { Icon(P4dIcons.Check, null, Modifier.size(22.dp), tint = p4d.accent) }
                            } else null,
                            action = {
                                onSelectTheme(pref)
                                showThemeSheet = false
                            },
                        )
                    }
                }
                Spacer(Modifier.height(16.dp))
            }
        }
    }

    confirmRemove?.let { host ->
        AlertDialog(
            onDismissRequest = { confirmRemove = null },
            containerColor = p4d.elev,
            title = { Text("解绑电脑？", fontSize = P4dTypeScale.nav, fontWeight = FontWeight.SemiBold, color = p4d.t1) },
            text = { Text("确定解绑「${host.displayName}」吗？解绑后需要重新配对。", fontSize = P4dTypeScale.secondary, color = p4d.t2) },
            confirmButton = {
                TextButton(onClick = {
                    confirmRemove = null
                    onRemoveHost(host.hostId)
                }) {
                    Text("解绑", color = p4d.red, fontWeight = FontWeight.SemiBold)
                }
            },
            dismissButton = {
                TextButton(onClick = { confirmRemove = null }) {
                    Text("取消", color = p4d.t2)
                }
            },
        )
    }
}

private fun formatUpdateMb(bytes: Long): String =
    String.format(Locale.US, "%.1f", bytes.coerceAtLeast(0L) / (1024.0 * 1024.0))

@Composable
private fun AppUpdateCard(
    currentVersion: String,
    updateSource: UpdateSource,
    state: AppUpdateUiState,
    onSelectUpdateSource: (UpdateSource) -> Unit,
    onCheckForUpdate: () -> Unit,
    onDownloadUpdate: (AndroidReleaseInfo) -> Unit,
    onCancelDownload: () -> Unit,
    onInstallUpdate: () -> Unit,
    onRetryUpdate: () -> Unit,
) {
    val p4d = p4dColors()
    val displayVersion = currentVersion.trim().removePrefix("v").removePrefix("V").ifEmpty { "0.2.1" }
    val checkEnabled = state !is AppUpdateUiState.Checking &&
        state !is AppUpdateUiState.Downloading &&
        state !is AppUpdateUiState.Verifying
    val sourceEnabled = state !is AppUpdateUiState.Downloading &&
        state !is AppUpdateUiState.Verifying

    InsetCard {
        // Primary version row: current version + 检查更新 action
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .heightIn(min = 58.dp)
                .padding(horizontal = 16.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Box(
                modifier = Modifier.size(24.dp),
                contentAlignment = Alignment.Center,
            ) {
                when (state) {
                    is AppUpdateUiState.Checking -> DeliveryLoadingMark(20, color = p4d.accent)
                    is AppUpdateUiState.Verifying -> WorkingMark(20.dp, color = p4d.accent)
                    is AppUpdateUiState.UpToDate,
                    is AppUpdateUiState.ReadyToInstall -> Icon(
                        imageVector = P4dIcons.CheckCircle,
                        contentDescription = null,
                        modifier = Modifier.size(22.dp),
                        tint = p4d.green,
                    )
                    is AppUpdateUiState.Available,
                    is AppUpdateUiState.Downloading -> Icon(
                        imageVector = P4dIcons.Download,
                        contentDescription = null,
                        modifier = Modifier.size(22.dp),
                        tint = p4d.accent,
                    )
                    is AppUpdateUiState.Error -> Icon(
                        imageVector = P4dIcons.XCircle,
                        contentDescription = null,
                        modifier = Modifier.size(22.dp),
                        tint = p4d.red,
                    )
                    is AppUpdateUiState.Idle -> Icon(
                        imageVector = P4dIcons.Download,
                        contentDescription = null,
                        modifier = Modifier.size(22.dp),
                        tint = p4d.t2,
                    )
                }
            }

            Column(
                modifier = Modifier.weight(1f),
                verticalArrangement = Arrangement.spacedBy(2.dp),
            ) {
                Text(
                    text = "v$displayVersion",
                    fontSize = P4dTypeScale.primary,
                    fontWeight = FontWeight.Medium,
                    color = p4d.t1,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                )
                val statusText = when (state) {
                    is AppUpdateUiState.Idle -> "当前版本"
                    is AppUpdateUiState.Checking -> "正在检查更新..."
                    is AppUpdateUiState.UpToDate -> "已是最新版本"
                    is AppUpdateUiState.Available -> "有新版本可更新"
                    is AppUpdateUiState.Downloading -> "正在下载 v${state.release.normalizedVersion}"
                    is AppUpdateUiState.Verifying -> "正在校验 SHA-256..."
                    is AppUpdateUiState.ReadyToInstall -> "v${state.release.normalizedVersion} 已下载并校验通过"
                    is AppUpdateUiState.Error -> "更新检查或下载未完成"
                }
                val statusColor = when (state) {
                    is AppUpdateUiState.UpToDate,
                    is AppUpdateUiState.ReadyToInstall -> p4d.green
                    is AppUpdateUiState.Available,
                    is AppUpdateUiState.Verifying -> p4d.accent
                    is AppUpdateUiState.Error -> p4d.red
                    else -> p4d.t3
                }
                Text(
                    text = statusText,
                    fontSize = P4dTypeScale.secondary,
                    color = statusColor,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }

            Box(
                modifier = Modifier
                    .heightIn(min = 44.dp)
                    .clickable(enabled = checkEnabled, role = Role.Button, onClick = onCheckForUpdate),
                contentAlignment = Alignment.Center,
            ) {
                Box(
                    modifier = Modifier
                        .height(30.dp)
                        .clip(RoundedCornerShape(15.dp))
                        .background(if (checkEnabled) p4d.fill2 else p4d.fill)
                        .padding(horizontal = 14.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        text = if (state is AppUpdateUiState.Checking) "检查中" else "检查更新",
                        fontSize = P4dTypeScale.secondary,
                        fontWeight = FontWeight.SemiBold,
                        color = if (checkEnabled) p4d.t1 else p4d.t4,
                    )
                }
            }
        }

        // Update mirror source selector (自动 / GitCode / GitHub)
        P4dHairline(modifier = Modifier.padding(start = 16.dp), color = p4d.sep)
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .heightIn(min = 50.dp)
                .padding(horizontal = 16.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(
                text = "更新源",
                fontSize = P4dTypeScale.secondary,
                fontWeight = FontWeight.Medium,
                color = p4d.t2,
            )
            Spacer(Modifier.weight(1f))
            Row(
                modifier = Modifier
                    .clip(RoundedCornerShape(10.dp))
                    .background(p4d.fill)
                    .padding(2.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(2.dp),
            ) {
                UpdateSource.entries.forEach { option ->
                    val selected = updateSource == option
                    Box(
                        modifier = Modifier
                            .heightIn(min = 32.dp)
                            .clip(RoundedCornerShape(8.dp))
                            .background(if (selected) p4d.accentTint else p4d.fill)
                            .clickable(enabled = sourceEnabled, role = Role.Button) {
                                onSelectUpdateSource(option)
                            }
                            .padding(horizontal = 10.dp, vertical = 6.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = option.label,
                            fontSize = 13.sp,
                            fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                            color = when {
                                !sourceEnabled -> p4d.t4
                                selected -> p4d.accent
                                else -> p4d.t2
                            },
                            maxLines = 1,
                        )
                    }
                }
            }
        }

        // Secondary action/status panel for active update states
        when (state) {
            is AppUpdateUiState.Available -> {
                P4dHairline(modifier = Modifier.padding(start = 16.dp), color = p4d.sep)
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 16.dp, vertical = 14.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .size(7.dp)
                                .clip(CircleShape)
                                .background(p4d.accent),
                        )
                        Text(
                            text = "发现新版本 v${state.release.normalizedVersion}",
                            modifier = Modifier.weight(1f),
                            fontSize = P4dTypeScale.primary,
                            fontWeight = FontWeight.SemiBold,
                            color = p4d.t1,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                        )
                        Box(
                            modifier = Modifier
                                .clip(RoundedCornerShape(6.dp))
                                .background(p4d.fill2)
                                .padding(horizontal = 7.dp, vertical = 2.dp),
                        ) {
                            Text(
                                text = state.release.source.label,
                                fontSize = 11.sp,
                                fontWeight = FontWeight.Medium,
                                color = p4d.t2,
                                maxLines = 1,
                            )
                        }
                        if (state.release.apkSize > 0L) {
                            Text(
                                text = "${formatUpdateMb(state.release.apkSize)} MB",
                                fontSize = P4dTypeScale.secondary,
                                color = p4d.t3,
                                style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                            )
                        }
                    }

                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 44.dp)
                            .clip(RoundedCornerShape(12.dp))
                            .background(p4d.accent)
                            .clickable(role = Role.Button) { onDownloadUpdate(state.release) }
                            .padding(horizontal = 16.dp, vertical = 10.dp),
                        horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.CenterHorizontally),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Icon(
                            imageVector = P4dIcons.Download,
                            contentDescription = null,
                            modifier = Modifier.size(18.dp),
                            tint = p4d.onAccent,
                        )
                        Text(
                            text = "一键下载更新",
                            fontSize = P4dTypeScale.primary,
                            fontWeight = FontWeight.SemiBold,
                            color = p4d.onAccent,
                        )
                    }
                }
            }

            is AppUpdateUiState.Downloading -> {
                val animatedProgress by animateFloatAsState(
                    targetValue = state.progress.coerceIn(0f, 1f),
                    animationSpec = tween(140),
                    label = "apk-update-progress",
                )
                val percent = (state.progress * 100f).roundToInt().coerceIn(0, 100)
                val progressLabel = if (state.totalBytes > 0L) {
                    "$percent% · ${formatUpdateMb(state.downloadedBytes)} / ${formatUpdateMb(state.totalBytes)} MB"
                } else {
                    "已下载 ${formatUpdateMb(state.downloadedBytes)} MB"
                }

                P4dHairline(modifier = Modifier.padding(start = 16.dp), color = p4d.sep)
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 16.dp, vertical = 14.dp),
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(6.dp)
                            .clip(RoundedCornerShape(3.dp))
                            .background(p4d.fill2),
                    ) {
                        Box(
                            modifier = Modifier
                                .fillMaxWidth(animatedProgress)
                                .height(6.dp)
                                .clip(RoundedCornerShape(3.dp))
                                .background(p4d.accent),
                        )
                    }

                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Text(
                            text = progressLabel,
                            modifier = Modifier.weight(1f),
                            fontSize = P4dTypeScale.secondary,
                            color = p4d.t2,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                        )
                        Box(
                            modifier = Modifier
                                .heightIn(min = 44.dp)
                                .clickable(role = Role.Button, onClick = onCancelDownload),
                            contentAlignment = Alignment.Center,
                        ) {
                            Box(
                                modifier = Modifier
                                    .height(30.dp)
                                    .clip(RoundedCornerShape(15.dp))
                                    .background(p4d.fill2)
                                    .padding(horizontal = 14.dp),
                                contentAlignment = Alignment.Center,
                            ) {
                                Text(
                                    text = "取消",
                                    fontSize = P4dTypeScale.secondary,
                                    fontWeight = FontWeight.SemiBold,
                                    color = p4d.t1,
                                )
                            }
                        }
                    }
                }
            }

            is AppUpdateUiState.Verifying -> {
                P4dHairline(modifier = Modifier.padding(start = 16.dp), color = p4d.sep)
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 16.dp, vertical = 14.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    WorkingMark(16.dp, color = p4d.accent)
                    Text(
                        text = "正在校验 SHA-256...",
                        fontSize = P4dTypeScale.secondary,
                        fontWeight = FontWeight.Medium,
                        color = p4d.t2,
                    )
                }
            }

            is AppUpdateUiState.ReadyToInstall -> {
                P4dHairline(modifier = Modifier.padding(start = 16.dp), color = p4d.sep)
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 16.dp, vertical = 14.dp),
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    if (state.needsUnknownSourcesPermission) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clip(RoundedCornerShape(10.dp))
                                .background(p4d.accentTint)
                                .padding(horizontal = 12.dp, vertical = 10.dp),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalAlignment = Alignment.Top,
                        ) {
                            Icon(
                                imageVector = P4dIcons.Info,
                                contentDescription = null,
                                modifier = Modifier
                                    .padding(top = 1.dp)
                                    .size(16.dp),
                                tint = p4d.accent,
                            )
                            Text(
                                text = "请先允许「安装未知应用」权限；授权后返回再次点击「立即安装」即可直接安装，无需重新下载。",
                                fontSize = P4dTypeScale.secondary,
                                lineHeight = 19.sp,
                                color = p4d.t2,
                            )
                        }
                    }

                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 44.dp)
                            .clip(RoundedCornerShape(12.dp))
                            .background(p4d.accent)
                            .clickable(role = Role.Button, onClick = onInstallUpdate)
                            .padding(horizontal = 16.dp, vertical = 10.dp),
                        horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.CenterHorizontally),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Icon(
                            imageVector = P4dIcons.CheckCircle,
                            contentDescription = null,
                            modifier = Modifier.size(18.dp),
                            tint = p4d.onAccent,
                        )
                        Text(
                            text = "立即安装",
                            fontSize = P4dTypeScale.primary,
                            fontWeight = FontWeight.SemiBold,
                            color = p4d.onAccent,
                        )
                    }
                }
            }

            is AppUpdateUiState.Error -> {
                P4dHairline(modifier = Modifier.padding(start = 16.dp), color = p4d.sep)
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 16.dp, vertical = 12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Row(
                        modifier = Modifier
                            .weight(1f)
                            .clip(RoundedCornerShape(10.dp))
                            .background(p4d.redTint)
                            .padding(horizontal = 12.dp, vertical = 8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Icon(
                            imageVector = P4dIcons.XCircle,
                            contentDescription = null,
                            modifier = Modifier.size(16.dp),
                            tint = p4d.red,
                        )
                        Text(
                            text = state.message,
                            fontSize = P4dTypeScale.secondary,
                            lineHeight = 19.sp,
                            color = p4d.red,
                        )
                    }

                    Box(
                        modifier = Modifier
                            .heightIn(min = 44.dp)
                            .clickable(role = Role.Button, onClick = onRetryUpdate),
                        contentAlignment = Alignment.Center,
                    ) {
                        Box(
                            modifier = Modifier
                                .height(30.dp)
                                .clip(RoundedCornerShape(15.dp))
                                .background(p4d.accentTint)
                                .padding(horizontal = 14.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = "重试",
                                fontSize = P4dTypeScale.secondary,
                                fontWeight = FontWeight.SemiBold,
                                color = p4d.accent,
                            )
                        }
                    }
                }
            }

            AppUpdateUiState.Idle,
            AppUpdateUiState.Checking,
            AppUpdateUiState.UpToDate -> Unit
        }
    }
}

@Composable
private fun HostDetailScreen(
    host: PairedHostRecord,
    active: Boolean,
    status: HostConnectionStatus?,
    capabilities: RemoteCapabilities?,
    onBack: () -> Unit,
    onReconnect: () -> Unit,
    onSwitchAndConnect: () -> Unit,
    onRemove: () -> Unit,
) {
    val p4d = p4dColors()
    val clipboard = LocalClipboardManager.current
    var copiedId by remember { mutableStateOf(false) }
    var confirmRemove by remember { mutableStateOf(false) }
    val scrollState = rememberScrollState()
    val scrolled by remember { derivedStateOf { scrollState.value > 4 } }
    val hairlineAlpha by animateFloatAsState(if (scrolled) 1f else 0f, tween(200), label = "host-detail-sep")

    LaunchedEffect(copiedId) {
        if (copiedId) {
            delay(1_600L)
            copiedId = false
        }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(p4d.bgGrouped),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .background(p4d.bgGrouped)
                .statusBarsPadding(),
        ) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(52.dp)
                    .padding(horizontal = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                P4dIconButton(
                    icon = P4dIcons.ChevronLeft,
                    contentDescription = "返回",
                    iconSize = 24.dp,
                    onClick = onBack,
                )
                Text(
                    text = host.displayName,
                    modifier = Modifier.weight(1f),
                    fontSize = P4dTypeScale.nav,
                    fontWeight = FontWeight.SemiBold,
                    color = p4d.t1,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            P4dHairline(modifier = Modifier.alpha(hairlineAlpha), color = p4d.sep)
        }

        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(scrollState)
                .padding(horizontal = 16.dp, vertical = 8.dp),
            verticalArrangement = Arrangement.spacedBy(20.dp),
        ) {
            InsetCard {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .heightIn(min = 52.dp)
                        .padding(horizontal = 16.dp, vertical = 12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Text("连接状态", modifier = Modifier.weight(1f), fontSize = P4dTypeScale.primary, color = p4d.t1)
                    Box(
                        modifier = Modifier
                            .size(7.dp)
                            .clip(CircleShape)
                            .background(if (status?.connected == true) p4d.green else p4d.t4),
                    )
                    Text(
                        text = formatMinimalHostStatus(host, status),
                        fontSize = P4dTypeScale.secondary,
                        color = p4d.t2,
                    )
                }
            }

            Column {
                SectionLabel("连接信息", top = 0)
                InsetCard {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 52.dp)
                            .clickable(role = Role.Button) {
                                clipboard.setText(AnnotatedString(host.hostId))
                                copiedId = true
                            }
                            .padding(horizontal = 16.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            Text("主机标识", fontSize = P4dTypeScale.primary, color = p4d.t1)
                            Text(
                                text = host.hostId,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 13.sp,
                                color = p4d.t3,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        Icon(
                            imageVector = if (copiedId) P4dIcons.Check else P4dIcons.Copy,
                            contentDescription = "复制主机 ID",
                            modifier = Modifier.size(18.dp),
                            tint = if (copiedId) p4d.green else p4d.t3,
                        )
                    }

                    host.endpoints.forEach { ep ->
                        P4dHairline(modifier = Modifier.padding(start = 16.dp), color = p4d.sep)
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 16.dp, vertical = 12.dp),
                            verticalArrangement = Arrangement.spacedBy(2.dp),
                        ) {
                            Text("局域网直连", fontSize = P4dTypeScale.primary, color = p4d.t1)
                            SelectionContainer {
                                Text(ep, fontFamily = FontFamily.Monospace, fontSize = 13.sp, color = p4d.t3)
                            }
                        }
                    }

                    if (!host.relayUrl.isNullOrBlank()) {
                        P4dHairline(modifier = Modifier.padding(start = 16.dp), color = p4d.sep)
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(horizontal = 16.dp, vertical = 12.dp),
                            verticalArrangement = Arrangement.spacedBy(2.dp),
                        ) {
                            Text("加密中继", fontSize = P4dTypeScale.primary, color = p4d.t1)
                            SelectionContainer {
                                Text(host.relayUrl, fontFamily = FontFamily.Monospace, fontSize = 13.sp, color = p4d.t3)
                            }
                        }
                    }
                }
            }

            InsetCard {
                SettingsCardRow(
                    icon = P4dIcons.Reset,
                    title = if (active) "重新连接" else "切换并连接",
                    titleColor = p4d.accent,
                    action = if (active) onReconnect else onSwitchAndConnect,
                )
                P4dHairline(modifier = Modifier.padding(start = 52.dp), color = p4d.sep)
                SettingsCardRow(
                    icon = P4dIcons.Trash,
                    title = "解绑此电脑",
                    titleColor = p4d.red,
                    action = { confirmRemove = true },
                )
            }

            Spacer(Modifier.height(24.dp))
        }
    }

    if (confirmRemove) {
        AlertDialog(
            onDismissRequest = { confirmRemove = false },
            containerColor = p4d.elev,
            title = { Text("解绑电脑？", fontSize = P4dTypeScale.nav, fontWeight = FontWeight.SemiBold, color = p4d.t1) },
            text = { Text("确定解绑「${host.displayName}」吗？", fontSize = P4dTypeScale.secondary, color = p4d.t2) },
            confirmButton = {
                TextButton(onClick = {
                    confirmRemove = false
                    onRemove()
                }) {
                    Text("解绑", color = p4d.red, fontWeight = FontWeight.SemiBold)
                }
            },
            dismissButton = {
                TextButton(onClick = { confirmRemove = false }) {
                    Text("取消", color = p4d.t2)
                }
            },
        )
    }
}
