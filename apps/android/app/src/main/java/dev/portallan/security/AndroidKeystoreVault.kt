package dev.portallan.security

import android.content.Context
import android.os.Build
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import androidx.core.util.AtomicFile
import dev.portallan.ffi.AndroidKeystoreBridge
import dev.portallan.ffi.FfiException
import java.io.File
import java.io.FileOutputStream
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
    private val ioLock = Any()

    companion object {
        private const val KEYSTORE_PROVIDER = "AndroidKeyStore"
        private const val KEY_ALIAS = "portallan_master_aes256_v1"
        private const val CIPHER_TRANSFORM = "AES/GCM/NoPadding"
        private const val GCM_TAG_BITS = 128
        private const val IV_LEN = 12
        private const val VAULT_FILE_NAME = "portallan_vault.enc"

        fun resetVault(context: Context) {
            runCatching {
                val ks = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
                ks.deleteEntry(KEY_ALIAS)
            }
            val dir = context.noBackupFilesDir
            File(dir, VAULT_FILE_NAME).delete()
            File(dir, "$VAULT_FILE_NAME.bak").delete()
            File(dir, "$VAULT_FILE_NAME.new").delete()
        }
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
                runCatching { ks.deleteEntry(KEY_ALIAS) }
                generate(strongBox = false)
            }
        } else {
            generate(strongBox = false)
        }
        return ks.getKey(KEY_ALIAS, null) as? SecretKey
            ?: throw IllegalStateException("AndroidKeyStore did not return generated master key")
    }

    override fun loadWrappedVault(): ByteArray? = synchronized(ioLock) {
        val atomicFile = AtomicFile(vaultFile)
        if (!vaultFile.exists() && !File(vaultFile.parentFile, "${vaultFile.name}.bak").exists()) {
            return null
        }
        try {
            val blob = atomicFile.readFully()
            if (blob.size <= IV_LEN) {
                throw FfiException.Core(
                    "Vault file is truncated or corrupted (${blob.size} bytes). Refusing to overwrite paired identity."
                )
            }
            val ks = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
            val key = (ks.getKey(KEY_ALIAS, null) as? SecretKey)
                ?: throw FfiException.Core(
                    "Keystore master key is missing or was invalidated while vault file exists."
                )
            val iv = blob.copyOfRange(0, IV_LEN)
            val ciphertext = blob.copyOfRange(IV_LEN, blob.size)
            val cipher = Cipher.getInstance(CIPHER_TRANSFORM).apply {
                init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(GCM_TAG_BITS, iv))
            }
            return cipher.doFinal(ciphertext)
        } catch (e: FfiException) {
            throw e
        } catch (e: Exception) {
            throw FfiException.Core("Keystore unwrap failed (${e.javaClass.simpleName}): ${e.message}")
        }
    }

    override fun saveWrappedVault(data: ByteArray) = synchronized(ioLock) {
        val parent = vaultFile.parentFile ?: throw FfiException.Core("Missing vault parent dir")
        parent.mkdirs()
        val atomicFile = AtomicFile(vaultFile)
        var fos: FileOutputStream? = null
        try {
            val cipher = Cipher.getInstance(CIPHER_TRANSFORM).apply {
                init(Cipher.ENCRYPT_MODE, getOrCreateMasterKey())
            }
            val iv = cipher.iv
            val ciphertext = cipher.doFinal(data)
            fos = atomicFile.startWrite()
            fos.write(iv)
            fos.write(ciphertext)
            fos.flush()
            atomicFile.finishWrite(fos)
            fos = null
        } catch (e: Exception) {
            if (fos != null) {
                atomicFile.failWrite(fos)
            }
            throw FfiException.Core("Keystore wrap failed (${e.javaClass.simpleName}): ${e.message}")
        }
    }
}
