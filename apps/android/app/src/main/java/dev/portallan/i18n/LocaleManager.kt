package dev.portallan.i18n

import android.app.LocaleManager
import android.content.Context
import android.content.res.Configuration
import android.os.Build
import android.os.LocaleList
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import java.util.Locale

data class SupportedLocale(
    val tag: String,
    val nativeName: String? = null
)

/**
 * Single registry for extensible Android app languages.
 * To add a new language:
 * 1. Add `res/values-<bcp47>/strings.xml` (e.g. `values-ja/strings.xml`).
 * 2. Add `<locale android:name="ja" />` to `res/xml/locales_config.xml`.
 * 3. Append one `SupportedLocale("ja", "日本語")` entry below.
 */
object AppLocales {
    const val TAG_SYSTEM = "system"
    private const val PREFS_NAME = "portallan_prefs"
    private const val KEY_LOCALE = "locale_tag"
    private const val KEY_SYSTEM_LOCALE_SYNCED = "locale_system_synced"

    val supported: List<SupportedLocale> = listOf(
        SupportedLocale(TAG_SYSTEM, null),
        SupportedLocale("en", "English"),
        SupportedLocale("zh-CN", "简体中文"),
    )

    private val _currentTag = MutableStateFlow(TAG_SYSTEM)
    val currentTag: StateFlow<String> = _currentTag

    private fun matchSupportedTag(localeList: LocaleList): String {
        if (localeList.isEmpty) return TAG_SYSTEM
        val first = localeList.get(0) ?: return TAG_SYSTEM
        val fullTag = first.toLanguageTag().lowercase(Locale.ROOT)
        supported.firstOrNull { it.tag != TAG_SYSTEM && it.tag.equals(fullTag, ignoreCase = true) }
            ?.let { return it.tag }
        return when (first.language.lowercase(Locale.ROOT)) {
            "zh" -> "zh-CN"
            "en" -> "en"
            else -> TAG_SYSTEM
        }
    }

    private fun desiredLocaleList(tag: String): LocaleList =
        if (tag == TAG_SYSTEM) LocaleList.getEmptyLocaleList()
        else LocaleList.forLanguageTags(tag)

    fun load(context: Context) {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val saved = prefs.getString(KEY_LOCALE, TAG_SYSTEM) ?: TAG_SYSTEM
        val synced = prefs.getBoolean(KEY_SYSTEM_LOCALE_SYNCED, false)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            val resolved = runCatching {
                val lm = context.getSystemService(LocaleManager::class.java)
                    ?: return@runCatching null
                val sysLocales = lm.applicationLocales
                if (!sysLocales.isEmpty) {
                    val matched = matchSupportedTag(sysLocales)
                    if (matched != saved || !synced) {
                        prefs.edit()
                            .putString(KEY_LOCALE, matched)
                            .putBoolean(KEY_SYSTEM_LOCALE_SYNCED, true)
                            .apply()
                    }
                    matched
                } else if (!synced && saved != TAG_SYSTEM) {
                    // One-time migration from SharedPreferences-only versions to system appLocales.
                    lm.applicationLocales = desiredLocaleList(saved)
                    prefs.edit().putBoolean(KEY_SYSTEM_LOCALE_SYNCED, true).apply()
                    saved
                } else {
                    if (saved != TAG_SYSTEM || !synced) {
                        prefs.edit()
                            .putString(KEY_LOCALE, TAG_SYSTEM)
                            .putBoolean(KEY_SYSTEM_LOCALE_SYNCED, true)
                            .apply()
                    }
                    TAG_SYSTEM
                }
            }.getOrNull()
            _currentTag.value = resolved ?: saved
            return
        }
        _currentTag.value = saved
    }

    fun set(context: Context, tag: String) {
        val valid = supported.any { it.tag == tag }
        val next = if (valid) tag else TAG_SYSTEM
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_LOCALE, next)
            .putBoolean(KEY_SYSTEM_LOCALE_SYNCED, true)
            .apply()
        _currentTag.value = next
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            runCatching {
                val lm = context.getSystemService(LocaleManager::class.java) ?: return@runCatching
                val desired = desiredLocaleList(next)
                if (lm.applicationLocales != desired) {
                    lm.applicationLocales = desired
                }
            }
        }
    }

    fun localizedContext(base: Context, tag: String): Context {
        if (tag == TAG_SYSTEM) return base
        val locale = Locale.forLanguageTag(tag)
        val config = Configuration(base.resources.configuration)
        config.setLocale(locale)
        return base.createConfigurationContext(config)
    }

    fun labelFor(item: SupportedLocale, systemLabel: String): String {
        return item.nativeName ?: systemLabel
    }
}

/**
 * Shared theme preference persisted across `MainActivity` and `ShareSheetActivity`.
 */
object AppThemePrefs {
    private const val PREFS_NAME = "portallan_prefs"
    private const val KEY_THEME_MODE = "theme_mode"
    const val MODE_SYSTEM = "system"
    const val MODE_LIGHT = "light"
    const val MODE_DARK = "dark"

    private val _mode = MutableStateFlow(MODE_SYSTEM)
    val mode: StateFlow<String> = _mode

    fun load(context: Context) {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val saved = prefs.getString(KEY_THEME_MODE, MODE_SYSTEM) ?: MODE_SYSTEM
        _mode.value = if (saved == MODE_LIGHT || saved == MODE_DARK) saved else MODE_SYSTEM
    }

    fun setDark(context: Context, dark: Boolean) {
        val next = if (dark) MODE_DARK else MODE_LIGHT
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_THEME_MODE, next)
            .apply()
        _mode.value = next
    }

    fun isDark(mode: String, systemDark: Boolean): Boolean = when (mode) {
        MODE_DARK -> true
        MODE_LIGHT -> false
        else -> systemDark
    }
}

@Composable
fun ProvidePortalLocale(content: @Composable () -> Unit) {
    val base = LocalContext.current
    val tag by AppLocales.currentTag.collectAsState()
    val localized = remember(base, tag) { AppLocales.localizedContext(base, tag) }
    val cfg = remember(localized) { localized.resources.configuration }
    CompositionLocalProvider(
        LocalContext provides localized,
        LocalConfiguration provides cfg,
        content = content
    )
}
