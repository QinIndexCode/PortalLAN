package dev.portallan.io

import android.content.Context
import android.os.StatFs
import android.os.storage.StorageManager
import dev.portallan.ffi.AndroidSpaceBridge
import dev.portallan.ffi.FfiSpaceInfo
import java.io.File

/**
 * Queries real available storage bytes on Android via `StorageManager.getAllocatableBytes`,
 * falling back to `StatFs.availableBytes`.
 */
class AndroidSpaceBridgeImpl(private val context: Context) : AndroidSpaceBridge {
    override fun querySpace(path: String): FfiSpaceInfo {
        val target = File(path).let { if (it.exists()) it else context.filesDir }
        val stat = StatFs(target.absolutePath)
        val total = stat.totalBytes
        var available = stat.availableBytes

        try {
            val sm = context.getSystemService(Context.STORAGE_SERVICE) as StorageManager
            val uuid = sm.getUuidForPath(target)
            available = sm.getAllocatableBytes(uuid).coerceAtLeast(available)
        } catch (_: Exception) {
            // Fall back cleanly to StatFs.availableBytes.
        }

        return FfiSpaceInfo(
            volumeKey = "android-internal",
            totalBytes = total.toULong(),
            availableBytes = available.toULong(),
            isSystemVolume = true
        )
    }
}
