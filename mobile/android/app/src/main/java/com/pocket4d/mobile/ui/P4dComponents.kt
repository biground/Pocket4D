@file:OptIn(androidx.compose.material3.ExperimentalMaterial3Api::class)

package com.pocket4d.mobile.ui

import android.content.Context
import android.database.ContentObserver
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import androidx.activity.compose.BackHandler
import androidx.annotation.DrawableRes
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.LinearEasing
import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.Spring
import androidx.compose.animation.core.animateDpAsState
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.scaleIn
import androidx.compose.animation.scaleOut
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.progressSemantics
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.SheetValue
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.State
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ColorFilter
import androidx.compose.ui.graphics.ColorMatrix
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.drawscope.rotate
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.boundsInWindow
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntRect
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.roundToIntRect
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Popup
import androidx.compose.ui.window.PopupPositionProvider
import androidx.compose.ui.window.PopupProperties
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.pocket4d.mobile.R
import com.pocket4d.mobile.data.RemoteThreadIndexRow
import com.pocket4d.mobile.data.RemoteThreadSummary
import com.pocket4d.mobile.ui.theme.P4dSpace
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors
import com.pocket4d.mobile.ui.theme.p4dIsDark
import kotlinx.coroutines.delay
import java.text.DateFormat
import java.text.SimpleDateFormat
import java.util.Calendar
import java.util.Date
import java.util.Locale

// ---------------------------------------------------------------------------
// Harness Marks & Circular Avatars (1:1 with wo188-mobile-redesign-opus.html)
// ---------------------------------------------------------------------------

internal data class P4dAgentMark(
    val id: String,
    val displayName: String,
    @DrawableRes val drawable: Int,
    val invertInDark: Boolean = false,
    val isPixelArt: Boolean = false,
)

/** CSS `filter: invert(1) brightness(0.93)` matrix for dark-mode Codex PNG icon. */
private val CODEX_DARK_INVERT_FILTER: ColorFilter = ColorFilter.colorMatrix(
    ColorMatrix(
        floatArrayOf(
            -0.93f, 0f, 0f, 0f, 237.15f,
            0f, -0.93f, 0f, 0f, 237.15f,
            0f, 0f, -0.93f, 0f, 237.15f,
            0f, 0f, 0f, 1f, 0f,
        )
    )
)

internal fun normalizeHarnessKey(harness: String?): String {
    val key = harness?.trim()?.lowercase(Locale.ROOT).orEmpty()
    return when {
        key.contains("opencode") -> "opencode"
        key.contains("qwen") -> "qwen"
        key.contains("kilo") -> "kilo"
        key == "omp" || key.contains("oh-my-pi") -> "omp"
        key.contains("cline") -> "cline"
        key.contains("codex") || key.contains("openai") -> "codex"
        key == "pi" || key.contains("pi-") || key.startsWith("pi ") -> "pi"
        key.contains("agy") || key.contains("antigravity") -> "agy"
        else -> "agy"
    }
}

internal fun resolveAgentMark(harness: String?): P4dAgentMark? {
    val key = harness?.trim()?.lowercase(Locale.ROOT) ?: return null
    return when {
        key.contains("opencode")
            || key.contains("qwen")
            || key.contains("kilo")
            || key == "omp"
            || key.contains("oh-my-pi")
            || key.contains("cline") -> null
        key.contains("codex") || key.contains("openai") ->
            P4dAgentMark("codex", "codex", R.drawable.agent_codex, invertInDark = true)
        key == "pi" || key.contains("pi-") || key.startsWith("pi ") ->
            P4dAgentMark("pi", "pi", R.drawable.agent_pi, invertInDark = false, isPixelArt = true)
        key.contains("agy") || key.contains("antigravity") ->
            P4dAgentMark("agy", "agy", R.drawable.agent_antigravity, invertInDark = false)
        else -> null
    }
}

internal fun harnessDisplayName(harness: String?): String = when (normalizeHarnessKey(harness)) {
    "codex" -> "codex"
    "pi" -> "pi"
    "opencode" -> "OpenCode"
    "qwen" -> "Qwen Code"
    "kilo" -> "Kilo"
    "omp" -> "OMP"
    "cline" -> "Cline"
    else -> harness?.takeIf { it.isNotBlank() && resolveAgentMark(it) == null } ?: "agy"
}

internal fun acpHarnessShortBadge(harness: String?): String? = when (normalizeHarnessKey(harness)) {
    "opencode" -> "OC"
    "qwen" -> "QW"
    "kilo" -> "KL"
    "omp" -> "OM"
    "cline" -> "CL"
    else -> null
}

internal fun delegationPhaseLabel(phase: String?): String? = when (phase?.trim()?.lowercase(Locale.ROOT)) {
    "registered" -> "已登记"
    "dispatching" -> "派发中"
    "accepted" -> "已受理"
    "succeeded" -> "已完成"
    "failed" -> "失败"
    "cancelled" -> "已取消"
    "unknown_dispatch" -> "派发未确认"
    else -> null
}

/**
 * Renders the authentic Orca Harness PNG from `drawable-nodpi`:
 * - `agent_antigravity` (`agy`)
 * - `agent_codex` (`codex`, automatically soft-white inverted in Dark theme)
 * - `agent_pi` (`pi`, scaled cleanly)
 */
@Composable
internal fun AgentLogo(
    harness: String?,
    size: Int = 20,
    modifier: Modifier = Modifier,
) {
    val acpBadge = acpHarnessShortBadge(harness)
    if (acpBadge != null) {
        val isDark = p4dIsDark()
        val tint = when (normalizeHarnessKey(harness)) {
            "opencode" -> if (isDark) Color(0xFF7FD9A8) else Color(0xFF1F7A4D)
            "qwen" -> if (isDark) Color(0xFFB49BFF) else Color(0xFF5E43A8)
            "kilo" -> if (isDark) Color(0xFFF2BF6D) else Color(0xFF9C6112)
            "omp" -> if (isDark) Color(0xFF6FD3E6) else Color(0xFF156F82)
            "cline" -> if (isDark) Color(0xFFF0959B) else Color(0xFFA33642)
            else -> if (isDark) Color(0xFF7FD9A8) else Color(0xFF1F7A4D)
        }
        Box(
            modifier = modifier
                .size(size.dp)
                .clip(RoundedCornerShape((size * 0.25f).dp))
                .background(tint.copy(alpha = if (isDark) 0.18f else 0.14f)),
            contentAlignment = Alignment.Center,
        ) {
            Text(
                text = acpBadge,
                fontFamily = FontFamily.Monospace,
                fontWeight = FontWeight.Bold,
                fontSize = (size * 0.48f).coerceAtLeast(8f).sp,
                lineHeight = (size * 0.52f).coerceAtLeast(9f).sp,
                color = tint,
                maxLines = 1,
                softWrap = false,
            )
        }
        return
    }
    val mark = resolveAgentMark(harness) ?: P4dAgentMark("agy", "agy", R.drawable.agent_antigravity)
    val isDark = p4dIsDark()
    val effectiveSize = if (mark.isPixelArt) (size * 0.88f).dp else size.dp
    Image(
        painter = painterResource(mark.drawable),
        contentDescription = mark.displayName,
        contentScale = ContentScale.Fit,
        modifier = modifier.size(effectiveSize),
        colorFilter = if (mark.invertInDark && isDark) CODEX_DARK_INVERT_FILTER else null,
    )
}

internal enum class HarnessAvatarStatus {
    None,
    Running,
    Attention,
}

/**
 * Circular Harness Avatar (44dp for flat session rows, 24dp for sub-sessions/chips/AI meta).
 * Matches `.av` / `.sub-av` / `.model-chip-av` / `.ai-av` in `wo188-mobile-redesign-opus.html`.
 */
@Composable
internal fun HarnessAvatar(
    harness: String?,
    size: Dp = 44.dp,
    status: HarnessAvatarStatus = HarnessAvatarStatus.None,
    ringColor: Color = p4dColors().bg,
    modifier: Modifier = Modifier,
) {
    val p4d = p4dColors()
    val iconPx = when {
        size >= 48.dp -> 28
        size >= 40.dp -> 24
        size >= 30.dp -> 18
        else -> 15
    }
    val dotOuter = when {
        size >= 40.dp -> 14.dp
        else -> 10.dp
    }
    val dotRing = if (size >= 40.dp) 2.5.dp else 2.dp

    Box(modifier = modifier.size(size)) {
        Box(
            modifier = Modifier
                .size(size)
                .clip(CircleShape)
                .background(p4d.avatar),
            contentAlignment = Alignment.Center,
        ) {
            AgentLogo(harness = harness, size = iconPx)
        }
        if (status != HarnessAvatarStatus.None) {
            val dotColor = if (status == HarnessAvatarStatus.Attention) p4d.accent else p4d.green
            Box(
                modifier = Modifier
                    .align(Alignment.BottomEnd)
                    .size(dotOuter)
                    .background(ringColor, CircleShape)
                    .padding(dotRing)
                    .background(dotColor, CircleShape),
            )
        }
    }
}

/** Compatibility wrappers so secondary screens (`Search`, `Sidebar`) share the circular Harness avatar. */
@Composable
internal fun TitleAvatar(
    thread: RemoteThreadSummary,
    size: Int,
    hasPendingDescendant: Boolean = false,
    hasRunningDescendant: Boolean = false,
) {
    val status = when {
        thread.selfNeedsAttention || hasPendingDescendant -> HarnessAvatarStatus.Attention
        thread.state.isRunning || hasRunningDescendant -> HarnessAvatarStatus.Running
        else -> HarnessAvatarStatus.None
    }
    HarnessAvatar(
        harness = thread.harness,
        size = size.dp,
        status = status,
        ringColor = p4dColors().bg,
    )
}

@Composable
internal fun AgentAvatar(harness: String?, state: String, size: Int = 24) {
    val status = when (state) {
        "processing" -> HarnessAvatarStatus.Running
        "unread" -> HarnessAvatarStatus.Attention
        else -> HarnessAvatarStatus.None
    }
    HarnessAvatar(
        harness = harness,
        size = size.dp,
        status = status,
        ringColor = p4dColors().elev,
    )
}

// ---------------------------------------------------------------------------
// Shared Opus Controls (>= 44dp touch targets, sliding segmented control, hairlines)
// ---------------------------------------------------------------------------

/** 44dp minimum hit-target icon button matching `.icon-btn`. */
@Composable
internal fun P4dIconButton(
    icon: ImageVector,
    contentDescription: String?,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    tint: Color = p4dColors().t1,
    iconSize: Dp = 22.dp,
) {
    val p4d = p4dColors()
    val resolvedTint = if (enabled) tint else p4d.t4
    Box(
        modifier = modifier
            .size(P4dSpace.touchMin)
            .clip(CircleShape)
            .clickable(enabled = enabled, role = Role.Button, onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            imageVector = icon,
            contentDescription = contentDescription,
            modifier = Modifier.size(iconSize),
            tint = resolvedTint,
        )
    }
}

/** 30dp visual circle with 44dp hit target matching `.close-btn`. */
@Composable
internal fun P4dCloseCircleButton(
    onClick: () -> Unit,
    icon: ImageVector = P4dIcons.X,
    contentDescription: String = "关闭",
    enabled: Boolean = true,
    modifier: Modifier = Modifier,
) {
    val p4d = p4dColors()
    Box(
        modifier = modifier
            .size(P4dSpace.touchMin)
            .clip(CircleShape)
            .clickable(enabled = enabled, role = Role.Button, onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        Box(
            modifier = Modifier
                .size(30.dp)
                .clip(CircleShape)
                .background(p4d.fill2),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = icon,
                contentDescription = contentDescription,
                modifier = Modifier.size(16.dp),
                tint = if (enabled) p4d.t2 else p4d.t4,
            )
        }
    }
}

/** 0.5dp Opus hairline divider. */
@Composable
internal fun P4dHairline(
    modifier: Modifier = Modifier,
    color: Color = p4dColors().sep,
) {
    Box(
        modifier = modifier
            .fillMaxWidth()
            .height(P4dSpace.hairline)
            .background(color),
    )
}

/**
 * 1:1 with `.seg` in `wo188-mobile-redesign-opus.html`:
 * iOS segmented control with smooth sliding thumb (`--seg-bg` / `--seg-thumb`).
 */
@Composable
internal fun P4dSegmentedControl(
    count: Int,
    selectedIndex: Int,
    onSelect: (Int) -> Unit,
    modifier: Modifier = Modifier,
    itemHeight: Dp = 34.dp,
    itemContent: @Composable RowScope.(index: Int, selected: Boolean) -> Unit,
) {
    if (count <= 0) return
    val p4d = p4dColors()
    val safeIndex = selectedIndex.coerceIn(0, count - 1)
    val trackShape = RoundedCornerShape(10.dp)
    val thumbShape = RoundedCornerShape(8.dp)

    BoxWithConstraints(
        modifier = modifier
            .clip(trackShape)
            .background(p4d.segBg)
            .padding(2.dp),
    ) {
        val segWidth = maxWidth / count
        val thumbOffset by animateDpAsState(
            targetValue = segWidth * safeIndex,
            animationSpec = spring(
                dampingRatio = Spring.DampingRatioNoBouncy,
                stiffness = Spring.StiffnessMediumLow,
            ),
            label = "seg-thumb",
        )

        Box(
            modifier = Modifier
                .offset(x = thumbOffset)
                .width(segWidth)
                .height(itemHeight)
                .shadow(
                    elevation = if (p4dIsDark()) 1.dp else 2.dp,
                    shape = thumbShape,
                    ambientColor = Color.Black.copy(alpha = 0.25f),
                    spotColor = Color.Black.copy(alpha = 0.25f),
                )
                .clip(thumbShape)
                .background(p4d.segThumb),
        )

        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            for (index in 0 until count) {
                val selected = index == safeIndex
                Row(
                    modifier = Modifier
                        .weight(1f)
                        .height(itemHeight)
                        .clip(thumbShape)
                        .clickable(
                            interactionSource = remember(index) { MutableInteractionSource() },
                            indication = null,
                            role = Role.Tab,
                        ) { onSelect(index) }
                        .padding(horizontal = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp, Alignment.CenterHorizontally),
                ) {
                    itemContent(index, selected)
                }
            }
        }
    }
}

/** Animated 3-dot typing indicator matching `.typing` in `wo188-mobile-redesign-opus.html`. */
@Composable
internal fun P4dTypingDots(
    color: Color = p4dColors().blue,
    modifier: Modifier = Modifier,
) {
    val animate = motionOn()
    val transition = if (animate) rememberInfiniteTransition(label = "typing") else null
    Row(
        modifier = modifier,
        horizontalArrangement = Arrangement.spacedBy(2.5.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        for (idx in 0..2) {
            val phase = transition?.animateFloat(
                initialValue = 0f,
                targetValue = 1f,
                animationSpec = infiniteRepeatable(
                    animation = tween(durationMillis = 1200, delayMillis = idx * 160, easing = FastOutSlowInEasing),
                    repeatMode = RepeatMode.Restart,
                ),
                label = "dot-$idx",
            )?.value ?: 0.5f
            val active = if (phase < 0.3f) phase / 0.3f else if (phase < 0.6f) (0.6f - phase) / 0.3f else 0f
            Box(
                modifier = Modifier
                    .size(4.dp)
                    .graphicsLayer {
                        alpha = 0.32f + 0.68f * active
                        translationY = (-2.dp.toPx()) * active
                    }
                    .background(color, CircleShape),
            )
        }
    }
}

@Composable
internal fun P4dStatusDot(
    color: Color,
    pulse: Boolean = false,
    size: Dp = 7.dp,
) {
    val alpha = if (pulse && motionOn()) {
        rememberInfiniteTransition(label = "status-dot").animateFloat(
            initialValue = 1f,
            targetValue = 0.35f,
            animationSpec = infiniteRepeatable(tween(1200), RepeatMode.Reverse),
            label = "status-dot-alpha",
        ).value
    } else {
        1f
    }
    Box(
        modifier = Modifier
            .size(size)
            .graphicsLayer { this.alpha = alpha }
            .background(color, CircleShape),
    )
}

/** Compact neutral tag used in secondary detail sheets & file viewers. */
@Composable
internal fun P4dEngineTag(
    text: String,
    modifier: Modifier = Modifier,
    textColor: Color? = null,
    backgroundColor: Color? = null,
    borderColor: Color? = null,
) {
    val p4d = p4dColors()
    val shape = RoundedCornerShape(6.dp)
    Box(
        modifier = modifier
            .height(20.dp)
            .clip(shape)
            .background(backgroundColor ?: p4d.fill)
            .then(
                if (borderColor != null) Modifier.border(P4dSpace.hairline, borderColor, shape)
                else Modifier
            )
            .padding(horizontal = 6.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = text,
            fontSize = P4dTypeScale.badge,
            lineHeight = 14.sp,
            fontWeight = FontWeight.Medium,
            color = textColor ?: p4d.t2,
            maxLines = 1,
            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
        )
    }
}

/** Compact sub-session counter capsule using vector `P4dIcons.Branch` (zero unicode symbols). */
@Composable
internal fun P4dSubSessionMicroPill(
    row: RemoteThreadIndexRow,
    modifier: Modifier = Modifier,
) {
    val p4d = p4dColors()
    val total = row.childCount ?: row.directChildCount ?: 0
    val pending = row.attentionChildCount ?: 0
    val shape = RoundedCornerShape(11.dp)

    if (total > 0) {
        Row(
            modifier = modifier
                .height(22.dp)
                .clip(shape)
                .background(if (pending > 0) p4d.accentTint else p4d.fill)
                .padding(horizontal = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(3.dp),
        ) {
            Icon(
                imageVector = P4dIcons.Branch,
                contentDescription = null,
                modifier = Modifier.size(13.dp),
                tint = if (pending > 0) p4d.accent else p4d.t2,
            )
            Text(
                text = total.toString(),
                fontSize = P4dTypeScale.badge,
                fontWeight = FontWeight.Medium,
                color = if (pending > 0) p4d.accent else p4d.t2,
                maxLines = 1,
                style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Progress & Running Marks
// ---------------------------------------------------------------------------

private object SystemMotion {
    private val on = mutableStateOf(true)
    private var watching = false

    fun state(context: Context): State<Boolean> {
        if (watching) return on
        watching = true
        val resolver = context.applicationContext.contentResolver
        fun read() = Settings.Global.getFloat(resolver, Settings.Global.ANIMATOR_DURATION_SCALE, 1f) != 0f
        on.value = read()
        runCatching {
            resolver.registerContentObserver(
                Settings.Global.getUriFor(Settings.Global.ANIMATOR_DURATION_SCALE),
                false,
                object : ContentObserver(Handler(Looper.getMainLooper())) {
                    override fun onChange(selfChange: Boolean) {
                        on.value = read()
                    }
                },
            )
        }
        return on
    }
}

@Composable
internal fun motionOn(): Boolean {
    val context = LocalContext.current
    val system = remember(context) { SystemMotion.state(context) }
    val lifecycle by LocalLifecycleOwner.current.lifecycle.currentStateFlow.collectAsState()
    return lifecycle.isAtLeast(Lifecycle.State.STARTED) && system.value
}

@Composable
private fun ringRotation(): State<Float> {
    return if (motionOn()) {
        rememberInfiniteTransition(label = "ring").animateFloat(
            initialValue = 0f,
            targetValue = 360f,
            animationSpec = infiniteRepeatable(tween(900, easing = LinearEasing)),
            label = "ring-angle",
        )
    } else {
        remember { mutableFloatStateOf(0f) }
    }
}

@Composable
internal fun WorkingMark(size: Dp, color: Color = p4dColors().blue) {
    val rotation = ringRotation()
    Canvas(Modifier.size(size).graphicsLayer { rotationZ = rotation.value }) {
        val line = 1.75.dp.toPx()
        val radius = (this.size.minDimension - line).coerceAtLeast(0f) / 2f
        drawCircle(color.copy(alpha = color.alpha * 0.25f), radius, style = Stroke(line))
        drawArc(
            color = color,
            startAngle = 0f,
            sweepAngle = 360f * 0.28f,
            useCenter = false,
            topLeft = Offset(line / 2f, line / 2f),
            size = Size(radius * 2f, radius * 2f),
            style = Stroke(line, cap = StrokeCap.Round),
        )
    }
}

@Composable
internal fun DeliveryLoadingMark(
    size: Int = 22,
    color: Color = p4dColors().accent,
    modifier: Modifier = Modifier,
) {
    val rotation = ringRotation()
    Canvas(modifier.size(size.dp).progressSemantics().graphicsLayer { rotationZ = rotation.value }) {
        val unit = this.size.minDimension / 24f
        val radius = 9f * unit
        val brush = Brush.sweepGradient(
            0f to color.copy(alpha = 0f),
            0.08f to color.copy(alpha = 0f),
            0.24f to color.copy(alpha = color.alpha * 0.22f),
            0.62f to color.copy(alpha = color.alpha * 0.72f),
            1f to color,
            center = center,
        )
        rotate(-90f) {
            drawArc(
                brush = brush,
                startAngle = 28.8f,
                sweepAngle = 331.2f,
                useCenter = false,
                topLeft = center - Offset(radius, radius),
                size = Size(radius * 2f, radius * 2f),
                style = Stroke(1.75f * unit, cap = StrokeCap.Round),
            )
        }
    }
}

@Composable
internal fun TickMark(size: Dp = 14.dp, stroke: Dp = 2.2.dp, color: Color = p4dColors().onAccent) {
    Canvas(Modifier.size(size)) {
        val unit = this.size.minDimension / 24f
        val path = Path().apply {
            moveTo(5f * unit, 12.5f * unit)
            lineTo(9.5f * unit, 17f * unit)
            lineTo(19f * unit, 7.5f * unit)
        }
        drawPath(path, color, style = Stroke(width = stroke.toPx(), cap = StrokeCap.Round, join = StrokeJoin.Round))
    }
}

// ---------------------------------------------------------------------------
// UpwardPanel
// ---------------------------------------------------------------------------

@Composable
internal fun UpwardPanel(
    expanded: Boolean,
    dismiss: () -> Unit,
    modifier: Modifier = Modifier,
    content: @Composable () -> Unit,
) {
    var anchor by remember { mutableStateOf(IntRect.Zero) }
    val density = LocalDensity.current
    Box(
        modifier
            .height(36.dp)
            .onGloballyPositioned { anchor = it.boundsInWindow().roundToIntRect() },
    ) {
        if (!expanded || anchor.width == 0) content()
    }
    BackHandler(expanded, dismiss)
    if (expanded && anchor.width > 0) {
        val position = remember(anchor) {
            object : PopupPositionProvider {
                override fun calculatePosition(
                    anchorBounds: IntRect,
                    windowSize: IntSize,
                    layoutDirection: LayoutDirection,
                    popupContentSize: IntSize,
                ): IntOffset = IntOffset(
                    anchor.left.coerceIn(0, (windowSize.width - popupContentSize.width).coerceAtLeast(0)),
                    (anchor.bottom - popupContentSize.height).coerceAtLeast(0),
                )
            }
        }
        Popup(
            popupPositionProvider = position,
            onDismissRequest = dismiss,
            properties = PopupProperties(
                focusable = false,
                dismissOnClickOutside = false,
                clippingEnabled = false,
            ),
        ) {
            Box(Modifier.width(with(density) { anchor.width.toDp() })) {
                content()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Island-style Floating Toast (1:1 with `.toast` in wo188-mobile-redesign-opus.html)
// ---------------------------------------------------------------------------

enum class P4dToastKind(val millis: Long) {
    Success(2_000L),
    Error(3_500L),
    Information(2_000L),
    Warning(2_800L),
}

data class P4dToast(
    val id: Long = System.nanoTime(),
    val text: String,
    val kind: P4dToastKind = P4dToastKind.Information,
    val showsClose: Boolean = false,
)

@Composable
fun P4dToastOverlay(
    toast: P4dToast?,
    onDismiss: (Long) -> Unit,
    bottomPadding: Dp = 84.dp,
) {
    var shown by remember { mutableStateOf<P4dToast?>(null) }
    if (toast != null) shown = toast
    LaunchedEffect(toast?.id) {
        val current = toast ?: return@LaunchedEffect
        delay(current.kind.millis)
        onDismiss(current.id)
    }
    Box(
        modifier = Modifier
            .fillMaxWidth()
            .statusBarsPadding()
            .padding(top = 10.dp, start = 24.dp, end = 24.dp),
        contentAlignment = Alignment.TopCenter,
    ) {
        AnimatedVisibility(
            visible = toast != null,
            enter = scaleIn(tween(260, easing = FastOutSlowInEasing), initialScale = 0.82f) + fadeIn(tween(180)),
            exit = scaleOut(tween(180), targetScale = 0.88f) + fadeOut(tween(160)),
        ) {
            shown?.let { message ->
                P4dToastCapsule(message) { onDismiss(message.id) }
            }
        }
    }
}

@Composable
private fun P4dToastCapsule(toast: P4dToast, dismiss: () -> Unit) {
    val p4d = p4dColors()
    val dotColor = when (toast.kind) {
        P4dToastKind.Success -> p4d.green
        P4dToastKind.Error -> p4d.red
        P4dToastKind.Warning -> p4d.accent
        P4dToastKind.Information -> null
    }
    Surface(
        modifier = Modifier
            .semantics { liveRegion = LiveRegionMode.Polite }
            .clickable(onClick = dismiss),
        shape = RoundedCornerShape(20.dp),
        color = Color(0xFF0A0A0C),
        border = BorderStroke(P4dSpace.hairline, Color.White.copy(alpha = 0.12f)),
        shadowElevation = 10.dp,
    ) {
        Row(
            modifier = Modifier
                .defaultMinSize(minWidth = 122.dp, minHeight = 36.dp)
                .padding(horizontal = 18.dp, vertical = 8.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (dotColor != null) {
                P4dStatusDot(color = dotColor, size = 7.dp)
            }
            Text(
                text = toast.text,
                fontSize = P4dTypeScale.secondary,
                fontWeight = FontWeight.Medium,
                color = Color(0xFFF5F5F5),
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Sheet, iOS Grouped Card, Section, Cells (1:1 with wo188-mobile-redesign-opus.html)
// ---------------------------------------------------------------------------

@Composable
private fun SheetHandle() {
    val p4d = p4dColors()
    Box(
        modifier = Modifier
            .fillMaxWidth()
            .height(18.dp),
        contentAlignment = Alignment.Center,
    ) {
        Box(
            modifier = Modifier
                .width(36.dp)
                .height(5.dp)
                .clip(RoundedCornerShape(3.dp))
                .background(p4d.t4.copy(alpha = 0.8f)),
        )
    }
}

@Composable
internal fun P4dSheet(
    dismiss: () -> Unit,
    containerColor: Color = p4dColors().elev,
    scrimColor: Color = p4dColors().scrim,
    canDismiss: Boolean = true,
    cornerRadius: Dp = 22.dp,
    content: @Composable ColumnScope.() -> Unit,
) {
    val maxHeight = (LocalConfiguration.current.screenHeightDp * 0.88f).dp
    ModalBottomSheet(
        onDismissRequest = { if (canDismiss) dismiss() },
        containerColor = containerColor,
        scrimColor = scrimColor,
        tonalElevation = 0.dp,
        shape = RoundedCornerShape(topStart = cornerRadius, topEnd = cornerRadius),
        sheetState = rememberModalBottomSheetState(
            skipPartiallyExpanded = true,
            confirmValueChange = { it != SheetValue.Hidden || canDismiss },
        ),
        dragHandle = null,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .heightIn(max = maxHeight),
        ) {
            SheetHandle()
            content()
        }
    }
}

@Composable
internal fun SheetHeader(
    title: String,
    subtitle: String? = null,
    countBadge: String? = null,
    dismiss: () -> Unit,
    dismissIcon: ImageVector = P4dIcons.X,
    enabled: Boolean = true,
    action: (@Composable () -> Unit)? = null,
) {
    val p4d = p4dColors()
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .defaultMinSize(minHeight = 44.dp)
            .padding(start = 16.dp, end = 6.dp, bottom = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(
                    text = title,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    fontSize = P4dTypeScale.nav,
                    fontWeight = FontWeight.SemiBold,
                    letterSpacing = (-0.25).sp,
                    color = p4d.t1,
                )
                if (!countBadge.isNullOrBlank()) {
                    Text(
                        text = countBadge,
                        fontSize = P4dTypeScale.primary,
                        fontWeight = FontWeight.Medium,
                        color = p4d.t3,
                        style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                    )
                }
            }
            if (!subtitle.isNullOrBlank()) {
                Text(
                    text = subtitle,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                    fontSize = P4dTypeScale.secondary,
                    color = p4d.t3,
                )
            }
        }
        action?.invoke()
        if (action == null) {
            P4dCloseCircleButton(
                onClick = dismiss,
                icon = dismissIcon,
                enabled = enabled,
            )
        }
    }
}

/** 1:1 with `.group` (`border-radius: 14px; background: var(--group)`). */
@Composable
internal fun InsetCard(
    modifier: Modifier = Modifier,
    radius: Int = 14,
    containerColor: Color? = null,
    borderColor: Color? = null,
    content: @Composable ColumnScope.() -> Unit,
) {
    val p4d = p4dColors()
    Surface(
        modifier = modifier.fillMaxWidth(),
        color = containerColor ?: p4d.group,
        shape = RoundedCornerShape(radius.dp),
        border = borderColor?.let { BorderStroke(P4dSpace.hairline, it) },
    ) {
        Column(content = content)
    }
}

/** 1:1 with `.section-label` (`13px`, `--t3`, `500`, `padding: 0 16px`). */
@Composable
internal fun SectionLabel(
    title: String,
    trailing: String? = null,
    top: Int = 16,
) {
    val p4d = p4dColors()
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(top = top.dp, start = 16.dp, end = 16.dp, bottom = 8.dp),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = title,
            color = p4d.t3,
            fontSize = 13.sp,
            fontWeight = FontWeight.Medium,
        )
        if (!trailing.isNullOrBlank()) {
            Text(
                text = trailing,
                color = p4d.t3,
                fontSize = P4dTypeScale.badge,
                fontFamily = FontFamily.Monospace,
            )
        }
    }
}

@Composable
internal fun SettingsCardRow(
    icon: ImageVector,
    title: String,
    subtitle: String? = null,
    enabled: Boolean = true,
    titleColor: Color = p4dColors().t1,
    leading: (@Composable () -> Unit)? = null,
    trailing: @Composable RowScope.() -> Unit = {},
    action: (() -> Unit)? = null,
) {
    val p4d = p4dColors()
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = 52.dp)
            .then(if (action != null) Modifier.clickable(enabled = enabled, onClick = action) else Modifier)
            .padding(horizontal = 16.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Box(Modifier.size(24.dp), contentAlignment = Alignment.Center) {
            if (leading != null) leading() else Icon(icon, contentDescription = null, modifier = Modifier.size(22.dp), tint = titleColor)
        }
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(
                text = title,
                fontSize = P4dTypeScale.primary,
                fontWeight = FontWeight.Medium,
                color = titleColor,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            if (!subtitle.isNullOrBlank()) {
                Text(
                    text = subtitle,
                    fontSize = P4dTypeScale.secondary,
                    color = p4d.t3,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        trailing()
    }
}

@Composable
internal fun OptionLine(
    title: String,
    detail: String? = null,
    enabled: Boolean = true,
    leading: (@Composable () -> Unit)? = null,
    trailing: (@Composable () -> Unit)? = null,
    action: (() -> Unit)? = null,
) {
    val p4d = p4dColors()
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .then(if (action != null) Modifier.clickable(enabled = enabled, onClick = action) else Modifier)
            .heightIn(min = 52.dp)
            .padding(horizontal = 16.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        leading?.invoke()
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(
                text = title,
                fontSize = P4dTypeScale.primary,
                fontWeight = FontWeight.Medium,
                color = if (enabled) p4d.t1 else p4d.t4,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
            )
            if (!detail.isNullOrBlank()) {
                Text(
                    text = detail,
                    fontSize = P4dTypeScale.secondary,
                    color = p4d.t3,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        if (trailing != null) {
            trailing()
        } else if (action != null) {
            Icon(
                P4dIcons.ChevronRight,
                contentDescription = null,
                modifier = Modifier.size(18.dp),
                tint = p4d.t4,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Press shade, time formatting, and search highlighting
// ---------------------------------------------------------------------------

@Composable
internal fun Modifier.pressShade(interaction: MutableInteractionSource): Modifier {
    val pressed by interaction.collectIsPressedAsState()
    val overlay = p4dColors().press
    return drawWithContent {
        drawContent()
        if (pressed) drawRect(overlay)
    }
}

@Composable
internal fun highlightedText(text: String, phrase: String): AnnotatedString {
    val p4d = p4dColors()
    val terms = phrase.trim().split(Regex("\\s+")).filter { it.isNotEmpty() }
    if (terms.isEmpty() || text.isEmpty()) return AnnotatedString(text)
    val lower = text.lowercase(Locale.ROOT)
    val ranges = mutableListOf<IntRange>()
    for (term in terms) {
        val needle = term.lowercase(Locale.ROOT)
        var start = 0
        while (true) {
            val idx = lower.indexOf(needle, start)
            if (idx < 0) break
            ranges.add(idx until (idx + needle.length))
            start = idx + needle.length
        }
    }
    if (ranges.isEmpty()) return AnnotatedString(text)
    val merged = mutableListOf<IntRange>()
    for (r in ranges.sortedBy { it.first }) {
        val last = merged.lastOrNull()
        if (last == null || r.first > last.last + 1) merged.add(r)
        else merged[merged.lastIndex] = last.first..maxOf(last.last, r.last)
    }
    return buildAnnotatedString {
        var pos = 0
        for (r in merged) {
            if (r.first > pos) append(text.substring(pos, r.first))
            withStyle(SpanStyle(color = p4d.accent, fontWeight = FontWeight.SemiBold, background = p4d.hit)) {
                append(text.substring(r.first, r.last + 1))
            }
            pos = r.last + 1
        }
        if (pos < text.length) append(text.substring(pos))
    }
}

internal fun formatRelativeTime(atMs: Long, fallback: String = ""): String {
    if (atMs <= 0L) return fallback
    val now = System.currentTimeMillis()
    val diffSec = maxOf(0L, (now - atMs) / 1000L)
    if (diffSec < 60L) return "刚刚"
    if (diffSec < 3_600L) return "${diffSec / 60L} 分钟前"
    val locale = Locale.getDefault()
    val day = Calendar.getInstance().apply { timeInMillis = atMs }
    val today = Calendar.getInstance()
    if (day.get(Calendar.YEAR) == today.get(Calendar.YEAR) &&
        day.get(Calendar.DAY_OF_YEAR) == today.get(Calendar.DAY_OF_YEAR)
    ) {
        return DateFormat.getTimeInstance(DateFormat.SHORT, locale).format(Date(atMs))
    }
    today.add(Calendar.DAY_OF_YEAR, -1)
    if (day.get(Calendar.YEAR) == today.get(Calendar.YEAR) &&
        day.get(Calendar.DAY_OF_YEAR) == today.get(Calendar.DAY_OF_YEAR)
    ) {
        return "昨天"
    }
    return SimpleDateFormat("M月d日", locale).format(Date(atMs))
}

internal fun formatDrawerTime(atMs: Long): String {
    if (atMs <= 0L) return ""
    val seconds = maxOf(0L, (System.currentTimeMillis() - atMs) / 1000L)
    return when {
        seconds < 60L -> "刚刚"
        seconds < 3_600L -> "${seconds / 60L}分"
        seconds < 86_400L -> "${seconds / 3_600L}时"
        seconds < 172_800L -> "昨天"
        else -> SimpleDateFormat("M/d", Locale.getDefault()).format(Date(atMs))
    }
}

internal fun formatDurationZh(ms: Long): String {
    val totalSeconds = maxOf(1L, ms / 1000L)
    val minutes = totalSeconds / 60L
    val seconds = totalSeconds % 60L
    return when {
        minutes == 0L -> "${seconds}秒"
        seconds == 0L -> "${minutes}分"
        else -> "${minutes}分${seconds}秒"
    }
}

internal fun formatDurationShort(ms: Long): String {
    if (ms < 1000L) return "${ms}ms"
    val tenths = (ms / 100L)
    return "${tenths / 10}.${tenths % 10}s"
}

internal fun formatByteSize(bytes: Long): String = when {
    bytes < 1024L -> "$bytes B"
    bytes < 1024L * 1024L -> String.format(Locale.US, "%.1f KB", bytes / 1024.0)
    else -> String.format(Locale.US, "%.2f MB", bytes / (1024.0 * 1024.0))
}
