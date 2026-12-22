package com.andyhui.cpime

import android.content.Context

/**
 * 鍵盤版面型態（依目標輸入框 `EditorInfo.inputType` 自動切換）
 */
enum class KeyboardLayoutMode {
    STANDARD,
    NUMERIC,
    URL_EMAIL,
}

/**
 * CPIME-Next 鍵盤使用者偏好設定（透過 SharedPreferences 持久化）
 */
data class ImePrefs(
    val hapticsEnabled: Boolean = true,
    val heightScale: Float = 1.0f,
    val fuzzyNL: Boolean = true,
    val fuzzyNgZero: Boolean = true,
    val fuzzyGwG: Boolean = true,
    val fuzzyKwK: Boolean = true,
    val fuzzyNNg: Boolean = true,
    val fuzzyTK: Boolean = true,
) {
    companion object {
        private const val PREF_NAME = "cpime_prefs"
        private const val KEY_HAPTICS = "haptics_enabled"
        private const val KEY_HEIGHT_SCALE = "height_scale"
        private const val KEY_FUZZY_NL = "fuzzy_n_l"
        private const val KEY_FUZZY_NG_ZERO = "fuzzy_ng_zero"
        private const val KEY_FUZZY_GW_G = "fuzzy_gw_g"
        private const val KEY_FUZZY_KW_K = "fuzzy_kw_k"
        private const val KEY_FUZZY_N_NG = "fuzzy_n_ng"
        private const val KEY_FUZZY_T_K = "fuzzy_t_k"

        fun load(context: Context): ImePrefs {
            val sp = context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
            return ImePrefs(
                hapticsEnabled = sp.getBoolean(KEY_HAPTICS, true),
                heightScale = sp.getFloat(KEY_HEIGHT_SCALE, 1.0f).coerceIn(0.85f, 1.25f),
                fuzzyNL = sp.getBoolean(KEY_FUZZY_NL, true),
                fuzzyNgZero = sp.getBoolean(KEY_FUZZY_NG_ZERO, true),
                fuzzyGwG = sp.getBoolean(KEY_FUZZY_GW_G, true),
                fuzzyKwK = sp.getBoolean(KEY_FUZZY_KW_K, true),
                fuzzyNNg = sp.getBoolean(KEY_FUZZY_N_NG, true),
                fuzzyTK = sp.getBoolean(KEY_FUZZY_T_K, true),
            )
        }

        fun save(context: Context, prefs: ImePrefs) {
            context.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
                .edit()
                .putBoolean(KEY_HAPTICS, prefs.hapticsEnabled)
                .putFloat(KEY_HEIGHT_SCALE, prefs.heightScale.coerceIn(0.85f, 1.25f))
                .putBoolean(KEY_FUZZY_NL, prefs.fuzzyNL)
                .putBoolean(KEY_FUZZY_NG_ZERO, prefs.fuzzyNgZero)
                .putBoolean(KEY_FUZZY_GW_G, prefs.fuzzyGwG)
                .putBoolean(KEY_FUZZY_KW_K, prefs.fuzzyKwK)
                .putBoolean(KEY_FUZZY_N_NG, prefs.fuzzyNNg)
                .putBoolean(KEY_FUZZY_T_K, prefs.fuzzyTK)
                .apply()
        }
    }
}
