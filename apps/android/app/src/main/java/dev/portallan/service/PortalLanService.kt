package dev.portallan.service

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import dev.portallan.R
import dev.portallan.ffi.AndroidEventSink
import dev.portallan.ffi.FfiEvent
import dev.portallan.ffi.FfiException
import dev.portallan.ffi.PortalLanClient
import dev.portallan.ffi.SasConfirmCallback
import dev.portallan.i18n.AppLocales
import dev.portallan.io.AndroidSpaceBridgeImpl
import dev.portallan.io.ContentUriStream
import dev.portallan.io.MediaStorePublisher
import dev.portallan.security.AndroidKeystoreVault
import dev.portallan.ui.MainActivity
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeoutOrNull
import java.io.File
import java.net.Inet4Address
import java.net.NetworkInterface
import java.util.Locale
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import org.json.JSONArray
import org.json.JSONObject

private sealed interface PointerPumpItem
private class PointerPumpMove(
    val peer: String,
    var dx: Int,
    var dy: Int,
    var scrollX: Int,
    var scrollY: Int,
) : PointerPumpItem
private class PointerPumpButton(
    val peer: String,
    val dx: Int,
    val dy: Int,
    val scrollX: Int,
    val scrollY: Int,
    val button: String,
) : PointerPumpItem

/**
 * Bounded ordered pointer queue with move coalescing and a single daemon worker. Mirrors the Rust
 * outbox so high-frequency touch events never accumulate unbounded Runnables in Java; ReleaseAll
 * clears pending work and jumps to the head.
 */
private object RemotePointerPump {
    private const val MAX_BUTTONS = 16
    private const val MAX_ITEMS = 34
    private val lock = Object()
    private val items = ArrayDeque<PointerPumpItem>()
    private var buttonCount = 0
    private var worker: Thread? = null

    private fun ensureWorkerLocked() {
        if (worker != null) return
        worker = Thread({ pumpLoop() }, "portallan-remote-pointer").apply {
            isDaemon = true
            start()
        }
    }

    fun move(peer: String, dx: Int, dy: Int, scrollX: Int, scrollY: Int) {
        if (dx == 0 && dy == 0 && scrollX == 0 && scrollY == 0) return
        synchronized(lock) {
            val last = items.lastOrNull()
            if (last is PointerPumpMove && last.peer == peer) {
                last.dx = (last.dx + dx).coerceIn(-32768, 32767)
                last.dy = (last.dy + dy).coerceIn(-32768, 32767)
                last.scrollX = (last.scrollX + scrollX).coerceIn(-32768, 32767)
                last.scrollY = (last.scrollY + scrollY).coerceIn(-32768, 32767)
            } else {
                if (items.size >= MAX_ITEMS) {
                    Log.w("PortalLanRemote", "pointer queue full; dropping move segment")
                    return
                }
                items.addLast(
                    PointerPumpMove(
                        peer,
                        dx.coerceIn(-32768, 32767),
                        dy.coerceIn(-32768, 32767),
                        scrollX.coerceIn(-32768, 32767),
                        scrollY.coerceIn(-32768, 32767),
                    )
                )
            }
            ensureWorkerLocked()
            lock.notifyAll()
        }
    }

    fun button(peer: String, dx: Int, dy: Int, scrollX: Int, scrollY: Int, label: String) {
        synchronized(lock) {
            if (label == "release_all") {
                items.clear()
                buttonCount = 0
                items.addLast(PointerPumpButton(peer, 0, 0, 0, 0, label))
            } else {
                if (buttonCount >= MAX_BUTTONS || items.size >= MAX_ITEMS) {
                    Log.w("PortalLanRemote", "remote pointer button queue full; refusing $label")
                    return
                }
                items.addLast(PointerPumpButton(peer, dx, dy, scrollX, scrollY, label))
                buttonCount++
            }
            ensureWorkerLocked()
            lock.notifyAll()
        }
    }

    private fun pumpLoop() {
        while (true) {
            val item = synchronized(lock) {
                while (items.isEmpty()) {
                    try {
                        lock.wait()
                    } catch (e: InterruptedException) {
                        return
                    }
                }
                val next = items.removeFirst()
                if (next is PointerPumpButton && next.button != "release_all") {
                    buttonCount = (buttonCount - 1).coerceAtLeast(0)
                }
                next
            }
            val client = PortalLanService.sharedClient ?: continue
            runCatching {
                when (item) {
                    is PointerPumpMove -> client.sendRemotePointer(
                        item.peer,
                        item.dx.coerceIn(-32768, 32767).toShort(),
                        item.dy.coerceIn(-32768, 32767).toShort(),
                        item.scrollX.coerceIn(-32768, 32767).toShort(),
                        item.scrollY.coerceIn(-32768, 32767).toShort(),
                        null,
                    )
                    is PointerPumpButton -> client.sendRemotePointer(
                        item.peer,
                        item.dx.coerceIn(-32768, 32767).toShort(),
                        item.dy.coerceIn(-32768, 32767).toShort(),
                        item.scrollX.coerceIn(-32768, 32767).toShort(),
                        item.scrollY.coerceIn(-32768, 32767).toShort(),
                        item.button,
                    )
                }
            }.onFailure {
                Log.w("PortalLanRemote", "sendRemotePointer failed: ${it.message}")
            }
        }
    }
}

data class IncomingSasPrompt(
    val sasCode: String,
    val peerLabel: String,
    val decision: CompletableDeferred<Boolean>,
    val expiresAtMillis: Long = System.currentTimeMillis() + 30_000L
)

data class PeerSpeedLimitNotice(
    val id: Long,
    val peerDeviceId: String,
    val effectiveBps: Long?,
)

/** Authorization grant sent by a peer allowing this device to remotely control it. */
data class PeerRemoteGrant(
    val allowed: Boolean,
    val scopes: Set<String>,
    val sessionActive: Boolean,
)

/**
 * Owns the singleton Rust `PortalLanClient` engine.
 * - Uses `connectedDevice` foreground service type on API 34+ (avoids Android 15 `dataSync` 6h/24h cap).
 * - Refcounts `WifiLock` + renewed `PARTIAL_WAKE_LOCK` across concurrent transfers (no 10-min cutoff).
 * - Acquires `MulticastLock` strictly during active stealth discovery probes.
 */
class PortalLanService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val lockGuard = Any()
    private var activeLockHolders = 0
    private var wifiLock: WifiManager.WifiLock? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var wakeRenewJob: Job? = null
    private var activeTransfers: Int = 0
    private var latestStartId: Int = 0
    private var standbyStartId: Int = 0
    private var destroyed: Boolean = false

    companion object {
        const val CHANNEL_STANDBY = "portallan_standby"
        const val CHANNEL_ALERTS = "portallan_alerts"
        const val CHANNEL_SAS = "portallan_sas"
        const val NOTIF_ID_STANDBY = 1001
        private const val NOTIF_ID_SAS = 1002
        private val serviceLock = Any()
        private val nextNotifId = AtomicInteger(2000)
        private val nextSpeedNoticeId = AtomicLong(1)
        private val mainHandler = Handler(Looper.getMainLooper())
        private const val WAKE_LOCK_TIMEOUT_MS = 10 * 60 * 1000L
        private const val WAKE_LOCK_RENEW_MS = 8 * 60 * 1000L
        const val MAX_TEXT_UTF8_BYTES = 64_000
        const val MAX_SHARED_URIS = 200
        const val MAX_URIS_BINDER_BYTES = 200_000L

        fun exceedsUtf8Limit(text: String, maxBytes: Int = MAX_TEXT_UTF8_BYTES): Boolean {
            if (text.length > maxBytes) return true
            return text.toByteArray(Charsets.UTF_8).size > maxBytes
        }

        internal fun rawErrorMessage(context: Context, err: Throwable?): String {
            val raw = when (err) {
                is FfiException.Core -> err.msg
                is FfiException.Unsupported -> err.msg
                else -> err?.message
            }?.trim().orEmpty()
            return when {
                raw.contains("single-frame limit", ignoreCase = true) ->
                    context.getString(R.string.notif_text_too_large)
                raw.isNotEmpty() -> raw
                else -> context.getString(R.string.notif_send_offline)
            }
        }

        internal fun formatSendError(context: Context, err: Throwable?): String {
            val raw = when (err) {
                is FfiException.Core -> err.msg
                is FfiException.Unsupported -> err.msg
                else -> err?.message
            }?.trim().orEmpty()
            return when {
                raw.contains("single-frame limit", ignoreCase = true) ->
                    context.getString(R.string.notif_text_too_large)
                raw.isNotEmpty() ->
                    context.getString(R.string.toast_send_failed_reason, raw)
                else ->
                    context.getString(R.string.toast_send_failed)
            }
        }

        const val ACTION_START_STANDBY = "dev.portallan.action.START_STANDBY"
        const val ACTION_STOP = "dev.portallan.action.STOP"
        const val ACTION_SEND_URIS = "dev.portallan.action.SEND_URIS"
        const val ACTION_SEND_TEXT = "dev.portallan.action.SEND_TEXT"
        const val EXTRA_PEER_ID = "peer_id"
        const val EXTRA_DEST = "destination"
        const val EXTRA_URIS = "uris"
        const val EXTRA_TEXT = "shared_text"
        const val DEFAULT_LOCAL_MCP_PORT: UShort = 41921u

        @Volatile
        var sharedClient: PortalLanClient? = null
            private set

        @Volatile
        var standbyEnabled: Boolean = false

        @Volatile
        var localMcpUrl: String? = null

        @Volatile
        var localMcpToken: String? = null

        private val _standbyState = MutableStateFlow(false)
        val standbyState: StateFlow<Boolean> = _standbyState

        private val _mcpRunningState = MutableStateFlow(false)
        val mcpRunningState: StateFlow<Boolean> = _mcpRunningState

        private val _initError = MutableStateFlow<String?>(null)
        val initError: StateFlow<String?> = _initError

        private val _pendingSasPrompt = MutableStateFlow<IncomingSasPrompt?>(null)
        val pendingSasPrompt: StateFlow<IncomingSasPrompt?> = _pendingSasPrompt

        private val _outgoingSasPrompt = MutableStateFlow<IncomingSasPrompt?>(null)
        val outgoingSasPrompt: StateFlow<IncomingSasPrompt?> = _outgoingSasPrompt

        private val _peerSpeedLimitNotice = MutableStateFlow<PeerSpeedLimitNotice?>(null)
        val peerSpeedLimitNotice: StateFlow<PeerSpeedLimitNotice?> = _peerSpeedLimitNotice

        private val _peerRemoteGrants = MutableStateFlow<Map<String, PeerRemoteGrant>>(emptyMap())
        val peerRemoteGrants: StateFlow<Map<String, PeerRemoteGrant>> = _peerRemoteGrants

        /**
         * Queues relative pointer input onto a dedicated FIFO worker so Compose gesture callbacks
         * never block the main thread and ordering is preserved. `button` uses FFI names such as
         * `release_all` / `left_click`.
         */
        fun sendRemotePointer(
            peerDeviceId: String,
            dx: Int,
            dy: Int,
            scrollX: Int,
            scrollY: Int,
            button: String?,
        ) {
            if (button == null) {
                RemotePointerPump.move(peerDeviceId, dx, dy, scrollX, scrollY)
            } else {
                RemotePointerPump.button(peerDeviceId, dx, dy, scrollX, scrollY, button)
            }
        }

        fun releaseRemotePointer(peerDeviceId: String) {
            sendRemotePointer(peerDeviceId, 0, 0, 0, 0, "release_all")
        }

        fun setStandbyState(enabled: Boolean) {
            synchronized(serviceLock) {
                standbyEnabled = enabled
                _standbyState.value = enabled
            }
        }

        fun setMcpState(url: String?, token: String?) {
            localMcpUrl = url
            localMcpToken = token
            _mcpRunningState.value = url != null
        }

        /**
         * Restarts foreground standby when the user previously enabled it and the process restarted.
         * Returns a failure only if the platform refuses starting the foreground service right now.
         */
        fun restorePersistedStandbyIfNeeded(context: Context): Result<Unit> {
            val appCtx = context.applicationContext
            if (!AppServicePrefs.isStandbyEnabled(appCtx)) return Result.success(Unit)
            if (_standbyState.value) return Result.success(Unit)
            val intent = Intent(appCtx, PortalLanService::class.java).apply {
                action = ACTION_START_STANDBY
            }
            return runCatching {
                ContextCompat.startForegroundService(appCtx, intent)
            }
        }

        fun clearPendingSas(prompt: IncomingSasPrompt) {
            _pendingSasPrompt.compareAndSet(prompt, null)
        }

        fun setOutgoingSasPrompt(prompt: IncomingSasPrompt?) {
            _outgoingSasPrompt.value = prompt
        }

        fun clearOutgoingSasPrompt(prompt: IncomingSasPrompt) {
            _outgoingSasPrompt.compareAndSet(prompt, null)
        }

        fun resetIdentityAndState(context: Context) {
            val appCtx = context.applicationContext
            synchronized(this) {
                sharedClient?.let { client ->
                    runCatching { client.stopLocalMcp() }
                    runCatching { client.stop() }
                }
                sharedClient = null
                AppServicePrefs.setLocalMcpEnabled(appCtx, false)
                setMcpState(null, null)
                _peerRemoteGrants.value = emptyMap()
                AndroidKeystoreVault.resetVault(appCtx)
                val cfgDir = File(appCtx.noBackupFilesDir, "portallan-cfg")
                listOf("state.db", "state.db-wal", "state.db-shm", "mcp.json").forEach { name ->
                    runCatching { File(cfgDir, name).delete() }
                }
                _initError.value = null
            }
            ensureClient(appCtx)
        }

        private fun locCtx(context: Context): Context {
            val appCtx = context.applicationContext
            return AppLocales.localizedContext(appCtx, AppLocales.currentTag.value)
        }

        fun ensureClient(context: Context): PortalLanClient {
            sharedClient?.let { return it }
            synchronized(this) {
                sharedClient?.let { return it }
                val appCtx = context.applicationContext
                AppLocales.load(appCtx)
                try {
                    val cfgDir = File(appCtx.noBackupFilesDir, "portallan-cfg").apply { mkdirs() }
                    val stagingDir = File(appCtx.noBackupFilesDir, "portallan-staging").apply { mkdirs() }
                    val devName = "${Build.MANUFACTURER} ${Build.MODEL}".trim().ifEmpty { "Android" }

                    val sink = object : AndroidEventSink {
                        override fun onEvent(event: FfiEvent) {
                            val lctx = locCtx(appCtx)
                            when (event.kind) {
                                "file_received" -> {
                                    val displayName = event.secondaryText ?: "file"
                                    val pub = MediaStorePublisher.publish(
                                        appCtx,
                                        event.primaryText,
                                        displayName,
                                        event.destination
                                    )
                                    if (pub.ok) {
                                        val title = lctx.getString(
                                            if (event.source == "mcp") R.string.notif_recv_file_mcp else R.string.notif_recv_file
                                        )
                                        val contentIntent = pub.uri?.let { uri ->
                                            Intent(Intent.ACTION_VIEW).apply {
                                                setDataAndType(uri, pub.mimeType)
                                                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
                                            }
                                        }
                                        notifyReceived(
                                            appCtx,
                                            title,
                                            "${pub.displayName} → ${pub.displayLocation}",
                                            contentIntent
                                        )
                                    } else {
                                        notifyReceived(
                                            appCtx,
                                            lctx.getString(R.string.notif_recv_publish_failed),
                                            lctx.getString(
                                                R.string.notif_recv_publish_failed_body,
                                                pub.displayName,
                                                pub.error ?: lctx.getString(R.string.toast_unknown_error)
                                            )
                                        )
                                    }
                                }
                                "speed_limit_changed" -> {
                                    // FFI mapping keeps the Rust Debug source string in secondaryText
                                    // ("Peer"/"Local"/"Auto"/"Both"/"Unlimited"); normalize for UI checks.
                                    val source = event.secondaryText.orEmpty().trim().lowercase(Locale.ROOT)
                                    if (source == "peer") {
                                        _peerSpeedLimitNotice.value = PeerSpeedLimitNotice(
                                            id = nextSpeedNoticeId.getAndIncrement(),
                                            peerDeviceId = event.peerDeviceId,
                                            effectiveBps = event.primaryText.trim().toLongOrNull(),
                                        )
                                    }
                                }
                                "remote_grant_changed" -> {
                                    val allowed = event.primaryText.trim().equals("true", ignoreCase = true)
                                    val detail = runCatching { JSONObject(event.secondaryText.orEmpty()) }.getOrNull()
                                    val localGrant = detail?.optBoolean("local_grant", false) ?: false
                                    if (!localGrant) {
                                        val scopes = mutableSetOf<String>()
                                        val arr = detail?.optJSONArray("scopes")
                                        if (arr is JSONArray) {
                                            for (i in 0 until arr.length()) {
                                                val s = arr.optString(i).trim().lowercase(Locale.ROOT)
                                                if (s.isNotEmpty()) scopes.add(s)
                                            }
                                        }
                                        val grant = PeerRemoteGrant(
                                            allowed = allowed,
                                            scopes = scopes,
                                            sessionActive = detail?.optBoolean("session_active", false) ?: false,
                                        )
                                        _peerRemoteGrants.update { cur -> cur + (event.peerDeviceId to grant) }
                                    }
                                }
                                "peer_connected" -> {
                                    _peerRemoteGrants.update { cur -> cur - event.peerDeviceId }
                                }
                                "peer_disconnected" -> {
                                    _peerRemoteGrants.update { cur -> cur - event.peerDeviceId }
                                }
                                "text_received" -> {
                                    val tooLarge = exceedsUtf8Limit(event.primaryText)
                                    if (event.asClipboard && !tooLarge) {
                                        mainHandler.post {
                                            runCatching {
                                                val cm = appCtx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                                                cm.setPrimaryClip(ClipData.newPlainText("PortalLAN", event.primaryText))
                                            }
                                        }
                                    }
                                    val title = lctx.getString(
                                        if (event.source == "mcp") R.string.notif_recv_text_mcp else R.string.notif_recv_text
                                    )
                                    val preview = event.primaryText.take(120)
                                    val body = if (tooLarge) {
                                        "${lctx.getString(R.string.notif_text_too_large)}\n$preview"
                                    } else {
                                        preview
                                    }
                                    notifyReceived(appCtx, title, body)
                                }
                            }
                        }
                    }

                    val client = PortalLanClient(
                        deviceName = devName,
                        configDir = cfgDir.absolutePath,
                        stagingReceiveDir = stagingDir.absolutePath,
                        preferredTcpPort = 41900u,
                        preferredUdpPort = 41901u,
                        enableUdpDiscovery = true,
                        keystore = AndroidKeystoreVault(appCtx),
                        spaceBridge = AndroidSpaceBridgeImpl(appCtx),
                        eventSink = sink
                    )
                    val savedSpeed = AppSpeedLimitPrefs.load(appCtx)
                    client.setSpeedLimitMode(savedSpeed.kind, savedSpeed.customBps.toULong())
                    client.setSasVerifier(object : SasConfirmCallback {
                        override fun confirmSas(sasCode: String, peerLabel: String): Boolean {
                            val prompt = IncomingSasPrompt(
                                sasCode = sasCode,
                                peerLabel = peerLabel,
                                decision = CompletableDeferred(),
                                expiresAtMillis = System.currentTimeMillis() + 30_000L
                            )
                            if (!_pendingSasPrompt.compareAndSet(null, prompt)) {
                                return false
                            }
                            notifyIncomingSas(appCtx, peerLabel, sasCode)
                            return try {
                                runBlocking {
                                    withTimeoutOrNull(30_000L) { prompt.decision.await() } ?: false
                                }
                            } finally {
                                cancelIncomingSasNotification(appCtx)
                                clearPendingSas(prompt)
                            }
                        }
                    })
                    client.start()
                    if (AppServicePrefs.isLocalMcpEnabled(appCtx)) {
                        runCatching {
                            val info = client.startLocalMcp(DEFAULT_LOCAL_MCP_PORT, emptyList())
                            setMcpState(info.url, info.token)
                        }.onFailure {
                            setMcpState(null, null)
                        }
                    }
                    Thread({
                        runCatching { MediaStorePublisher.cleanupStalePending(appCtx) }
                    }, "portallan-mediastore-cleanup").apply {
                        isDaemon = true
                        start()
                    }
                    sharedClient = client
                    _initError.value = null
                    return client
                } catch (e: Exception) {
                    _initError.value = e.message ?: e.javaClass.simpleName
                    throw e
                }
            }
        }

        /** Persists and applies the local speed preset to the running engine (call from an IO thread). */
        fun applySpeedLimitMode(context: Context, kind: String, customBps: Long) {
            val normalized = AppSpeedLimitPrefs.normalize(kind, customBps)
            val client = ensureClient(context)
            client.setSpeedLimitMode(normalized.kind, normalized.customBps.toULong())
            AppSpeedLimitPrefs.save(context, normalized.kind, normalized.customBps)
        }

        fun probeDiscoveryWithMulticastLock(context: Context): UInt {
            val wm = context.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            val lock = wm.createMulticastLock("PortalLAN_Discovery").apply { setReferenceCounted(false) }
            return try {
                lock.acquire()
                ensureClient(context).probeDiscoveryOnce()
            } finally {
                if (lock.isHeld) lock.release()
            }
        }

        internal fun rankLanInterface(name: String?): Int? {
            val lower = name.orEmpty().lowercase(Locale.ROOT)
            if (lower.isEmpty()) return null
            val excluded = listOf("tun", "tap", "ppp", "rmnet", "ccmni", "p2p", "wg", "tailscale")
            if (excluded.any { lower.startsWith(it) }) return null
            return if (lower.startsWith("wlan") || lower.startsWith("eth")) 0 else 1
        }

        fun localLanIps(): List<String> {
            val preferred = LinkedHashSet<String>()
            val others = LinkedHashSet<String>()
            try {
                val ifaces = NetworkInterface.getNetworkInterfaces()
                while (ifaces.hasMoreElements()) {
                    val iface = ifaces.nextElement()
                    if (!iface.isUp || iface.isLoopback) continue
                    val rank = rankLanInterface(iface.name) ?: continue
                    val addrs = iface.inetAddresses
                    while (addrs.hasMoreElements()) {
                        val a = addrs.nextElement()
                        if (a is Inet4Address && !a.isLoopbackAddress && a.isSiteLocalAddress) {
                            val host = a.hostAddress ?: continue
                            if (rank == 0) preferred.add(host) else others.add(host)
                        }
                    }
                }
            } catch (_: Exception) {
            }
            return (preferred + others).toList()
        }

        private fun ensureChannels(context: Context) {
            val lctx = locCtx(context)
            val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            nm.createNotificationChannel(
                NotificationChannel(
                    CHANNEL_STANDBY,
                    lctx.getString(R.string.channel_standby_name),
                    NotificationManager.IMPORTANCE_LOW
                )
            )
            nm.createNotificationChannel(
                NotificationChannel(
                    CHANNEL_ALERTS,
                    lctx.getString(R.string.channel_alerts_name),
                    NotificationManager.IMPORTANCE_DEFAULT
                )
            )
            nm.createNotificationChannel(
                NotificationChannel(
                    CHANNEL_SAS,
                    lctx.getString(R.string.channel_sas_name),
                    NotificationManager.IMPORTANCE_HIGH
                )
            )
        }

        private fun notifyIncomingSas(context: Context, peerLabel: String, sasCode: String) {
            ensureChannels(context)
            val lctx = locCtx(context)
            val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            val openMain = Intent(context, MainActivity::class.java).apply {
                addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            val pi = PendingIntent.getActivity(
                context,
                NOTIF_ID_SAS,
                openMain,
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
            )
            val notif = NotificationCompat.Builder(context, CHANNEL_SAS)
                .setSmallIcon(android.R.drawable.ic_lock_lock)
                .setContentTitle(lctx.getString(R.string.notif_sas_title))
                .setContentText(lctx.getString(R.string.notif_sas_body, peerLabel, sasCode))
                .setPriority(NotificationCompat.PRIORITY_HIGH)
                .setCategory(NotificationCompat.CATEGORY_CALL)
                .setContentIntent(pi)
                .setTimeoutAfter(30_000L)
                .setAutoCancel(true)
                .build()
            nm.notify(NOTIF_ID_SAS, notif)
        }

        private fun cancelIncomingSasNotification(context: Context) {
            val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            nm.cancel(NOTIF_ID_SAS)
        }

        private fun notifyReceived(
            context: Context,
            title: String,
            body: String,
            contentIntent: Intent? = null
        ) {
            ensureChannels(context)
            val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            val fallbackIntent = Intent(context, MainActivity::class.java).apply {
                addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
            }
            val pi = PendingIntent.getActivity(
                context,
                nextNotifId.getAndIncrement(),
                contentIntent ?: fallbackIntent,
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
            )
            val notif = NotificationCompat.Builder(context, CHANNEL_ALERTS)
                .setSmallIcon(android.R.drawable.stat_sys_download_done)
                .setContentTitle(title)
                .setContentText(body)
                .setStyle(NotificationCompat.BigTextStyle().bigText(body))
                .setContentIntent(pi)
                .setAutoCancel(true)
                .build()
            nm.notify(nextNotifId.getAndIncrement(), notif)
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        synchronized(serviceLock) {
            destroyed = false
            activeTransfers = 0
            latestStartId = 0
            standbyStartId = 0
        }
        AppLocales.load(this)
        ensureChannels(this)
    }

    override fun onDestroy() {
        synchronized(serviceLock) {
            destroyed = true
            activeTransfers = 0
            standbyEnabled = false
            _standbyState.value = false
        }
        wakeRenewJob?.cancel()
        wakeRenewJob = null
        scope.cancel()
        synchronized(lockGuard) {
            activeLockHolders = 0
            wifiLock?.let { if (it.isHeld) it.release() }
            wifiLock = null
            wakeLock?.let { if (it.isHeld) it.release() }
            wakeLock = null
        }
        super.onDestroy()
    }

    override fun onTimeout(startId: Int, fgsType: Int) {
        wakeRenewJob?.cancel()
        wakeRenewJob = null
        synchronized(lockGuard) {
            activeLockHolders = 0
            wifiLock?.let { if (it.isHeld) it.release() }
            wifiLock = null
            wakeLock?.let { if (it.isHeld) it.release() }
            wakeLock = null
        }
        synchronized(serviceLock) {
            standbyEnabled = false
            _standbyState.value = false
            activeTransfers = 0
            destroyed = true
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelfResult(latestStartId.coerceAtLeast(startId))
        }
    }

    private fun restoreOrStopIfIdleLocked() {
        if (!destroyed && activeTransfers == 0) {
            if (standbyEnabled) {
                startForegroundCompat(
                    locCtx(this).getString(R.string.notif_standby_text),
                    showProgress = false
                )
            } else {
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelfResult(latestStartId)
            }
        }
    }

    private fun finishTransferAndMaybeStop(startId: Int) {
        synchronized(serviceLock) {
            activeTransfers = (activeTransfers - 1).coerceAtLeast(0)
            if (!destroyed && activeTransfers == 0) {
                if (standbyEnabled) {
                    startForegroundCompat(
                        locCtx(this).getString(R.string.notif_standby_text),
                        showProgress = false
                    )
                } else {
                    stopForeground(STOP_FOREGROUND_REMOVE)
                    stopSelfResult(latestStartId.coerceAtLeast(startId))
                }
            }
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val lctx = locCtx(this)
        ensureChannels(this)

        when (intent?.action) {
            ACTION_STOP -> {
                synchronized(serviceLock) {
                    if (startId > latestStartId) {
                        latestStartId = startId
                    }
                    standbyEnabled = false
                    _standbyState.value = false
                }
                synchronized(serviceLock) {
                    if (!destroyed && activeTransfers == 0 && !standbyEnabled) {
                        stopForeground(STOP_FOREGROUND_REMOVE)
                        stopSelfResult(latestStartId)
                    }
                }
                return START_NOT_STICKY
            }
            ACTION_SEND_TEXT -> {
                val peerId = intent.getStringExtra(EXTRA_PEER_ID)
                val sharedText = intent.getStringExtra(EXTRA_TEXT)
                if (peerId.isNullOrBlank() || sharedText.isNullOrEmpty()) {
                    synchronized(serviceLock) {
                        if (startId > latestStartId) latestStartId = startId
                        if (!destroyed) {
                            startForegroundCompat(lctx.getString(R.string.notif_preparing), showProgress = false)
                            restoreOrStopIfIdleLocked()
                        }
                    }
                    return START_NOT_STICKY
                }
                if (exceedsUtf8Limit(sharedText)) {
                    synchronized(serviceLock) {
                        if (startId > latestStartId) latestStartId = startId
                        if (!destroyed) {
                            startForegroundCompat(lctx.getString(R.string.notif_preparing), showProgress = false)
                            restoreOrStopIfIdleLocked()
                        }
                    }
                    notifyReceived(
                        this,
                        lctx.getString(R.string.notif_send_failed),
                        lctx.getString(R.string.notif_text_too_large)
                    )
                    return START_NOT_STICKY
                }
                val accepted = synchronized(serviceLock) {
                    if (startId > latestStartId) latestStartId = startId
                    if (destroyed) {
                        false
                    } else {
                        activeTransfers++
                        startForegroundCompat(lctx.getString(R.string.notif_sending_text), showProgress = true)
                        true
                    }
                }
                if (!accepted) return START_NOT_STICKY
                scope.launch {
                    acquireTransferLocks()
                    try {
                        val client = ensureClient(this@PortalLanService)
                        runCatching { client.connectPaired(peerId, null) }
                        val sendRes = runCatching {
                            client.sendText(peerId, sharedText, true, "user")
                        }
                        val doneCtx = locCtx(this@PortalLanService)
                        sendRes.fold(
                            onSuccess = { ok ->
                                if (ok) {
                                    notifyReceived(
                                        this@PortalLanService,
                                        doneCtx.getString(R.string.notif_text_sent),
                                        sharedText.take(120)
                                    )
                                } else {
                                    notifyReceived(
                                        this@PortalLanService,
                                        doneCtx.getString(R.string.notif_send_failed),
                                        doneCtx.getString(R.string.notif_send_offline)
                                    )
                                }
                            },
                            onFailure = { err ->
                                notifyReceived(
                                    this@PortalLanService,
                                    doneCtx.getString(R.string.notif_send_failed),
                                    rawErrorMessage(doneCtx, err)
                                )
                            }
                        )
                    } catch (e: Exception) {
                        val errCtx = locCtx(this@PortalLanService)
                        notifyReceived(
                            this@PortalLanService,
                            errCtx.getString(R.string.notif_send_failed),
                            rawErrorMessage(errCtx, e)
                        )
                    } finally {
                        releaseTransferLocks()
                        finishTransferAndMaybeStop(startId)
                    }
                }
                return START_NOT_STICKY
            }
            ACTION_SEND_URIS -> {
                val peerId = intent.getStringExtra(EXTRA_PEER_ID)
                val dest = intent.getStringExtra(EXTRA_DEST) ?: "default"
                @Suppress("DEPRECATION")
                val uris = intent.getParcelableArrayListExtra<Uri>(EXTRA_URIS) ?: arrayListOf()
                if (peerId.isNullOrBlank() || uris.isEmpty()) {
                    synchronized(serviceLock) {
                        if (startId > latestStartId) latestStartId = startId
                        if (!destroyed) {
                            startForegroundCompat(lctx.getString(R.string.notif_preparing), showProgress = false)
                            restoreOrStopIfIdleLocked()
                        }
                    }
                    return START_NOT_STICKY
                }

                val accepted = synchronized(serviceLock) {
                    if (startId > latestStartId) latestStartId = startId
                    if (destroyed) {
                        false
                    } else {
                        activeTransfers++
                        startForegroundCompat(
                            lctx.getString(R.string.notif_sending_count, uris.size),
                            showProgress = true
                        )
                        true
                    }
                }
                if (!accepted) return START_NOT_STICKY
                scope.launch {
                    acquireTransferLocks()
                    try {
                        val client = ensureClient(this@PortalLanService)
                        val connected = runCatching { client.connectPaired(peerId, null) }
                        if (connected.isFailure) {
                            val errCtx = locCtx(this@PortalLanService)
                            notifyReceived(
                                this@PortalLanService,
                                errCtx.getString(R.string.notif_send_failed),
                                rawErrorMessage(errCtx, connected.exceptionOrNull())
                            )
                            return@launch
                        }
                        var ok = 0
                        var failed = 0
                        var cancelled = 0
                        var lastError: String? = null
                        for ((idx, uri) in uris.withIndex()) {
                            if (ContentUriStream.isDisallowedAppPrivateUri(this@PortalLanService, uri)) {
                                val errCtx = locCtx(this@PortalLanService)
                                failed++
                                lastError = errCtx.getString(R.string.toast_private_uri_blocked)
                                continue
                            }
                            val meta = ContentUriStream.queryMeta(this@PortalLanService, uri)
                            updateNotification(
                                locCtx(this@PortalLanService).getString(
                                    R.string.notif_sending_progress,
                                    idx + 1,
                                    uris.size,
                                    meta.displayName
                                ),
                                showProgress = true
                            )
                            try {
                                val r = ContentUriStream.sendUri(this@PortalLanService, client, peerId, uri, dest)
                                val cOk = r.completedCount.toInt()
                                val cFail = r.failedCount.toInt()
                                val cCancel = r.cancelledCount.toInt()
                                ok += cOk
                                failed += cFail
                                cancelled += cCancel
                                if (cFail > 0 || cCancel > 0 || cOk == 0) {
                                    val errCtx = locCtx(this@PortalLanService)
                                    val reason = r.message.takeIf { it.isNotBlank() }
                                        ?: errCtx.getString(R.string.notif_error_generic)
                                    lastError = "${meta.displayName}: $reason"
                                }
                            } catch (e: Exception) {
                                val errCtx = locCtx(this@PortalLanService)
                                failed++
                                lastError = "${meta.displayName}: ${rawErrorMessage(errCtx, e)}"
                            }
                        }
                        val doneCtx = locCtx(this@PortalLanService)
                        val total = uris.size
                        when {
                            failed == 0 && cancelled == 0 && ok >= total -> {
                                notifyReceived(
                                    this@PortalLanService,
                                    doneCtx.getString(R.string.notif_send_done, ok, total),
                                    doneCtx.getString(
                                        if (dest == "agent_inbox") R.string.notif_send_done_inbox else R.string.notif_send_done_default
                                    )
                                )
                            }
                            ok > 0 -> {
                                val counts = doneCtx.getString(R.string.notif_send_partial_counts, failed, cancelled)
                                val body = if (!lastError.isNullOrBlank()) "$counts · $lastError" else counts
                                notifyReceived(
                                    this@PortalLanService,
                                    doneCtx.getString(R.string.notif_send_partial, ok, total),
                                    body
                                )
                            }
                            cancelled > 0 && failed == 0 -> {
                                notifyReceived(
                                    this@PortalLanService,
                                    doneCtx.getString(R.string.notif_send_cancelled, cancelled, total),
                                    lastError ?: doneCtx.getString(R.string.notif_error_generic)
                                )
                            }
                            else -> {
                                notifyReceived(
                                    this@PortalLanService,
                                    doneCtx.getString(R.string.notif_send_failed),
                                    lastError ?: doneCtx.getString(R.string.notif_error_generic)
                                )
                            }
                        }
                    } catch (e: Exception) {
                        val errCtx = locCtx(this@PortalLanService)
                        notifyReceived(
                            this@PortalLanService,
                            errCtx.getString(R.string.notif_send_failed),
                            rawErrorMessage(errCtx, e)
                        )
                    } finally {
                        releaseTransferLocks()
                        finishTransferAndMaybeStop(startId)
                    }
                }
                return START_NOT_STICKY
            }
            else -> {
                if (intent?.action == null && !AppServicePrefs.isStandbyEnabled(this)) {
                    synchronized(serviceLock) {
                        if (startId > latestStartId) latestStartId = startId
                        if (!destroyed && activeTransfers == 0 && !standbyEnabled) {
                            stopSelfResult(latestStartId)
                        }
                    }
                    return START_NOT_STICKY
                }
                val accepted = synchronized(serviceLock) {
                    if (startId > latestStartId) latestStartId = startId
                    if (destroyed) {
                        false
                    } else {
                        standbyStartId = startId
                        standbyEnabled = true
                        _standbyState.value = true
                        // Always enter foreground immediately before async Rust/Keystore initialization.
                        startForegroundCompat(lctx.getString(R.string.notif_standby_text), showProgress = false)
                        true
                    }
                }
                if (!accepted) return START_NOT_STICKY
                scope.launch {
                    runCatching { ensureClient(this@PortalLanService) }
                        .onFailure { err ->
                            val errCtx = locCtx(this@PortalLanService)
                            notifyReceived(
                                this@PortalLanService,
                                errCtx.getString(R.string.init_error_title),
                                err.message ?: errCtx.getString(R.string.toast_unknown_error)
                            )
                            synchronized(serviceLock) {
                                if (standbyStartId == startId) {
                                    standbyEnabled = false
                                    _standbyState.value = false
                                }
                                if (!destroyed && activeTransfers == 0 && !standbyEnabled) {
                                    stopForeground(STOP_FOREGROUND_REMOVE)
                                    stopSelfResult(latestStartId)
                                }
                            }
                        }
                }
                return START_STICKY
            }
        }
    }

    private fun buildForegroundNotification(text: String, showProgress: Boolean): Notification {
        val pi = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java).apply {
                addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
            },
            PendingIntent.FLAG_IMMUTABLE
        )
        return NotificationCompat.Builder(this, CHANNEL_STANDBY)
            .setSmallIcon(
                if (showProgress) android.R.drawable.stat_sys_upload
                else android.R.drawable.stat_notify_sync_noanim
            )
            .setContentTitle("PortalLAN")
            .setContentText(text)
            .setContentIntent(pi)
            .setOngoing(true)
            .setProgress(0, 0, showProgress)
            .build()
    }

    private fun updateNotification(text: String, showProgress: Boolean) {
        synchronized(serviceLock) {
            if (destroyed) return
            val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            nm.notify(NOTIF_ID_STANDBY, buildForegroundNotification(text, showProgress))
        }
    }

    private fun startForegroundCompat(text: String, showProgress: Boolean) {
        val notif = buildForegroundNotification(text, showProgress)
        // Always stay on connectedDevice on API 34+ to avoid Android 15 dataSync 6h/24h timeout caps.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            startForeground(NOTIF_ID_STANDBY, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
        } else {
            startForeground(NOTIF_ID_STANDBY, notif)
        }
    }

    private fun acquireTransferLocks() {
        synchronized(lockGuard) {
            activeLockHolders++
            if (activeLockHolders > 1) return
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                WifiManager.WIFI_MODE_FULL_LOW_LATENCY
            } else {
                @Suppress("DEPRECATION")
                WifiManager.WIFI_MODE_FULL_HIGH_PERF
            }
            wifiLock = wm.createWifiLock(mode, "PortalLAN_Transfer").apply {
                setReferenceCounted(false)
                acquire()
            }
            val pm = applicationContext.getSystemService(Context.POWER_SERVICE) as PowerManager
            val wl = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "PortalLAN:Transfer").apply {
                setReferenceCounted(false)
                acquire(WAKE_LOCK_TIMEOUT_MS)
            }
            wakeLock = wl
            wakeRenewJob?.cancel()
            wakeRenewJob = scope.launch {
                while (isActive) {
                    delay(WAKE_LOCK_RENEW_MS)
                    synchronized(lockGuard) {
                        if (activeLockHolders <= 0) return@launch
                        wakeLock?.acquire(WAKE_LOCK_TIMEOUT_MS)
                    }
                }
            }
        }
    }

    private fun releaseTransferLocks() {
        synchronized(lockGuard) {
            if (activeLockHolders > 0) activeLockHolders--
            if (activeLockHolders > 0) return
            wakeRenewJob?.cancel()
            wakeRenewJob = null
            wifiLock?.let { if (it.isHeld) it.release() }
            wifiLock = null
            wakeLock?.let { if (it.isHeld) it.release() }
            wakeLock = null
        }
    }
}
