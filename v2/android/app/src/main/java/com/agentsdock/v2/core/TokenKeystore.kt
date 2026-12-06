package com.agentsdock.v2.core

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import java.nio.charset.StandardCharsets
import java.security.KeyStore
import java.util.concurrent.ConcurrentHashMap
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

interface TokenStore {
    fun readToken(profileId: String): String?
    fun saveToken(profileId: String, token: String)
    fun deleteToken(profileId: String)
}

/**
 * Stores profile access tokens encrypted with a hardware-backed AES-256-GCM key in AndroidKeyStore
 * (no plaintext tokens persisted in SQLite `profiles.json`). Falls back safely to in-memory storage
 * when AndroidKeyStore is unavailable (e.g., local JVM unit tests).
 */
class AndroidKeystoreTokenStore(
    context: Context?,
    private val keyAlias: String = "agentsdock_v2_profile_tokens_v1",
    private val prefsName: String = "agentsdock_v2_secure_tokens"
) : TokenStore {
    private val fallback = InMemoryTokenStore()
    private val prefs = context?.applicationContext?.getSharedPreferences(prefsName, Context.MODE_PRIVATE)

    override fun readToken(profileId: String): String? {
        val cleanId = profileId.trim()
        if (cleanId.isEmpty()) return null
        val sp = prefs ?: return fallback.readToken(cleanId)
        val encoded = sp.getString(prefKey(cleanId), null) ?: return fallback.readToken(cleanId)
        return try {
            val raw = Base64.decode(encoded, Base64.NO_WRAP)
            if (raw.size <= GCM_IV_BYTES) return null
            val iv = raw.copyOfRange(0, GCM_IV_BYTES)
            val ciphertext = raw.copyOfRange(GCM_IV_BYTES, raw.size)
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, getOrCreateSecretKey(), GCMParameterSpec(GCM_TAG_BITS, iv))
            String(cipher.doFinal(ciphertext), StandardCharsets.UTF_8).takeIf { it.isNotEmpty() }
        } catch (_: Throwable) {
            fallback.readToken(cleanId)
        }
    }

    override fun saveToken(profileId: String, token: String) {
        val cleanId = profileId.trim()
        if (cleanId.isEmpty()) return
        if (token.isEmpty()) {
            deleteToken(cleanId)
            return
        }
        val sp = prefs
        if (sp == null) {
            fallback.saveToken(cleanId, token)
            return
        }
        try {
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.ENCRYPT_MODE, getOrCreateSecretKey())
            val iv = cipher.iv
            val ciphertext = cipher.doFinal(token.toByteArray(StandardCharsets.UTF_8))
            val combined = ByteArray(iv.size + ciphertext.size)
            System.arraycopy(iv, 0, combined, 0, iv.size)
            System.arraycopy(ciphertext, 0, combined, iv.size, ciphertext.size)
            val encoded = Base64.encodeToString(combined, Base64.NO_WRAP)
            sp.edit().putString(prefKey(cleanId), encoded).apply()
            fallback.saveToken(cleanId, token)
        } catch (_: Throwable) {
            fallback.saveToken(cleanId, token)
        }
    }

    override fun deleteToken(profileId: String) {
        val cleanId = profileId.trim()
        if (cleanId.isEmpty()) return
        prefs?.edit()?.remove(prefKey(cleanId))?.apply()
        fallback.deleteToken(cleanId)
    }

    private fun prefKey(profileId: String): String = "tok_$profileId"

    private fun getOrCreateSecretKey(): SecretKey {
        val keyStore = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
        val existing = keyStore.getKey(keyAlias, null) as? SecretKey
        if (existing != null) return existing

        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, ANDROID_KEYSTORE)
        val spec = KeyGenParameterSpec.Builder(
            keyAlias,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
        )
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .build()
        generator.init(spec)
        return generator.generateKey()
    }

    companion object {
        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        private const val TRANSFORMATION = "AES/GCM/NoPadding"
        private const val GCM_IV_BYTES = 12
        private const val GCM_TAG_BITS = 128
    }
}

class InMemoryTokenStore(initial: Map<String, String> = emptyMap()) : TokenStore {
    private val map = ConcurrentHashMap<String, String>(initial)

    override fun readToken(profileId: String): String? =
        map[profileId]?.takeIf { it.isNotEmpty() }

    override fun saveToken(profileId: String, token: String) {
        if (token.isEmpty()) {
            map.remove(profileId)
        } else {
            map[profileId] = token
        }
    }

    override fun deleteToken(profileId: String) {
        map.remove(profileId)
    }
}
