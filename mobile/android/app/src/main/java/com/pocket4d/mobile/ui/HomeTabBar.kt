package com.pocket4d.mobile.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.ui.theme.P4dSpace
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors

enum class P4dHomeTab(val label: String) {
    Sessions("会话"),
    Hosts("电脑"),
    Search("搜索"),
    Settings("设置"),
}

private data class OpusTabItem(
    val id: String,
    val label: String,
    val icon: ImageVector,
    val selected: Boolean,
    val badgeCount: Int = 0,
    val badgeExact: Boolean = true,
    val showDot: Boolean = false,
    val onClick: () -> Unit,
)

/**
 * 1:1 with `.tabbar` in `wo188-mobile-redesign-opus.html`:
 * Translucent frosted `p4d.bar`, 0.5dp `p4d.sep` top hairline, 49dp content height + safe-bottom,
 * 3 focused navigation destinations: `会话` (with compact 18dp accent badge) · `阅读` · `电脑`.
 */
@Composable
internal fun HomeTabBar(
    selection: P4dHomeTab,
    attentionCount: Int,
    attentionCountIsExact: Boolean = true,
    offlineHostCount: Int = 0,
    hasAppUpdate: Boolean = false,
    onSelect: (P4dHomeTab) -> Unit,
    onOpenReader: () -> Unit = {},
) {
    val p4d = p4dColors()
    val items = listOf(
        OpusTabItem(
            id = "sessions",
            label = "会话",
            icon = P4dIcons.Chat,
            selected = selection != P4dHomeTab.Hosts,
            badgeCount = attentionCount,
            badgeExact = attentionCountIsExact,
            onClick = { onSelect(P4dHomeTab.Sessions) },
        ),
        OpusTabItem(
            id = "reader",
            label = "阅读",
            icon = P4dIcons.Reader,
            selected = false,
            onClick = onOpenReader,
        ),
        OpusTabItem(
            id = "hosts",
            label = "电脑",
            icon = P4dIcons.Monitor,
            selected = selection == P4dHomeTab.Hosts,
            badgeCount = 0,
            showDot = hasAppUpdate,
            onClick = { onSelect(P4dHomeTab.Hosts) },
        ),
    )

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .background(p4d.bar),
    ) {
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .height(P4dSpace.hairline)
                .background(p4d.sep),
        )
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .navigationBarsPadding()
                .height(49.dp)
                .padding(horizontal = 24.dp),
            contentAlignment = Alignment.Center,
        ) {
            Row(
                modifier = Modifier
                    .widthIn(max = 520.dp)
                    .fillMaxWidth()
                    .fillMaxHeight()
                    .selectableGroup(),
                horizontalArrangement = Arrangement.SpaceAround,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                items.forEach { tab ->
                    val tint = if (tab.selected) p4d.accent else p4d.t3
                    val badgeText = when {
                        tab.badgeCount > 99 -> "99+"
                        !tab.badgeExact -> "${tab.badgeCount}+"
                        else -> tab.badgeCount.toString()
                    }
                    Column(
                        modifier = Modifier
                            .widthIn(min = 84.dp)
                            .fillMaxHeight()
                            .semantics {
                                if (tab.badgeCount > 0) {
                                    stateDescription = badgeText
                                } else if (tab.showDot) {
                                    stateDescription = "有可用更新"
                                }
                            }
                            .selectable(
                                selected = tab.selected,
                                interactionSource = remember(tab.id) { MutableInteractionSource() },
                                indication = null,
                                role = Role.Tab,
                                onClick = tab.onClick,
                            ),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(2.dp, Alignment.CenterVertically),
                    ) {
                        Box(Modifier.size(28.dp), contentAlignment = Alignment.Center) {
                            Icon(
                                imageVector = tab.icon,
                                contentDescription = tab.label,
                                modifier = Modifier.size(26.dp),
                                tint = tint,
                            )
                            if (tab.badgeCount > 0) {
                                Box(
                                    modifier = Modifier
                                        .align(Alignment.TopEnd)
                                        .offset(x = 10.dp, y = (-3).dp)
                                        .heightIn(min = 18.dp)
                                        .widthIn(min = 18.dp)
                                        .clip(RoundedCornerShape(9.dp))
                                        .background(p4d.bg)
                                        .padding(2.dp)
                                        .clip(RoundedCornerShape(9.dp))
                                        .background(p4d.accent)
                                        .padding(horizontal = 4.dp)
                                        .clearAndSetSemantics {},
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Text(
                                        text = badgeText,
                                        color = p4d.onAccent,
                                        fontSize = P4dTypeScale.badge,
                                        lineHeight = 14.sp,
                                        fontWeight = FontWeight.SemiBold,
                                        maxLines = 1,
                                        style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                                    )
                                }
                            } else if (tab.showDot) {
                                Box(
                                    modifier = Modifier
                                        .align(Alignment.TopEnd)
                                        .offset(x = 3.dp, y = (-1).dp)
                                        .size(10.dp)
                                        .clip(CircleShape)
                                        .background(p4d.bg)
                                        .padding(1.5.dp)
                                        .clip(CircleShape)
                                        .background(p4d.accent)
                                        .clearAndSetSemantics {},
                                )
                            }
                        }
                        Text(
                            text = tab.label,
                            color = tint,
                            fontSize = P4dTypeScale.badge,
                            lineHeight = 13.sp,
                            fontWeight = if (tab.selected) FontWeight.SemiBold else FontWeight.Medium,
                            maxLines = 1,
                        )
                    }
                }
            }
        }
    }
}
