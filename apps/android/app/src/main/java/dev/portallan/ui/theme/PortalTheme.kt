package dev.portallan.ui.theme

import android.app.Activity
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.view.WindowCompat

/**
 * PortalLAN Design System v2 — strictly shared with Windows desktop tokens.
 * Warm limestone alabaster light, matte obsidian dark, monochrome primary actions,
 * whisper-quiet hardware status LEDs only.
 */
@Immutable
data class PortalPalette(
    val isDark: Boolean,
    val canvas: Color,
    val surface: Color,
    val tint: Color,
    val border: Color,
    val borderStrong: Color,
    val inkPrimary: Color,
    val inkSecondary: Color,
    val inkTertiary: Color,
    val accent: Color,
    val accentSoft: Color,
    val accentInk: Color,
    val ledOnline: Color,
    val ledOnlineSoft: Color,
    val ledMcp: Color,
    val ledMcpSoft: Color,
    val ledOffline: Color,
    val ledError: Color,
    val ledErrorSoft: Color,
)

val LightPalette = PortalPalette(
    isDark = false,
    canvas = Color(0xFFF4F3EF),
    surface = Color(0xFFFCFBF9),
    tint = Color(0xFFECEAE4),
    border = Color(0xFFE3E0D8),
    borderStrong = Color(0xFFCFCBC0),
    inkPrimary = Color(0xFF161618),
    inkSecondary = Color(0xFF5C5A55),
    inkTertiary = Color(0xFF8C8982),
    accent = Color(0xFF1A1A1D),
    accentSoft = Color(0x0F1A1A1D),
    accentInk = Color(0xFFFCFBF9),
    ledOnline = Color(0xFF2E855A),
    ledOnlineSoft = Color(0x1C2E855A),
    ledMcp = Color(0xFFB8741E),
    ledMcpSoft = Color(0x1CB8741E),
    ledOffline = Color(0xFFA8A49B),
    ledError = Color(0xFFB83B3B),
    ledErrorSoft = Color(0x1AB83B3B),
)

val DarkPalette = PortalPalette(
    isDark = true,
    canvas = Color(0xFF0E0E10),
    surface = Color(0xFF151518),
    tint = Color(0xFF1E1E22),
    border = Color(0xFF252529),
    borderStrong = Color(0xFF35353B),
    inkPrimary = Color(0xFFECEBE6),
    inkSecondary = Color(0xFF9A9891),
    inkTertiary = Color(0xFF686661),
    accent = Color(0xFFECEBE6),
    accentSoft = Color(0x14ECEBE6),
    accentInk = Color(0xFF111113),
    ledOnline = Color(0xFF48A878),
    ledOnlineSoft = Color(0x2448A878),
    ledMcp = Color(0xFFD4943A),
    ledMcpSoft = Color(0x24D4943A),
    ledOffline = Color(0xFF525257),
    ledError = Color(0xFFD46060),
    ledErrorSoft = Color(0x24D46060),
)

val LocalPortalPalette = staticCompositionLocalOf { LightPalette }

@Composable
fun PortalTheme(dark: Boolean, content: @Composable () -> Unit) {
    val palette = if (dark) DarkPalette else LightPalette
    val view = LocalView.current
    if (!view.isInEditMode) {
        SideEffect {
            val window = (view.context as? Activity)?.window ?: return@SideEffect
            val controller = WindowCompat.getInsetsController(window, view)
            controller.isAppearanceLightStatusBars = !dark
            controller.isAppearanceLightNavigationBars = !dark
        }
    }

    val colorScheme = if (dark) {
        darkColorScheme(
            primary = palette.accent,
            onPrimary = palette.accentInk,
            secondary = palette.inkSecondary,
            onSecondary = palette.canvas,
            background = palette.canvas,
            onBackground = palette.inkPrimary,
            surface = palette.surface,
            onSurface = palette.inkPrimary,
            surfaceVariant = palette.tint,
            onSurfaceVariant = palette.inkSecondary,
            outline = palette.borderStrong,
            outlineVariant = palette.border,
            error = palette.ledError,
        )
    } else {
        lightColorScheme(
            primary = palette.accent,
            onPrimary = palette.accentInk,
            secondary = palette.inkSecondary,
            onSecondary = palette.canvas,
            background = palette.canvas,
            onBackground = palette.inkPrimary,
            surface = palette.surface,
            onSurface = palette.inkPrimary,
            surfaceVariant = palette.tint,
            onSurfaceVariant = palette.inkSecondary,
            outline = palette.borderStrong,
            outlineVariant = palette.border,
            error = palette.ledError,
        )
    }

    CompositionLocalProvider(LocalPortalPalette provides palette) {
        MaterialTheme(colorScheme = colorScheme, content = content)
    }
}

/**
 * Shared interlocking dual-portal geometric mark matching Windows desktop SVG & app icon.
 */
@Composable
fun PortalMark(size: Dp = 32.dp) {
    val p = LocalPortalPalette.current
    Box(
        modifier = Modifier
            .size(size)
            .clip(RoundedCornerShape(9.dp))
            .background(Color(0xFF141416))
            .border(1.dp, p.borderStrong, RoundedCornerShape(9.dp)),
        contentAlignment = Alignment.Center
    ) {
        Canvas(modifier = Modifier.size(size * 0.72f)) {
            val s = this.size.width / 108f
            val stroke = Stroke(width = 6.5f * s)
            val stone = Color(0xFF8D8A82)
            val alabaster = Color(0xFFF2F1EC)

            drawRoundRect(
                color = stone,
                topLeft = Offset(22f * s, 22f * s),
                size = Size(40f * s, 40f * s),
                cornerRadius = CornerRadius(10f * s, 10f * s),
                style = stroke
            )
            drawRoundRect(
                color = alabaster,
                topLeft = Offset(46f * s, 46f * s),
                size = Size(40f * s, 40f * s),
                cornerRadius = CornerRadius(10f * s, 10f * s),
                style = stroke
            )
            val lens = Path().apply {
                moveTo(52f * s, 46f * s)
                lineTo(62f * s, 46f * s)
                lineTo(62f * s, 56f * s)
                cubicTo(62f * s, 59.3f * s, 59.3f * s, 62f * s, 56f * s, 62f * s)
                lineTo(46f * s, 62f * s)
                lineTo(46f * s, 52f * s)
                cubicTo(46f * s, 48.7f * s, 48.7f * s, 46f * s, 52f * s, 46f * s)
                close()
            }
            drawPath(lens, color = alabaster)
        }
    }
}

@Composable
fun monoStyle(
    size: Float = 11f,
    color: Color = LocalPortalPalette.current.inkSecondary,
    weight: FontWeight = FontWeight.Normal,
): TextStyle = TextStyle(
    fontFamily = FontFamily.Monospace,
    fontSize = size.sp,
    fontWeight = weight,
    color = color,
    fontFeatureSettings = "tnum",
    letterSpacing = 0.sp,
)
