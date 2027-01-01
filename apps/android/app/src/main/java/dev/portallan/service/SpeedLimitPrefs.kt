package dev.portallan.service

import android.content.Context

data class SpeedLimitSetting(
    val kind: String,
    val customBps: Long,
)

/**
 * Persists the local transfer-speed preset in the shared `portallan_prefs` file.
 * Custom values are stored as bytes/sec in the 1..1000 MB/s UI range.
 */
object AppSpeedLimitPrefs {
    const val KIND_UNLIMITED = "unlimited"
    const val KIND_AUTO = "auto"
    const val KIND_BALANCED = "balanced"
    const val KIND_GENTLE = "gentle"
    const val KIND_CUSTOM = "custom"

    const val MIN_CUSTOM_MB = 1L
    const val MAX_CUSTOM_MB = 1000L
    const val DEFAULT_CUSTOM_BPS = 10_000_000L

    private const val PREFS_NAME = "portallan_prefs"
    private const val KEY_KIND = "speed_limit_kind"
    private const val KEY_CUSTOM_BPS = "speed_limit_custom_bps"
    private val VALID_KINDS = setOf(
        KIND_UNLIMITED,
        KIND_AUTO,
        KIND_BALANCED,
        KIND_GENTLE,
        KIND_CUSTOM,
    )

    fun normalize(kind: String, customBps: Long): SpeedLimitSetting {
        val normalizedKind = if (kind in VALID_KINDS) kind else KIND_UNLIMITED
        val minBps = MIN_CUSTOM_MB * 1_000_000L
        val maxBps = MAX_CUSTOM_MB * 1_000_000L
        val clampedBps = customBps.coerceIn(minBps, maxBps)
        return SpeedLimitSetting(normalizedKind, clampedBps)
    }

    fun load(context: Context): SpeedLimitSetting {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val kind = prefs.getString(KEY_KIND, KIND_UNLIMITED) ?: KIND_UNLIMITED
        val bps = prefs.getLong(KEY_CUSTOM_BPS, DEFAULT_CUSTOM_BPS)
        return normalize(kind, bps)
    }

    fun save(context: Context, kind: String, customBps: Long): SpeedLimitSetting {
        val setting = normalize(kind, customBps)
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_KIND, setting.kind)
            .putLong(KEY_CUSTOM_BPS, setting.customBps)
            .apply()
        return setting
    }
}
