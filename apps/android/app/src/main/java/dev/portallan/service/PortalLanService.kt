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
import android.os.IBinder
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import dev.portallan.ffi.AndroidEventSink
import dev.portallan.ffi.FfiEvent
import dev.portallan.ffi.PortalLanClient
import dev.portallan.io.AndroidSpaceBridgeImpl
import dev.portallan.io.ContentUriStream
import dev.portallan.io.MediaStorePublisher
import dev.portallan.security.AndroidKeystoreVault
import dev.portallan.ui.MainActivity
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import java.io.File
import java.net.Inet4Address
import java.net.NetworkInterface

/**
 * Owns the singleton Rust `PortalLanClient` engine.
 * - Standby mode uses `connectedDevice` foreground service type (avoids Android 15 `dataSync` 6h/24h cap).
 * - Acquires `WifiLock` + `PARTIAL_WAKE_LOCK` strictly during active transfers, releasing immediately after.
 * - Acquires `MulticastLock` strictly during active stealth discovery probes.
 */
class PortalLanService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private var wifiLock: WifiManager.WifiLock? = null
    private var wakeLock: PowerManager.WakeLock? = null

    companion object {
        const val CHANNEL_STANDBY = "portallan_standby"
        const val CHANNEL_ALERTS = "portallan_alerts"
        const val NOTIF_ID_STANDBY = 1001

        const val ACTION_START_STANDBY = "dev.portallan.action.START_STANDBY"
        const val ACTION_STOP = "dev.portallan.action.STOP"
        const val ACTION_SEND_URIS = "dev.portallan.action.SEND_URIS"
        const val EXTRA_PEER_ID = "peer_id"
        const val EXTRA_DEST = "destination"
        const val EXTRA_URIS = "uris"

        @Volatile
        var sharedClient: PortalLanClient? = null
            private set

        @Volatile
        var standbyEnabled: Boolean = false

        @Volatile
        var localMcpUrl: String? = null

        @Volatile
        var localMcpToken: String? = null

        fun ensureClient(context: Context): PortalLanClient {
            sharedClient?.let { return it }
            synchronized(this) {
                sharedClient?.let { return it }
                val appCtx = context.applicationContext
                val cfgDir = File(appCtx.noBackupFilesDir, "portallan-cfg").apply { mkdirs() }
                val stagingDir = File(appCtx.noBackupFilesDir, "portallan-staging").apply { mkdirs() }
                val devName = "${Build.MANUFACTURER} ${Build.MODEL}".trim().ifEmpty { "Android" }

                val sink = object : AndroidEventSink {
                    override fun onEvent(event: FfiEvent) {
                        when (event.kind) {
                            "file_received" -> {
                                val displayName = event.secondaryText ?: "file"
                                val published = MediaStorePublisher.publish(
                                    appCtx,
                                    event.primaryText,
                                    displayName,
                                    event.destination
                                )
                                notifyReceived(
                                    appCtx,
                                    if (event.source == "mcp") "[MCP] 已接收文件" else "已接收文件",
                                    "$displayName → ${if (event.destination == "agent_inbox") "agent-inbox" else "PortalLAN"} ($published)"
                                )
                            }
                            "text_received" -> {
                                if (event.asClipboard) {
                                    val cm = appCtx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                                    cm.setPrimaryClip(ClipData.newPlainText("PortalLAN", event.primaryText))
                                }
                                notifyReceived(
                                    appCtx,
                                    if (event.source == "mcp") "[MCP] 收到文本" else "收到文本",
                                    event.primaryText.take(120)
                                )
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
                client.start()
                sharedClient = client
                return client
            }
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

        fun localLanIps(): List<String> {
            val ips = mutableListOf<String>()
            try {
                val ifaces = NetworkInterface.getNetworkInterfaces()
                while (ifaces.hasMoreElements()) {
                    val iface = ifaces.nextElement()
                    if (!iface.isUp || iface.isLoopback) continue
                    val addrs = iface.inetAddresses
                    while (addrs.hasMoreElements()) {
                        val a = addrs.nextElement()
                        if (a is Inet4Address && !a.isLoopbackAddress && a.isSiteLocalAddress) {
                            a.hostAddress?.let { ips.add(it) }
                        }
                    }
                }
            } catch (_: Exception) {
            }
            return ips
        }

        private fun ensureChannels(context: Context) {
            val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            if (nm.getNotificationChannel(CHANNEL_STANDBY) == null) {
                nm.createNotificationChannel(
                    NotificationChannel(CHANNEL_STANDBY, "常驻待命", NotificationManager.IMPORTANCE_LOW)
                )
            }
            if (nm.getNotificationChannel(CHANNEL_ALERTS) == null) {
                nm.createNotificationChannel(
                    NotificationChannel(CHANNEL_ALERTS, "传输通知", NotificationManager.IMPORTANCE_DEFAULT)
                )
            }
        }

        private fun notifyReceived(context: Context, title: String, body: String) {
            ensureChannels(context)
            val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            val notif = NotificationCompat.Builder(context, CHANNEL_ALERTS)
                .setSmallIcon(android.R.drawable.stat_sys_download_done)
                .setContentTitle(title)
                .setContentText(body)
                .setAutoCancel(true)
                .build()
            nm.notify((System.currentTimeMillis() and 0x7FFF).toInt(), notif)
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        ensureChannels(this)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                standbyEnabled = false
                sharedClient?.stopLocalMcp()
                localMcpUrl = null
                localMcpToken = null
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_SEND_URIS -> {
                val peerId = intent.getStringExtra(EXTRA_PEER_ID) ?: return START_NOT_STICKY
                val dest = intent.getStringExtra(EXTRA_DEST) ?: "default"
                @Suppress("DEPRECATION")
                val uris = intent.getParcelableArrayListExtra<Uri>(EXTRA_URIS) ?: arrayListOf()
                startForegroundCompat(
                    "正在发送 ${uris.size} 个文件…",
                    isActiveTransfer = true
                )
                scope.launch {
                    acquireTransferLocks()
                    try {
                        val client = ensureClient(this@PortalLanService)
                        try {
                            client.connectPaired(peerId, null)
                        } catch (_: Exception) {
                        }
                        var ok = 0
                        for (uri in uris) {
                            try {
                                val r = ContentUriStream.sendUri(this@PortalLanService, client, peerId, uri, dest)
                                ok += r.completedCount.toInt()
                            } catch (e: Exception) {
                                notifyReceived(this@PortalLanService, "发送失败", e.message ?: "error")
                            }
                        }
                        notifyReceived(
                            this@PortalLanService,
                            "发送完成 ($ok/${uris.size})",
                            if (dest == "agent_inbox") "已投递至 PC agent-inbox" else "已送达目标设备"
                        )
                    } finally {
                        releaseTransferLocks()
                        if (standbyEnabled) {
                            startForegroundCompat("常驻待命 · 监听已配对设备", isActiveTransfer = false)
                        } else {
                            stopForeground(STOP_FOREGROUND_REMOVE)
                            stopSelf()
                        }
                    }
                }
                return START_NOT_STICKY
            }
            else -> {
                standbyEnabled = true
                ensureClient(this)
                startForegroundCompat("常驻待命 · 监听已配对设备", isActiveTransfer = false)
                return START_STICKY
            }
        }
    }

    private fun startForegroundCompat(text: String, isActiveTransfer: Boolean) {
        val pi = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE
        )
        val notif: Notification = NotificationCompat.Builder(this, CHANNEL_STANDBY)
            .setSmallIcon(android.R.drawable.stat_notify_sync_noanim)
            .setContentTitle("PortalLAN")
            .setContentText(text)
            .setContentIntent(pi)
            .setOngoing(true)
            .build()

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            val fgsType = if (isActiveTransfer && Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC
            } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
            } else {
                0
            }
            if (fgsType != 0) {
                startForeground(NOTIF_ID_STANDBY, notif, fgsType)
            } else {
                startForeground(NOTIF_ID_STANDBY, notif)
            }
        } else {
            startForeground(NOTIF_ID_STANDBY, notif)
        }
    }

    private fun acquireTransferLocks() {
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
        wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "PortalLAN:Transfer").apply {
            setReferenceCounted(false)
            acquire(10 * 60 * 1000L)
        }
    }

    private fun releaseTransferLocks() {
        wifiLock?.let { if (it.isHeld) it.release() }
        wifiLock = null
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
    }
}
