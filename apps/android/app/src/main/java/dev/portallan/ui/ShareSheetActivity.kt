package dev.portallan.ui

import android.content.ClipData
import android.content.Intent
import android.graphics.Color as AndroidColor
import android.net.Uri
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Laptop
import androidx.compose.material.icons.outlined.SmartToy
import androidx.compose.material.icons.outlined.Smartphone
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import dev.portallan.R
import dev.portallan.ffi.FfiDeviceInfo
import dev.portallan.i18n.AppLocales
import dev.portallan.i18n.ProvidePortalLocale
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

        val uris = extractUris(intent)
        if (uris.isEmpty()) {
            finish()
            return
        }

        AppLocales.load(this)
        setContent {
            ProvidePortalLocale {
                PortalTheme(dark = isSystemInDarkTheme()) {
                    ShareBottomSheet(
                    uriCount = uris.size,
                    onDismiss = { finish() },
                    onSelectTarget = { peerId, dest ->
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
                        ContextCompat.startForegroundService(this, svc)
                        finish()
                    }
                )
            }
        }
        }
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
    onDismiss: () -> Unit,
    onSelectTarget: (peerId: String, destination: String) -> Unit
) {
    val ctx = LocalContext.current
    val p = LocalPortalPalette.current
    var devices by remember { mutableStateOf<List<FfiDeviceInfo>>(emptyList()) }

    LaunchedEffect(Unit) {
        devices = withContext(Dispatchers.IO) {
            runCatching { PortalLanService.ensureClient(ctx).listPairedDevices() }.getOrDefault(emptyList())
        }
    }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .clickable(onClick = onDismiss),
        contentAlignment = Alignment.BottomCenter
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(topStart = 20.dp, topEnd = 20.dp))
                .border(1.dp, p.borderStrong, RoundedCornerShape(topStart = 20.dp, topEnd = 20.dp))
                .background(p.surface)
                .clickable(enabled = false) {}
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
                    Text(stringResource(R.string.sheet_count, uriCount), style = monoStyle(11f, p.inkSecondary))
                }
            }

            // Pinned quick target -> PC Agent Inbox
            devices.firstOrNull { it.agentSendAllowed }?.let { firstPc ->
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(12.dp))
                        .border(1.dp, p.ledMcp.copy(alpha = 0.65f), RoundedCornerShape(12.dp))
                        .background(p.ledMcpSoft)
                        .clickable { onSelectTarget(firstPc.deviceId, "agent_inbox") }
                        .padding(horizontal = 14.dp, vertical = 12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp)
                ) {
                    Box(
                        modifier = Modifier
                            .size(36.dp)
                            .clip(RoundedCornerShape(9.dp))
                            .background(p.surface)
                            .border(1.dp, p.ledMcp.copy(alpha = 0.4f), RoundedCornerShape(9.dp)),
                        contentAlignment = Alignment.Center
                    ) {
                        Icon(Icons.Outlined.SmartToy, null, tint = p.ledMcp, modifier = Modifier.size(18.dp))
                    }
                    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(
                            stringResource(R.string.sheet_inbox_title, firstPc.alias),
                            color = p.inkPrimary,
                            fontSize = 13.5.sp,
                            fontWeight = FontWeight.SemiBold
                        )
                        Text(stringResource(R.string.sheet_inbox_subtitle), style = monoStyle(10.5f, p.inkSecondary))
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
                            modifier = Modifier.weight(1f)
                        )
                        Text(dev.shortFingerprint, style = monoStyle(11f, p.inkTertiary))
                    }
                }
            }
            Spacer(Modifier.height(6.dp))
        }
    }
}
