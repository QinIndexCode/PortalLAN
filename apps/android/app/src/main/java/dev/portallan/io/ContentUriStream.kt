package dev.portallan.io

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import dev.portallan.ffi.ByteStreamReader
import dev.portallan.ffi.FfiSendResult
import dev.portallan.ffi.PortalLanClient
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.util.Locale

data class ContentMeta(
    val displayName: String,
    val sizeBytes: Long?
)

/**
 * Streams Android `content://` URIs (WeChat, Gallery, Files, Drive) without pre-copying to cache:
 * 1. Prefers `openFileDescriptor(uri, "r").detachFd()` for zero-copy native Rust reading.
 * 2. Falls back to `ByteStreamReader` callback over `InputStream` only when opening/detaching FD fails.
 */
object ContentUriStream {
    private fun sanitizeBaseName(raw: String?): String {
        val cleaned = raw
            ?.replace('\\', '/')
            ?.substringAfterLast('/')
            ?.trim()
            .orEmpty()
        return if (cleaned.isEmpty() || cleaned == "." || cleaned == "..") "shared_file" else cleaned
    }

    internal fun resolveFdTotalSize(statSize: Long, metaSizeBytes: Long?): ULong? = when {
        statSize > 0L -> statSize.toULong()
        // Treat statSize == 0 cautiously: real empty files have 0/null meta, while virtual
        // providers may report statSize == 0 for nonzero content -> pass null (unknown length).
        statSize == 0L -> if (metaSizeBytes != null && metaSizeBytes > 0L) null else 0uL
        // Never trust provider metadata when FD statSize is unknown (< 0).
        else -> null
    }

    internal fun isDisallowedAppPrivatePath(
        rawPath: String?,
        packageName: String,
        privateDirs: List<String>
    ): Boolean {
        if (rawPath.isNullOrBlank() || rawPath.indexOf('\u0000') >= 0) return true
        val candidates = LinkedHashSet<String>()
        try {
            val f = File(rawPath)
            candidates.add(f.canonicalPath)
            candidates.add(f.absolutePath)
        } catch (_: Exception) {
            // Fail closed if filesystem path cannot be canonicalized.
            return true
        }
        val normalizedBases = privateDirs.mapNotNull { dir ->
            runCatching { File(dir).canonicalPath }.getOrNull() ?: dir
        } + listOf(
            "/data/data/$packageName",
            runCatching { File("/data/data/$packageName").canonicalPath }.getOrNull()
        ).filterNotNull()

        val pkgEsc = Regex.escape(packageName)
        val userDirRegex = Regex("^/data/(?:user|user_de)/\\d+/$pkgEsc(?:/|$)")
        val dataDirRegex = Regex("^/data/data/$pkgEsc(?:/|$)")

        for (candidate in candidates) {
            val posix = candidate.replace('\\', '/')
            if (userDirRegex.containsMatchIn(posix) || dataDirRegex.containsMatchIn(posix)) {
                return true
            }
            for (base in normalizedBases) {
                val basePosix = base.replace('\\', '/').trimEnd('/')
                if (basePosix.isNotEmpty() && (posix == basePosix || posix.startsWith("$basePosix/"))) {
                    return true
                }
            }
        }
        return false
    }

    fun isDisallowedAppPrivateUri(context: Context, uri: Uri): Boolean {
        val scheme = uri.scheme?.lowercase(Locale.ROOT)
        val isFilesystemScheme = scheme == ContentResolver.SCHEME_FILE ||
            (scheme == null && !uri.path.isNullOrEmpty())
        if (!isFilesystemScheme) return false
        val privateDirs = listOfNotNull(
            runCatching { context.dataDir?.absolutePath }.getOrNull(),
            runCatching { context.applicationInfo?.dataDir }.getOrNull(),
            runCatching { context.noBackupFilesDir?.absolutePath }.getOrNull(),
            runCatching { context.filesDir?.absolutePath }.getOrNull(),
            runCatching { context.cacheDir?.absolutePath }.getOrNull(),
            runCatching { context.codeCacheDir?.absolutePath }.getOrNull(),
            runCatching { context.createDeviceProtectedStorageContext().dataDir?.absolutePath }.getOrNull()
        )
        return isDisallowedAppPrivatePath(uri.path, context.packageName, privateDirs)
    }

    fun queryMeta(context: Context, uri: Uri): ContentMeta {
        var name = sanitizeBaseName(uri.lastPathSegment)
        var size: Long? = null
        try {
            context.contentResolver.query(uri, null, null, null, null)?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val nameIdx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (nameIdx >= 0) {
                        cursor.getString(nameIdx)?.takeIf { it.isNotBlank() }?.let {
                            name = sanitizeBaseName(it)
                        }
                    }
                    val sizeIdx = cursor.getColumnIndex(OpenableColumns.SIZE)
                    if (sizeIdx >= 0 && !cursor.isNull(sizeIdx)) {
                        val s = cursor.getLong(sizeIdx)
                        // Treat 0 cautiously here; confirm against pfd.statSize before reserving 0 bytes.
                        if (s >= 0) size = s
                    }
                }
            }
        } catch (_: Exception) {
            // Virtual provider without query metadata -> treat size as unknown (null).
        }
        return ContentMeta(name, size)
    }

    fun sendUri(
        context: Context,
        client: PortalLanClient,
        peerDeviceId: String,
        uri: Uri,
        destination: String
    ): FfiSendResult {
        if (isDisallowedAppPrivateUri(context, uri)) {
            throw SecurityException("Access to app-private URI is not allowed")
        }
        val meta = queryMeta(context, uri)

        // Fast path: only catch failures opening/detaching the FD; never retry sendFdStream errors
        // as a second InputStream transfer (which could duplicate sends or truncate one-shot pipes).
        var detachedFd: Int? = null
        var effectiveTotalSize: ULong? = null
        var pfd: ParcelFileDescriptor? = null
        try {
            val openedPfd = context.contentResolver.openFileDescriptor(uri, "r")
            pfd = openedPfd
            if (openedPfd != null) {
                val statSize = runCatching { openedPfd.statSize }.getOrDefault(-1L)
                effectiveTotalSize = resolveFdTotalSize(statSize, meta.sizeBytes)
                detachedFd = openedPfd.detachFd()
                pfd = null
            }
        } catch (_: Exception) {
            runCatching { pfd?.close() }
            detachedFd = null
        }

        if (detachedFd != null) {
            return client.sendFdStream(
                peerDeviceId = peerDeviceId,
                fd = detachedFd,
                relPath = meta.displayName,
                totalSize = effectiveTotalSize,
                destination = destination
            )
        }

        // Compatible path: unknown-length streaming callback via InputStream.
        val input: InputStream = context.contentResolver.openInputStream(uri)
            ?: throw IllegalStateException("Unable to open content stream: $uri")
        input.use { stream ->
            val scratch = ByteArray(64 * 1024)
            val reader = object : ByteStreamReader {
                override fun readChunk(maxLen: UInt): ByteArray {
                    val cap = maxLen.toInt().coerceIn(1, scratch.size)
                    var zeroReads = 0
                    while (true) {
                        val n = stream.read(scratch, 0, cap)
                        if (n < 0) return ByteArray(0)
                        if (n > 0) {
                            return if (n == scratch.size) scratch else scratch.copyOf(n)
                        }
                        zeroReads++
                        if (zeroReads > 100) {
                            throw IOException("Content stream returned 0 bytes repeatedly")
                        }
                        Thread.sleep(minOf(50L, zeroReads * 2L))
                    }
                }
            }
            return client.sendByteStream(
                peerDeviceId = peerDeviceId,
                relPath = meta.displayName,
                totalSize = null, // strictly unknown-length safe
                reader = reader,
                destination = destination
            )
        }
    }
}
