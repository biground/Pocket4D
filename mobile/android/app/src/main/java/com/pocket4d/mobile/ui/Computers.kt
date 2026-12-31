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
import com.pocket4d.mobile.data.HostConnectionStatus
import com.pocket4d.mobile.data.P4dThemePreference
import com.pocket4d.mobile.data.PairedHostRecord
import com.pocket4d.mobile.data.RemoteCapabilities
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors
import com.pocket4d.mobile.ui.theme.p4dIsDark
import kotlinx.coroutines.delay
import java.util.Locale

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
    onSelectTheme: (P4dThemePreference) -> Unit = {},
    onSelectHost: (String) -> Unit,
    onReconnectHost: (String) -> Unit,
    onRemoveHost: (String) -> Unit,
    onAddHost: () -> Unit,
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
