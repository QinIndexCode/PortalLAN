package dev.portallan.i18n

import android.content.Context
import android.content.res.Configuration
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

    val supported: List<SupportedLocale> = listOf(
        SupportedLocale(TAG_SYSTEM, null),
        SupportedLocale("en", "English"),
        SupportedLocale("zh-CN", "简体中文"),
    )

    private val _currentTag = MutableStateFlow(TAG_SYSTEM)
    val currentTag: StateFlow<String> = _currentTag

    fun load(context: Context) {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val saved = prefs.getString(KEY_LOCALE, TAG_SYSTEM) ?: TAG_SYSTEM
        _currentTag.value = saved
    }

    fun set(context: Context, tag: String) {
        val valid = supported.any { it.tag == tag }
        val next = if (valid) tag else TAG_SYSTEM
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_LOCALE, next)
            .apply()
        _currentTag.value = next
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
