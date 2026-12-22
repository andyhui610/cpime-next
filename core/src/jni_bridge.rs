//! Android JNI 橋接模組 (`com.andyhui.cpime.NativeEngine`)
//!
//! 暴露 C ABI / JNI 函式給 Kotlin 前端呼叫，支援引擎生命週期管理、音節切分顯示、
//! 候選詞查詢（JSON）、候選詞選取上屏（含個人學習與自造詞合成）、Bigram 聯想詞及口語/書面語切換。

use std::panic::{catch_unwind, AssertUnwindSafe};

use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jint, jlong, jstring, JNI_FALSE};
use jni::JNIEnv;
use serde::Serialize;

use crate::engine::{Candidate, CpimeEngine, OutputMode};
use crate::phonetics::{format_segmented_pinyin, FuzzyConfig};

/// JNI 回傳給 Android 前端之候選詞 JSON 結構（統一採用 camelCase 欄位）
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct JniCandidateDto {
    word: String,
    matched_code: String,
    consumed_chars: usize,
    source: String,
    score: i32,
}

impl From<Candidate> for JniCandidateDto {
    fn from(c: Candidate) -> Self {
        Self {
            word: c.word,
            matched_code: c.matched_code,
            consumed_chars: c.consumed_chars,
            source: c.source.label().to_string(),
            score: c.score,
        }
    }
}

/// 單次 JNI 查詢綜合回應結構（同時回傳音節切分字串與候選詞陣列）
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct JniQueryResponseDto {
    segmented: String,
    candidates: Vec<JniCandidateDto>,
}

/// 輔助函式：將音節切分與候選詞序列化為 JSON 物件字串
pub fn serialize_query_json(segmented: String, candidates: Vec<Candidate>) -> String {
    let dto = JniQueryResponseDto {
        segmented,
        candidates: candidates.into_iter().map(JniCandidateDto::from).collect(),
    };
    serde_json::to_string(&dto)
        .unwrap_or_else(|_| r#"{"segmented":"","candidates":[]}"#.to_string())
}

/// 輔助函式：安全將 `JString` 轉換為 Rust `String`
fn get_string(env: &mut JNIEnv, jstr: &JString) -> String {
    if jstr.is_null() {
        return String::new();
    }
    env.get_string(jstr)
        .map(|s| s.into())
        .unwrap_or_default()
}

/// 輔助函式：安全建立回傳的 `jstring`，若建立失敗則回傳 null 指標
fn to_jstring(env: &mut JNIEnv, text: &str) -> jstring {
    match env.new_string(text) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// 輔助函式：將候選詞清單序列化為 JSON 陣列字串
pub fn serialize_candidates_json(candidates: Vec<Candidate>) -> String {
    let dtos: Vec<JniCandidateDto> = candidates.into_iter().map(JniCandidateDto::from).collect();
    serde_json::to_string(&dtos).unwrap_or_else(|_| "[]".to_string())
}

/// 輔助函式：從 `jlong` 取得可變引擎參考（需確保呼叫端不並發存取同一指標且指標仍有效）
unsafe fn engine_mut<'a>(ptr: jlong) -> Option<&'a mut CpimeEngine> {
    if ptr == 0 {
        None
    } else {
        Some(&mut *(ptr as *mut CpimeEngine))
    }
}

/// 輔助函式：從 `jlong` 取得唯讀引擎參考
unsafe fn engine_ref<'a>(ptr: jlong) -> Option<&'a CpimeEngine> {
    if ptr == 0 {
        None
    } else {
        Some(&*(ptr as *const CpimeEngine))
    }
}

fn init_engine_impl(sys_path: &str, user_path: &str) -> jlong {
    if sys_path.trim().is_empty() {
        return 0;
    }

    let engine = if user_path.trim().is_empty() {
        CpimeEngine::open(sys_path)
    } else {
        CpimeEngine::open_with_user_dict(sys_path, user_path)
            .or_else(|_| CpimeEngine::open(sys_path))
    };

    match engine {
        Ok(eng) => Box::into_raw(Box::new(eng)) as jlong,
        Err(_) => 0,
    }
}

/// 初始化輸入法引擎，回傳 `CpimeEngine` 原生指標（失敗回傳 `0`）
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeInit(
    mut env: JNIEnv,
    _class: JClass,
    sys_db_path: JString,
    user_db_path: JString,
) -> jlong {
    let sys_path = get_string(&mut env, &sys_db_path);
    let user_path = get_string(&mut env, &user_db_path);
    catch_unwind(AssertUnwindSafe(|| init_engine_impl(&sys_path, &user_path))).unwrap_or(0)
}

/// 釋放 `CpimeEngine` 原生記憶體
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeDestroy(
    _env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if engine_ptr != 0 {
            unsafe {
                drop(Box::from_raw(engine_ptr as *mut CpimeEngine));
            }
        }
    }));
}

/// 格式化連續無空格粵拼字串為帶單引號分隔的音節（如 `ngo'gam'jat`）
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeFormatPinyin(
    mut env: JNIEnv,
    _class: JClass,
    _engine_ptr: jlong,
    input: JString,
) -> jstring {
    let raw = get_string(&mut env, &input);
    let formatted = catch_unwind(AssertUnwindSafe(|| format_segmented_pinyin(&raw)))
        .unwrap_or_else(|_| raw);
    to_jstring(&mut env, &formatted)
}

/// 查詢候選詞並回傳 JSON 陣列（含 `word`, `matchedCode`, `consumedChars`, `source`, `score`）
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeGetCandidatesJson(
    mut env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
    input: JString,
    limit: jint,
) -> jstring {
    let raw = get_string(&mut env, &input);
    if limit <= 0 {
        return to_jstring(&mut env, "[]");
    }

    let json = catch_unwind(AssertUnwindSafe(|| unsafe {
        match engine_ref(engine_ptr) {
            Some(engine) => {
                let candidates = engine.lookup_with_limit(&raw, limit as usize);
                serialize_candidates_json(candidates)
            }
            None => "[]".to_string(),
        }
    }))
    .unwrap_or_else(|_| "[]".to_string());
    to_jstring(&mut env, &json)
}

/// 選中第 `index` 個候選詞（0-based），更新個人學習詞庫與自造詞緩衝區，並回傳實際上屏的文字
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeCommitCandidate(
    mut env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
    input: JString,
    index: jint,
) -> jstring {
    let raw = get_string(&mut env, &input);
    if index < 0 {
        return to_jstring(&mut env, "");
    }

    let committed = catch_unwind(AssertUnwindSafe(|| unsafe {
        match engine_mut(engine_ptr) {
            Some(engine) => engine
                .commit_candidate(&raw, index as usize)
                .unwrap_or_default(),
            None => String::new(),
        }
    }))
    .unwrap_or_default();
    to_jstring(&mut env, &committed)
}

/// 選中無碼聯想詞（BigramContext），更新 Bigram 次數與 `last_committed_word` 以推進下一層聯想
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeCommitPrediction(
    mut env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
    word: JString,
    matched_code: JString,
) {
    let zh_word = get_string(&mut env, &word);
    let code = get_string(&mut env, &matched_code);
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(engine) = engine_mut(engine_ptr) {
            engine.commit_prediction(&zh_word, &code);
        }
    }));
}

/// 查詢 Bigram 語境聯想詞（當未輸入拼音且 `last_committed_word` 存在時）
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeGetPredictionsJson(
    mut env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
    limit: jint,
) -> jstring {
    if limit <= 0 {
        return to_jstring(&mut env, "[]");
    }

    let json = catch_unwind(AssertUnwindSafe(|| unsafe {
        match engine_ref(engine_ptr) {
            Some(engine) => {
                let preds = engine.get_predictions(limit as usize);
                serialize_candidates_json(preds)
            }
            None => "[]".to_string(),
        }
    }))
    .unwrap_or_else(|_| "[]".to_string());
    to_jstring(&mut env, &json)
}

/// 切換輸出語體模式（`true` = 書面語模式，`false` = 道地口語模式）
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeSetOutputMode(
    _env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
    is_written: jboolean,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(engine) = engine_mut(engine_ptr) {
            let mode = if is_written != JNI_FALSE {
                OutputMode::Written
            } else {
                OutputMode::Colloquial
            };
            engine.set_output_mode(mode);
        }
    }));
}

/// 切換英文整句直出廣東話模式（`true` = 啟用整句模式，`false` = 一般粵拼雙軌模式）
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeSetEnSentenceMode(
    _env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
    enabled: jboolean,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(engine) = engine_mut(engine_ptr) {
            engine.set_en_sentence_mode(enabled != JNI_FALSE);
        }
    }));
}

/// 清空當前上下文並結算自造詞緩衝區
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeClearContext(
    _env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(engine) = engine_mut(engine_ptr) {
            engine.clear_context();
        }
    }));
}

/// 取消當前上下文並切斷自造詞緩衝區而不結算寫入（供退格刪字等修正動作使用）
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeCancelContext(
    _env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(engine) = engine_mut(engine_ptr) {
            engine.cancel_context();
        }
    }));
}

/// 單次查詢音節切分與候選詞，回傳 JSON 物件 `{"segmented":"...","candidates":[...]}`
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeQuery(
    mut env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
    input: JString,
    limit: jint,
) -> jstring {
    let raw = get_string(&mut env, &input);
    let json = catch_unwind(AssertUnwindSafe(|| unsafe {
        let segmented = format_segmented_pinyin(&raw);
        if limit <= 0 {
            return serialize_query_json(segmented, Vec::new());
        }
        match engine_ref(engine_ptr) {
            Some(engine) => {
                let candidates = engine.lookup_with_limit(&raw, limit as usize);
                serialize_query_json(segmented, candidates)
            }
            None => serialize_query_json(segmented, Vec::new()),
        }
    }))
    .unwrap_or_else(|_| r#"{"segmented":"","candidates":[]}"#.to_string());
    to_jstring(&mut env, &json)
}

/// 從個人學習詞庫移除指定詞彙（供長按候選詞遺忘使用）
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeRemoveUserWord(
    mut env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
    input_code: JString,
    zh_word: JString,
) {
    let code = get_string(&mut env, &input_code);
    let word = get_string(&mut env, &zh_word);
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(engine) = engine_ref(engine_ptr) {
            engine.remove_user_word(&code, &word);
        }
    }));
}

/// 設定隱私／無痕模式（密碼欄位等情境啟用後停止寫入個人學習詞庫）
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeSetIncognitoMode(
    _env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
    enabled: jboolean,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(engine) = engine_mut(engine_ptr) {
            engine.set_incognito_mode(enabled != JNI_FALSE);
        }
    }));
}

/// 更新模糊音開關設定
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeSetFuzzyConfig(
    _env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
    n_l: jboolean,
    ng_zero: jboolean,
    gw_g: jboolean,
    kw_k: jboolean,
    n_ng: jboolean,
    t_k: jboolean,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        if let Some(engine) = engine_mut(engine_ptr) {
            engine.set_fuzzy_config(FuzzyConfig {
                n_l: n_l != JNI_FALSE,
                ng_zero: ng_zero != JNI_FALSE,
                gw_g: gw_g != JNI_FALSE,
                kw_k: kw_k != JNI_FALSE,
                n_ng: n_ng != JNI_FALSE,
                t_k: t_k != JNI_FALSE,
            });
        }
    }));
}

/// 匯出個人學習詞庫為 TSV 字串
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeExportUserDict(
    mut env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
) -> jstring {
    let tsv = catch_unwind(AssertUnwindSafe(|| unsafe {
        match engine_ref(engine_ptr) {
            Some(engine) => engine.export_user_dict_tsv(),
            None => String::new(),
        }
    }))
    .unwrap_or_default();
    to_jstring(&mut env, &tsv)
}

/// 匯入 TSV 個人學習詞庫字串，回傳成功匯入筆數
#[no_mangle]
pub extern "system" fn Java_com_andyhui_cpime_NativeEngine_nativeImportUserDict(
    mut env: JNIEnv,
    _class: JClass,
    engine_ptr: jlong,
    tsv: JString,
) -> jint {
    let tsv_str = get_string(&mut env, &tsv);
    catch_unwind(AssertUnwindSafe(|| unsafe {
        match engine_ref(engine_ptr) {
            Some(engine) => engine.import_user_dict_tsv(&tsv_str) as jint,
            None => 0,
        }
    }))
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::CandidateSource;

    #[test]
    fn test_serialize_candidates_json_contains_expected_fields() {
        let candidates = vec![
            Candidate {
                word: "今日".to_string(),
                matched_code: "gam1 jat6".to_string(),
                source: CandidateSource::Jyutping,
                score: 15000,
                consumed_chars: 6,
            },
            Candidate {
                word: "太陽".to_string(),
                matched_code: "sun".to_string(),
                source: CandidateSource::English,
                score: 12000,
                consumed_chars: 3,
            },
        ];

        let json_str = serialize_candidates_json(candidates.clone());
        let parsed: serde_json::Value = serde_json::from_str(&json_str).expect("JSON 解析應成功");
        let arr = parsed.as_array().expect("應為 JSON 陣列");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["word"], "今日");
        assert_eq!(arr[0]["matchedCode"], "gam1 jat6");
        assert_eq!(arr[0]["consumedChars"], 6);
        assert!(arr[0].get("consumed_chars").is_none(), "應只保留 camelCase 欄位");
        assert_eq!(arr[0]["source"], "粵拼");
        assert_eq!(arr[1]["word"], "太陽");
        assert_eq!(arr[1]["source"], "英文反查");

        let query_json = serialize_query_json("gam'jat".to_string(), candidates);
        let query_parsed: serde_json::Value =
            serde_json::from_str(&query_json).expect("query JSON 解析應成功");
        assert_eq!(query_parsed["segmented"], "gam'jat");
        assert_eq!(query_parsed["candidates"].as_array().unwrap().len(), 2);
        assert_eq!(query_parsed["candidates"][0]["word"], "今日");
    }

    #[test]
    fn test_init_engine_impl_and_cleanup() {
        let db_path = CpimeEngine::default_db_path();
        let db_str = db_path.to_string_lossy();
        let ptr = init_engine_impl(&db_str, "");
        assert_ne!(ptr, 0, "使用預設資料庫初始化引擎指標不應為 0");

        unsafe {
            let engine = engine_mut(ptr).expect("應能還原引擎指標");
            let cands = engine.lookup_with_limit("sun", 5);
            let json = serialize_candidates_json(cands);
            assert!(json.contains("\"word\":\"新\""));
            assert!(json.contains("\"consumedChars\":3"));
            drop(Box::from_raw(ptr as *mut CpimeEngine));
        }

        assert_eq!(init_engine_impl("", ""), 0);
        assert_eq!(init_engine_impl("/non/existent/cpime_dict.db", ""), 0);
    }
}
