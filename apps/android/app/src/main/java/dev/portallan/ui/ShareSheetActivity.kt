package dev.portallan.ui

import android.content.ClipData
import android.content.Intent
import android.graphics.Color as AndroidColor
import android.net.Uri
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Laptop
import androidx.compose.material.icons.outlined.SmartToy
import androidx.compose.material.icons.outlined.Smartphone
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import dev.portallan.R
import dev.portallan.ffi.FfiDeviceInfo
import dev.portallan.i18n.AppLocales
import dev.portallan.i18n.AppThemePrefs
import dev.portallan.i18n.ProvidePortalLocale
import dev.portallan.io.ContentUriStream
import dev.portallan.service.PortalLanService
import dev.portallan.ui.theme.LocalPortalPalette
import dev.portallan.ui.theme.PortalTheme
import dev.portallan.ui.theme.monoStyle
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/**
 * Translucent edge-to-edge half-screen Bottom Sheet launched from Android's system Share Menu.
 * Forwards temporary `content://` read grants cleanly to `PortalLanService` and dismisses immediately.
 */
class ShareSheetActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.auto(AndroidColor.TRANSPARENT, AndroidColor.TRANSPARENT),
            navigationBarStyle = SystemBarStyle.auto(AndroidColor.TRANSPARENT, AndroidColor.TRANSPARENT),
        )
        super.onCreate(savedInstanceState)

        AppLocales.load(this)
        AppThemePrefs.load(this)
        val lctx = AppLocales.localizedContext(applicationContext, AppLocales.currentTag.value)

        val uris = extractUris(intent)
        if (uris.any { ContentUriStream.isDisallowedAppPrivateUri(this, it) }) {
            Toast.makeText(
                applicationContext,
                lctx.getString(R.string.toast_private_uri_blocked),
                Toast.LENGTH_LONG
            ).show()
            finish()
            return
        }
        if (uris.size > PortalLanService.MAX_SHARED_URIS) {
            Toast.makeText(
                applicationContext,
                lctx.getString(R.string.toast_too_many_items, PortalLanService.MAX_SHARED_URIS),
                Toast.LENGTH_LONG
            ).show()
            finish()
            return
        }
        val totalUriBytes = uris.sumOf { it.toString().toByteArray(Charsets.UTF_8).size.toLong() }
        if (totalUriBytes > PortalLanService.MAX_URIS_BINDER_BYTES) {
            Toast.makeText(
                applicationContext,
                lctx.getString(R.string.toast_service_start_failed, "Intent payload exceeds limit"),
                Toast.LENGTH_LONG
            ).show()
            finish()
            return
        }
        val sharedText = if (uris.isEmpty()) extractSharedText(intent) else null
        if (!sharedText.isNullOrEmpty() && PortalLanService.exceedsUtf8Limit(sharedText)) {
            Toast.makeText(
                applicationContext,
                lctx.getString(R.string.notif_text_too_large),
                Toast.LENGTH_LONG
            ).show()
            finish()
            return
        }
        if (uris.isEmpty() && sharedText.isNullOrEmpty()) {
            finish()
            return
        }

        setContent {
            val themeMode by AppThemePrefs.mode.collectAsState()
            val dark = AppThemePrefs.isDark(themeMode, isSystemInDarkTheme())
            ProvidePortalLocale {
                PortalTheme(dark = dark) {
                    ShareBottomSheet(
                    uriCount = uris.size,
                    sharedTextPreview = sharedText?.let { it.replace('\n', ' ').trim().take(120) },
                    sharedTextLength = sharedText?.length,
                    onDismiss = { finish() },
                    onSelectTarget = { peerId, dest ->
                        val toastCtx = AppLocales.localizedContext(applicationContext, AppLocales.currentTag.value)
                        if (uris.isNotEmpty()) {
                            val svc = Intent(this, PortalLanService::class.java).apply {
                                action = PortalLanService.ACTION_SEND_URIS
                                putExtra(PortalLanService.EXTRA_PEER_ID, peerId)
                                putExtra(PortalLanService.EXTRA_DEST, dest)
                                putParcelableArrayListExtra(PortalLanService.EXTRA_URIS, ArrayList(uris))
                                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                                val clip = ClipData.newRawUri("portallan_share", uris.first())
                                for (i in 1 until uris.size) {
                                    clip.addItem(ClipData.Item(uris[i]))
                                }
                                clipData = clip
                            }
                            uris.forEach { uri ->
                                runCatching {
                                    grantUriPermission(packageName, uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
                                }
                            }
                            runCatching { ContextCompat.startForegroundService(this, svc) }
                                .onFailure { err ->
                                    Toast.makeText(
                                        applicationContext,
                                        toastCtx.getString(
                                            R.string.toast_service_start_failed,
                                            err.message ?: toastCtx.getString(R.string.toast_unknown_error)
                                        ),
                                        Toast.LENGTH_LONG
                                    ).show()
                                }
                        } else if (!sharedText.isNullOrEmpty()) {
                            if (PortalLanService.exceedsUtf8Limit(sharedText)) {
                                Toast.makeText(
                                    applicationContext,
                                    toastCtx.getString(R.string.notif_text_too_large),
                                    Toast.LENGTH_LONG
                                ).show()
                            } else {
                                val svc = Intent(this, PortalLanService::class.java).apply {
                                    action = PortalLanService.ACTION_SEND_TEXT
                                    putExtra(PortalLanService.EXTRA_PEER_ID, peerId)
                                    putExtra(PortalLanService.EXTRA_TEXT, sharedText)
                                }
                                runCatching { ContextCompat.startForegroundService(this, svc) }
                                    .onFailure { err ->
                                        Toast.makeText(
                                            applicationContext,
                                            toastCtx.getString(
                                                R.string.toast_service_start_failed,
                                                err.message ?: toastCtx.getString(R.string.toast_unknown_error)
                                            ),
                                            Toast.LENGTH_LONG
                                        ).show()
                                    }
                            }
                        }
                        finish()
                    }
                )
            }
        }
        }
    }

    private fun extractSharedText(intent: Intent?): String? {
        if (intent == null || intent.action != Intent.ACTION_SEND) return null
        intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()?.takeIf { it.isNotEmpty() }?.let {
            return it
        }
        intent.clipData?.let { clip ->
            for (i in 0 until clip.itemCount) {
                clip.getItemAt(i).text?.toString()?.takeIf { it.isNotEmpty() }?.let { return it }
            }
        }
        return null
    }

    @Suppress("DEPRECATION")
    private fun extractUris(intent: Intent?): List<Uri> {
        if (intent == null) return emptyList()
        val found = mutableListOf<Uri>()
        when (intent.action) {
            Intent.ACTION_VIEW -> {
                intent.data?.let { found.add(it) }
            }
            Intent.ACTION_SEND -> {
                intent.getParcelableExtra<Uri>(Intent.EXTRA_STREAM)?.let { found.add(it) }
            }
            Intent.ACTION_SEND_MULTIPLE -> {
                intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM)?.let { found.addAll(it) }
            }
        }
        // Fallback for WeChat / file managers that attach content:// URIs via ClipData.
        if (found.isEmpty()) {
            intent.clipData?.let { clip ->
                for (i in 0 until clip.itemCount) {
                    clip.getItemAt(i).uri?.let { found.add(it) }
                }
            }
        }
        return found.distinct()
    }
}

@Composable
private fun ShareBottomSheet(
    uriCount: Int,
    sharedTextPreview: String?,
    sharedTextLength: Int?,
    onDismiss: () -> Unit,
    onSelectTarget: (peerId: String, destination: String) -> Unit
) {
    val ctx = LocalContext.current
    val p = LocalPortalPalette.current
    var devices by remember { mutableStateOf<List<FfiDeviceInfo>>(emptyList()) }
    var isLoading by remember { mutableStateOf(true) }
    var loadError by remember { mutableStateOf<String?>(null) }

    var sheetVisible by remember { mutableStateOf(false) }
    LaunchedEffect(Unit) {
        sheetVisible = true
        val res = withContext(Dispatchers.IO) {
            runCatching { PortalLanService.ensureClient(ctx).listPairedDevices() }
        }
        res.fold(
            onSuccess = {
                devices = it
                loadError = null
            },
            onFailure = {
                loadError = it.message ?: ctx.getString(R.string.sheet_load_failed)
            }
        )
        isLoading = false
    }

    val backdropInteraction = remember { MutableInteractionSource() }
    Box(
        modifier = Modifier
            .fillMaxSize()
            .statusBarsPadding()
            .displayCutoutPadding()
            .clickable(
                interactionSource = backdropInteraction,
                indication = null,
                onClick = onDismiss
            ),
        contentAlignment = Alignment.BottomCenter
    ) {
        AnimatedVisibility(
            visible = sheetVisible,
            enter = slideInVertically(tween(220, easing = FastOutSlowInEasing)) { it / 2 } + fadeIn(tween(180)),
            exit = fadeOut(tween(120)),
        ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(topStart = 20.dp, topEnd = 20.dp))
                .border(1.dp, p.borderStrong, RoundedCornerShape(topStart = 20.dp, topEnd = 20.dp))
                .background(p.surface)
                .clickable(
                    interactionSource = remember { MutableInteractionSource() },
                    indication = null,
                    enabled = true
                ) {}
                .navigationBarsPadding()
                .padding(horizontal = 20.dp, vertical = 12.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp)
        ) {
            // Centered drag handle pill
            Box(
                modifier = Modifier
                    .align(Alignment.CenterHorizontally)
                    .width(34.dp)
                    .height(4.dp)
                    .clip(RoundedCornerShape(99.dp))
                    .background(p.borderStrong)
            )
            Spacer(Modifier.height(2.dp))
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Text(stringResource(R.string.sheet_title), color = p.inkPrimary, fontSize = 15.5.sp, fontWeight = FontWeight.SemiBold)
                Box(
                    modifier = Modifier
                        .clip(RoundedCornerShape(6.dp))
                        .background(p.canvas)
                        .border(1.dp, p.border, RoundedCornerShape(6.dp))
                        .padding(horizontal = 7.dp, vertical = 2.dp)
                ) {
                    Text(
                        if (sharedTextLength != null) {
                            stringResource(R.string.sheet_text_badge)
                        } else {
                            stringResource(R.string.sheet_count, uriCount)
                        },
                        style = monoStyle(11f, p.inkSecondary)
                    )
                }
            }

            if (sharedTextLength != null && !sharedTextPreview.isNullOrEmpty()) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(10.dp))
                        .background(p.canvas)
                        .border(1.dp, p.border, RoundedCornerShape(10.dp))
                        .padding(horizontal = 12.dp, vertical = 9.dp),
                    verticalArrangement = Arrangement.spacedBy(3.dp)
                ) {
                    Text(
                        stringResource(R.string.sheet_text_preview, sharedTextLength),
                        style = monoStyle(10.5f, p.inkTertiary)
                    )
                    Text(
                        sharedTextPreview,
                        color = p.inkSecondary,
                        fontSize = 12.sp,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis
                    )
                }
            }

            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(max = 440.dp)
                    .verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(10.dp)
            ) {
                if (isLoading) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 24.dp),
                        contentAlignment = Alignment.Center
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(10.dp)
                        ) {
                            CircularProgressIndicator(
                                modifier = Modifier.size(16.dp),
                                strokeWidth = 2.dp,
                                color = p.inkSecondary
                            )
                            Text(stringResource(R.string.loading), color = p.inkSecondary, fontSize = 12.5.sp)
                        }
                    }
                } else if (loadError != null) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(12.dp))
                            .border(1.dp, p.ledError.copy(alpha = 0.5f), RoundedCornerShape(12.dp))
                            .background(p.ledErrorSoft)
                            .padding(16.dp),
                        contentAlignment = Alignment.Center
                    ) {
                        Text(loadError.orEmpty(), color = p.ledError, fontSize = 12.5.sp)
                    }
                } else {
                    // Pinned quick targets -> all non-Android peers allowing Agent Inbox (files only)
                    val inboxPeers = if (sharedTextLength == null) {
                        devices.filter { it.agentSendAllowed && it.deviceKind != "android" }
                    } else {
                        emptyList()
                    }
                    inboxPeers.forEach { pc ->
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clip(RoundedCornerShape(12.dp))
                                .border(1.dp, p.ledMcp.copy(alpha = 0.65f), RoundedCornerShape(12.dp))
                                .background(p.ledMcpSoft)
                                .clickable { onSelectTarget(pc.deviceId, "agent_inbox") }
                                .padding(horizontal = 14.dp, vertical = 12.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(12.dp)
                        ) {
                            Box(modifier = Modifier.size(36.dp)) {
                                Box(
                                    modifier = Modifier
                                        .fillMaxSize()
                                        .clip(RoundedCornerShape(9.dp))
                                        .background(p.surface)
                                        .border(1.dp, p.ledMcp.copy(alpha = 0.4f), RoundedCornerShape(9.dp)),
                                    contentAlignment = Alignment.Center
                                ) {
                                    Icon(Icons.Outlined.SmartToy, null, tint = p.ledMcp, modifier = Modifier.size(18.dp))
                                }
                                Box(
                                    modifier = Modifier
                                        .size(10.dp)
                                        .align(Alignment.BottomEnd)
                                        .clip(CircleShape)
                                        .background(p.ledMcpSoft)
                                        .padding(2.dp)
                                        .clip(CircleShape)
                                        .background(if (pc.online) p.ledOnline else p.ledOffline)
                                )
                            }
                            Column(
                                modifier = Modifier.weight(1f),
                                verticalArrangement = Arrangement.spacedBy(2.dp)
                            ) {
                                Text(
                                    stringResource(R.string.sheet_inbox_title, pc.alias),
                                    color = p.inkPrimary,
                                    fontSize = 13.5.sp,
                                    fontWeight = FontWeight.SemiBold,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis
                                )
                                Text(
                                    stringResource(R.string.sheet_inbox_subtitle),
                                    style = monoStyle(10.5f, p.inkSecondary),
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis
                                )
                            }
                        }
                    }

                    if (devices.isEmpty()) {
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clip(RoundedCornerShape(12.dp))
                                .border(1.dp, p.border, RoundedCornerShape(12.dp))
                                .background(p.canvas)
                                .padding(18.dp),
                            contentAlignment = Alignment.Center
                        ) {
                            Text(stringResource(R.string.sheet_no_devices), color = p.inkSecondary, fontSize = 12.5.sp)
                        }
                    } else {
                        devices.forEach { dev ->
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clip(RoundedCornerShape(12.dp))
                                    .border(1.dp, p.border, RoundedCornerShape(12.dp))
                                    .background(p.canvas)
                                    .clickable { onSelectTarget(dev.deviceId, "default") }
                                    .padding(horizontal = 14.dp, vertical = 11.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(12.dp)
                            ) {
                                Box(modifier = Modifier.size(36.dp)) {
                                    Box(
                                        modifier = Modifier
                                            .fillMaxSize()
                                            .clip(RoundedCornerShape(9.dp))
                                            .background(p.surface)
                                            .border(1.dp, p.border, RoundedCornerShape(9.dp)),
                                        contentAlignment = Alignment.Center
                                    ) {
                                        Icon(
                                            if (dev.deviceKind == "android") Icons.Outlined.Smartphone else Icons.Outlined.Laptop,
                                            null,
                                            tint = p.inkSecondary,
                                            modifier = Modifier.size(18.dp)
                                        )
                                    }
                                    Box(
                                        modifier = Modifier
                                            .size(10.dp)
                                            .align(Alignment.BottomEnd)
                                            .clip(CircleShape)
                                            .background(p.canvas)
                                            .padding(2.dp)
                                            .clip(CircleShape)
                                            .background(if (dev.online) p.ledOnline else p.ledOffline)
                                    )
                                }
                                Text(
                                    dev.alias,
                                    color = p.inkPrimary,
                                    fontSize = 14.sp,
                                    fontWeight = FontWeight.Medium,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                    modifier = Modifier.weight(1f)
                                )
                                Text(dev.shortFingerprint, style = monoStyle(11f, p.inkTertiary))
                            }
                        }
                    }
                }
            }
            Spacer(Modifier.height(6.dp))
        }
        }
    }
}
