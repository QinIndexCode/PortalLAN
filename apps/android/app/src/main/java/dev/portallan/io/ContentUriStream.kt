package dev.portallan.io

import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import dev.portallan.ffi.ByteStreamReader
import dev.portallan.ffi.FfiSendResult
import dev.portallan.ffi.PortalLanClient
import java.io.InputStream

data class ContentMeta(
    val displayName: String,
    val sizeBytes: Long?
)

/**
 * Streams Android `content://` URIs (WeChat, Gallery, Files, Drive) without pre-copying to cache:
 * 1. Prefers `openFileDescriptor(uri, "r").detachFd()` for zero-copy native Rust reading.
 * 2. Falls back to `ByteStreamReader` callback over `InputStream` for virtual/pipe providers.
 */
object ContentUriStream {
    fun queryMeta(context: Context, uri: Uri): ContentMeta {
        var name = uri.lastPathSegment?.substringAfterLast('/') ?: "shared_file"
        var size: Long? = null
        try {
            context.contentResolver.query(uri, null, null, null, null)?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val nameIdx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (nameIdx >= 0) {
                        cursor.getString(nameIdx)?.takeIf { it.isNotBlank() }?.let { name = it }
                    }
                    val sizeIdx = cursor.getColumnIndex(OpenableColumns.SIZE)
                    if (sizeIdx >= 0 && !cursor.isNull(sizeIdx)) {
                        val s = cursor.getLong(sizeIdx)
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
        val meta = queryMeta(context, uri)
        val totalSize: ULong? = meta.sizeBytes?.toULong()

        // Fast path: detach OS file descriptor for zero-copy native Rust read.
        try {
            val pfd = context.contentResolver.openFileDescriptor(uri, "r")
            if (pfd != null) {
                val fd = pfd.detachFd()
                return client.sendFdStream(
                    peerDeviceId = peerDeviceId,
                    fd = fd,
                    relPath = meta.displayName,
                    totalSize = totalSize,
                    destination = destination
                )
            }
        } catch (_: Exception) {
            // Fall through to InputStream callback reader for pipe/virtual providers.
        }

        // Compatible path: unknown-length streaming callback via InputStream.
        val input: InputStream = context.contentResolver.openInputStream(uri)
            ?: throw IllegalStateException("Unable to open content stream: $uri")
        input.use { stream ->
            val reader = object : ByteStreamReader {
                override fun readChunk(maxLen: UInt): ByteArray {
                    val cap = maxLen.toInt().coerceIn(1, 64 * 1024)
                    val buf = ByteArray(cap)
                    val n = stream.read(buf)
                    if (n <= 0) return ByteArray(0)
                    return if (n == buf.size) buf else buf.copyOf(n)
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
