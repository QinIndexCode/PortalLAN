package dev.portallan.io

import android.content.ContentValues
import android.content.Context
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import java.io.File

/**
 * Atomically publishes a BLAKE3-verified staged file from app-private storage into
 * `MediaStore.Downloads` (`Download/PortalLAN/` or `Download/PortalLAN/agent-inbox/`)
 * using `IS_PENDING = 1 -> 0` so no `MANAGE_EXTERNAL_STORAGE` permission is needed.
 */
object MediaStorePublisher {
    fun publish(
        context: Context,
        stagingPath: String,
        displayName: String,
        destination: String
    ): String {
        val src = File(stagingPath)
        if (!src.exists()) return stagingPath

        val subFolder = if (destination == "agent_inbox") {
            "PortalLAN/agent-inbox"
        } else {
            "PortalLAN"
        }

        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            val destDir = File(
                Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS),
                subFolder
            )
            destDir.mkdirs()
            val out = uniqueFile(destDir, displayName)
            src.copyTo(out, overwrite = false)
            src.delete()
            return out.absolutePath
        }

        val resolver = context.contentResolver
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, displayName)
            put(MediaStore.Downloads.RELATIVE_PATH, "${Environment.DIRECTORY_DOWNLOADS}/$subFolder")
            put(MediaStore.Downloads.IS_PENDING, 1)
        }
        val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: return stagingPath

        try {
            resolver.openOutputStream(uri)?.use { out ->
                src.inputStream().use { inp ->
                    inp.copyTo(out, bufferSize = 64 * 1024)
                }
            }
            val done = ContentValues().apply {
                put(MediaStore.Downloads.IS_PENDING, 0)
            }
            resolver.update(uri, done, null, null)
            src.delete()
            return uri.toString()
        } catch (_: Exception) {
            resolver.delete(uri, null, null)
            return stagingPath
        }
    }

    private fun uniqueFile(dir: File, name: String): File {
        var f = File(dir, name)
        if (!f.exists()) return f
        val dot = name.lastIndexOf('.')
        val stem = if (dot > 0) name.substring(0, dot) else name
        val ext = if (dot > 0) name.substring(dot) else ""
        for (i in 1..9999) {
            f = File(dir, "$stem ($i)$ext")
            if (!f.exists()) return f
        }
        return f
    }
}
