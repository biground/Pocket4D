package com.pocket4d.mobile.ui

import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.CubicBezierEasing
import androidx.compose.animation.core.Spring
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.Orientation
import androidx.compose.foundation.gestures.draggable
import androidx.compose.foundation.gestures.rememberDraggableState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.IntrinsicSize
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.wrapContentWidth
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.CustomAccessibilityAction
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.customActions
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.data.RemoteThreadSummary
import com.pocket4d.mobile.ui.theme.p4dColors
import kotlinx.coroutines.launch
import kotlin.math.abs
import kotlin.math.roundToInt

private val OpusEase = CubicBezierEasing(0.32f, 0.72f, 0f, 1f)

internal data class RevealAction(
    val title: String,
    val icon: ImageVector,
    val color: Color,
    val enabled: Boolean = true,
    val perform: () -> Unit,
)

/**
 * Telegram rubber-band damping formula matching `wo188-mobile-redesign-opus.html`:
 * - Beyond `-maxWidth`: 0.25x rubber-band damping
 * - Past `0` (right over-drag): 0.20x rubber-band damping
 */
internal fun dampedSwipeOffset(rawOffset: Float, maxWidth: Float): Float = when {
    rawOffset < -maxWidth -> -maxWidth + (rawOffset + maxWidth) * 0.25f
    rawOffset > 0f -> rawOffset * 0.20f
    else -> rawOffset
}

internal fun shouldSnapSwipeOpen(
    currentOffset: Float,
    velocityPxPerSec: Float,
    maxWidth: Float,
    density: Float,
): Boolean {
    val fastLeft = velocityPxPerSec < -350f * density
    val fastRight = velocityPxPerSec > 350f * density
    if (fastLeft) return true
    if (fastRight) return false
    return currentOffset < -maxWidth * 0.38f
}

/**
 * 1:1 with `.swipe` + `.swipe-actions` (`216dp` = `3 × 72dp`) in `wo188-mobile-redesign-opus.html`:
 * Full-height Telegram-style damped left-swipe strip with rubber-band physics & velocity snap.
 */
@Composable
internal fun TelegramSwipeRow(
    actions: List<RevealAction>,
    enabled: Boolean,
    revealed: Boolean,
    onReveal: (Boolean) -> Unit,
    actionWidth: Dp = 72.dp,
    content: @Composable (close: () -> Boolean) -> Unit,
) {
    if (actions.isEmpty()) {
        content { false }
        return
    }
    val density = LocalDensity.current
    val dp = density.density
    val totalActionWidthDp = actionWidth * actions.size
    val totalWidthPx = with(density) { totalActionWidthDp.toPx() }
    val scope = rememberCoroutineScope()
    val offset = remember { Animatable(0f) }
    var rawDrag by remember { mutableFloatStateOf(0f) }
    var dragging by remember { mutableStateOf(false) }

    val displayed = if (dragging) dampedSwipeOffset(rawDrag, totalWidthPx) else offset.value

    fun close(): Boolean {
        val wasOpen = revealed || abs(displayed) > 1f
        if (wasOpen) {
            onReveal(false)
            scope.launch { offset.animateTo(0f, tween(340, easing = OpusEase)) }
        }
        return wasOpen
    }

    LaunchedEffect(revealed, totalWidthPx) {
        if (!dragging) {
            val target = if (revealed) -totalWidthPx else 0f
            if (abs(offset.value - target) > 0.5f) {
                offset.animateTo(target, tween(340, easing = OpusEase))
            }
        }
    }

    LaunchedEffect(enabled) {
        if (!enabled && abs(offset.value) > 0.5f) {
            dragging = false
            onReveal(false)
            offset.animateTo(0f, tween(260, easing = OpusEase))
        }
    }

    Box(
        modifier = Modifier
            .fillMaxWidth()
            .height(IntrinsicSize.Min)
            .clipToBounds()
            .semantics {
                if (enabled) {
                    customActions = actions.filter { it.enabled }.map { act ->
                        CustomAccessibilityAction(act.title) {
                            close()
                            act.perform()
                            true
                        }
                    }
                }
            },
    ) {
        // Full-height trailing Telegram action strip behind sliding surface
        if (displayed < -0.5f) {
            val revealWidthPx = (-displayed).coerceAtLeast(0f)
            Box(
                modifier = Modifier
                    .align(Alignment.CenterEnd)
                    .fillMaxHeight()
                    .width(with(density) { revealWidthPx.toDp() })
                    .clipToBounds(),
            ) {
                Row(
                    modifier = Modifier
                        .fillMaxHeight()
                        .wrapContentWidth(Alignment.End, unbounded = true)
                        .width(with(density) { maxOf(totalWidthPx, revealWidthPx).toDp() }),
                ) {
                    actions.forEach { action ->
                        Column(
                            modifier = Modifier
                                .weight(1f)
                                .fillMaxHeight()
                                .background(action.color)
                                .clickable(enabled = enabled && action.enabled, role = Role.Button) {
                                    close()
                                    action.perform()
                                },
                            horizontalAlignment = Alignment.CenterHorizontally,
                            verticalArrangement = Arrangement.spacedBy(6.dp, Alignment.CenterVertically),
                        ) {
                            Icon(
                                imageVector = action.icon,
                                contentDescription = action.title,
                                modifier = Modifier.size(24.dp),
                                tint = Color.White,
                            )
                            Text(
                                text = action.title,
                                fontSize = 13.sp,
                                lineHeight = 15.sp,
                                fontWeight = FontWeight.Medium,
                                color = Color.White,
                                maxLines = 1,
                            )
                        }
                    }
                }
            }
        }

        // Sliding foreground row surface
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .offset { IntOffset(displayed.roundToInt(), 0) }
                .draggable(
                    state = rememberDraggableState { delta ->
                        rawDrag += delta
                        if (rawDrag < -8f * dp && !revealed) {
                            onReveal(true)
                        }
                    },
                    orientation = Orientation.Horizontal,
                    enabled = enabled,
                    onDragStarted = {
                        scope.launch { offset.stop() }
                        rawDrag = offset.value
                        dragging = true
                    },
                    onDragStopped = { velocity ->
                        val snappedCur = dampedSwipeOffset(rawDrag, totalWidthPx)
                        dragging = false
                        val open = shouldSnapSwipeOpen(snappedCur, velocity, totalWidthPx, dp)
                        onReveal(open)
                        scope.launch {
                            offset.snapTo(snappedCur)
                            offset.animateTo(
                                targetValue = if (open) -totalWidthPx else 0f,
                                animationSpec = spring(
                                    dampingRatio = Spring.DampingRatioNoBouncy,
                                    stiffness = Spring.StiffnessMediumLow,
                                ),
                            )
                        }
                    },
                ),
        ) {
            content(::close)
        }
    }
}

/**
 * 1:1 with Telegram 3-action session swipe in `wo188-mobile-redesign-opus.html`:
 * `置顶 / 取消置顶` (`swPin`) · `已读 / 未读` (`swRead`) · `归档` (`swArchive`)
 */
@Composable
internal fun HomeSwipeRow(
    thread: RemoteThreadSummary,
    pinned: Boolean,
    isUnread: Boolean,
    enabled: Boolean,
    onPinToggle: () -> Unit,
    onToggleRead: () -> Unit,
    onArchive: () -> Unit,
    revealed: Boolean,
    onReveal: (Boolean) -> Unit,
    content: @Composable (() -> Boolean) -> Unit,
) {
    val p4d = p4dColors()
    val actions = listOf(
        RevealAction(
            title = if (pinned) "取消置顶" else "置顶",
            icon = if (pinned) P4dIcons.Unpin else P4dIcons.Pin,
            color = p4d.swPin,
            perform = onPinToggle,
        ),
        RevealAction(
            title = if (isUnread) "已读" else "未读",
            icon = if (isUnread) P4dIcons.Read else P4dIcons.Unread,
            color = p4d.swRead,
            perform = onToggleRead,
        ),
        RevealAction(
            title = "归档",
            icon = P4dIcons.Archive,
            color = p4d.swArchive,
            perform = onArchive,
        ),
    )
    TelegramSwipeRow(
        actions = actions,
        enabled = enabled,
        revealed = revealed,
        onReveal = onReveal,
        actionWidth = 72.dp,
        content = content,
    )
}

internal data class RowSwipeAction(
    val title: String,
    val icon: ImageVector,
    val color: Color,
    val perform: () -> Unit,
)

/** Swipe row for iOS grouped Computers list (e.g. unbind action). */
@Composable
internal fun SwipeMenuRow(
    actions: List<RowSwipeAction>,
    enabled: Boolean,
    revealed: Boolean,
    onReveal: (Boolean) -> Unit,
    content: @Composable (close: () -> Boolean) -> Unit,
) {
    TelegramSwipeRow(
        actions = actions.map { RevealAction(it.title, it.icon, it.color, perform = it.perform) },
        enabled = enabled,
        revealed = revealed,
        onReveal = onReveal,
        actionWidth = 76.dp,
        content = content,
    )
}
