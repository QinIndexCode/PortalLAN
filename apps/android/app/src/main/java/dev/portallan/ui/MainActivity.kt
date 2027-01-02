package dev.portallan.ui

import android.Manifest
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color as AndroidColor
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.LinearEasing
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalLifecycleOwner
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.repeatOnLifecycle
import dev.portallan.R
import dev.portallan.ffi.FfiDeviceInfo
import dev.portallan.ffi.FfiQrTicket
import dev.portallan.ffi.FfiRemoteAck
import dev.portallan.ffi.FfiRemoteCaps
import dev.portallan.ffi.FfiSpaceSummary
import dev.portallan.ffi.FfiSpeedLimit
import dev.portallan.ffi.FfiTransferSummary
import dev.portallan.ffi.SasConfirmCallback
import dev.portallan.i18n.AppLocales
import dev.portallan.i18n.AppThemePrefs
import dev.portallan.i18n.ProvidePortalLocale
import dev.portallan.service.AppServicePrefs
import dev.portallan.service.AppSpeedLimitPrefs
import dev.portallan.service.IncomingSasPrompt
import dev.portallan.service.PeerRemoteGrant
import dev.portallan.service.PortalLanService
import dev.portallan.service.SpeedLimitSetting
import dev.portallan.ui.theme.LocalPortalPalette
import dev.portallan.ui.theme.PortalMark
import dev.portallan.ui.theme.PortalPalette
import dev.portallan.ui.theme.PortalTheme
import dev.portallan.ui.theme.monoStyle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import java.util.Locale
import kotlin.math.abs
import kotlin.math.roundToInt
import kotlin.math.roundToLong

private data class RefreshSnapshot(
    val fingerprint: String,
    val port: Int,
    val devices: List<FfiDeviceInfo>,
    val history: List<FfiTransferSummary>,
    val space: FfiSpaceSummary?,
    val speedLimits: Map<String, FfiSpeedLimit>,
    val remoteCaps: Map<String, FfiRemoteCaps>,
)

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.auto(AndroidColor.TRANSPARENT, AndroidColor.TRANSPARENT),
            navigationBarStyle = SystemBarStyle.auto(AndroidColor.TRANSPARENT, AndroidColor.TRANSPARENT),
        )
        super.onCreate(savedInstanceState)

        if (savedInstanceState == null) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                if (ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS)
                    != PackageManager.PERMISSION_GRANTED
                ) {
                    requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 10)
                }
            } else if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
                if (ContextCompat.checkSelfPermission(this, Manifest.permission.WRITE_EXTERNAL_STORAGE)
                    != PackageManager.PERMISSION_GRANTED
                ) {
                    requestPermissions(arrayOf(Manifest.permission.WRITE_EXTERNAL_STORAGE), 11)
                }
            }
        }

        AppLocales.load(this)
        AppThemePrefs.load(this)
        val standbyRestoreError = PortalLanService.restorePersistedStandbyIfNeeded(this)
            .exceptionOrNull()
            ?.let { it.message ?: it.javaClass.simpleName }
        setContent {
            val sysDark = isSystemInDarkTheme()
            val themeMode by AppThemePrefs.mode.collectAsState()
            val dark = AppThemePrefs.isDark(themeMode, sysDark)
            ProvidePortalLocale {
                PortalTheme(dark = dark) {
                    PortalLanApp(
                        dark = dark,
                        onToggleTheme = { AppThemePrefs.setDark(this, !dark) },
                        initialStandbyRestoreError = standbyRestoreError,
                    )
                }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun PortalLanApp(
    dark: Boolean,
    onToggleTheme: () -> Unit,
    initialStandbyRestoreError: String? = null,
) {
    val ctx = LocalContext.current
    val p = LocalPortalPalette.current
    val scope = rememberCoroutineScope()

    var fingerprint by remember { mutableStateOf("----") }
    var port by remember { mutableIntStateOf(0) }
    var devices by remember { mutableStateOf<List<FfiDeviceInfo>>(emptyList()) }
    var history by remember { mutableStateOf<List<FfiTransferSummary>>(emptyList()) }
    var space by remember { mutableStateOf<FfiSpaceSummary?>(null) }
    var speedLimits by remember { mutableStateOf<Map<String, FfiSpeedLimit>>(emptyMap()) }
    var remoteCaps by remember { mutableStateOf<Map<String, FfiRemoteCaps>>(emptyMap()) }
    var speedSetting by remember { mutableStateOf(AppSpeedLimitPrefs.load(ctx)) }
    var remoteTarget by remember { mutableStateOf<FfiDeviceInfo?>(null) }

    var qrTicket by remember { mutableStateOf<FfiQrTicket?>(null) }
    var pairRemaining by remember { mutableIntStateOf(0) }
    var showSettings by remember { mutableStateOf(false) }
    var showManualSheet by remember { mutableStateOf(false) }
    var manualAddr by remember { mutableStateOf("") }
    var manualError by remember { mutableStateOf<String?>(null) }
    var manualBusy by remember { mutableStateOf(false) }

    var toastMessage by remember { mutableStateOf<String?>(null) }
    val standbyOn by PortalLanService.standbyState.collectAsState()
    val mcpRunning by PortalLanService.mcpRunningState.collectAsState()
    val initError by PortalLanService.initError.collectAsState()
    val incomingSasPrompt by PortalLanService.pendingSasPrompt.collectAsState()
    val outgoingSasPrompt by PortalLanService.outgoingSasPrompt.collectAsState()
    val peerSpeedLimitNotice by PortalLanService.peerSpeedLimitNotice.collectAsState()
    val peerRemoteGrants by PortalLanService.peerRemoteGrants.collectAsState()
    var confirmUnpairTarget by remember { mutableStateOf<FfiDeviceInfo?>(null) }
    var confirmResetIdentity by remember { mutableStateOf(false) }
    val lifecycleOwner = LocalLifecycleOwner.current

    fun showToast(msg: String) {
        toastMessage = msg
    }

    LaunchedEffect(toastMessage) {
        if (toastMessage != null) {
            delay(2600)
            toastMessage = null
        }
    }

    LaunchedEffect(initialStandbyRestoreError) {
        if (!initialStandbyRestoreError.isNullOrBlank()) {
            showToast(ctx.getString(R.string.toast_standby_failed, initialStandbyRestoreError))
        }
    }

    suspend fun refreshAllOnce() {
        val snapshot = withContext(Dispatchers.IO) {
            runCatching {
                val client = PortalLanService.ensureClient(ctx)
                val fp = client.shortFingerprint()
                val lp = client.localPort().toInt()
                val devs = runCatching { client.listPairedDevices() }.getOrDefault(emptyList())
                val hist = runCatching { client.listHistory(25u) }.getOrDefault(emptyList())
                val sp = runCatching { client.volumeSpaceSummary() }.getOrNull()
                val limits = devs.mapNotNull { dev ->
                    if (!dev.online) {
                        null
                    } else {
                        runCatching { client.getEffectiveSpeedLimit(dev.deviceId) }
                            .getOrNull()
                            ?.let { dev.deviceId to it }
                    }
                }.toMap()
                val caps = devs.mapNotNull { dev ->
                    if (!dev.online) {
                        null
                    } else {
                        runCatching { client.getPeerRemoteCaps(dev.deviceId) }
                            .getOrNull()
                            ?.let { dev.deviceId to it }
                    }
                }.toMap()
                RefreshSnapshot(fp, lp, devs, hist, sp, limits, caps)
            }
        }
        snapshot.onSuccess { snap ->
            fingerprint = snap.fingerprint
            port = snap.port
            devices = snap.devices
            history = snap.history
            space = snap.space
            speedLimits = snap.speedLimits
            remoteCaps = snap.remoteCaps
        }
    }

    fun refreshAll() {
        scope.launch { refreshAllOnce() }
    }

    fun remoteAckErrorMessage(code: String?): String = when (code?.trim()?.lowercase(Locale.ROOT)) {
        "unauthorized" -> ctx.getString(R.string.remote_error_unauthorized)
        "rate_limited" -> ctx.getString(R.string.remote_error_rate_limited)
        "ui_privilege_blocked" -> ctx.getString(R.string.remote_error_privilege)
        "not_supported" -> ctx.getString(R.string.remote_error_not_supported)
        "platform_error" -> ctx.getString(R.string.remote_error_platform)
        else -> ctx.getString(R.string.remote_error_generic)
    }

    fun sendRemoteCommand(peerId: String, cmdKind: String) {
        scope.launch {
            val res = withContext(Dispatchers.IO) {
                runCatching { PortalLanService.ensureClient(ctx).sendRemoteCmd(peerId, cmdKind) }
            }
            res.onFailure {
                showToast(PortalLanService.rawErrorMessage(ctx, it))
            }.onSuccess { ack: FfiRemoteAck ->
                if (!ack.ok) showToast(remoteAckErrorMessage(ack.errorCode))
            }
        }
    }

    LaunchedEffect(peerSpeedLimitNotice?.id) {
        val notice = peerSpeedLimitNotice ?: return@LaunchedEffect
        val alias = devices.firstOrNull { it.deviceId == notice.peerDeviceId }?.alias
            ?: notice.peerDeviceId.take(8)
        val bps = notice.effectiveBps
        val msg = if (bps != null) {
            ctx.getString(R.string.toast_peer_speed_limit, alias, formatSpeedRate(bps))
        } else {
            ctx.getString(R.string.toast_peer_speed_limit_unlimited, alias)
        }
        showToast(msg)
        refreshAll()
    }

    LaunchedEffect(lifecycleOwner, initError) {
        if (initError != null) return@LaunchedEffect
        lifecycleOwner.lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            while (true) {
                refreshAllOnce()
                delay(2000)
            }
        }
    }

    LaunchedEffect(qrTicket) {
        val t = qrTicket ?: return@LaunchedEffect
        while (true) {
            val rem = (t.expiresAtUnix.toLong() - System.currentTimeMillis() / 1000L)
                .toInt()
                .coerceAtLeast(0)
            pairRemaining = rem
            if (rem == 0) {
                qrTicket = null
                break
            }
            delay(500)
        }
    }

    val scanLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { result ->
        if (result.resultCode != Activity.RESULT_OK) return@rememberLauncherForActivityResult
        val data = result.data ?: return@rememberLauncherForActivityResult
        if (data.getBooleanExtra(QrScannerActivity.EXTRA_OPEN_DIRECT, false)) {
            manualError = null
            showManualSheet = true
            return@rememberLauncherForActivityResult
        }
        val content = data.getStringExtra(QrScannerActivity.EXTRA_QR_RESULT) ?: return@rememberLauncherForActivityResult
        scope.launch {
            val msg = withContext(Dispatchers.IO) {
                runCatching {
                    val dev = PortalLanService.ensureClient(ctx).pairViaQr(content)
                    ctx.getString(R.string.toast_paired, dev.alias)
                }.getOrElse {
                    ctx.getString(
                        R.string.toast_pair_failed,
                        it.message ?: ctx.getString(R.string.toast_unknown_error)
                    )
                }
            }
            showToast(msg)
            refreshAll()
        }
    }

    val pickTarget = rememberSaveable { mutableStateOf<String?>(null) }
    val filePicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris: List<Uri> ->
        val peerId = pickTarget.value ?: return@rememberLauncherForActivityResult
        if (uris.isEmpty()) return@rememberLauncherForActivityResult
        if (uris.size > PortalLanService.MAX_SHARED_URIS) {
            showToast(ctx.getString(R.string.toast_too_many_items, PortalLanService.MAX_SHARED_URIS))
            return@rememberLauncherForActivityResult
        }
        val totalUriBytes = uris.sumOf { it.toString().toByteArray(Charsets.UTF_8).size.toLong() }
        if (totalUriBytes > PortalLanService.MAX_URIS_BINDER_BYTES) {
            showToast(ctx.getString(R.string.toast_service_start_failed, "Intent payload exceeds limit"))
            return@rememberLauncherForActivityResult
        }
        val intent = Intent(ctx, PortalLanService::class.java).apply {
            action = PortalLanService.ACTION_SEND_URIS
            putExtra(PortalLanService.EXTRA_PEER_ID, peerId)
            putExtra(PortalLanService.EXTRA_DEST, "default")
            putParcelableArrayListExtra(PortalLanService.EXTRA_URIS, ArrayList(uris))
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            val clip = ClipData.newRawUri("portallan_pick", uris.first())
            for (i in 1 until uris.size) {
                clip.addItem(ClipData.Item(uris[i]))
            }
            clipData = clip
        }
        uris.forEach { uri ->
            runCatching {
                ctx.grantUriPermission(ctx.packageName, uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
        }
        runCatching {
            ContextCompat.startForegroundService(ctx, intent)
        }.fold(
            onSuccess = {
                showToast(ctx.getString(R.string.toast_streaming_sent))
            },
            onFailure = { err ->
                showToast(
                    ctx.getString(
                        R.string.toast_service_start_failed,
                        err.message ?: ctx.getString(R.string.toast_unknown_error)
                    )
                )
            }
        )
    }

    val openScanner: () -> Unit = {
        scanLauncher.launch(Intent(ctx, QrScannerActivity::class.java))
    }

    val openMyQr: () -> Unit = {
        scope.launch {
            val res = withContext(Dispatchers.IO) {
                runCatching {
                    val c = PortalLanService.ensureClient(ctx)
                    check(c.localPort() > 0u) { ctx.getString(R.string.toast_node_not_ready) }
                    val ips = PortalLanService.localLanIps()
                    c.createQrPairing(ips, 60u)
                }
            }
            res.fold(
                onSuccess = { qrTicket = it },
                onFailure = {
                    showToast(it.message ?: ctx.getString(R.string.toast_node_not_ready))
                }
            )
        }
    }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(p.canvas)
    ) {
        AnimatedContent(
            targetState = showSettings,
            transitionSpec = {
                if (targetState) {
                    (slideInHorizontally(tween(220, easing = FastOutSlowInEasing)) { it / 10 } +
                        fadeIn(tween(180))) togetherWith
                        (slideOutHorizontally(tween(200, easing = FastOutSlowInEasing)) { -it / 16 } +
                            fadeOut(tween(140)))
                } else {
                    (slideInHorizontally(tween(220, easing = FastOutSlowInEasing)) { -it / 12 } +
                        fadeIn(tween(180))) togetherWith
                        (slideOutHorizontally(tween(200, easing = FastOutSlowInEasing)) { it / 10 } +
                            fadeOut(tween(140)))
                }
            },
            label = "mainSettingsTransition"
        ) { inSettings ->
        if (inSettings) {
            SettingsScreen(
                p = p,
                fingerprint = fingerprint,
                port = port,
                space = space,
                standbyOn = standbyOn,
                mcpRunning = mcpRunning,
                speedSetting = speedSetting,
                onApplySpeedLimit = { kind, customBps ->
                    scope.launch {
                        val res = withContext(Dispatchers.IO) {
                            runCatching { PortalLanService.applySpeedLimitMode(ctx, kind, customBps) }
                        }
                        res.fold(
                            onSuccess = {
                                speedSetting = AppSpeedLimitPrefs.load(ctx)
                                refreshAll()
                            },
                            onFailure = {
                                showToast(it.message ?: ctx.getString(R.string.toast_unknown_error))
                            }
                        )
                    }
                },
                onBack = { showSettings = false },
                onToggleStandby = { enable ->
                    val intent = Intent(ctx, PortalLanService::class.java).apply {
                        action = if (enable) {
                            PortalLanService.ACTION_START_STANDBY
                        } else {
                            PortalLanService.ACTION_STOP
                        }
                    }
                    if (enable) {
                        val started = runCatching {
                            ContextCompat.startForegroundService(ctx, intent)
                        }
                        started.fold(
                            onSuccess = {
                                AppServicePrefs.setStandbyEnabled(ctx, true)
                                PortalLanService.setStandbyState(true)
                                showToast(ctx.getString(R.string.toast_standby_on))
                            },
                            onFailure = {
                                PortalLanService.setStandbyState(false)
                                showToast(
                                    ctx.getString(
                                        R.string.toast_standby_failed,
                                        it.message ?: ctx.getString(R.string.toast_unknown_error)
                                    )
                                )
                            }
                        )
                    } else {
                        AppServicePrefs.setStandbyEnabled(ctx, false)
                        PortalLanService.setStandbyState(false)
                        runCatching { ctx.startService(intent) }
                        showToast(ctx.getString(R.string.toast_standby_off))
                    }
                },
                onToggleMcp = { enable ->
                    scope.launch {
                        val res = withContext(Dispatchers.IO) {
                            runCatching {
                                if (enable) {
                                    val c = PortalLanService.ensureClient(ctx)
                                    val info = c.startLocalMcp(PortalLanService.DEFAULT_LOCAL_MCP_PORT, emptyList())
                                    PortalLanService.setMcpState(info.url, info.token)
                                    AppServicePrefs.setLocalMcpEnabled(ctx, true)
                                } else {
                                    AppServicePrefs.setLocalMcpEnabled(ctx, false)
                                    PortalLanService.sharedClient?.stopLocalMcp()
                                    PortalLanService.setMcpState(null, null)
                                }
                            }
                        }
                        res.fold(
                            onSuccess = {
                                showToast(
                                    ctx.getString(
                                        if (enable) R.string.toast_mcp_on else R.string.toast_mcp_off
                                    )
                                )
                            },
                            onFailure = {
                                showToast(
                                    ctx.getString(
                                        R.string.toast_mcp_failed,
                                        it.message ?: ctx.getString(R.string.toast_unknown_error)
                                    )
                                )
                            }
                        )
                    }
                },
                onCopyToken = {
                    val token = PortalLanService.localMcpToken ?: return@SettingsScreen
                    val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                    cm.setPrimaryClip(ClipData.newPlainText("PortalLAN MCP Token", token))
                    showToast(ctx.getString(R.string.toast_token_copied))
                },
                onBatteryGuide = {
                    val intent = Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS)
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    runCatching {
                        ctx.startActivity(intent)
                    }.onFailure {
                        showToast(ctx.getString(R.string.toast_open_settings_failed))
                    }
                },
                onCleanupOrphans = {
                    scope.launch {
                        val res = withContext(Dispatchers.IO) {
                            runCatching { PortalLanService.ensureClient(ctx).cleanupOrphans() }
                        }
                        res.fold(
                            onSuccess = { freed ->
                                showToast(ctx.getString(R.string.toast_freed, fmtBytes(freed.toLong())))
                                refreshAll()
                            },
                            onFailure = {
                                showToast(it.message ?: ctx.getString(R.string.toast_unknown_error))
                            }
                        )
                    }
                },
                onProbe = {
                    scope.launch {
                        val res = withContext(Dispatchers.IO) {
                            runCatching { PortalLanService.probeDiscoveryWithMulticastLock(ctx) }
                        }
                        res.fold(
                            onSuccess = { count ->
                                showToast(ctx.getString(R.string.toast_probed, count.toInt()))
                            },
                            onFailure = {
                                showToast(it.message ?: ctx.getString(R.string.toast_unknown_error))
                            }
                        )
                    }
                },
            )
        } else {
            Column(modifier = Modifier.fillMaxSize()) {
                // Unified serene header matching Windows desktop
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .background(p.surface)
                        .statusBarsPadding()
                ) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 18.dp, vertical = 13.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(12.dp)
                        ) {
                            PortalMark(size = 32.dp)
                            Column(verticalArrangement = Arrangement.spacedBy(1.dp)) {
                                Row(
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(6.dp)
                                ) {
                                    Text(
                                        "PortalLAN",
                                        color = p.inkPrimary,
                                        fontSize = 15.5.sp,
                                        fontWeight = FontWeight.SemiBold,
                                        letterSpacing = (-0.3).sp
                                    )
                                    if (mcpRunning) {
                                        Box(
                                            modifier = Modifier
                                                .clip(RoundedCornerShape(4.dp))
                                                .background(p.ledMcpSoft)
                                                .padding(horizontal = 4.dp, vertical = 1.dp)
                                        ) {
                                            Text("MCP", style = monoStyle(9.5f, p.ledMcp, FontWeight.SemiBold))
                                        }
                                    }
                                }
                                Row(
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(6.dp)
                                ) {
                                    Box(
                                        modifier = Modifier
                                            .size(6.dp)
                                            .clip(CircleShape)
                                            .background(if (port > 0) p.ledOnline else p.ledOffline)
                                    )
                                    Text(
                                        if (port > 0) "$fingerprint · :$port" else stringResource(R.string.initializing_node),
                                        style = monoStyle(10.5f, p.inkTertiary)
                                    )
                                }
                            }
                        }

                        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                            HeaderIconButton(
                                icon = if (dark) Icons.Outlined.LightMode else Icons.Outlined.DarkMode,
                                desc = stringResource(R.string.toggle_theme),
                                p = p,
                                onClick = onToggleTheme
                            )
                            HeaderIconButton(
                                icon = Icons.Outlined.Settings,
                                desc = stringResource(R.string.settings),
                                p = p,
                                onClick = { showSettings = true }
                            )
                        }
                    }
                    HorizontalDivider(color = p.border, thickness = 1.dp)
                }

                // Scroll content
                LazyColumn(
                    modifier = Modifier.weight(1f).fillMaxWidth(),
                    contentPadding = PaddingValues(horizontal = 16.dp, vertical = 16.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp)
                ) {
                    // Monochrome restrained action bar (identical language to desktop)
                    item {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp)
                        ) {
                            Button(
                                onClick = openScanner,
                                modifier = Modifier
                                    .weight(1.25f)
                                    .height(42.dp),
                                shape = RoundedCornerShape(8.dp),
                                elevation = ButtonDefaults.buttonElevation(0.dp, 0.dp),
                                contentPadding = PaddingValues(horizontal = 12.dp),
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = p.accent,
                                    contentColor = p.accentInk
                                )
                            ) {
                                Icon(Icons.Outlined.QrCodeScanner, null, modifier = Modifier.size(16.dp))
                                Spacer(Modifier.width(7.dp))
                                Text(stringResource(R.string.action_scan_pair), fontSize = 13.sp, fontWeight = FontWeight.Medium)
                            }
                            SurfaceActionButton(
                                label = stringResource(R.string.action_my_qr),
                                icon = Icons.Outlined.QrCode2,
                                p = p,
                                modifier = Modifier.weight(0.95f),
                                onClick = openMyQr
                            )
                            SurfaceActionButton(
                                label = stringResource(R.string.action_direct),
                                icon = Icons.Outlined.Link,
                                p = p,
                                modifier = Modifier.weight(0.85f),
                                onClick = {
                                    manualError = null
                                    showManualSheet = true
                                }
                            )
                        }
                    }

                    // Paired Devices
                    item {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(top = 6.dp, start = 2.dp, end = 2.dp),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text(stringResource(R.string.paired_devices), color = p.inkSecondary, fontSize = 12.sp, fontWeight = FontWeight.Medium)
                            Text(
                                stringResource(R.string.online_ratio, devices.count { it.online }, devices.size),
                                style = monoStyle(10.5f, p.inkTertiary)
                            )
                        }
                    }

                    if (initError != null) {
                        item {
                            Column(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clip(RoundedCornerShape(12.dp))
                                    .background(p.ledErrorSoft)
                                    .border(1.dp, p.ledError.copy(alpha = 0.5f), RoundedCornerShape(12.dp))
                                    .padding(16.dp),
                                verticalArrangement = Arrangement.spacedBy(8.dp)
                            ) {
                                Text(
                                    stringResource(R.string.init_error_title),
                                    color = p.ledError,
                                    fontSize = 13.5.sp,
                                    fontWeight = FontWeight.SemiBold
                                )
                                Text(
                                    initError.orEmpty(),
                                    style = monoStyle(11f, p.inkSecondary)
                                )
                                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                    OutlinedButton(
                                        onClick = { refreshAll() },
                                        shape = RoundedCornerShape(8.dp),
                                        border = BorderStroke(1.dp, p.ledError.copy(alpha = 0.6f))
                                    ) {
                                        Text(stringResource(R.string.retry), color = p.ledError, fontSize = 12.5.sp)
                                    }
                                    OutlinedButton(
                                        onClick = { confirmResetIdentity = true },
                                        shape = RoundedCornerShape(8.dp),
                                        border = BorderStroke(1.dp, p.borderStrong)
                                    ) {
                                        Text(stringResource(R.string.reset_identity), color = p.inkPrimary, fontSize = 12.5.sp)
                                    }
                                }
                            }
                        }
                    }

                    if (devices.isEmpty()) {
                        item {
                            EmptyDevicesCard(p = p, onScan = openScanner)
                        }
                    } else {
                        items(devices, key = { it.deviceId }) { dev ->
                            DeviceListCard(
                                dev = dev,
                                p = p,
                                speedLimit = speedLimits[dev.deviceId],
                                remoteCaps = remoteCaps[dev.deviceId],
                                remoteGrant = peerRemoteGrants[dev.deviceId],
                                onRemote = { remoteTarget = dev },
                                onSendFile = {
                                    pickTarget.value = dev.deviceId
                                    filePicker.launch(arrayOf("*/*"))
                                },
                                onSendClipboard = {
                                    val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                                    val text = cm.primaryClip
                                        ?.takeIf { it.itemCount > 0 }
                                        ?.getItemAt(0)
                                        ?.coerceToText(ctx)
                                        ?.toString()
                                    if (text.isNullOrEmpty()) {
                                        showToast(ctx.getString(R.string.toast_clipboard_empty))
                                    } else if (PortalLanService.exceedsUtf8Limit(text)) {
                                        showToast(ctx.getString(R.string.notif_text_too_large))
                                    } else {
                                        scope.launch {
                                            val res = withContext(Dispatchers.IO) {
                                                runCatching {
                                                    val c = PortalLanService.ensureClient(ctx)
                                                    runCatching { c.connectPaired(dev.deviceId, null) }
                                                    c.sendText(dev.deviceId, text, true, "user")
                                                }
                                            }
                                            showToast(
                                                res.fold(
                                                    onSuccess = { ok ->
                                                        if (ok) ctx.getString(R.string.toast_clipboard_sent, dev.alias)
                                                        else ctx.getString(R.string.toast_send_failed)
                                                    },
                                                    onFailure = { err ->
                                                        PortalLanService.formatSendError(ctx, err)
                                                    }
                                                )
                                            )
                                        }
                                    }
                                },
                                onToggleAgent = {
                                    scope.launch {
                                        val res = withContext(Dispatchers.IO) {
                                            runCatching {
                                                PortalLanService.ensureClient(ctx)
                                                    .setAgentSendAllowed(dev.deviceId, !dev.agentSendAllowed)
                                            }
                                        }
                                        res.onFailure {
                                            showToast(it.message ?: ctx.getString(R.string.toast_unknown_error))
                                        }
                                        refreshAll()
                                    }
                                },
                                onReconnect = {
                                    scope.launch {
                                        val ok = withContext(Dispatchers.IO) {
                                            runCatching {
                                                PortalLanService.ensureClient(ctx)
                                                    .connectPaired(dev.deviceId, null)
                                            }.isSuccess
                                        }
                                        showToast(
                                            if (ok) ctx.getString(R.string.toast_reconnected, dev.alias)
                                            else ctx.getString(R.string.toast_reconnect_failed)
                                        )
                                        refreshAll()
                                    }
                                },
                                onRevoke = {
                                    confirmUnpairTarget = dev
                                }
                            )
                        }
                    }

                    // Transfers
                    item {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(top = 8.dp, start = 2.dp, end = 2.dp),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text(stringResource(R.string.recent_transfers), color = p.inkSecondary, fontSize = 12.sp, fontWeight = FontWeight.Medium)
                            if (history.isNotEmpty()) {
                                Text(stringResource(R.string.records_count, history.size), style = monoStyle(10.5f, p.inkTertiary))
                            }
                        }
                    }

                    if (history.isEmpty()) {
                        item {
                            Box(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clip(RoundedCornerShape(12.dp))
                                    .border(1.dp, p.border, RoundedCornerShape(12.dp))
                                    .background(p.surface)
                                    .padding(vertical = 22.dp, horizontal = 16.dp),
                                contentAlignment = Alignment.Center
                            ) {
                                Text(
                                    stringResource(R.string.no_transfers),
                                    color = p.inkTertiary,
                                    fontSize = 12.sp,
                                    textAlign = TextAlign.Center
                                )
                            }
                        }
                    } else {
                        items(history, key = { it.id }) { h ->
                            TransferHistoryCard(h = h, p = p)
                        }
                    }
                }

                // Quiet unified footer strip matching Windows desktop
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .background(p.surface)
                        .navigationBarsPadding()
                ) {
                    HorizontalDivider(color = p.border, thickness = 1.dp)
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 18.dp, vertical = 9.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(6.dp)
                        ) {
                            Box(
                                modifier = Modifier
                                    .size(6.dp)
                                    .clip(CircleShape)
                                    .background(if (mcpRunning) p.ledMcp else p.ledOffline)
                            )
                            Text(
                                if (mcpRunning) "MCP · 127.0.0.1" else stringResource(R.string.mcp_off),
                                style = monoStyle(10f, p.inkTertiary)
                            )
                        }
                        Text("Noise_IK · ChaCha20 · BLAKE3", style = monoStyle(10f, p.inkTertiary))
                    }
                }
            }
        }
        }

        // Floating precision toast above footer/nav bar
        AnimatedVisibility(
            visible = toastMessage != null,
            enter = fadeIn(),
            exit = fadeOut(),
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .navigationBarsPadding()
                .padding(horizontal = 20.dp, vertical = 52.dp)
        ) {
            Box(
                modifier = Modifier
                    .clip(RoundedCornerShape(9.dp))
                    .background(p.inkPrimary)
                    .padding(horizontal = 14.dp, vertical = 9.dp)
            ) {
                Text(
                    toastMessage.orEmpty(),
                    style = monoStyle(11.5f, p.canvas, FontWeight.Medium)
                )
            }
        }
    }

    // QR Pairing Modal Bottom Sheet
    qrTicket?.let { ticket ->
        val bmp = remember(ticket.uri) { QrUtils.renderQr(ticket.uri, 440) }
        ModalBottomSheet(
            onDismissRequest = {
                scope.launch {
                    withContext(Dispatchers.IO) {
                        runCatching { PortalLanService.ensureClient(ctx).closePairWindow() }
                    }
                }
                qrTicket = null
            },
            containerColor = p.surface,
            dragHandle = { SheetHandle(p) },
            shape = RoundedCornerShape(topStart = 20.dp, topEnd = 20.dp),
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .navigationBarsPadding()
                    .padding(horizontal = 24.dp, vertical = 8.dp),
                horizontalAlignment = Alignment.CenterHorizontally
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    Text(stringResource(R.string.qr_sheet_title), color = p.inkPrimary, fontSize = 15.5.sp, fontWeight = FontWeight.SemiBold)
                    Box(
                        modifier = Modifier
                            .clip(RoundedCornerShape(6.dp))
                            .background(p.accentSoft)
                            .padding(horizontal = 8.dp, vertical = 3.dp)
                    ) {
                        Text(
                            "00:${pairRemaining.toString().padStart(2, '0')}",
                            style = monoStyle(11.5f, p.inkPrimary, FontWeight.Medium)
                        )
                    }
                }
                Spacer(Modifier.height(6.dp))
                Text(
                    stringResource(R.string.qr_sheet_hint),
                    color = p.inkSecondary,
                    fontSize = 12.5.sp,
                    modifier = Modifier.fillMaxWidth()
                )
                Spacer(Modifier.height(18.dp))
                if (bmp != null) {
                    Box(
                        modifier = Modifier
                            .size(220.dp)
                            .clip(RoundedCornerShape(14.dp))
                            .background(Color.White)
                            .border(1.dp, p.border, RoundedCornerShape(14.dp))
                            .padding(10.dp),
                        contentAlignment = Alignment.Center
                    ) {
                        Image(
                            bitmap = bmp.asImageBitmap(),
                            contentDescription = stringResource(R.string.qr_cd),
                            modifier = Modifier.fillMaxSize()
                        )
                    }
                }
                Spacer(Modifier.height(16.dp))
                val animatedPairFraction by animateFloatAsState(
                    targetValue = (pairRemaining / 60f).coerceIn(0f, 1f),
                    animationSpec = tween(durationMillis = 480, easing = LinearEasing),
                    label = "qrCountdown"
                )
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(2.dp)
                        .clip(RoundedCornerShape(99.dp))
                        .background(p.tint)
                ) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth(animatedPairFraction)
                            .fillMaxHeight()
                            .background(p.accent)
                    )
                }
                Spacer(Modifier.height(12.dp))
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(10.dp))
                        .background(p.canvas)
                        .border(1.dp, p.border, RoundedCornerShape(10.dp))
                        .padding(horizontal = 12.dp, vertical = 10.dp),
                    verticalArrangement = Arrangement.spacedBy(3.dp)
                ) {
                    ticket.candidateIps.take(3).forEach { ip ->
                        Text("$ip:${ticket.port}", style = monoStyle(11.5f, p.inkSecondary))
                    }
                }
                Spacer(Modifier.height(18.dp))
            }
        }
    }

    // Remote control panel (requires online supported peer + active grant + scope).
    remoteTarget?.let { target ->
        val caps = remoteCaps[target.deviceId]
        val grant = peerRemoteGrants[target.deviceId]
        if (caps != null && grant?.allowed == true && grant.sessionActive && grant.scopes.isNotEmpty()) {
            RemoteControlSheet(
                peerId = target.deviceId,
                alias = target.alias,
                caps = caps,
                scopes = grant.scopes,
                p = p,
                onDismiss = { remoteTarget = null },
                onSendCmd = { cmdKind -> sendRemoteCommand(target.deviceId, cmdKind) },
            )
        } else {
            LaunchedEffect(target.deviceId, caps, grant?.allowed) {
                PortalLanService.releaseRemotePointer(target.deviceId)
                remoteTarget = null
            }
        }
    }

    // Manual IP:Port Sheet
    if (showManualSheet) {
        ModalBottomSheet(
            onDismissRequest = { if (!manualBusy) showManualSheet = false },
            containerColor = p.surface,
            dragHandle = { SheetHandle(p) },
            shape = RoundedCornerShape(topStart = 20.dp, topEnd = 20.dp),
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .navigationBarsPadding()
                    .imePadding()
                    .padding(horizontal = 24.dp, vertical = 8.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp)
            ) {
                Text(stringResource(R.string.manual_title), color = p.inkPrimary, fontSize = 15.5.sp, fontWeight = FontWeight.SemiBold)
                Text(
                    stringResource(R.string.manual_hint),
                    color = p.inkSecondary,
                    fontSize = 12.5.sp
                )
                OutlinedTextField(
                    value = manualAddr,
                    onValueChange = {
                        manualAddr = it
                        manualError = null
                    },
                    placeholder = { Text("192.168.1.10:41900", style = monoStyle(13f, p.inkTertiary)) },
                    textStyle = monoStyle(13f, p.inkPrimary),
                    singleLine = true,
                    isError = manualError != null,
                    shape = RoundedCornerShape(8.dp),
                    modifier = Modifier.fillMaxWidth()
                )
                manualError?.let {
                    Text(it, style = monoStyle(11.5f, p.ledError))
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(10.dp)
                ) {
                    OutlinedButton(
                        onClick = { showManualSheet = false },
                        enabled = !manualBusy,
                        modifier = Modifier.weight(1f).height(42.dp),
                        shape = RoundedCornerShape(8.dp),
                        border = BorderStroke(1.dp, p.borderStrong)
                    ) {
                        Text(stringResource(R.string.cancel), color = p.inkPrimary, fontSize = 13.sp)
                    }
                    Button(
                        onClick = {
                            val target = manualAddr.trim()
                            if (!target.contains(":")) {
                                manualError = ctx.getString(R.string.manual_format_err)
                                return@Button
                            }
                            manualBusy = true
                            scope.launch {
                                val res = withContext(Dispatchers.IO) {
                                    runCatching {
                                        val client = PortalLanService.ensureClient(ctx)
                                        client.pairViaManualSasInteractive(target, object : SasConfirmCallback {
                                            override fun confirmSas(sasCode: String, peerLabel: String): Boolean {
                                                val prompt = IncomingSasPrompt(
                                                    sasCode = sasCode,
                                                    peerLabel = peerLabel,
                                                    decision = CompletableDeferred(),
                                                    expiresAtMillis = System.currentTimeMillis() + 30_000L
                                                )
                                                PortalLanService.setOutgoingSasPrompt(prompt)
                                                return try {
                                                    runBlocking {
                                                        withTimeoutOrNull(30_000L) { prompt.decision.await() } ?: false
                                                    }
                                                } finally {
                                                    PortalLanService.clearOutgoingSasPrompt(prompt)
                                                }
                                            }
                                        })
                                    }
                                }
                                manualBusy = false
                                res.fold(
                                    onSuccess = { dev ->
                                        showManualSheet = false
                                        manualAddr = ""
                                        showToast(ctx.getString(R.string.toast_paired, dev.alias))
                                        refreshAll()
                                    },
                                    onFailure = {
                                        manualError = it.message ?: ctx.getString(R.string.manual_timeout_err)
                                    }
                                )
                            }
                        },
                        enabled = !manualBusy,
                        modifier = Modifier.weight(1f).height(42.dp),
                        shape = RoundedCornerShape(8.dp),
                        elevation = ButtonDefaults.buttonElevation(0.dp, 0.dp),
                        colors = ButtonDefaults.buttonColors(
                            containerColor = p.accent,
                            contentColor = p.accentInk
                        )
                    ) {
                        Text(
                            stringResource(if (manualBusy) R.string.manual_connecting else R.string.manual_pair_btn),
                            fontSize = 13.sp,
                            fontWeight = FontWeight.Medium
                        )
                    }
                }
                Spacer(Modifier.height(14.dp))
            }
        }
    }

    val activeSas = outgoingSasPrompt ?: incomingSasPrompt
    activeSas?.let { prompt ->
        var sasRemainingSecs by remember(prompt.expiresAtMillis) {
            mutableIntStateOf(
                ((prompt.expiresAtMillis - System.currentTimeMillis() + 999L) / 1000L)
                    .toInt()
                    .coerceIn(0, 30)
            )
        }
        LaunchedEffect(prompt.expiresAtMillis) {
            while (true) {
                val rem = ((prompt.expiresAtMillis - System.currentTimeMillis() + 999L) / 1000L)
                    .toInt()
                    .coerceIn(0, 30)
                sasRemainingSecs = rem
                if (rem == 0) {
                    prompt.decision.complete(false)
                    break
                }
                delay(250)
            }
        }
        AlertDialog(
            onDismissRequest = { prompt.decision.complete(false) },
            containerColor = p.surface,
            title = {
                Text(
                    stringResource(R.string.sas_dialog_title),
                    color = p.inkPrimary,
                    fontSize = 16.sp,
                    fontWeight = FontWeight.SemiBold
                )
            },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Text(
                        stringResource(R.string.sas_dialog_body, prompt.peerLabel),
                        color = p.inkSecondary,
                        fontSize = 13.sp
                    )
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(10.dp))
                            .background(p.canvas)
                            .border(1.dp, p.borderStrong, RoundedCornerShape(10.dp))
                            .padding(vertical = 14.dp),
                        contentAlignment = Alignment.Center
                    ) {
                        Text(
                            prompt.sasCode,
                            style = monoStyle(26f, p.inkPrimary, FontWeight.SemiBold)
                        )
                    }
                    Text(
                        stringResource(R.string.sas_expires_in, sasRemainingSecs),
                        style = monoStyle(10.5f, p.inkTertiary),
                        modifier = Modifier.align(Alignment.CenterHorizontally)
                    )
                }
            },
            dismissButton = {
                TextButton(onClick = { prompt.decision.complete(false) }) {
                    Text(stringResource(R.string.sas_reject), color = p.inkSecondary)
                }
            },
            confirmButton = {
                Button(
                    onClick = { prompt.decision.complete(true) },
                    shape = RoundedCornerShape(8.dp),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = p.accent,
                        contentColor = p.accentInk
                    )
                ) {
                    Text(stringResource(R.string.sas_confirm))
                }
            }
        )
    }

    if (confirmResetIdentity) {
        AlertDialog(
            onDismissRequest = { confirmResetIdentity = false },
            containerColor = p.surface,
            title = {
                Text(
                    stringResource(R.string.reset_identity_title),
                    color = p.inkPrimary,
                    fontSize = 16.sp,
                    fontWeight = FontWeight.SemiBold
                )
            },
            text = {
                Text(
                    stringResource(R.string.reset_identity_body),
                    color = p.inkSecondary,
                    fontSize = 13.sp
                )
            },
            dismissButton = {
                TextButton(onClick = { confirmResetIdentity = false }) {
                    Text(stringResource(R.string.cancel), color = p.inkSecondary)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        confirmResetIdentity = false
                        scope.launch {
                            val res = withContext(Dispatchers.IO) {
                                runCatching { PortalLanService.resetIdentityAndState(ctx) }
                            }
                            res.fold(
                                onSuccess = {
                                    showToast(ctx.getString(R.string.toast_reset_done))
                                    refreshAll()
                                },
                                onFailure = {
                                    showToast(it.message ?: ctx.getString(R.string.toast_unknown_error))
                                }
                            )
                        }
                    },
                    shape = RoundedCornerShape(8.dp),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = p.ledError,
                        contentColor = Color.White
                    )
                ) {
                    Text(stringResource(R.string.reset_identity_confirm))
                }
            }
        )
    }

    confirmUnpairTarget?.let { target ->
        AlertDialog(
            onDismissRequest = { confirmUnpairTarget = null },
            containerColor = p.surface,
            title = {
                Text(
                    stringResource(R.string.unpair_confirm_title, target.alias),
                    color = p.inkPrimary,
                    fontSize = 16.sp,
                    fontWeight = FontWeight.SemiBold
                )
            },
            text = {
                Text(
                    stringResource(R.string.unpair_confirm_body),
                    color = p.inkSecondary,
                    fontSize = 13.sp
                )
            },
            dismissButton = {
                TextButton(onClick = { confirmUnpairTarget = null }) {
                    Text(stringResource(R.string.cancel), color = p.inkSecondary)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        confirmUnpairTarget = null
                        scope.launch {
                            withContext(Dispatchers.IO) {
                                runCatching {
                                    PortalLanService.ensureClient(ctx).revokeDevice(target.deviceId)
                                }
                            }
                            showToast(ctx.getString(R.string.toast_revoked, target.alias))
                            refreshAll()
                        }
                    },
                    shape = RoundedCornerShape(8.dp),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = p.ledError,
                        contentColor = Color.White
                    )
                ) {
                    Text(stringResource(R.string.unpair))
                }
            }
        )
    }
}

@Composable
private fun HeaderIconButton(
    icon: ImageVector,
    desc: String,
    p: PortalPalette,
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
                .size(32.dp)
                .clip(RoundedCornerShape(8.dp))
                .background(p.canvas)
                .border(1.dp, p.border, RoundedCornerShape(8.dp)),
            contentAlignment = Alignment.Center
        ) {
            Icon(icon, desc, tint = p.inkSecondary, modifier = Modifier.size(16.dp))
        }
    }
}

@Composable
private fun SurfaceActionButton(
    label: String,
    icon: ImageVector,
    p: PortalPalette,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    Row(
        modifier = modifier
            .height(42.dp)
            .clip(RoundedCornerShape(8.dp))
            .background(p.surface)
            .border(1.dp, p.borderStrong, RoundedCornerShape(8.dp))
            .clickable(onClick = onClick)
            .padding(horizontal = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.Center
    ) {
        Icon(icon, null, tint = p.inkSecondary, modifier = Modifier.size(15.dp))
        Spacer(Modifier.width(5.dp))
        Text(
            label,
            color = p.inkPrimary,
            fontSize = 13.sp,
            fontWeight = FontWeight.Medium,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis
        )
    }
}

@Composable
private fun EmptyDevicesCard(p: PortalPalette, onScan: () -> Unit) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(p.surface)
            .border(1.dp, p.border, RoundedCornerShape(12.dp))
            .padding(horizontal = 24.dp, vertical = 28.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(8.dp)
    ) {
        Box(
            modifier = Modifier
                .size(40.dp)
                .clip(RoundedCornerShape(10.dp))
                .background(p.accentSoft),
            contentAlignment = Alignment.Center
        ) {
            Icon(Icons.Outlined.Devices, null, tint = p.inkSecondary, modifier = Modifier.size(20.dp))
        }
        Spacer(Modifier.height(2.dp))
        Text(
            stringResource(R.string.empty_devices_title),
            color = p.inkPrimary,
            fontSize = 14.sp,
            fontWeight = FontWeight.SemiBold,
            textAlign = TextAlign.Center
        )
        Text(
            stringResource(R.string.empty_devices_hint),
            color = p.inkSecondary,
            fontSize = 12.5.sp,
            lineHeight = 19.sp,
            textAlign = TextAlign.Center
        )
        Spacer(Modifier.height(4.dp))
        Text(
            stringResource(R.string.empty_devices_cta),
            color = p.inkPrimary,
            fontSize = 12.5.sp,
            fontWeight = FontWeight.Medium,
            modifier = Modifier
                .clip(RoundedCornerShape(6.dp))
                .clickable(onClick = onScan)
                .padding(horizontal = 10.dp, vertical = 6.dp)
        )
    }
}

@Composable
private fun DeviceListCard(
    dev: FfiDeviceInfo,
    p: PortalPalette,
    speedLimit: FfiSpeedLimit?,
    remoteCaps: FfiRemoteCaps?,
    remoteGrant: PeerRemoteGrant?,
    onRemote: () -> Unit,
    onSendFile: () -> Unit,
    onSendClipboard: () -> Unit,
    onToggleAgent: () -> Unit,
    onReconnect: () -> Unit,
    onRevoke: () -> Unit,
) {
    val remoteSupported = dev.online && remoteCaps != null &&
        (remoteCaps.media || remoteCaps.presentation || remoteCaps.power || remoteCaps.pointer)
    val remoteAuthorized = remoteSupported && remoteGrant?.allowed == true &&
        remoteGrant.sessionActive && remoteGrant.scopes.isNotEmpty()
    var menuOpen by remember { mutableStateOf(false) }
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(p.surface)
            .border(1.dp, p.border, RoundedCornerShape(12.dp))
            .padding(horizontal = 14.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp)
    ) {
        Box(modifier = Modifier.size(38.dp)) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .clip(RoundedCornerShape(9.dp))
                    .background(p.canvas)
                    .border(1.dp, p.border, RoundedCornerShape(9.dp)),
                contentAlignment = Alignment.Center
            ) {
                Icon(
                    if (dev.deviceKind == "android") Icons.Outlined.Smartphone else Icons.Outlined.Laptop,
                    contentDescription = null,
                    tint = p.inkSecondary,
                    modifier = Modifier.size(19.dp)
                )
            }
            Box(
                modifier = Modifier
                    .size(11.dp)
                    .align(Alignment.BottomEnd)
                    .clip(CircleShape)
                    .background(p.surface)
                    .padding(2.dp)
                    .clip(CircleShape)
                    .background(if (dev.online) p.ledOnline else p.ledOffline)
            )
        }

        Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp)
            ) {
                Text(
                    dev.alias,
                    color = p.inkPrimary,
                    fontSize = 14.sp,
                    fontWeight = FontWeight.SemiBold,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis
                )
                if (dev.agentSendAllowed) {
                    Box(
                        modifier = Modifier
                            .clip(RoundedCornerShape(4.dp))
                            .background(p.ledMcpSoft)
                            .padding(horizontal = 4.dp, vertical = 1.dp)
                    ) {
                        Text("MCP", style = monoStyle(9f, p.ledMcp, FontWeight.SemiBold))
                    }
                }
            }
            Text(
                "${dev.shortFingerprint} · ${stringResource(if (dev.online) R.string.online else R.string.offline)}",
                style = monoStyle(10.5f, if (dev.online) p.ledOnline else p.inkTertiary)
            )
            if (dev.online && speedLimit != null &&
                (speedLimit.effectiveBps != null || speedLimit.source.equals("auto", ignoreCase = true))
            ) {
                Box(modifier = Modifier.padding(top = 1.dp)) {
                    SpeedLimitBadge(limit = speedLimit, p = p)
                }
            }
            if (remoteSupported && !remoteAuthorized) {
                Text(
                    stringResource(R.string.remote_need_allow),
                    style = monoStyle(9.5f, p.inkTertiary),
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis
                )
            }
        }

        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(4.dp)) {
            if (remoteSupported) {
                Box(
                    modifier = Modifier
                        .clip(RoundedCornerShape(7.dp))
                        .background(if (remoteAuthorized) p.canvas else p.tint)
                        .border(
                            1.dp,
                            if (remoteAuthorized) p.borderStrong else p.border,
                            RoundedCornerShape(7.dp)
                        )
                        .clickable(enabled = remoteAuthorized, onClick = onRemote)
                        .padding(horizontal = 9.dp, vertical = 6.dp)
                ) {
                    Text(
                        stringResource(R.string.remote_entry),
                        color = if (remoteAuthorized) p.inkPrimary else p.inkTertiary,
                        fontSize = 12.sp,
                        fontWeight = FontWeight.Medium
                    )
                }
            }
            Box(
                modifier = Modifier
                    .clip(RoundedCornerShape(7.dp))
                    .background(p.canvas)
                    .border(1.dp, p.borderStrong, RoundedCornerShape(7.dp))
                    .clickable(onClick = onSendFile)
                    .padding(horizontal = 11.dp, vertical = 6.dp)
            ) {
                Text(stringResource(R.string.send), color = p.inkPrimary, fontSize = 12.sp, fontWeight = FontWeight.Medium)
            }
            Box {
                IconButton(onClick = { menuOpen = true }, modifier = Modifier.size(48.dp)) {
                    Icon(Icons.Outlined.MoreVert, stringResource(R.string.more_actions), tint = p.inkSecondary, modifier = Modifier.size(18.dp))
                }
                DropdownMenu(
                    expanded = menuOpen,
                    onDismissRequest = { menuOpen = false },
                    modifier = Modifier.background(p.surface)
                ) {
                    DropdownMenuItem(
                        text = { Text(stringResource(R.string.send_clipboard), color = p.inkPrimary, fontSize = 13.sp) },
                        leadingIcon = { Icon(Icons.Outlined.ContentPaste, null, tint = p.inkSecondary, modifier = Modifier.size(17.dp)) },
                        onClick = {
                            menuOpen = false
                            onSendClipboard()
                        }
                    )
                    if (!dev.online) {
                        DropdownMenuItem(
                            text = { Text(stringResource(R.string.reconnect_last), color = p.inkPrimary, fontSize = 13.sp) },
                            leadingIcon = { Icon(Icons.Outlined.Refresh, null, tint = p.inkSecondary, modifier = Modifier.size(17.dp)) },
                            onClick = {
                                menuOpen = false
                                onReconnect()
                            }
                        )
                    }
                    DropdownMenuItem(
                        text = {
                            Text(
                                stringResource(if (dev.agentSendAllowed) R.string.deny_agent else R.string.allow_agent),
                                color = p.inkPrimary,
                                fontSize = 13.sp
                            )
                        },
                        leadingIcon = { Icon(Icons.Outlined.SmartToy, null, tint = p.ledMcp, modifier = Modifier.size(17.dp)) },
                        onClick = {
                            menuOpen = false
                            onToggleAgent()
                        }
                    )
                    HorizontalDivider(color = p.border, thickness = 1.dp)
                    DropdownMenuItem(
                        text = { Text(stringResource(R.string.unpair), color = p.ledError, fontSize = 13.sp) },
                        leadingIcon = { Icon(Icons.Outlined.LinkOff, null, tint = p.ledError, modifier = Modifier.size(17.dp)) },
                        onClick = {
                            menuOpen = false
                            onRevoke()
                        }
                    )
                }
            }
        }
    }
}

@Composable
private fun TransferHistoryCard(h: FfiTransferSummary, p: PortalPalette) {
    val isSend = h.direction == "send"
    val ok = h.status == "completed"
    val statusText = when (h.status) {
        "completed" -> stringResource(R.string.status_delivered)
        "cancelled" -> stringResource(R.string.status_cancelled)
        else -> stringResource(R.string.status_failed)
    }
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(p.surface)
            .border(1.dp, p.border, RoundedCornerShape(12.dp))
            .padding(horizontal = 14.dp, vertical = 11.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(11.dp)
    ) {
        Box(
            modifier = Modifier
                .size(32.dp)
                .clip(RoundedCornerShape(8.dp))
                .background(p.canvas),
            contentAlignment = Alignment.Center
        ) {
            Icon(
                if (isSend) Icons.Outlined.NorthEast else Icons.Outlined.SouthWest,
                contentDescription = null,
                tint = p.inkSecondary,
                modifier = Modifier.size(15.dp)
            )
        }
        Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(5.dp)
            ) {
                if (h.source == "mcp") {
                    Text("[MCP]", style = monoStyle(9.5f, p.ledMcp, FontWeight.SemiBold))
                }
                Text(
                    h.relPath.substringAfterLast('/'),
                    color = p.inkPrimary,
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis
                )
            }
            Text(
                "${fmtBytes(h.sizeBytes.toLong())}${if (h.destination == "agent_inbox") " · inbox" else ""}",
                style = monoStyle(10.5f, p.inkTertiary)
            )
        }
        Box(
            modifier = Modifier
                .clip(RoundedCornerShape(6.dp))
                .background(if (ok) p.ledOnlineSoft else p.ledErrorSoft)
                .padding(horizontal = 8.dp, vertical = 3.dp)
        ) {
            Text(statusText, style = monoStyle(10f, if (ok) p.ledOnline else p.ledError, FontWeight.Medium))
        }
    }
}

@Composable
private fun SettingsScreen(
    p: PortalPalette,
    fingerprint: String,
    port: Int,
    space: FfiSpaceSummary?,
    standbyOn: Boolean,
    mcpRunning: Boolean,
    speedSetting: SpeedLimitSetting,
    onApplySpeedLimit: (String, Long) -> Unit,
    onBack: () -> Unit,
    onToggleStandby: (Boolean) -> Unit,
    onToggleMcp: (Boolean) -> Unit,
    onCopyToken: () -> Unit,
    onBatteryGuide: () -> Unit,
    onCleanupOrphans: () -> Unit,
    onProbe: () -> Unit,
) {
    BackHandler(onBack = onBack)
    Column(modifier = Modifier.fillMaxSize().background(p.canvas)) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .background(p.surface)
                .statusBarsPadding()
        ) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 10.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(4.dp)
            ) {
                IconButton(onClick = onBack) {
                    Icon(Icons.AutoMirrored.Outlined.ArrowBack, stringResource(R.string.back), tint = p.inkPrimary)
                }
                Text(stringResource(R.string.settings), color = p.inkPrimary, fontSize = 16.sp, fontWeight = FontWeight.SemiBold)
                Spacer(Modifier.weight(1f))
                Text(
                    "$fingerprint · :$port",
                    style = monoStyle(10.5f, p.inkTertiary),
                    modifier = Modifier.padding(end = 10.dp)
                )
            }
            HorizontalDivider(color = p.border, thickness = 1.dp)
        }

        val ctx = LocalContext.current
        val lifecycleOwner = LocalLifecycleOwner.current
        val currentLocaleTag by AppLocales.currentTag.collectAsState()
        val systemLabel = stringResource(R.string.language_system)
        var langMenuOpen by remember { mutableStateOf(false) }
        var ignoringBatteryOpt by remember { mutableStateOf(isIgnoringBatteryOptimizations(ctx)) }
        DisposableEffect(lifecycleOwner, ctx) {
            val observer = LifecycleEventObserver { _, event ->
                if (event == Lifecycle.Event.ON_RESUME) {
                    ignoringBatteryOpt = isIgnoringBatteryOptimizations(ctx)
                }
            }
            lifecycleOwner.lifecycle.addObserver(observer)
            onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
        }
        val activeLangItem = AppLocales.supported.firstOrNull { it.tag == currentLocaleTag } ?: AppLocales.supported.first()

        LazyColumn(
            modifier = Modifier.fillMaxSize(),
            contentPadding = PaddingValues(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp)
        ) {
            item { SectionLabel(stringResource(R.string.section_general), p) }
            item {
                SettingsGroup(p) {
                    Box {
                        SettingsActionRow(
                            title = stringResource(R.string.language_title),
                            subtitle = AppLocales.labelFor(activeLangItem, systemLabel),
                            icon = Icons.Outlined.Language,
                            p = p,
                            onClick = { langMenuOpen = true }
                        )
                        DropdownMenu(
                            expanded = langMenuOpen,
                            onDismissRequest = { langMenuOpen = false },
                            modifier = Modifier.background(p.surface)
                        ) {
                            AppLocales.supported.forEach { item ->
                                DropdownMenuItem(
                                    text = {
                                        Text(
                                            AppLocales.labelFor(item, systemLabel),
                                            color = p.inkPrimary,
                                            fontWeight = if (item.tag == currentLocaleTag) FontWeight.SemiBold else FontWeight.Normal,
                                            fontSize = 13.sp
                                        )
                                    },
                                    onClick = {
                                        langMenuOpen = false
                                        AppLocales.set(ctx, item.tag)
                                    }
                                )
                            }
                        }
                    }
                }
            }

            item { SectionLabel(stringResource(R.string.section_connection), p) }
            item {
                SettingsGroup(p) {
                    SettingsSwitchRow(
                        title = stringResource(R.string.standby_title),
                        subtitle = stringResource(R.string.standby_subtitle),
                        monoTag = "connectedDevice",
                        checked = standbyOn,
                        p = p,
                        onCheckedChange = onToggleStandby
                    )
                    HorizontalDivider(color = p.border, thickness = 1.dp)
                    SettingsActionRow(
                        title = stringResource(R.string.battery_title),
                        subtitle = stringResource(
                            if (ignoringBatteryOpt) R.string.battery_subtitle_allowed
                            else R.string.battery_subtitle
                        ),
                        icon = Icons.Outlined.BatteryChargingFull,
                        p = p,
                        onClick = onBatteryGuide
                    )
                    HorizontalDivider(color = p.border, thickness = 1.dp)
                    SettingsActionRow(
                        title = stringResource(R.string.probe_title),
                        subtitle = stringResource(R.string.probe_subtitle),
                        icon = Icons.Outlined.WifiFind,
                        p = p,
                        onClick = onProbe
                    )
                }
            }

            item { SectionLabel(stringResource(R.string.section_speed), p) }
            item {
                SettingsGroup(p) {
                    SpeedLimitSelectorCard(
                        p = p,
                        setting = speedSetting,
                        onApply = onApplySpeedLimit,
                    )
                }
            }

            item { SectionLabel(stringResource(R.string.section_mcp), p) }
            item {
                SettingsGroup(p) {
                    SettingsSwitchRow(
                        title = stringResource(R.string.mcp_endpoint_title),
                        subtitle = stringResource(R.string.mcp_endpoint_subtitle),
                        monoTag = PortalLanService.localMcpUrl ?: "127.0.0.1 · OFF",
                        checked = mcpRunning,
                        p = p,
                        onCheckedChange = onToggleMcp
                    )
                    if (mcpRunning && PortalLanService.localMcpToken != null) {
                        HorizontalDivider(color = p.border, thickness = 1.dp)
                        SettingsActionRow(
                            title = stringResource(R.string.copy_token_title),
                            subtitle = stringResource(R.string.copy_token_subtitle),
                            icon = Icons.Outlined.Key,
                            p = p,
                            onClick = onCopyToken
                        )
                    }
                }
            }

            space?.let { sp ->
                item { SectionLabel(stringResource(R.string.section_storage), p) }
                item {
                    SettingsGroup(p) {
                        val total = sp.totalBytes.toDouble().coerceAtLeast(1.0)
                        val avail = sp.availableBytes.toDouble()
                        val usedRatio = ((total - avail) / total).toFloat().coerceIn(0f, 1f)
                        Column(
                            modifier = Modifier.padding(16.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp)
                        ) {
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically
                            ) {
                                Text(stringResource(R.string.device_storage), color = p.inkPrimary, fontSize = 13.5.sp, fontWeight = FontWeight.Medium)
                                Text(
                                    stringResource(R.string.available_bytes, fmtBytes(sp.availableBytes.toLong())),
                                    style = monoStyle(11f, p.inkPrimary, FontWeight.Medium)
                                )
                            }
                            Box(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .height(3.dp)
                                    .clip(RoundedCornerShape(99.dp))
                                    .background(p.tint)
                            ) {
                                Box(
                                    modifier = Modifier
                                        .fillMaxWidth(usedRatio)
                                        .fillMaxHeight()
                                        .background(p.inkPrimary)
                                )
                            }
                            Text(
                                stringResource(
                                    R.string.storage_watermark_total,
                                    fmtBytes(sp.watermarkBytes.toLong()),
                                    fmtBytes(sp.totalBytes.toLong())
                                ),
                                style = monoStyle(10.5f, p.inkTertiary)
                            )
                        }
                        HorizontalDivider(color = p.border, thickness = 1.dp)
                        SettingsActionRow(
                            title = stringResource(R.string.cleanup_orphans_title),
                            subtitle = stringResource(R.string.cleanup_orphans_subtitle, fmtBytes(sp.reclaimableOrphanBytes.toLong())),
                            icon = Icons.Outlined.CleaningServices,
                            p = p,
                            onClick = onCleanupOrphans
                        )
                    }
                }
            }

            item { Spacer(Modifier.navigationBarsPadding()) }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun RemoteControlSheet(
    peerId: String,
    alias: String,
    caps: FfiRemoteCaps,
    scopes: Set<String>,
    p: PortalPalette,
    onDismiss: () -> Unit,
    onSendCmd: (String) -> Unit,
) {
    val lifecycleOwner = LocalLifecycleOwner.current
    var confirmLock by remember { mutableStateOf(false) }
    val mediaOn = caps.media && scopes.contains("media")
    val presentationOn = caps.presentation && scopes.contains("presentation")
    val powerOn = caps.power && scopes.contains("power")
    val pointerOn = caps.pointer && scopes.contains("pointer")

    DisposableEffect(lifecycleOwner, peerId) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                PortalLanService.releaseRemotePointer(peerId)
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
            PortalLanService.releaseRemotePointer(peerId)
        }
    }

    ModalBottomSheet(
        onDismissRequest = {
            PortalLanService.releaseRemotePointer(peerId)
            onDismiss()
        },
        containerColor = p.surface,
        dragHandle = { SheetHandle(p) },
        shape = RoundedCornerShape(topStart = 20.dp, topEnd = 20.dp),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .navigationBarsPadding()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 24.dp, vertical = 8.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp)
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Text(
                    stringResource(R.string.remote_title, alias),
                    color = p.inkPrimary,
                    fontSize = 15.5.sp,
                    fontWeight = FontWeight.SemiBold,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f)
                )
            }

            SectionLabel(stringResource(R.string.remote_section_media), p)
            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    RemoteActionButton(
                        stringResource(R.string.remote_media_prev),
                        mediaOn,
                        p,
                        Modifier.weight(1f)
                    ) { onSendCmd("media_prev") }
                    RemoteActionButton(
                        stringResource(R.string.remote_media_play_pause),
                        mediaOn,
                        p,
                        Modifier.weight(1f)
                    ) { onSendCmd("media_play_pause") }
                    RemoteActionButton(
                        stringResource(R.string.remote_media_next),
                        mediaOn,
                        p,
                        Modifier.weight(1f)
                    ) { onSendCmd("media_next") }
                }
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    RemoteActionButton(
                        stringResource(R.string.remote_volume_mute),
                        mediaOn,
                        p,
                        Modifier.weight(1f)
                    ) { onSendCmd("volume_mute") }
                    RemoteActionButton(
                        stringResource(R.string.remote_volume_down),
                        mediaOn,
                        p,
                        Modifier.weight(1f)
                    ) { onSendCmd("volume_down") }
                    RemoteActionButton(
                        stringResource(R.string.remote_volume_up),
                        mediaOn,
                        p,
                        Modifier.weight(1f)
                    ) { onSendCmd("volume_up") }
                }
            }

            SectionLabel(stringResource(R.string.remote_section_presentation), p)
            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    RemoteActionButton(
                        stringResource(R.string.remote_slide_prev),
                        presentationOn,
                        p,
                        Modifier.weight(1f)
                    ) { onSendCmd("slide_prev") }
                    RemoteActionButton(
                        stringResource(R.string.remote_slide_next),
                        presentationOn,
                        p,
                        Modifier.weight(1f)
                    ) { onSendCmd("slide_next") }
                    RemoteActionButton(
                        stringResource(R.string.remote_key_esc),
                        presentationOn,
                        p,
                        Modifier.weight(1f)
                    ) { onSendCmd("key_esc") }
                }
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    RemoteActionButton(
                        stringResource(R.string.remote_key_space),
                        presentationOn,
                        p,
                        Modifier.weight(1f)
                    ) { onSendCmd("key_space") }
                    RemoteActionButton(
                        stringResource(R.string.remote_key_fullscreen),
                        presentationOn,
                        p,
                        Modifier.weight(1f)
                    ) { onSendCmd("key_fullscreen") }
                }
            }

            SectionLabel(stringResource(R.string.remote_section_power), p)
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                RemoteActionButton(
                    stringResource(R.string.remote_power_screen_off),
                    powerOn,
                    p,
                    Modifier.weight(1f)
                ) { onSendCmd("screen_off") }
                RemoteActionButton(
                    stringResource(R.string.remote_power_lock),
                    powerOn,
                    p,
                    Modifier.weight(1f)
                ) { if (powerOn) confirmLock = true }
            }

            SectionLabel(stringResource(R.string.remote_touchpad_title), p)
            RemoteTouchpad(peerId = peerId, enabled = pointerOn, p = p)
            Text(
                stringResource(R.string.remote_touchpad_hint),
                style = monoStyle(9.5f, p.inkTertiary)
            )
            Spacer(Modifier.height(6.dp))
        }
    }

    if (confirmLock) {
        AlertDialog(
            onDismissRequest = { confirmLock = false },
            containerColor = p.surface,
            title = {
                Text(
                    stringResource(R.string.remote_lock_confirm_title),
                    color = p.inkPrimary,
                    fontSize = 15.sp,
                    fontWeight = FontWeight.SemiBold
                )
            },
            text = {
                Text(
                    stringResource(R.string.remote_lock_confirm_body, alias),
                    color = p.inkSecondary,
                    fontSize = 12.5.sp
                )
            },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirmLock = false
                        onSendCmd("lock_work_station")
                    }
                ) {
                    Text(
                        stringResource(R.string.remote_lock_confirm_yes),
                        color = p.ledError,
                        fontWeight = FontWeight.SemiBold
                    )
                }
            },
            dismissButton = {
                TextButton(onClick = { confirmLock = false }) {
                    Text(stringResource(R.string.cancel), color = p.inkSecondary)
                }
            }
        )
    }
}

@Composable
private fun RemoteActionButton(
    label: String,
    enabled: Boolean,
    p: PortalPalette,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    Box(
        modifier = modifier
            .height(38.dp)
            .clip(RoundedCornerShape(8.dp))
            .background(if (enabled) p.canvas else p.tint)
            .border(1.dp, if (enabled) p.borderStrong else p.border, RoundedCornerShape(8.dp))
            .clickable(enabled = enabled, onClick = onClick)
            .padding(horizontal = 4.dp),
        contentAlignment = Alignment.Center
    ) {
        Text(
            label,
            color = if (enabled) p.inkPrimary else p.inkTertiary,
            fontSize = 11.5.sp,
            fontWeight = FontWeight.Medium,
            maxLines = 1,
            textAlign = TextAlign.Center
        )
    }
}

@Composable
private fun RemoteTouchpad(peerId: String, enabled: Boolean, p: PortalPalette) {
    val gestureModifier = if (enabled) {
        Modifier.pointerInput(peerId, enabled) {
            try {
                awaitEachGesture {
                    val touchSlop = viewConfiguration.touchSlop
                    val down = awaitFirstDown(requireUnconsumed = false)
                    val startMs = System.currentTimeMillis()
                    var lastCentroid = down.position
                    var anchor = down.position
                    var lastPointerCount = 1
                    var maxPointers = 1
                    var moved = false
                    var scrolled = false
                    var longPressSent = false
                    var scrollAccumX = 0f
                    var scrollAccumY = 0f
                    try {
                        while (true) {
                            val event = awaitPointerEvent()
                            val pressed = event.changes.filter { it.pressed }
                            if (pressed.isEmpty()) break
                            maxPointers = maxOf(maxPointers, pressed.size)
                            val cx = pressed.sumOf { it.position.x.toDouble() }.toFloat() / pressed.size
                            val cy = pressed.sumOf { it.position.y.toDouble() }.toFloat() / pressed.size
                            val centroid = Offset(cx, cy)
                            if (pressed.size != lastPointerCount) {
                                // Finger down/up changes the centroid discontinuously; rebase without emitting motion.
                                lastPointerCount = pressed.size
                                lastCentroid = centroid
                                anchor = centroid
                                scrollAccumX = 0f
                                scrollAccumY = 0f
                                event.changes.forEach { it.consume() }
                                continue
                            }
                            val delta = centroid - lastCentroid
                            lastCentroid = centroid
                            if (pressed.size >= 2) {
                                if ((centroid - anchor).getDistance() > touchSlop) moved = true
                                scrollAccumX += delta.x
                                scrollAccumY += delta.y
                                val stepsX = (scrollAccumX / 36f).toInt()
                                val stepsY = (scrollAccumY / 36f).toInt()
                                if (stepsX != 0 || stepsY != 0) {
                                    scrollAccumX -= stepsX * 36f
                                    scrollAccumY -= stepsY * 36f
                                    scrolled = true
                                    PortalLanService.sendRemotePointer(
                                        peerId,
                                        0,
                                        0,
                                        stepsX * 120,
                                        stepsY * 120,
                                        null
                                    )
                                }
                            } else {
                                if (!moved) {
                                    if ((centroid - anchor).getDistance() > touchSlop) {
                                        moved = true
                                        // Emit the accumulated slop distance once so slow drags neither stall nor click.
                                        val dx = (centroid.x - anchor.x).roundToInt()
                                        val dy = (centroid.y - anchor.y).roundToInt()
                                        if (dx != 0 || dy != 0) {
                                            PortalLanService.sendRemotePointer(peerId, dx, dy, 0, 0, null)
                                        }
                                    }
                                } else if (abs(delta.x) >= 0.5f || abs(delta.y) >= 0.5f) {
                                    val dx = delta.x.roundToInt()
                                    val dy = delta.y.roundToInt()
                                    if (dx != 0 || dy != 0) {
                                        PortalLanService.sendRemotePointer(peerId, dx, dy, 0, 0, null)
                                    }
                                }
                            }
                            if (pressed.size == 1 && !moved && !longPressSent &&
                                System.currentTimeMillis() - startMs >= 480L
                            ) {
                                PortalLanService.sendRemotePointer(peerId, 0, 0, 0, 0, "right_click")
                                longPressSent = true
                            }
                            event.changes.forEach { it.consume() }
                        }
                        if (!moved && !scrolled && !longPressSent) {
                            val heldMs = System.currentTimeMillis() - startMs
                            when {
                                maxPointers >= 2 ->
                                    PortalLanService.sendRemotePointer(peerId, 0, 0, 0, 0, "right_click")
                                heldMs >= 480L ->
                                    PortalLanService.sendRemotePointer(peerId, 0, 0, 0, 0, "right_click")
                                else ->
                                    PortalLanService.sendRemotePointer(peerId, 0, 0, 0, 0, "left_click")
                            }
                        }
                    } catch (e: CancellationException) {
                        // Only force-release if the gesture was cancelled mid-flight; normal
                        // ACTION_UP must not wipe clicks/trailing motion from the pointer queue.
                        PortalLanService.releaseRemotePointer(peerId)
                        throw e
                    }
                }
            } finally {
                PortalLanService.releaseRemotePointer(peerId)
            }
        }
    } else {
        Modifier
    }
    Box(
        modifier = Modifier
            .fillMaxWidth()
            .height(168.dp)
            .clip(RoundedCornerShape(10.dp))
            .background(p.canvas)
            .border(1.dp, p.border, RoundedCornerShape(10.dp))
            .then(gestureModifier),
        contentAlignment = Alignment.Center
    ) {
        if (!enabled) {
            Text(
                stringResource(R.string.remote_touchpad_disabled),
                style = monoStyle(10.5f, p.inkTertiary)
            )
        }
    }
}

@Composable
private fun SpeedLimitBadge(limit: FfiSpeedLimit, p: PortalPalette) {
    val source = limit.source.lowercase(Locale.ROOT)
    val rate = limit.effectiveBps?.toLong()?.let { formatSpeedRate(it) }
    val text = when (source) {
        "peer" -> rate?.let { stringResource(R.string.device_speed_cap_peer, it) }
        "local" -> rate?.let { stringResource(R.string.device_speed_cap_local, it) }
        "both" -> rate?.let { stringResource(R.string.device_speed_cap_both, it) }
        "auto" -> if (rate != null) {
            stringResource(R.string.device_speed_cap_auto_val, rate)
        } else {
            stringResource(R.string.device_speed_cap_auto)
        }
        else -> null
    } ?: return
    Box(
        modifier = Modifier
            .clip(RoundedCornerShape(4.dp))
            .background(p.tint)
            .padding(horizontal = 4.dp, vertical = 1.dp)
    ) {
        Text(
            text,
            style = monoStyle(9.5f, p.inkSecondary, FontWeight.Medium),
            maxLines = 1
        )
    }
}

private fun formatSpeedRate(bps: Long): String {
    val mb = (bps.toDouble() / 1_000_000.0).roundToLong().coerceAtLeast(1L)
    return "$mb MB/s"
}

@Composable
private fun SpeedLimitSelectorCard(
    p: PortalPalette,
    setting: SpeedLimitSetting,
    onApply: (String, Long) -> Unit,
) {
    var customOpen by remember { mutableStateOf(setting.kind == AppSpeedLimitPrefs.KIND_CUSTOM) }
    var customInput by remember {
        mutableStateOf((setting.customBps / 1_000_000L).coerceIn(1L, 1000L).toString())
    }
    var customError by remember { mutableStateOf(false) }
    val options = listOf(
        AppSpeedLimitPrefs.KIND_UNLIMITED to R.string.speed_mode_unlimited,
        AppSpeedLimitPrefs.KIND_AUTO to R.string.speed_mode_auto,
        AppSpeedLimitPrefs.KIND_BALANCED to R.string.speed_mode_balanced,
        AppSpeedLimitPrefs.KIND_GENTLE to R.string.speed_mode_gentle,
        AppSpeedLimitPrefs.KIND_CUSTOM to R.string.speed_mode_custom,
    )
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp)
    ) {
        Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(
                stringResource(R.string.speed_limit_title),
                color = p.inkPrimary,
                fontSize = 13.5.sp,
                fontWeight = FontWeight.Medium
            )
            Text(
                stringResource(R.string.speed_limit_hint),
                color = p.inkSecondary,
                fontSize = 11.5.sp
            )
        }
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(4.dp)
        ) {
            options.forEach { (key, labelRes) ->
                val active = if (key == AppSpeedLimitPrefs.KIND_CUSTOM) {
                    customOpen || setting.kind == key
                } else {
                    !customOpen && setting.kind == key
                }
                Box(
                    modifier = Modifier
                        .weight(1f)
                        .height(32.dp)
                        .clip(RoundedCornerShape(7.dp))
                        .background(if (active) p.accent else p.canvas)
                        .border(1.dp, if (active) p.accent else p.border, RoundedCornerShape(7.dp))
                        .clickable {
                            if (key == AppSpeedLimitPrefs.KIND_CUSTOM) {
                                customOpen = true
                                customError = false
                            } else {
                                customOpen = false
                                customError = false
                                onApply(key, setting.customBps)
                            }
                        },
                    contentAlignment = Alignment.Center
                ) {
                    Text(
                        stringResource(labelRes),
                        color = if (active) p.accentInk else p.inkSecondary,
                        fontSize = 10.sp,
                        fontWeight = FontWeight.Medium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.padding(horizontal = 2.dp)
                    )
                }
            }
        }
        if (customOpen || setting.kind == AppSpeedLimitPrefs.KIND_CUSTOM) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp)
            ) {
                BasicTextField(
                    value = customInput,
                    onValueChange = { raw ->
                        if (raw.length <= 4 && raw.all { it.isDigit() }) {
                            customInput = raw
                            customError = false
                        }
                    },
                    textStyle = monoStyle(12f, p.inkPrimary),
                    singleLine = true,
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                    cursorBrush = SolidColor(p.inkPrimary),
                    modifier = Modifier
                        .width(76.dp)
                        .height(32.dp)
                ) { inner ->
                    Box(
                        modifier = Modifier
                            .fillMaxSize()
                            .clip(RoundedCornerShape(7.dp))
                            .background(p.canvas)
                            .border(
                                1.dp,
                                if (customError) p.ledError else p.border,
                                RoundedCornerShape(7.dp)
                            )
                            .padding(horizontal = 8.dp),
                        contentAlignment = Alignment.CenterStart
                    ) {
                        if (customInput.isEmpty()) {
                            Text("10", style = monoStyle(12f, p.inkTertiary))
                        }
                        inner()
                    }
                }
                Text("MB/s", style = monoStyle(10.5f, p.inkTertiary))
                Spacer(Modifier.weight(1f))
                Box(
                    modifier = Modifier
                        .height(32.dp)
                        .clip(RoundedCornerShape(7.dp))
                        .background(p.accent)
                        .clickable {
                            val mb = customInput.trim().toLongOrNull()
                            if (mb == null || mb < AppSpeedLimitPrefs.MIN_CUSTOM_MB ||
                                mb > AppSpeedLimitPrefs.MAX_CUSTOM_MB
                            ) {
                                customError = true
                            } else {
                                customError = false
                                customInput = mb.toString()
                                onApply(
                                    AppSpeedLimitPrefs.KIND_CUSTOM,
                                    mb * 1_000_000L
                                )
                            }
                        }
                        .padding(horizontal = 12.dp),
                    contentAlignment = Alignment.Center
                ) {
                    Text(
                        stringResource(R.string.speed_custom_apply),
                        color = p.accentInk,
                        fontSize = 11.5.sp,
                        fontWeight = FontWeight.Medium
                    )
                }
            }
            if (customError) {
                Text(
                    stringResource(R.string.speed_custom_invalid),
                    style = monoStyle(10f, p.ledError)
                )
            }
        }
    }
}

@Composable
private fun SectionLabel(text: String, p: PortalPalette) {
    Text(
        text,
        color = p.inkSecondary,
        fontSize = 11.5.sp,
        fontWeight = FontWeight.Medium,
        modifier = Modifier.padding(start = 2.dp, top = 4.dp)
    )
}

@Composable
private fun SettingsGroup(p: PortalPalette, content: @Composable ColumnScope.() -> Unit) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(p.surface)
            .border(1.dp, p.border, RoundedCornerShape(12.dp)),
        content = content
    )
}

@Composable
private fun SettingsSwitchRow(
    title: String,
    subtitle: String,
    monoTag: String,
    checked: Boolean,
    p: PortalPalette,
    onCheckedChange: (Boolean) -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp)
    ) {
        Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(title, color = p.inkPrimary, fontSize = 13.5.sp, fontWeight = FontWeight.Medium)
            Text(subtitle, color = p.inkSecondary, fontSize = 11.5.sp)
            Text(monoTag, style = monoStyle(10f, p.inkTertiary))
        }
        Switch(
            checked = checked,
            onCheckedChange = onCheckedChange,
            colors = SwitchDefaults.colors(
                checkedThumbColor = p.accentInk,
                checkedTrackColor = p.accent,
                uncheckedThumbColor = p.inkTertiary,
                uncheckedTrackColor = p.tint,
                uncheckedBorderColor = p.borderStrong,
            )
        )
    }
}

@Composable
private fun SettingsActionRow(
    title: String,
    subtitle: String,
    icon: ImageVector,
    p: PortalPalette,
    onClick: () -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(onClick = onClick)
            .padding(horizontal = 16.dp, vertical = 13.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp)
    ) {
        Box(
            modifier = Modifier
                .size(32.dp)
                .clip(RoundedCornerShape(8.dp))
                .background(p.canvas),
            contentAlignment = Alignment.Center
        ) {
            Icon(icon, null, tint = p.inkSecondary, modifier = Modifier.size(16.dp))
        }
        Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(title, color = p.inkPrimary, fontSize = 13.5.sp, fontWeight = FontWeight.Medium)
            Text(subtitle, color = p.inkSecondary, fontSize = 11.5.sp)
        }
        Icon(Icons.Outlined.ChevronRight, null, tint = p.inkTertiary, modifier = Modifier.size(17.dp))
    }
}

@Composable
private fun SheetHandle(p: PortalPalette) {
    Box(
        modifier = Modifier
            .padding(top = 12.dp, bottom = 6.dp)
            .width(34.dp)
            .height(4.dp)
            .clip(RoundedCornerShape(99.dp))
            .background(p.borderStrong)
    )
}

private fun isIgnoringBatteryOptimizations(context: Context): Boolean {
    val pm = context.applicationContext.getSystemService(Context.POWER_SERVICE) as? PowerManager
        ?: return false
    return pm.isIgnoringBatteryOptimizations(context.packageName)
}

private fun fmtBytes(bytes: Long): String {
    if (bytes <= 0) return "0 B"
    val units = arrayOf("B", "KB", "MB", "GB", "TB")
    var v = bytes.toDouble()
    var idx = 0
    while (v >= 1024 && idx < units.lastIndex) {
        v /= 1024
        idx++
    }
    return if (idx == 0) "$bytes B" else String.format(Locale.US, "%.1f %s", v, units[idx])
}
