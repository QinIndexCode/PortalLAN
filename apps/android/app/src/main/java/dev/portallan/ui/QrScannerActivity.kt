package dev.portallan.ui

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color as AndroidColor
import android.os.Bundle
import android.view.HapticFeedbackConstants
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.LinearEasing
import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.CameraAlt
import androidx.compose.material.icons.outlined.FlashOff
import androidx.compose.material.icons.outlined.FlashOn
import androidx.compose.material.icons.outlined.Link
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.BlendMode
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.CompositingStrategy
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import com.google.zxing.BarcodeFormat
import com.google.zxing.DecodeHintType
import com.journeyapps.barcodescanner.BarcodeCallback
import com.journeyapps.barcodescanner.BarcodeResult
import com.journeyapps.barcodescanner.BarcodeView
import com.journeyapps.barcodescanner.DefaultDecoderFactory
import com.journeyapps.barcodescanner.camera.CameraSettings
import dev.portallan.R
import dev.portallan.i18n.AppLocales
import dev.portallan.i18n.ProvidePortalLocale
import dev.portallan.ui.theme.DarkPalette
import dev.portallan.ui.theme.PortalTheme
import dev.portallan.ui.theme.monoStyle
import kotlin.math.min

/**
 * Custom portrait QR scanner styled strictly in PortalLAN's matte obsidian industrial palette.
 * Optimized for rapid QR pairing:
 * - Decodes QR_CODE only (skips 15+ unused barcode formats per frame)
 * - Tight centered square ROI to slash per-frame decode latency
 * - Continuous autofocus + metering enabled + tap-to-refocus
 * - Zero beep, instant haptic confirmation, torch toggle, and direct IP:Port fallback
 */
class QrScannerActivity : ComponentActivity() {
    companion object {
        const val EXTRA_QR_RESULT = "qr_result"
        const val EXTRA_OPEN_DIRECT = "open_direct"
    }

    private var barcodeView: BarcodeView? = null
    private var scanFinished = false

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.dark(AndroidColor.TRANSPARENT),
            navigationBarStyle = SystemBarStyle.dark(AndroidColor.TRANSPARENT),
        )
        super.onCreate(savedInstanceState)
        AppLocales.load(this)

        setContent {
            ProvidePortalLocale {
                PortalTheme(dark = true) {
                    ScannerScreen(
                        onBack = { finish() },
                        onOpenDirect = {
                            if (!scanFinished) {
                                scanFinished = true
                                setResult(Activity.RESULT_OK, Intent().putExtra(EXTRA_OPEN_DIRECT, true))
                                finish()
                            }
                        },
                        onBindView = { view -> barcodeView = view },
                        onQrDecoded = { text ->
                            if (!scanFinished && text.isNotBlank()) {
                                scanFinished = true
                                setResult(Activity.RESULT_OK, Intent().putExtra(EXTRA_QR_RESULT, text))
                                finish()
                            }
                        },
                    )
                }
            }
        }
    }

    override fun onResume() {
        super.onResume()
        if (!scanFinished && hasCameraPermission()) {
            barcodeView?.resume()
        }
    }

    override fun onPause() {
        barcodeView?.pause()
        super.onPause()
    }

    override fun onDestroy() {
        barcodeView?.pauseAndWait()
        barcodeView = null
        super.onDestroy()
    }

    private fun hasCameraPermission(): Boolean {
        return ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) ==
            PackageManager.PERMISSION_GRANTED
    }
}

@Composable
private fun ScannerScreen(
    onBack: () -> Unit,
    onOpenDirect: () -> Unit,
    onBindView: (BarcodeView) -> Unit,
    onQrDecoded: (String) -> Unit,
) {
    val ctx = LocalContext.current
    val hostView = LocalView.current
    val p = DarkPalette
    var hasPermission by remember {
        mutableStateOf(
            ContextCompat.checkSelfPermission(ctx, Manifest.permission.CAMERA) ==
                PackageManager.PERMISSION_GRANTED
        )
    }
    var requestedOnce by remember { mutableStateOf(false) }
    var torchOn by remember { mutableStateOf(false) }
    var matched by remember { mutableStateOf(false) }
    var scannerRef by remember { mutableStateOf<BarcodeView?>(null) }

    val hasFlash = remember {
        ctx.packageManager.hasSystemFeature(PackageManager.FEATURE_CAMERA_FLASH)
    }

    val permissionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { granted ->
        hasPermission = granted
    }

    LaunchedEffect(Unit) {
        if (!hasPermission && !requestedOnce) {
            requestedOnce = true
            permissionLauncher.launch(Manifest.permission.CAMERA)
        }
    }

    val bracketColor by animateColorAsState(
        targetValue = if (matched) p.ledOnline else p.inkPrimary,
        animationSpec = tween(140),
        label = "bracketColor"
    )

    val sweepTransition = rememberInfiniteTransition(label = "scanSweep")
    val sweepFraction by sweepTransition.animateFloat(
        initialValue = 0.08f,
        targetValue = 0.92f,
        animationSpec = infiniteRepeatable(
            animation = tween(durationMillis = 2100, easing = LinearEasing),
            repeatMode = RepeatMode.Reverse
        ),
        label = "sweepFraction"
    )

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(p.canvas)
    ) {
        if (hasPermission) {
            BoxWithConstraints(modifier = Modifier.fillMaxSize()) {
                val density = LocalDensity.current
                val widthPx = with(density) { maxWidth.toPx() }
                val heightPx = with(density) { maxHeight.toPx() }
                val boxSizeDp = (min(maxWidth.value, maxHeight.value) * 0.66f).coerceIn(210f, 290f).dp
                val boxSizePx = with(density) { boxSizeDp.toPx() }
                val boxTopPx = ((heightPx - boxSizePx) * 0.44f).coerceAtLeast(with(density) { 104.dp.toPx() })
                val boxLeftPx = (widthPx - boxSizePx) / 2f
                val cornerRadiusPx = with(density) { 18.dp.toPx() }

                AndroidView(
                    modifier = Modifier.fillMaxSize(),
                    factory = { viewCtx ->
                        BarcodeView(viewCtx).apply {
                            layoutParams = ViewGroup.LayoutParams(
                                ViewGroup.LayoutParams.MATCH_PARENT,
                                ViewGroup.LayoutParams.MATCH_PARENT
                            )
                            val hints = mapOf(
                                DecodeHintType.POSSIBLE_FORMATS to listOf(BarcodeFormat.QR_CODE),
                                DecodeHintType.CHARACTER_SET to "UTF-8",
                            )
                            // Fast single-format decoder (skips all 1D/PDF417/Aztec formats & TRY_HARDER stalls).
                            decoderFactory = DefaultDecoderFactory(
                                listOf(BarcodeFormat.QR_CODE),
                                hints,
                                "UTF-8",
                                0
                            )
                            cameraSettings = CameraSettings().apply {
                                isAutoFocusEnabled = true
                                isContinuousFocusEnabled = true
                                isExposureEnabled = true
                                isMeteringEnabled = true
                                isScanInverted = false
                                isBarcodeSceneModeEnabled = false
                                focusMode = CameraSettings.FocusMode.CONTINUOUS
                            }
                            // Centered square ROI slashes per-frame luminance decode cost.
                            val roiPx = boxSizePx.toInt().coerceAtLeast(240)
                            framingRectSize = com.journeyapps.barcodescanner.Size(roiPx, roiPx)
                            marginFraction = 0.08
                            isFocusableInTouchMode = true

                            var hit = false
                            decodeContinuous(object : BarcodeCallback {
                                override fun barcodeResult(result: BarcodeResult?) {
                                    val txt = result?.text?.trim().orEmpty()
                                    if (txt.isEmpty() || hit) return
                                    // Prefer instant lock on PortalLAN URIs; accept others only if non-empty.
                                    hit = true
                                    matched = true
                                    pause()
                                    hostView.performHapticFeedback(HapticFeedbackConstants.VIRTUAL_KEY)
                                    postDelayed({ onQrDecoded(txt) }, 90)
                                }

                                override fun possibleResultPoints(
                                    resultPoints: MutableList<com.google.zxing.ResultPoint>?
                                ) = Unit
                            })
                            scannerRef = this
                            onBindView(this)
                            resume()
                        }
                    },
                    update = { view ->
                        val roiPx = boxSizePx.toInt().coerceAtLeast(240)
                        if (view.framingRectSize?.width != roiPx) {
                            view.framingRectSize = com.journeyapps.barcodescanner.Size(roiPx, roiPx)
                        }
                    }
                )

                // Matte obsidian scrim + precision rounded cutout + 2dp corner brackets
                Canvas(
                    modifier = Modifier
                        .fillMaxSize()
                        .graphicsLayer { compositingStrategy = CompositingStrategy.Offscreen }
                ) {
                    drawRect(color = Color(0xA60E0E10))
                    drawRoundRect(
                        color = Color.Transparent,
                        topLeft = Offset(boxLeftPx, boxTopPx),
                        size = Size(boxSizePx, boxSizePx),
                        cornerRadius = CornerRadius(cornerRadiusPx, cornerRadiusPx),
                        blendMode = BlendMode.Clear
                    )
                    // Subtle 1px inner border
                    drawRoundRect(
                        color = Color(0x33ECEBE6),
                        topLeft = Offset(boxLeftPx, boxTopPx),
                        size = Size(boxSizePx, boxSizePx),
                        cornerRadius = CornerRadius(cornerRadiusPx, cornerRadiusPx),
                        style = androidx.compose.ui.graphics.drawscope.Stroke(width = 1.dp.toPx())
                    )
                    // Precision hairline sweep (replaces legacy red laser)
                    if (!matched) {
                        val lineY = boxTopPx + boxSizePx * sweepFraction
                        val pad = 18.dp.toPx()
                        drawLine(
                            brush = Brush.horizontalGradient(
                                colors = listOf(
                                    Color.Transparent,
                                    Color(0x99ECEBE6),
                                    Color.Transparent
                                ),
                                startX = boxLeftPx + pad,
                                endX = boxLeftPx + boxSizePx - pad
                            ),
                            start = Offset(boxLeftPx + pad, lineY),
                            end = Offset(boxLeftPx + boxSizePx - pad, lineY),
                            strokeWidth = 1.25.dp.toPx(),
                            cap = StrokeCap.Round
                        )
                    }
                    // Minimal 2.2dp corner brackets
                    val seg = 22.dp.toPx()
                    val strokeW = 2.2.dp.toPx()
                    val r = boxLeftPx + boxSizePx
                    val b = boxTopPx + boxSizePx
                    val c = bracketColor
                    // Top-left
                    drawLine(c, Offset(boxLeftPx, boxTopPx + seg), Offset(boxLeftPx, boxTopPx + cornerRadiusPx), strokeW, StrokeCap.Round)
                    drawLine(c, Offset(boxLeftPx + cornerRadiusPx, boxTopPx), Offset(boxLeftPx + seg, boxTopPx), strokeW, StrokeCap.Round)
                    // Top-right
                    drawLine(c, Offset(r - seg, boxTopPx), Offset(r - cornerRadiusPx, boxTopPx), strokeW, StrokeCap.Round)
                    drawLine(c, Offset(r, boxTopPx + cornerRadiusPx), Offset(r, boxTopPx + seg), strokeW, StrokeCap.Round)
                    // Bottom-left
                    drawLine(c, Offset(boxLeftPx, b - seg), Offset(boxLeftPx, b - cornerRadiusPx), strokeW, StrokeCap.Round)
                    drawLine(c, Offset(boxLeftPx + cornerRadiusPx, b), Offset(boxLeftPx + seg, b), strokeW, StrokeCap.Round)
                    // Bottom-right
                    drawLine(c, Offset(r - seg, b), Offset(r - cornerRadiusPx, b), strokeW, StrokeCap.Round)
                    drawLine(c, Offset(r, b - cornerRadiusPx), Offset(r, b - seg), strokeW, StrokeCap.Round)
                }

                // Bottom frosted guidance panel anchored below reticle
                Column(
                    modifier = Modifier
                        .align(Alignment.BottomCenter)
                        .navigationBarsPadding()
                        .padding(horizontal = 24.dp, vertical = 28.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(12.dp)
                ) {
                    Column(
                        modifier = Modifier
                            .clip(RoundedCornerShape(12.dp))
                            .background(Color(0xCC151518))
                            .border(1.dp, Color(0xFF2B2B30), RoundedCornerShape(12.dp))
                            .padding(horizontal = 16.dp, vertical = 12.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(4.dp)
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(6.dp)
                        ) {
                            Box(
                                modifier = Modifier
                                    .size(6.dp)
                                    .clip(CircleShape)
                                    .background(if (matched) p.ledOnline else p.inkTertiary)
                            )
                            Text(
                                text = stringResource(R.string.scan_prompt),
                                color = p.inkPrimary,
                                fontSize = 13.sp,
                                fontWeight = FontWeight.Medium,
                                textAlign = TextAlign.Center
                            )
                        }
                        Text(
                            text = stringResource(R.string.scan_hint_sub),
                            style = monoStyle(10.5f, p.inkSecondary)
                        )
                    }

                    Row(
                        modifier = Modifier
                            .clip(RoundedCornerShape(8.dp))
                            .background(Color(0xCC151518))
                            .border(1.dp, Color(0xFF35353B), RoundedCornerShape(8.dp))
                            .clickable(onClick = onOpenDirect)
                            .padding(horizontal = 14.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp)
                    ) {
                        Icon(Icons.Outlined.Link, null, tint = p.inkSecondary, modifier = Modifier.size(15.dp))
                        Text(
                            stringResource(R.string.scan_switch_direct),
                            color = p.inkPrimary,
                            fontSize = 12.5.sp,
                            fontWeight = FontWeight.Medium
                        )
                    }
                }
            }
        } else {
            // Clean permission request card styled identically to main app
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(horizontal = 24.dp),
                contentAlignment = Alignment.Center
            ) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(14.dp))
                        .background(p.surface)
                        .border(1.dp, p.border, RoundedCornerShape(14.dp))
                        .padding(24.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(10.dp)
                ) {
                    Box(
                        modifier = Modifier
                            .size(44.dp)
                            .clip(RoundedCornerShape(11.dp))
                            .background(p.accentSoft)
                            .border(1.dp, p.borderStrong, RoundedCornerShape(11.dp)),
                        contentAlignment = Alignment.Center
                    ) {
                        Icon(Icons.Outlined.CameraAlt, null, tint = p.inkPrimary, modifier = Modifier.size(20.dp))
                    }
                    Text(
                        stringResource(R.string.scan_perm_title),
                        color = p.inkPrimary,
                        fontSize = 15.sp,
                        fontWeight = FontWeight.SemiBold,
                        textAlign = TextAlign.Center
                    )
                    Text(
                        stringResource(R.string.scan_perm_body),
                        color = p.inkSecondary,
                        fontSize = 12.5.sp,
                        lineHeight = 19.sp,
                        textAlign = TextAlign.Center
                    )
                    Spacer(Modifier.height(4.dp))
                    Button(
                        onClick = { permissionLauncher.launch(Manifest.permission.CAMERA) },
                        shape = RoundedCornerShape(8.dp),
                        colors = ButtonDefaults.buttonColors(
                            containerColor = p.accent,
                            contentColor = p.accentInk
                        ),
                        modifier = Modifier.fillMaxWidth().height(42.dp)
                    ) {
                        Text(stringResource(R.string.scan_perm_btn), fontSize = 13.sp, fontWeight = FontWeight.Medium)
                    }
                }
            }
        }

        // Clean top overlay header matching MainActivity
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .statusBarsPadding()
                .padding(horizontal = 12.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween
        ) {
            ScannerCircleButton(
                icon = Icons.AutoMirrored.Outlined.ArrowBack,
                desc = stringResource(R.string.back),
                onClick = onBack
            )
            Text(
                stringResource(R.string.scan_title),
                color = p.inkPrimary,
                fontSize = 14.5.sp,
                fontWeight = FontWeight.SemiBold,
                letterSpacing = (-0.2).sp
            )
            if (hasPermission && hasFlash) {
                ScannerCircleButton(
                    icon = if (torchOn) Icons.Outlined.FlashOn else Icons.Outlined.FlashOff,
                    desc = stringResource(if (torchOn) R.string.scan_torch_off else R.string.scan_torch_on),
                    active = torchOn,
                    onClick = {
                        val next = !torchOn
                        torchOn = next
                        runCatching { scannerRef?.setTorch(next) }
                    }
                )
            } else {
                Spacer(Modifier.size(48.dp))
            }
        }
    }
}

@Composable
private fun ScannerCircleButton(
    icon: androidx.compose.ui.graphics.vector.ImageVector,
    desc: String,
    active: Boolean = false,
    onClick: () -> Unit,
) {
    Box(
        modifier = Modifier
            .size(48.dp)
            .clip(RoundedCornerShape(10.dp))
            .clickable(onClick = onClick),
        contentAlignment = Alignment.Center
    ) {
        Box(
            modifier = Modifier
                .size(36.dp)
                .clip(RoundedCornerShape(9.dp))
                .background(if (active) Color(0xFFECEBE6) else Color(0xB8151518))
                .border(
                    1.dp,
                    if (active) Color(0xFFECEBE6) else Color(0xFF35353B),
                    RoundedCornerShape(9.dp)
                ),
            contentAlignment = Alignment.Center
        ) {
            Icon(
                icon,
                desc,
                tint = if (active) Color(0xFF111113) else Color(0xFFECEBE6),
                modifier = Modifier.size(17.dp)
            )
        }
    }
}
