package dev.portallan.io

import android.content.ContentUris
import android.content.ContentValues
import android.content.Context
import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.provider.MediaStore
import android.webkit.MimeTypeMap
import java.io.File
import java.io.IOException
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap

data class PublishResult(
    val ok: Boolean,
    val displayLocation: String,
    val uri: Uri?,
    val mimeType: String,
    val displayName: String,
    val error: String? = null
)

/**
 * Atomically publishes a BLAKE3-verified staged file from app-private storage into
 * `MediaStore.Downloads` (`Download/PortalLAN/` or `Download/PortalLAN/agent-inbox/`)
 * using `IS_PENDING = 1 -> 0` so no `MANAGE_EXTERNAL_STORAGE` permission is needed.
 */
object MediaStorePublisher {
    private val activePendingUris = ConcurrentHashMap.newKeySet<Uri>()

    private fun inferMimeType(name: String): String {
        val ext = name.substringAfterLast('.', "").lowercase()
        if (ext.isEmpty()) return "application/octet-stream"
        return MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext)
            ?: "application/octet-stream"
    }

    private fun sanitizeDisplayName(name: String): String {
        val clean = name.replace('\\', '/').substringAfterLast('/').trim()
        return if (clean.isEmpty() || clean == "." || clean == "..") "received_file" else clean
    }

    fun cleanupStalePending(context: Context) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return
        val resolver = context.contentResolver
        val cutoffSecs = (System.currentTimeMillis() / 1000L) - 300L
        val projection = arrayOf(
            MediaStore.Downloads._ID,
            MediaStore.Downloads.DATE_ADDED,
            MediaStore.Downloads.RELATIVE_PATH,
            MediaStore.Downloads.IS_PENDING
        )
        try {
            val cursor = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val args = Bundle().apply {
                    putInt(MediaStore.QUERY_ARG_MATCH_PENDING, MediaStore.MATCH_ONLY)
                    putString(
                        android.content.ContentResolver.QUERY_ARG_SQL_SELECTION,
                        "${MediaStore.Downloads.RELATIVE_PATH} LIKE ?"
                    )
                    putStringArray(
                        android.content.ContentResolver.QUERY_ARG_SQL_SELECTION_ARGS,
                        arrayOf("${Environment.DIRECTORY_DOWNLOADS}/PortalLAN/%")
                    )
                }
                resolver.query(MediaStore.Downloads.EXTERNAL_CONTENT_URI, projection, args, null)
            } else {
                @Suppress("DEPRECATION")
                val queryUri = MediaStore.setIncludePending(MediaStore.Downloads.EXTERNAL_CONTENT_URI)
                resolver.query(
                    queryUri,
                    projection,
                    "${MediaStore.Downloads.IS_PENDING} = 1 AND ${MediaStore.Downloads.RELATIVE_PATH} LIKE ?",
                    arrayOf("${Environment.DIRECTORY_DOWNLOADS}/PortalLAN/%"),
                    null
                )
            }
            cursor?.use { c ->
                val idIdx = c.getColumnIndex(MediaStore.Downloads._ID)
                val dateIdx = c.getColumnIndex(MediaStore.Downloads.DATE_ADDED)
                while (c.moveToNext()) {
                    if (idIdx < 0) continue
                    val id = c.getLong(idIdx)
                    val added = if (dateIdx >= 0 && !c.isNull(dateIdx)) c.getLong(dateIdx) else 0L
                    val uri = ContentUris.withAppendedId(MediaStore.Downloads.EXTERNAL_CONTENT_URI, id)
                    if (!activePendingUris.contains(uri) && added in 1 until cutoffSecs) {
                        runCatching { resolver.delete(uri, null, null) }
                    }
                }
            }
        } catch (_: Exception) {
            // Best-effort cleanup of stale pending rows left by prior process death.
        }
    }

    fun publish(
        context: Context,
        stagingPath: String,
        displayName: String,
        destination: String
    ): PublishResult {
        val safeName = sanitizeDisplayName(displayName)
        val mimeType = inferMimeType(safeName)
        val src = File(stagingPath)
        val isAgentInbox = destination == "agent_inbox"
        val subFolder = if (isAgentInbox) {
            "PortalLAN/agent-inbox"
        } else {
            "PortalLAN"
        }
        val folderLabel = "${Environment.DIRECTORY_DOWNLOADS}/$subFolder"

        if (!src.exists()) {
            return PublishResult(
                ok = false,
                displayLocation = stagingPath,
                uri = null,
                mimeType = mimeType,
                displayName = safeName,
                error = "Staging file missing"
            )
        }

        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            return try {
                val destDir = File(
                    Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS),
                    subFolder
                )
                if (!destDir.exists() && !destDir.mkdirs()) {
                    throw IOException("Cannot create download directory: $destDir")
                }
                val out = uniqueFile(destDir, safeName)
                src.inputStream().use { inp ->
                    out.outputStream().use { fout ->
                        inp.copyTo(fout, bufferSize = 64 * 1024)
                        fout.flush()
                    }
                }
                // Keep agent-inbox staged copy intact so on-device MCP can read it.
                if (!isAgentInbox) {
                    src.delete()
                }
                runCatching {
                    MediaScannerConnection.scanFile(
                        context,
                        arrayOf(out.absolutePath),
                        arrayOf(mimeType),
                        null
                    )
                }
                PublishResult(
                    ok = true,
                    displayLocation = "$folderLabel/${out.name}",
                    uri = null,
                    mimeType = mimeType,
                    displayName = out.name
                )
            } catch (e: Exception) {
                PublishResult(
                    ok = false,
                    displayLocation = stagingPath,
                    uri = null,
                    mimeType = mimeType,
                    displayName = safeName,
                    error = e.message ?: e.javaClass.simpleName
                )
            }
        }

        val resolver = context.contentResolver
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, safeName)
            put(MediaStore.Downloads.MIME_TYPE, mimeType)
            put(MediaStore.Downloads.RELATIVE_PATH, folderLabel)
            put(MediaStore.Downloads.IS_PENDING, 1)
        }
        val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: return PublishResult(
                ok = false,
                displayLocation = stagingPath,
                uri = null,
                mimeType = mimeType,
                displayName = safeName,
                error = "MediaStore insert failed"
            )

        activePendingUris.add(uri)
        try {
            val out = resolver.openOutputStream(uri)
                ?: throw IOException("MediaStore openOutputStream returned null")
            out.use { stream ->
                src.inputStream().use { inp ->
                    inp.copyTo(stream, bufferSize = 64 * 1024)
                }
                stream.flush()
            }
            val done = ContentValues().apply {
                put(MediaStore.Downloads.IS_PENDING, 0)
            }
            val updated = resolver.update(uri, done, null, null)
            if (updated <= 0) {
                throw IOException("MediaStore failed to clear IS_PENDING")
            }
            val actualName = runCatching {
                resolver.query(
                    uri,
                    arrayOf(MediaStore.Downloads.DISPLAY_NAME),
                    null,
                    null,
                    null
                )?.use { c ->
                    if (c.moveToFirst()) {
                        val idx = c.getColumnIndex(MediaStore.Downloads.DISPLAY_NAME)
                        if (idx >= 0 && !c.isNull(idx)) {
                            c.getString(idx)?.takeIf { it.isNotBlank() }
                        } else {
                            null
                        }
                    } else {
                        null
                    }
                }
            }.getOrNull() ?: safeName
            // Keep agent-inbox staged copy intact so on-device MCP can read it.
            if (!isAgentInbox) {
                src.delete()
            }
            return PublishResult(
                ok = true,
                displayLocation = "$folderLabel/$actualName",
                uri = uri,
                mimeType = mimeType,
                displayName = actualName
            )
        } catch (e: Exception) {
            runCatching { resolver.delete(uri, null, null) }
            return PublishResult(
                ok = false,
                displayLocation = stagingPath,
                uri = null,
                mimeType = mimeType,
                displayName = safeName,
                error = e.message ?: e.javaClass.simpleName
            )
        } finally {
            activePendingUris.remove(uri)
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
        return File(dir, "$stem-${UUID.randomUUID()}$ext")
    }
}
