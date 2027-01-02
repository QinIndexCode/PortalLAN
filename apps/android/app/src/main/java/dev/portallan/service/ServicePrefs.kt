package dev.portallan.service

import android.content.Context

/**
 * Persists user-controlled Android service toggles in the shared `portallan_prefs` file.
 * Transient runtime failures never clear saved preferences; only explicit user toggles do.
 */
object AppServicePrefs {
    private const val PREFS_NAME = "portallan_prefs"
    private const val KEY_STANDBY_ENABLED = "standby_enabled"
    private const val KEY_LOCAL_MCP_ENABLED = "local_mcp_enabled"

    fun isStandbyEnabled(context: Context): Boolean {
        val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        return prefs.getBoolean(KEY_STANDBY_ENABLED, false)
    }

    fun setStandbyEnabled(context: Context, enabled: Boolean) {
        context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(KEY_STANDBY_ENABLED, enabled)
            .apply()
    }

    fun isLocalMcpEnabled(context: Context): Boolean {
        val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        return prefs.getBoolean(KEY_LOCAL_MCP_ENABLED, false)
    }

    fun setLocalMcpEnabled(context: Context, enabled: Boolean) {
        context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(KEY_LOCAL_MCP_ENABLED, enabled)
            .apply()
    }
}
