package dev.portallan.security

import android.content.Context
import android.os.Build
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import dev.portallan.ffi.AndroidKeystoreBridge
import dev.portallan.ffi.FfiException
import java.io.File
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Hardware-backed Android Keystore AES-256-GCM envelope vault.
 * Prefers StrongBox when available, gracefully falling back to TEE.
 * Stores ciphertext inside `noBackupFilesDir` (excluded from Android Auto Backup).
 */
class AndroidKeystoreVault(context: Context) : AndroidKeystoreBridge {
    private val vaultFile = File(context.noBackupFilesDir, "portallan_vault.enc")

    companion object {
        private const val KEYSTORE_PROVIDER = "AndroidKeyStore"
        private const val KEY_ALIAS = "portallan_master_aes256_v1"
        private const val CIPHER_TRANSFORM = "AES/GCM/NoPadding"
        private const val GCM_TAG_BITS = 128
        private const val IV_LEN = 12
    }

    private fun getOrCreateMasterKey(): SecretKey {
        val ks = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
        (ks.getKey(KEY_ALIAS, null) as? SecretKey)?.let { return it }

        val kg = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE_PROVIDER)
        fun generate(strongBox: Boolean) {
            val builder = KeyGenParameterSpec.Builder(
                KEY_ALIAS,
                KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
            )
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
            if (strongBox && Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                builder.setIsStrongBoxBacked(true)
            }
            kg.init(builder.build())
            kg.generateKey()
        }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            try {
                generate(strongBox = true)
            } catch (_: Exception) {
                generate(strongBox = false)
            }
        } else {
            generate(strongBox = false)
        }
        return ks.getKey(KEY_ALIAS, null) as SecretKey
    }

    override fun loadWrappedVault(): ByteArray? {
        if (!vaultFile.exists()) return null
        val blob = vaultFile.readBytes()
        if (blob.size <= IV_LEN) return null
        val iv = blob.copyOfRange(0, IV_LEN)
        val ciphertext = blob.copyOfRange(IV_LEN, blob.size)
        val cipher = Cipher.getInstance(CIPHER_TRANSFORM).apply {
            init(Cipher.DECRYPT_MODE, getOrCreateMasterKey(), GCMParameterSpec(GCM_TAG_BITS, iv))
        }
        return cipher.doFinal(ciphertext)
    }

    override fun saveWrappedVault(data: ByteArray) {
        try {
            val cipher = Cipher.getInstance(CIPHER_TRANSFORM).apply {
                init(Cipher.ENCRYPT_MODE, getOrCreateMasterKey())
            }
            val iv = cipher.iv
            val ciphertext = cipher.doFinal(data)
            val tmp = File(vaultFile.parentFile, "${vaultFile.name}.tmp")
            tmp.outputStream().use { out ->
                out.write(iv)
                out.write(ciphertext)
                out.flush()
            }
            if (!tmp.renameTo(vaultFile)) {
                tmp.copyTo(vaultFile, overwrite = true)
                tmp.delete()
            }
        } catch (e: Exception) {
            throw FfiException.Core("Keystore wrap failed: ${e.message}")
        }
    }
}
