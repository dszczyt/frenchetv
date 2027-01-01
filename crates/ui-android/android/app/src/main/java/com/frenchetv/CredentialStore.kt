package com.frenchetv

import android.content.Context
import android.content.SharedPreferences
import android.os.Build
import android.util.Log
import androidx.security.crypto.EncryptedSharedPreferences
import androidx.security.crypto.MasterKey
import java.security.KeyStore

/**
 * Encrypted key/value storage for the optional "remember me" login and for
 * operator session tokens. What goes under which key is decided by the only
 * caller, `credentials.rs`.
 *
 * Values go through EncryptedSharedPreferences, which seals its contents with
 * a key held in the AndroidKeyStore. The key material never leaves the
 * keystore, so the stored blob is useless if the file is lifted off the device
 * (via backup extraction, or off a rooted box).
 *
 * This is still "the app can decrypt the password on demand", which is what
 * remembering a password means. It protects the file at rest, not against a
 * compromised device.
 *
 * Requires API 23, and minSdk is 21: on older devices nothing is stored here.
 *
 * Synchronized because sessions are also cleared from a background thread.
 * Writes use commit(), not apply(): "forgotten" has to mean gone from disk.
 */
object CredentialStore {
    private const val TAG = "frenchetv"
    private const val FILE = "frenchetv_credentials"

    private var cached: SharedPreferences? = null

    /** [context] is unused: every entry point called over JNI takes one. */
    @JvmStatic
    fun isAvailable(@Suppress("UNUSED_PARAMETER") context: Context): Boolean = isSupported()

    private fun isSupported(): Boolean = Build.VERSION.SDK_INT >= Build.VERSION_CODES.M

    private fun open(context: Context): SharedPreferences {
        val masterKey = MasterKey.Builder(context)
            .setKeyScheme(MasterKey.KeyScheme.AES256_GCM)
            .build()
        val p = EncryptedSharedPreferences.create(
            context,
            FILE,
            masterKey,
            EncryptedSharedPreferences.PrefKeyEncryptionScheme.AES256_SIV,
            EncryptedSharedPreferences.PrefValueEncryptionScheme.AES256_GCM,
        )
        // Logins saved by versions that did not record the operator. Erased
        // rather than attributed from config.toml, which could be wrong.
        if (p.contains("password")) {
            p.edit().remove("username").remove("password").commit()
        }
        return p
    }

    private fun prefs(context: Context): SharedPreferences? {
        if (!isSupported()) return null
        cached?.let { return it }
        cached = try {
            open(context)
        } catch (e: Exception) {
            // A corrupted keystore entry makes this throw, and would on every
            // launch from now on. The contents are unreadable either way, so
            // start over: having to log in again is recoverable.
            Log.w(TAG, "CredentialStore unreadable, resetting: ${e.message}")
            try {
                context.getSharedPreferences(FILE, Context.MODE_PRIVATE).edit().clear().commit()
                KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
                    .deleteEntry(MasterKey.DEFAULT_MASTER_KEY_ALIAS)
                open(context)
            } catch (e: Exception) {
                Log.w(TAG, "CredentialStore unavailable: ${e.message}")
                null
            }
        }
        return cached
    }

    /** False when the value could not be stored. */
    @JvmStatic
    @Synchronized
    fun put(context: Context, key: String, value: String): Boolean =
        prefs(context)?.edit()?.putString(key, value)?.commit() ?: false

    /** Empty when nothing is stored under [key]. */
    @JvmStatic
    @Synchronized
    fun get(context: Context, key: String): String =
        prefs(context)?.getString(key, null) ?: ""

    @JvmStatic
    @Synchronized
    fun remove(context: Context, key: String): Boolean =
        prefs(context)?.edit()?.remove(key)?.commit() ?: false
}
