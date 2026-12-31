package com.pocket4d.mobile.ui.theme

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.ReadOnlyComposable
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

/**
 * Pocket4D Mobile · WO-188 Opus 1:1 Design Tokens
 * Exact parity with `docs/wo188-mobile-redesign-opus.html`:
 * - Dark: warm graphite (`#0F1012` canvas, `#F0B672` warm amber accent)
 * - Light: warm paper (`#FFFFFF` / `#F3F2EE` grouped canvas, `#A65A12` warm copper-amber accent)
 * - 4-level type scale: 28sp display · 17sp nav · 16sp primary · 14sp secondary (12sp badge/tab only)
 * - 4 / 8 / 12 / 16 / 20 / 24 dp spacing grid · 0.5dp hairlines
 */
object P4dSpace {
    val xxs = 4.dp
    val xs = 8.dp
    val sm = 12.dp
    val md = 16.dp
    val lg = 20.dp
    val xl = 24.dp
    val hairline = 0.5.dp
    val touchMin = 44.dp
}

object P4dTypeScale {
    val display = 28.sp
    val nav = 17.sp
    val primary = 16.sp
    val secondary = 14.sp
    val badge = 12.sp
}

@Immutable
data class P4dColors(
    // ---- Opus 1:1 primary tokens ----
    val bg: Color,
    val bgGrouped: Color,
    val rowPinned: Color,
    val subBg: Color,
    val elev: Color,
    val group: Color,
    val field: Color,
    val fill: Color,
    val fill2: Color,
    val press: Color,
    val segBg: Color,
    val segThumb: Color,
    val bar: Color,
    val sep: Color,
    val sepStrong: Color,
    val avatar: Color,

    val t1: Color,
    val t2: Color,
    val t3: Color,
    val t4: Color,

    val accent: Color,
    val accentPress: Color,
    val onAccent: Color,
    val accentTint: Color,
    val accentTint2: Color,
    val focus: Color,

    val green: Color,
    val blue: Color,
    val red: Color,
    val teal: Color,
    val redTint: Color,
    val tealTint: Color,

    val swPin: Color,
    val swRead: Color,
    val swArchive: Color,

    val bubble: Color,
    val hit: Color,

    val codeBg: Color,
    val codeBar: Color,
    val codeSep: Color,
    val codeT: Color,
    val codeMute: Color,
    val synKw: Color,
    val synFn: Color,
    val synStr: Color,
    val synType: Color,
    val synNum: Color,
    val synCmt: Color,

    val diffAddBg: Color,
    val diffAddText: Color,
    val diffDelBg: Color,
    val diffDelText: Color,
    val tblHead: Color,
    val scrim: Color,
    val scrimLight: Color,

    // ---- Legacy compatibility bridges mapped directly to Opus tokens ----
    val panel: Color,
    val shell: Color,
    val floating: Color,
    val raised: Color,
    val inset: Color,
    val hover: Color,
    val active: Color,
    val beacon: Color,
    val wishBg: Color,
    val wishBorder: Color,
    val line: Color,
    val lineOpaque: Color,
    val lineStrong: Color,
    val lineSubtle: Color,
    val text: Color,
    val textMuted: Color,
    val textFaint: Color,
    val textGhost: Color,
    val ink: Color,
    val inkFg: Color,
    val brand: Color,
    val brandHover: Color,
    val brandPress: Color,
    val brandFg: Color,
    val accentSoft: Color,
    val accentInk: Color,
    val good: Color,
    val goodSoft: Color,
    val caution: Color,
    val cautionSoft: Color,
    val bad: Color,
    val badSoft: Color,
    val sigRun: Color,
    val sigRunSoft: Color,
)

val P4dDarkColors = P4dColors(
    bg = Color(0xFF0F1012),
    bgGrouped = Color(0xFF0F1012),
    rowPinned = Color(0xFF15161A),
    subBg = Color(0xFF131417),
    elev = Color(0xFF1B1C1F),
    group = Color(0xFF252629),
    field = Color.White.copy(alpha = 0.07f),
    fill = Color.White.copy(alpha = 0.065f),
    fill2 = Color.White.copy(alpha = 0.11f),
    press = Color.White.copy(alpha = 0.055f),
    segBg = Color(0xFF767680).copy(alpha = 0.22f),
    segThumb = Color(0xFF3A3B40),
    bar = Color(0xFF111214).copy(alpha = 0.88f),
    sep = Color.White.copy(alpha = 0.085f),
    sepStrong = Color.White.copy(alpha = 0.15f),
    avatar = Color(0xFF202125),

    t1 = Color(0xFFF3F3F4),
    t2 = Color(0xFFA3A6AD),
    t3 = Color(0xFF6E7178),
    t4 = Color(0xFF4B4E55),

    accent = Color(0xFFF0B672),
    accentPress = Color(0xFFDEA25C),
    onAccent = Color(0xFF1C1206),
    accentTint = Color(0xFFF0B672).copy(alpha = 0.12f),
    accentTint2 = Color(0xFFF0B672).copy(alpha = 0.22f),
    focus = Color(0xFFF0B672).copy(alpha = 0.55f),

    green = Color(0xFF6DCA95),
    blue = Color(0xFF82B4E8),
    red = Color(0xFFEE8B80),
    teal = Color(0xFF72C6B4),
    redTint = Color(0xFFEE8B80).copy(alpha = 0.13f),
    tealTint = Color(0xFF72C6B4).copy(alpha = 0.13f),

    swPin = Color(0xFFC98A3F),
    swRead = Color(0xFF4F7FB8),
    swArchive = Color(0xFF5D6068),

    bubble = Color(0xFF2A241C),
    hit = Color(0xFFF0B672).copy(alpha = 0.30f),

    codeBg = Color(0xFF141518),
    codeBar = Color(0xFF18191D),
    codeSep = Color.White.copy(alpha = 0.06f),
    codeT = Color(0xFFE3E5EA),
    codeMute = Color(0xFF767A85),
    synKw = Color(0xFFF0B672),
    synFn = Color(0xFF8DC2F0),
    synStr = Color(0xFF79C9B8),
    synType = Color(0xFFD4A7EA),
    synNum = Color(0xFFF2A587),
    synCmt = Color(0xFF6B7180),

    diffAddBg = Color(0xFF6DCA95).copy(alpha = 0.11f),
    diffAddText = Color(0xFF8BD6AC),
    diffDelBg = Color(0xFFEE8B80).copy(alpha = 0.12f),
    diffDelText = Color(0xFFF19E94),
    tblHead = Color(0xFF17181B),
    scrim = Color.Black.copy(alpha = 0.48f),
    scrimLight = Color.Black.copy(alpha = 0.22f),

    // Legacy compatibility mapping
    panel = Color(0xFF1B1C1F),
    shell = Color(0xFF0B0B0C),
    floating = Color(0xFF1B1C1F),
    raised = Color(0xFF252629),
    inset = Color(0xFF131417),
    hover = Color(0xFF202125),
    active = Color(0xFF2A2B30),
    beacon = Color(0xFF2A241C),
    wishBg = Color(0xFF2A241C),
    wishBorder = Color(0xFFF0B672).copy(alpha = 0.20f),
    line = Color.White.copy(alpha = 0.085f),
    lineOpaque = Color(0xFF26272B),
    lineStrong = Color.White.copy(alpha = 0.15f),
    lineSubtle = Color.White.copy(alpha = 0.065f),
    text = Color(0xFFF3F3F4),
    textMuted = Color(0xFFA3A6AD),
    textFaint = Color(0xFF6E7178),
    textGhost = Color(0xFF4B4E55),
    ink = Color(0xFFF3F3F4),
    inkFg = Color(0xFF0F1012),
    brand = Color(0xFFF0B672),
    brandHover = Color(0xFFF5C488),
    brandPress = Color(0xFFDEA25C),
    brandFg = Color(0xFF1C1206),
    accentSoft = Color(0xFFF0B672).copy(alpha = 0.12f),
    accentInk = Color(0xFFF0B672),
    good = Color(0xFF6DCA95),
    goodSoft = Color(0xFF6DCA95).copy(alpha = 0.14f),
    caution = Color(0xFFF0B672),
    cautionSoft = Color(0xFFF0B672).copy(alpha = 0.14f),
    bad = Color(0xFFEE8B80),
    badSoft = Color(0xFFEE8B80).copy(alpha = 0.13f),
    sigRun = Color(0xFF82B4E8),
    sigRunSoft = Color(0xFF82B4E8).copy(alpha = 0.14f),
)

val P4dLightColors = P4dColors(
    bg = Color(0xFFFFFFFF),
    bgGrouped = Color(0xFFF3F2EE),
    rowPinned = Color(0xFFF8F7F4),
    subBg = Color(0xFFFAF9F7),
    elev = Color(0xFFF3F2EE),
    group = Color(0xFFFFFFFF),
    field = Color(0xFFF1EFEB),
    fill = Color(0xFF3C301E).copy(alpha = 0.06f),
    fill2 = Color(0xFF3C301E).copy(alpha = 0.10f),
    press = Color(0xFF3C301E).copy(alpha = 0.05f),
    segBg = Color(0xFF766E62).copy(alpha = 0.13f),
    segThumb = Color(0xFFFFFFFF),
    bar = Color(0xFFFFFFFF).copy(alpha = 0.90f),
    sep = Color(0xFF3C301E).copy(alpha = 0.10f),
    sepStrong = Color(0xFF3C301E).copy(alpha = 0.18f),
    avatar = Color(0xFFF2F0EC),

    t1 = Color(0xFF1B1A18),
    t2 = Color(0xFF5E5B56),
    t3 = Color(0xFF8E8B85),
    t4 = Color(0xFFBAB7B0),

    accent = Color(0xFFA65A12),
    accentPress = Color(0xFF8E4B0C),
    onAccent = Color(0xFFFFFFFF),
    accentTint = Color(0xFFA65A12).copy(alpha = 0.085f),
    accentTint2 = Color(0xFFA65A12).copy(alpha = 0.16f),
    focus = Color(0xFFA65A12).copy(alpha = 0.45f),

    green = Color(0xFF1F7A4F),
    blue = Color(0xFF2D68A8),
    red = Color(0xFFB3392E),
    teal = Color(0xFF17695A),
    redTint = Color(0xFFB3392E).copy(alpha = 0.08f),
    tealTint = Color(0xFF17695A).copy(alpha = 0.085f),

    swPin = Color(0xFFC4822F),
    swRead = Color(0xFF3F78BD),
    swArchive = Color(0xFF8E8C88),

    bubble = Color(0xFFF6EDDF),
    hit = Color(0xFFA65A12).copy(alpha = 0.18f),

    codeBg = Color(0xFF1D1E22),
    codeBar = Color(0xFF232428),
    codeSep = Color.White.copy(alpha = 0.07f),
    codeT = Color(0xFFEAECF1),
    codeMute = Color(0xFF8A8F9B),
    synKw = Color(0xFFF3BF84),
    synFn = Color(0xFF93C6F2),
    synStr = Color(0xFF7FD0BF),
    synType = Color(0xFFD9A9EE),
    synNum = Color(0xFFF4A88C),
    synCmt = Color(0xFF7E8698),

    diffAddBg = Color(0xFF1F7A4F).copy(alpha = 0.09f),
    diffAddText = Color(0xFF17603D),
    diffDelBg = Color(0xFFB3392E).copy(alpha = 0.08f),
    diffDelText = Color(0xFF9C2D24),
    tblHead = Color(0xFFFAF9F6),
    scrim = Color(0xFF19140C).copy(alpha = 0.30f),
    scrimLight = Color.Black.copy(alpha = 0.22f),

    // Legacy compatibility mapping
    panel = Color(0xFFFFFFFF),
    shell = Color(0xFFE8E6E1),
    floating = Color(0xFFF3F2EE),
    raised = Color(0xFFFFFFFF),
    inset = Color(0xFFF1EFEB),
    hover = Color(0xFFF5F3EF),
    active = Color(0xFFECEAE4),
    beacon = Color(0xFFF6EDDF),
    wishBg = Color(0xFFF6EDDF),
    wishBorder = Color(0xFFA65A12).copy(alpha = 0.18f),
    line = Color(0xFF3C301E).copy(alpha = 0.10f),
    lineOpaque = Color(0xFFE5E2DC),
    lineStrong = Color(0xFF3C301E).copy(alpha = 0.18f),
    lineSubtle = Color(0xFF3C301E).copy(alpha = 0.08f),
    text = Color(0xFF1B1A18),
    textMuted = Color(0xFF5E5B56),
    textFaint = Color(0xFF8E8B85),
    textGhost = Color(0xFFBAB7B0),
    ink = Color(0xFF1B1A18),
    inkFg = Color(0xFFFFFFFF),
    brand = Color(0xFFA65A12),
    brandHover = Color(0xFFB8671A),
    brandPress = Color(0xFF8E4B0C),
    brandFg = Color(0xFFFFFFFF),
    accentSoft = Color(0xFFA65A12).copy(alpha = 0.085f),
    accentInk = Color(0xFFA65A12),
    good = Color(0xFF1F7A4F),
    goodSoft = Color(0xFF1F7A4F).copy(alpha = 0.10f),
    caution = Color(0xFFA65A12),
    cautionSoft = Color(0xFFA65A12).copy(alpha = 0.10f),
    bad = Color(0xFFB3392E),
    badSoft = Color(0xFFB3392E).copy(alpha = 0.08f),
    sigRun = Color(0xFF2D68A8),
    sigRunSoft = Color(0xFF2D68A8).copy(alpha = 0.10f),
)

private val LocalP4dColors = staticCompositionLocalOf { P4dDarkColors }
private val LocalP4dIsDark = staticCompositionLocalOf { true }

object P4dThemeTokens {
    val colors: P4dColors
        @Composable
        @ReadOnlyComposable
        get() = LocalP4dColors.current

    val isDark: Boolean
        @Composable
        @ReadOnlyComposable
        get() = LocalP4dIsDark.current
}

object P4dStyle {
    val AccentAmberDark = P4dDarkColors.accent
    val AccentAmberLight = P4dLightColors.accent
    val StatusOnlineDark = P4dDarkColors.green
    val StatusOnlineLight = P4dLightColors.green
    val StatusRunningDark = P4dDarkColors.blue
    val StatusRunningLight = P4dLightColors.blue
    val DangerDark = P4dDarkColors.red
    val DangerLight = P4dLightColors.red
}

private val LightMaterialColors = lightColorScheme(
    primary = P4dLightColors.accent,
    onPrimary = P4dLightColors.onAccent,
    primaryContainer = P4dLightColors.accentTint,
    onPrimaryContainer = P4dLightColors.accent,
    secondary = P4dLightColors.teal,
    onSecondary = P4dLightColors.onAccent,
    secondaryContainer = P4dLightColors.tealTint,
    onSecondaryContainer = P4dLightColors.teal,
    surface = P4dLightColors.bg,
    background = P4dLightColors.bg,
    onSurface = P4dLightColors.t1,
    onBackground = P4dLightColors.t1,
    onSurfaceVariant = P4dLightColors.t2,
    surfaceContainer = P4dLightColors.elev,
    surfaceContainerLow = P4dLightColors.subBg,
    surfaceContainerHigh = P4dLightColors.field,
    surfaceContainerHighest = P4dLightColors.group,
    surfaceTint = Color.Transparent,
    outline = P4dLightColors.sepStrong,
    outlineVariant = P4dLightColors.sep,
    error = P4dLightColors.red,
    onError = P4dLightColors.onAccent,
    errorContainer = P4dLightColors.redTint,
    onErrorContainer = P4dLightColors.red,
)

private val DarkMaterialColors = darkColorScheme(
    primary = P4dDarkColors.accent,
    onPrimary = P4dDarkColors.onAccent,
    primaryContainer = P4dDarkColors.accentTint,
    onPrimaryContainer = P4dDarkColors.accent,
    secondary = P4dDarkColors.teal,
    onSecondary = P4dDarkColors.onAccent,
    secondaryContainer = P4dDarkColors.tealTint,
    onSecondaryContainer = P4dDarkColors.teal,
    surface = P4dDarkColors.bg,
    background = P4dDarkColors.bg,
    onSurface = P4dDarkColors.t1,
    onBackground = P4dDarkColors.t1,
    onSurfaceVariant = P4dDarkColors.t2,
    surfaceContainer = P4dDarkColors.elev,
    surfaceContainerLow = P4dDarkColors.subBg,
    surfaceContainerHigh = P4dDarkColors.group,
    surfaceContainerHighest = P4dDarkColors.segThumb,
    surfaceTint = Color.Transparent,
    outline = P4dDarkColors.sepStrong,
    outlineVariant = P4dDarkColors.sep,
    error = P4dDarkColors.red,
    onError = P4dDarkColors.onAccent,
    errorContainer = P4dDarkColors.redTint,
    onErrorContainer = P4dDarkColors.red,
)

@Composable
fun P4dTheme(
    darkTheme: Boolean = isSystemInDarkTheme(),
    content: @Composable () -> Unit,
) {
    val p4dColors = if (darkTheme) P4dDarkColors else P4dLightColors
    val base = Typography()

    fun text(
        size: Int,
        line: Float,
        weight: FontWeight = FontWeight.Normal,
        tracking: Float = 0f,
    ) = TextStyle(
        fontFamily = FontFamily.SansSerif,
        fontSize = size.sp,
        lineHeight = line.sp,
        fontWeight = weight,
        letterSpacing = tracking.sp,
        fontFeatureSettings = "tnum",
    )

    CompositionLocalProvider(
        LocalP4dColors provides p4dColors,
        LocalP4dIsDark provides darkTheme,
    ) {
        MaterialTheme(
            colorScheme = if (darkTheme) DarkMaterialColors else LightMaterialColors,
            typography = base.copy(
                headlineMedium = text(28, 34f, FontWeight.Bold, -0.6f),
                headlineSmall = text(22, 28.6f, FontWeight.Bold, -0.4f),
                titleLarge = text(17, 23f, FontWeight.SemiBold, -0.25f),
                titleMedium = text(16, 22f, FontWeight.SemiBold, -0.2f),
                titleSmall = text(14, 20f, FontWeight.Medium),
                bodyLarge = text(16, 26.4f, FontWeight.Normal),
                bodyMedium = text(14, 20.3f, FontWeight.Normal),
                bodySmall = text(12, 16f, FontWeight.Medium),
                labelLarge = text(16, 22f, FontWeight.SemiBold),
                labelMedium = text(14, 19f, FontWeight.Medium),
                labelSmall = text(12, 15f, FontWeight.SemiBold),
            ),
            shapes = Shapes(
                extraSmall = RoundedCornerShape(6.dp),
                small = RoundedCornerShape(10.dp),
                medium = RoundedCornerShape(12.dp),
                large = RoundedCornerShape(14.dp),
                extraLarge = RoundedCornerShape(22.dp),
            ),
        ) {
            androidx.compose.material3.ProvideTextStyle(
                value = TextStyle(
                    fontFamily = FontFamily.SansSerif,
                    fontFeatureSettings = "tnum",
                ),
                content = content,
            )
        }
    }
}

@Composable
@ReadOnlyComposable
fun p4dColors(): P4dColors = P4dThemeTokens.colors

@Composable
@ReadOnlyComposable
fun p4dIsDark(): Boolean = P4dThemeTokens.isDark

@Composable
@ReadOnlyComposable
fun chatInk(): Color = P4dThemeTokens.colors.t1

@Composable
@ReadOnlyComposable
fun chatError(): Color = P4dThemeTokens.colors.red

@Composable
@ReadOnlyComposable
fun chatDivider(): Color = P4dThemeTokens.colors.sep

@Composable
@ReadOnlyComposable
fun chatTertiary(): Color = P4dThemeTokens.colors.t3

@Composable
@ReadOnlyComposable
fun chatSecondary(): Color = P4dThemeTokens.colors.t2

@Composable
@ReadOnlyComposable
fun chatRunning(): Color = P4dThemeTokens.colors.blue

@Composable
@ReadOnlyComposable
fun chatRunningHighlight(): Color = P4dThemeTokens.colors.accent

@Composable
@ReadOnlyComposable
fun chatPanel(): Color = P4dThemeTokens.colors.elev

@Composable
@ReadOnlyComposable
fun chatBorder(): Color = P4dThemeTokens.colors.sep

@Composable
@ReadOnlyComposable
fun settingsCanvas(): Color = P4dThemeTokens.colors.bgGrouped

@Composable
@ReadOnlyComposable
fun composerSheetCanvas(): Color = P4dThemeTokens.colors.elev
