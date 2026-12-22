//! CPIME-Next 核心雙軌檢索、個人詞頻學習與 Bigram 上下文混排引擎
//!
//! 負責管理 SQLite 詞庫連線、執行粵語軌（標準粵拼 / 多制式正規化 / 懶音容錯 / 首字母簡拼 / 聲調篩選 / 高頻前綴）
//! 與英文反查軌（精確匹配 / 高頻前綴匹配）查詢，並整合 `UserDict` 實作個人詞頻加權與前後字連帶排序。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags, Result as SqlResult};

use crate::decoder::SentenceDecoder;
use crate::en_sentence::{is_en_sentence_trigger, EnSentenceTranslator};
use crate::phonetics::{
    build_syllable_dag, expand_phonetic_queries_with_config, normalize_to_jyutping,
    parse_toned_query, sanitize_input, segment_hybrid_syllables, FuzzyConfig, SyllableKind,
};
use crate::phrase_composer::{PhraseComposer, PhraseCompositionEvent};
use crate::user_dict::{current_unix_micros, UserDict};

/// 候選詞來源標籤
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateSource {
    /// 標準粵拼、多制式正規化（教院/耶魯/劉錫祥/港式）或首字母簡拼
    Jyutping,
    /// 模糊音與懶音容錯（如 n/l、ng/零聲母、gw/g、-n/-ng 等）
    Fuzzy,
    /// 英漢反查詞庫（打英文直出中文）
    English,
    /// Bigram 前後字語境連帶推薦
    BigramContext,
    /// 使用者自造詞或個人記憶詞庫
    UserCustom,
    /// DAG 詞圖 + Viterbi 演算法產出之長句連打整句候選
    SentenceDecoded,
}

impl CandidateSource {
    /// 與規範文件對應之整句來源別名
    #[allow(non_upper_case_globals)]
    pub const Sentence: CandidateSource = CandidateSource::SentenceDecoded;

    /// 回傳繁體中文來源標籤名稱
    pub fn label(&self) -> &'static str {
        match self {
            CandidateSource::Jyutping => "粵拼",
            CandidateSource::Fuzzy => "懶音",
            CandidateSource::English => "英文反查",
            CandidateSource::BigramContext => "前後字連帶",
            CandidateSource::UserCustom => "個人詞庫",
            CandidateSource::SentenceDecoded => "整句連打",
        }
    }
}

impl fmt::Display for CandidateSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.label())
    }
}

/// 單一候選詞結構
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// 候選中文字詞（完整支援 UTF-8 四位元組香港擴展漢字，如 𨋢、嘅、喺）
    pub word: String,
    /// 匹配到的讀音或英文單字
    pub matched_code: String,
    /// 候選詞來源標籤（粵拼 / 懶音 / 英文反查 / 前後字連帶 / 個人詞庫 / 整句連打）
    pub source: CandidateSource,
    /// 內部排序權重分數
    pub score: i32,
    /// 選中此候選詞後應從原始 `input_buffer` 開頭消耗掉的英文字元數
    pub consumed_chars: usize,
}

/// 粵語軌內部查詢結果摘要
struct CantoneseTrackResult {
    candidates: Vec<Candidate>,
    /// 是否有非懶音的完整粵拼匹配（含標準粵拼與多制式正規化，不含簡拼與前綴）
    has_exact_or_normalized_full: bool,
    /// 是否有任何完整音節匹配（含懶音容錯）
    has_any_full_syllable: bool,
    /// 是否有高頻簡拼直接命中（如 `hg` -> 香港、`nh` -> 你好，避免 2 字母簡拼被低頻英語縮寫覆蓋）
    has_strong_abbr_match: bool,
}

/// 英文反查軌內部查詢結果摘要
struct EnglishTrackResult {
    candidates: Vec<Candidate>,
    /// 是否有精確英文單字匹配（用於精準判定短碼撞碼）
    has_exact_match: bool,
}

/// 輸出語體模式（道地口語 / 標準書面語）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputMode {
    /// 口語模式（預設）：優先輸出道地香港粵語用字（如：嘅、喺、唔、𨋢、佢哋、聽日）
    #[default]
    Colloquial,
    /// 書面語模式：自動將高頻粵音映射為標準書面語並提升非口語詞權重（如：的、在、不、升降機、他們、明天）
    Written,
}

/// 輸入模式（粵拼雙軌模式 / 英文直通模式 / 英譯粵整句模式）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputMode {
    /// 一般廣東話雙軌模式（粵拼 + 英文單字反查，並支援 `;` / `/` 前綴觸發英譯粵整句）
    #[default]
    Cantonese,
    /// 英文直通模式
    English,
    /// 英文整句直出廣東話模式（允許輸入空白鍵組成英文句子並即時組裝廣東話整句）
    EnSentenceMode,
}

/// 計算帶時間衰減的最近使用加成 (`latest_bonus`)，避免久遠誤點永久霸佔第 1 名
#[inline]
pub(crate) fn compute_latest_bonus(last_used_micros: i64, now_micros: i64) -> i32 {
    if last_used_micros <= 0 {
        return 0;
    }
    let age_secs = now_micros.saturating_sub(last_used_micros) / 1_000_000;
    if age_secs <= 600 {
        3_500
    } else if age_secs <= 3_600 {
        2_200
    } else if age_secs <= 86_400 {
        1_200
    } else {
        500
    }
}

/// 高頻「粵音直出書面語映射表」（於 `OutputMode::Written` 啟用時注入候選清單第 1~2 名）
pub(crate) fn written_cantonese_mapping(code: &str) -> Option<&'static [&'static str]> {
    match code {
        // 結構助詞與動詞
        "ge" => Some(&["的"]),
        "hai" => Some(&["是", "在"]),
        "mhai" => Some(&["不是"]),
        "haidou" => Some(&["正在", "在這裡", "在"]),
        "haibindou" => Some(&["在哪裡"]),
        "m" => Some(&["不", "沒"]),
        "mou" => Some(&["沒有"]),
        "jau" => Some(&["有"]),
        "zo" => Some(&["了"]),
        "gan" => Some(&["著", "正在"]),
        "gwo" => Some(&["過"]),
        "dou" => Some(&["都", "到"]),
        "zau" => Some(&["就"]),
        "zung" => Some(&["還", "仍"]),
        "sin" => Some(&["先"]),
        "tim" => Some(&["還", "再"]),
        "dak" => Some(&["行", "可以", "得"]),
        "mdak" => Some(&["不行"]),
        "msai" => Some(&["不用", "不必"]),
        "mhou" => Some(&["不要", "不好"]),
        "mgai" | "mgoi" => Some(&["請問", "謝謝", "勞駕"]),
        "doze" => Some(&["謝謝", "多謝"]),
        "deoimzyu" => Some(&["對不起"]),
        // 代名詞與指示詞
        "ngo" => Some(&["我"]),
        "ngodei" => Some(&["我們"]),
        "nei" => Some(&["你"]),
        "neidei" => Some(&["你們"]),
        "keoi" => Some(&["他", "她"]),
        "keoidei" => Some(&["他們", "她們"]),
        "keoideige" => Some(&["他們的"]),
        "ngodeige" => Some(&["我們的"]),
        "neideige" => Some(&["你們的"]),
        "di" => Some(&["些", "點"]),
        "nidi" => Some(&["這些"]),
        "godi" => Some(&["那些"]),
        "nigo" => Some(&["這個"]),
        "gogo" => Some(&["那個"]),
        "nidou" => Some(&["這裡"]),
        "godou" => Some(&["那裡"]),
        "gam" => Some(&["這麼", "那麼", "這樣"]),
        "gamjoeng" => Some(&["這樣"]),
        // 疑問詞
        "bingo" => Some(&["誰"]),
        "matje" | "me" => Some(&["什麼"]),
        "je" => Some(&["東西", "事情"]),
        "dimgaai" => Some(&["為什麼"]),
        "dim" => Some(&["怎麼"]),
        "dimjoeng" => Some(&["怎麼樣"]),
        "bindou" => Some(&["哪裡"]),
        "bingaan" => Some(&["哪間"]),
        "geido" => Some(&["多少"]),
        "geisi" => Some(&["什麼時候"]),
        "zoumat" | "zoume" => Some(&["做什麼"]),
        // 時間詞
        "gamjat" => Some(&["今天"]),
        "tingjat" => Some(&["明天"]),
        "camjat" | "kamjat" => Some(&["昨天"]),
        "cinjat" => Some(&["前天"]),
        "haujat" => Some(&["後天"]),
        "jigaa" => Some(&["現在"]),
        "tauzin" => Some(&["剛才"]),
        "zicin" => Some(&["以前"]),
        "zihau" => Some(&["之後"]),
        "ziuzou" => Some(&["早上"]),
        "ngaanzaau" => Some(&["下午"]),
        "jemaan" => Some(&["晚上"]),
        "maanhak" => Some(&["夜晚"]),
        "gamci" => Some(&["這次"]),
        "haaci" => Some(&["下次"]),
        "soengci" => Some(&["上次"]),
        // 常用名詞與稱謂
        "ukkei" => Some(&["家", "家裡"]),
        "gungsi" => Some(&["公司"]),
        "hokhaau" => Some(&["學校"]),
        "lip" => Some(&["升降機", "電梯"]),
        "diksi" => Some(&["計程車"]),
        "deitit" => Some(&["地鐵"]),
        "baasi" => Some(&["巴士", "公車"]),
        "saijou" => Some(&["洗手間", "廁所"]),
        "ciso" => Some(&["廁所"]),
        "nganbaau" => Some(&["錢包"]),
        "saigei" => Some(&["司機"]),
        "saifung" => Some(&["手機"]),
        "dinwaa" => Some(&["電話"]),
        "dinnou" => Some(&["電腦"]),
        "saulou" | "saijo" => Some(&["小孩", "小朋友"]),
        "sailou" => Some(&["弟弟"]),
        "gaaze" => Some(&["姐姐"]),
        "daailou" => Some(&["哥哥"]),
        "saikmui" | "muimui" => Some(&["妹妹"]),
        "lousi" => Some(&["老師"]),
        "pangjau" => Some(&["朋友"]),
        "saangji" => Some(&["生意"]),
        // 常用動詞與日常生活
        "tai" => Some(&["看"]),
        "taihei" => Some(&["看電影"]),
        "taisyu" => Some(&["看書"]),
        "sik" => Some(&["吃"]),
        "sikfaan" => Some(&["吃飯"]),
        "sikngaan" => Some(&["吃午飯"]),
        "sikzoucaan" => Some(&["吃早餐"]),
        "jam" => Some(&["喝"]),
        "jamcaa" => Some(&["喝茶", "飲茶"]),
        "jamseoi" => Some(&["喝水"]),
        "kinggai" => Some(&["聊天"]),
        "gong" | "waa" => Some(&["說"]),
        "teng" => Some(&["聽"]),
        "lai" => Some(&["來"]),
        "heoi" => Some(&["去"]),
        "faan" => Some(&["回", "返回"]),
        "faangung" => Some(&["上班"]),
        "fonggung" | "saugung" => Some(&["下班"]),
        "faanukkei" => Some(&["回家"]),
        "faanhok" => Some(&["上學"]),
        "fonghok" => Some(&["放學"]),
        "maaije" => Some(&["買東西"]),
        "maaidan" => Some(&["結帳", "買單"]),
        "haanggaai" => Some(&["逛街"]),
        "haanglou" => Some(&["走路"]),
        "daapce" => Some(&["乘車", "搭車"]),
        "fangaau" => Some(&["睡覺"]),
        "heisan" => Some(&["起床"]),
        "cungsan" | "cungloeng" => Some(&["洗澡"]),
        "zungji" => Some(&["喜歡"]),
        "mzungji" => Some(&["不喜歡"]),
        "gokdak" => Some(&["覺得"]),
        "zidou" => Some(&["知道"]),
        "mzidou" => Some(&["不知道"]),
        "sengjat" => Some(&["總是"]),
        "hoji" => Some(&["可以"]),
        "jinggoi" => Some(&["應該"]),
        "bongsau" => Some(&["幫忙"]),
        "wan" => Some(&["找"]),
        "bei" => Some(&["給"]),
        "naa" => Some(&["拿"]),
        "fong" => Some(&["放"]),
        "houdo" => Some(&["很多"]),
        "houhou" => Some(&["很好"]),
        "mco" => Some(&["不錯"]),
        "mouman" | "moumantai" => Some(&["沒問題"]),
        "mougaanjin" => Some(&["沒關係"]),
        _ => None,
    }
}

/// 記憶體高頻英文前綴索引項目（避免 SQLite 子查詢按字母截斷並使前綴查詢 < 0.05ms）
struct EnPrefixEntry {
    en_word: String,
    zh_word: String,
    is_colloquial: i32,
    weight: i32,
}

/// 記憶體高頻粵拼前綴索引項目
struct CantoPrefixEntry {
    toneless: String,
    zh_word: String,
    jyutping_toned: String,
    weight: i32,
    is_colloquial: i32,
}

struct PrefixIndex {
    en_buckets: [Vec<EnPrefixEntry>; 26],
    canto_buckets: [Vec<CantoPrefixEntry>; 26],
}

impl PrefixIndex {
    fn build(conn: &Connection, has_canto_colloquial: bool) -> Self {
        let mut en_buckets: [Vec<EnPrefixEntry>; 26] = std::array::from_fn(|_| Vec::new());
        let mut canto_buckets: [Vec<CantoPrefixEntry>; 26] = std::array::from_fn(|_| Vec::new());

        if let Ok(mut stmt) = conn.prepare(
            "SELECT en_word, zh_word, is_colloquial, weight
             FROM english_dict
             ORDER BY weight DESC
             LIMIT 20000",
        ) {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i32>(2)?,
                    row.get::<_, i32>(3)?,
                ))
            }) {
                for (en_word, zh_word, is_colloquial, weight) in rows.flatten() {
                    if let Some(first) = en_word.as_bytes().first() {
                        if (b'a'..=b'z').contains(first) {
                            en_buckets[(first - b'a') as usize].push(EnPrefixEntry {
                                en_word,
                                zh_word,
                                is_colloquial,
                                weight,
                            });
                        }
                    }
                }
            }
        }

        let canto_sql = if has_canto_colloquial {
            "SELECT toneless, zh_word, jyutping_toned, weight, COALESCE(is_colloquial, 0)
             FROM cantonese_dict
             ORDER BY weight DESC
             LIMIT 25000"
        } else {
            "SELECT toneless, zh_word, jyutping_toned, weight, 0
             FROM cantonese_dict
             ORDER BY weight DESC
             LIMIT 25000"
        };
        if let Ok(mut stmt) = conn.prepare(canto_sql) {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i32>(3)?,
                    row.get::<_, i32>(4)?,
                ))
            }) {
                for (toneless, zh_word, jyutping_toned, weight, is_colloquial) in rows.flatten() {
                    if let Some(first) = toneless.as_bytes().first() {
                        if (b'a'..=b'z').contains(first) {
                            canto_buckets[(first - b'a') as usize].push(CantoPrefixEntry {
                                toneless,
                                zh_word,
                                jyutping_toned,
                                weight,
                                is_colloquial,
                            });
                        }
                    }
                }
            }
        }

        Self {
            en_buckets,
            canto_buckets,
        }
    }

    fn query_english_prefix(&self, prefix: &str, limit: usize) -> Vec<&EnPrefixEntry> {
        let Some(first) = prefix.as_bytes().first() else {
            return Vec::new();
        };
        if !(b'a'..=b'z').contains(first) {
            return Vec::new();
        }
        let bucket = &self.en_buckets[(first - b'a') as usize];
        let mut out = Vec::with_capacity(limit);
        for entry in bucket {
            if entry.en_word.len() > prefix.len() && entry.en_word.starts_with(prefix) {
                out.push(entry);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    fn query_canto_prefix(&self, prefix: &str, limit: usize) -> Vec<&CantoPrefixEntry> {
        let Some(first) = prefix.as_bytes().first() else {
            return Vec::new();
        };
        if !(b'a'..=b'z').contains(first) {
            return Vec::new();
        }
        let bucket = &self.canto_buckets[(first - b'a') as usize];
        let mut out = Vec::with_capacity(limit);
        for entry in bucket {
            if entry.toneless.len() > prefix.len() && entry.toneless.starts_with(prefix) {
                out.push(entry);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }
}

/// 最近一次查詢結果快取（確保 `commit_candidate` 與前端候選清單索引完全一致、免重查，並保留整句分段供分段學習）
#[derive(Debug, Clone)]
struct LookupCache {
    raw_input: String,
    output_mode: OutputMode,
    en_sentence_mode: bool,
    fuzzy_config: FuzzyConfig,
    last_committed_word: Option<String>,
    candidates: Vec<Candidate>,
    sentence_segments: Option<(String, Vec<(String, String)>)>,
}

/// CPIME-Next 核心輸入法引擎
pub struct CpimeEngine {
    conn: Connection,
    /// 個人詞頻與 Bigram 語境記憶資料庫 (`user_dict.db`)
    pub user_dict: UserDict,
    /// 上一次上屏的字詞（用於 Bigram 前後字語境連帶）
    pub last_committed_word: Option<String>,
    /// 智慧自造詞滑動視窗與虛詞過濾合成器
    pub phrase_composer: PhraseComposer,
    /// 目前輸出語體模式（口語 / 書面語）
    pub output_mode: OutputMode,
    /// 目前輸入模式（預設粵拼雙軌，亦可切換為 `EnSentenceMode`）
    pub input_mode: InputMode,
    /// 是否開啟「英文整句直出廣東話模式」
    pub en_sentence_mode: bool,
    /// 可配置模糊音／懶音開關
    pub fuzzy_config: FuzzyConfig,
    /// 無痕模式（密碼欄等隱私情境下關閉學習寫入）
    pub incognito_mode: bool,
    /// 系統詞庫 `cantonese_dict` 是否帶有 `is_colloquial` 欄位
    has_canto_colloquial: bool,
    /// 記憶體高頻前綴索引
    prefix_index: PrefixIndex,
    /// 最近一次 `lookup_with_limit` 查詢快取
    last_lookup_cache: RefCell<Option<LookupCache>>,
}

/// `Engine` 型別別名，方便外部模組以 `Engine` 或 `CpimeEngine` 存取
pub type Engine = CpimeEngine;

impl CpimeEngine {
    /// 從指定的系統詞庫路徑初始化引擎（預設搭配 `:memory:` 個人詞庫，適合單元測試或獨立執行個體）
    pub fn open<P: AsRef<Path>>(db_path: P) -> SqlResult<Self> {
        let user_dict = UserDict::open_in_memory()?;
        Self::with_user_dict(db_path, user_dict)
    }

    /// 從指定的系統詞庫路徑與 `user_dict.db` 路徑初始化引擎
    pub fn open_with_user_dict<P1: AsRef<Path>, P2: AsRef<Path>>(
        db_path: P1,
        user_db_path: P2,
    ) -> SqlResult<Self> {
        let user_dict = UserDict::open(user_db_path)?;
        Self::with_user_dict(db_path, user_dict)
    }

    /// 從指定的系統詞庫路徑與已初始化的 `UserDict` 實例建立引擎（全程僅開啟 1 個唯讀系統詞庫連線）
    pub fn with_user_dict<P: AsRef<Path>>(db_path: P, user_dict: UserDict) -> SqlResult<Self> {
        let path_ref = db_path.as_ref();

        // 將路徑轉換為 SQLite URI 並附加 immutable=1，徹底免除唯讀詞庫在每次查詢時的 OS 檔案鎖 (LockFileEx) 開銷
        let canonical = path_ref
            .canonicalize()
            .unwrap_or_else(|_| path_ref.to_path_buf());
        let mut path_str = canonical.to_string_lossy().replace('\\', "/");
        if let Some(stripped) = path_str.strip_prefix("//?/") {
            path_str = stripped.to_string();
        }
        let uri = format!("file:///{}?immutable=1", path_str.trim_start_matches('/'));
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;

        let conn = Connection::open_with_flags(&uri, flags).or_else(|_| {
            Connection::open_with_flags(
                path_ref,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
        })?;

        // 啟用唯讀查詢最佳化、記憶體快取與 64MB Memory-Mapped I/O，確保單次查詢延遲低於 1ms
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16000;
             PRAGMA mmap_size = 67108864;",
        )?;

        let has_canto_colloquial = Self::detect_canto_colloquial_column(&conn);
        let prefix_index = PrefixIndex::build(&conn, has_canto_colloquial);
        let _ = user_dict.prune_stale_staging(30);

        let engine = Self {
            conn,
            user_dict,
            last_committed_word: None,
            phrase_composer: PhraseComposer::new(),
            output_mode: OutputMode::Colloquial,
            input_mode: InputMode::Cantonese,
            en_sentence_mode: false,
            fuzzy_config: FuzzyConfig::default(),
            incognito_mode: false,
            has_canto_colloquial,
            prefix_index,
            last_lookup_cache: RefCell::new(None),
        };
        let _ = engine.lookup_with_limit("sun", 1);
        let _ = engine.lookup_with_limit("aftern", 1);
        let _ = engine.lookup_with_limit("gamjat", 1);
        engine.invalidate_lookup_cache();
        Ok(engine)
    }

    fn detect_canto_colloquial_column(conn: &Connection) -> bool {
        let Ok(mut stmt) = conn.prepare("PRAGMA table_info(cantonese_dict)") else {
            return false;
        };
        let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
            return false;
        };
        let found = rows.flatten().any(|name| name == "is_colloquial");
        found
    }

    #[inline]
    fn invalidate_lookup_cache(&self) {
        *self.last_lookup_cache.borrow_mut() = None;
    }

    /// 供外部模組取得系統詞庫唯讀連線參考
    pub fn sys_connection(&self) -> &Connection {
        &self.conn
    }

    /// 設定是否啟用無痕模式（例如輸入密碼時暫停所有個人詞庫學習）
    pub fn set_incognito_mode(&mut self, enabled: bool) {
        self.incognito_mode = enabled;
        if enabled {
            self.phrase_composer.break_sequence();
        }
    }

    /// 取得目前是否處於無痕模式
    pub fn is_incognito_mode(&self) -> bool {
        self.incognito_mode
    }

    /// 設定模糊音／懶音開關設定
    pub fn set_fuzzy_config(&mut self, config: FuzzyConfig) {
        self.fuzzy_config = config;
        self.invalidate_lookup_cache();
    }

    /// 取得目前模糊音／懶音開關設定
    pub fn get_fuzzy_config(&self) -> FuzzyConfig {
        self.fuzzy_config
    }

    /// 設定是否啟用「英文整句直出廣東話模式」
    pub fn set_en_sentence_mode(&mut self, enabled: bool) {
        self.en_sentence_mode = enabled;
        self.input_mode = if enabled {
            InputMode::EnSentenceMode
        } else if self.input_mode == InputMode::EnSentenceMode {
            InputMode::Cantonese
        } else {
            self.input_mode
        };
        self.invalidate_lookup_cache();
    }

    /// 取得目前是否啟用「英文整句直出廣東話模式」
    pub fn is_en_sentence_mode(&self) -> bool {
        self.en_sentence_mode
    }

    /// 設定輸入模式（同步維護 `en_sentence_mode` 狀態）
    pub fn set_input_mode(&mut self, mode: InputMode) {
        self.input_mode = mode;
        self.en_sentence_mode = mode == InputMode::EnSentenceMode;
        self.invalidate_lookup_cache();
    }

    /// 取得目前輸入模式
    pub fn get_input_mode(&self) -> InputMode {
        self.input_mode
    }

    /// 判斷給定輸入是否觸發英文整句直出廣東話模式（獨立模式開關、`;` / `/` 前綴、或含空白的英文句子）
    pub fn is_en_sentence_input(&self, raw_input: &str) -> bool {
        is_en_sentence_trigger(raw_input, self.en_sentence_mode)
    }

    /// 設定輸出語體模式（口語 / 書面語）
    pub fn set_output_mode(&mut self, mode: OutputMode) {
        self.output_mode = mode;
        self.invalidate_lookup_cache();
    }

    /// 取得目前輸出語體模式（口語 / 書面語）
    pub fn get_output_mode(&self) -> OutputMode {
        self.output_mode
    }

    /// 重新載入個人記憶詞庫 (`user_dict.db`)
    pub fn reload_user_dict(&mut self) -> SqlResult<()> {
        self.invalidate_lookup_cache();
        self.user_dict.reload()
    }

    /// 清理超過 `max_age_days` 天未轉正的自造詞觀察期草稿
    pub fn prune_stale_custom_phrases(&self, max_age_days: u64) -> usize {
        self.user_dict.prune_stale_staging(max_age_days)
    }

    /// 匯出個人記憶詞庫為可攜 TSV 格式
    pub fn export_user_dict_tsv(&self) -> String {
        self.user_dict.export_tsv()
    }

    /// 從可攜 TSV 格式匯入個人記憶詞條
    pub fn import_user_dict_tsv(&self, tsv: &str) -> usize {
        self.invalidate_lookup_cache();
        self.user_dict.import_tsv(tsv)
    }

    /// 自動尋找預設的 `/core/assets/cpime_dict.db` 並開啟引擎（搭配 `:memory:` 個人詞庫）
    pub fn open_default() -> SqlResult<Self> {
        let db_path = Self::default_db_path();
        Self::open(db_path)
    }

    /// 自動尋找預設系統詞庫並搭配指定的 `user_dict.db` 路徑開啟引擎
    pub fn open_default_with_user_dict<P: AsRef<Path>>(user_db_path: P) -> SqlResult<Self> {
        let db_path = Self::default_db_path();
        Self::open_with_user_dict(db_path, user_db_path)
    }

    /// 取得預設系統詞庫路徑 (`/core/assets/cpime_dict.db`)
    pub fn default_db_path() -> PathBuf {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        manifest_dir.join("assets").join("cpime_dict.db")
    }

    /// 取得預設個人詞庫路徑 (`/core/assets/user_dict.db`)
    pub fn default_user_db_path() -> PathBuf {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        manifest_dir.join("assets").join("user_dict.db")
    }

    /// 清空當前上下文狀態（供換行、分段或點擊其他視窗時重置 `last_committed_word` 並結算清空自造詞緩衝區）
    pub fn clear_context(&mut self) {
        self.last_committed_word = None;
        if self.incognito_mode {
            self.phrase_composer.break_sequence();
        } else {
            let _ = self
                .phrase_composer
                .flush_with_conn(&mut self.user_dict, Some(&self.conn));
        }
        self.invalidate_lookup_cache();
    }

    /// 取消當前上下文（重置 `last_committed_word` 並直接切斷自造詞緩衝區而不結算寫入，適合退格刪字等修正動作）
    pub fn cancel_context(&mut self) {
        self.last_committed_word = None;
        self.phrase_composer.break_sequence();
        self.invalidate_lookup_cache();
    }

    /// 當使用者按 Backspace、輸入英文反查詞或選中過長多字詞時，切斷自造詞合成序列
    pub fn break_sequence(&mut self) {
        self.phrase_composer.break_sequence();
    }

    /// 結算並清空目前自造詞緩衝區（如遇到標點符號、空白鍵或視窗切換）
    pub fn flush_custom_phrases(&mut self) -> Vec<PhraseCompositionEvent> {
        if self.incognito_mode {
            self.phrase_composer.break_sequence();
            return Vec::new();
        }
        self.phrase_composer
            .flush_with_conn(&mut self.user_dict, Some(&self.conn))
    }

    /// 執行雙軌混合與個人記憶加權查詢，預設回傳前 9 個排序後的候選詞
    pub fn get_candidates(&self, input: &str) -> Vec<Candidate> {
        self.lookup_with_limit(input, 9)
    }

    /// 執行雙軌混合與個人記憶加權查詢（`get_candidates` 之別名，維持既有 API 相容）
    pub fn lookup(&self, raw_input: &str) -> Vec<Candidate> {
        self.lookup_with_limit(raw_input, 9)
    }

    /// 執行雙軌混合與個人記憶加權查詢並指定最大候選詞數量（並快取結果供 `commit_candidate` 對齊索引）
    pub fn lookup_with_limit(&self, raw_input: &str, limit: usize) -> Vec<Candidate> {
        if limit == 0 || raw_input.trim().is_empty() {
            return Vec::new();
        }
        let (candidates, sentence_segments) =
            self.lookup_with_limit_uncached_inner(raw_input, limit);
        *self.last_lookup_cache.borrow_mut() = Some(LookupCache {
            raw_input: raw_input.to_string(),
            output_mode: self.output_mode,
            en_sentence_mode: self.en_sentence_mode,
            fuzzy_config: self.fuzzy_config,
            last_committed_word: self.last_committed_word.clone(),
            candidates: candidates.clone(),
            sentence_segments,
        });
        candidates
    }

    fn lookup_with_limit_uncached_inner(
        &self,
        raw_input: &str,
        limit: usize,
    ) -> (Vec<Candidate>, Option<(String, Vec<(String, String)>)>) {
        if limit == 0 || raw_input.trim().is_empty() {
            return (Vec::new(), None);
        }

        // 英文整句直出廣東話模式：獨立開關、`;` / `/` 免切換前綴，或包含空格的多字英文句子
        if self.is_en_sentence_input(raw_input) {
            let mut sentence_cands = EnSentenceTranslator::translate_en_sentence_with_conn(
                raw_input,
                self.output_mode,
                Some(&self.conn),
            );
            sentence_cands.truncate(limit);
            return (sentence_cands, None);
        }

        let (cleaned, tone_filter) = parse_toned_query(raw_input);
        if cleaned.is_empty() {
            return (Vec::new(), None);
        }

        let canto_res = self.query_cantonese_track(&cleaned, tone_filter);
        let eng_res = self.query_english_track(&cleaned, canto_res.has_any_full_syllable);

        let syllables = segment_hybrid_syllables(raw_input);
        let is_all_full_cantonese = syllables.len() >= 2
            && syllables.iter().all(|s| match &s.kind {
                SyllableKind::Full(jp) => jp.len() >= 2 || jp == "m",
                SyllableKind::Abbr(_) => false,
            });

        let has_canto_full_or_fuzzy = canto_res.has_any_full_syllable;
        let is_short_collision =
            cleaned.len() <= 4 && canto_res.has_any_full_syllable && eng_res.has_exact_match;
        let is_pure_or_long_english = !eng_res.candidates.is_empty()
            && ((!canto_res.has_any_full_syllable
                && !canto_res.has_strong_abbr_match
                && !is_all_full_cantonese)
                || (cleaned.len() >= 5
                    && !canto_res.has_exact_or_normalized_full
                    && (eng_res.has_exact_match || !is_all_full_cantonese)));

        // 先保留較寬的雙軌候選池，避免排名較後的系統候選詞在加權前被截斷
        let pool_limit = limit.max(30);
        let mut candidates = self.merge_dual_tracks(
            &cleaned,
            canto_res,
            eng_res,
            is_short_collision,
            is_pure_or_long_english,
            pool_limit,
        );

        // 整合 user_unigrams（含自造詞）與 user_bigrams 動態加權排序
        self.apply_user_learning(&cleaned, &mut candidates);

        let full_consumed = raw_input.len();
        for cand in &mut candidates {
            cand.consumed_chars = full_consumed;
        }

        // 英文長單字與短碼撞碼保護：維持原本雙軌排序，不拆解為粵語長句
        if !is_short_collision && !is_pure_or_long_english && syllables.len() >= 2 {
            let has_whole_word_match = has_canto_full_or_fuzzy
                || candidates.iter().any(|c| {
                    matches!(
                        c.source,
                        CandidateSource::UserCustom | CandidateSource::BigramContext
                    )
                });
            let has_abbr_node = syllables
                .iter()
                .any(|s| matches!(s.kind, SyllableKind::Abbr(_)));
            let has_full_node = syllables
                .iter()
                .any(|s| matches!(s.kind, SyllableKind::Full(_)));
            let is_hybrid_two_syllable = syllables.len() == 2 && has_abbr_node && has_full_node;

            if has_whole_word_match && syllables.len() == 2 && !is_hybrid_two_syllable {
                candidates.truncate(limit);
                return (candidates, None);
            }

            let decoded_opt = if let Some(dag) = build_syllable_dag(raw_input) {
                SentenceDecoder::decode_dag(
                    &self.conn,
                    &self.user_dict,
                    self.output_mode,
                    self.last_committed_word.as_deref(),
                    raw_input,
                    &dag,
                    &self.fuzzy_config,
                )
            } else {
                SentenceDecoder::decode_with_config(
                    &self.conn,
                    &self.user_dict,
                    self.output_mode,
                    self.last_committed_word.as_deref(),
                    raw_input,
                    &syllables,
                    &self.fuzzy_config,
                )
            };

            if let Some(decoded) = decoded_opt {
                let mut combined =
                    Vec::with_capacity(limit.max(decoded.prefix_candidates.len() + 4));
                let mut seen_words = HashSet::new();
                let segs_record = if !decoded.segments.is_empty() {
                    Some((decoded.full_sentence.clone(), decoded.segments))
                } else {
                    None
                };

                if !has_whole_word_match
                    && (syllables.len() >= 3
                        || is_all_full_cantonese
                        || (is_hybrid_two_syllable && decoded.is_single_whole_word))
                {
                    // 情況 B1：多詞連打長句（含全拼、混合與純簡拼），或 2 音節混合整詞命中，
                    // 將 Viterbi 解碼結果置於第 1 順位，第 2~9 位放開頭前綴詞/單字
                    let sentence_cand = Candidate {
                        word: decoded.full_sentence,
                        matched_code: decoded.matched_code,
                        source: CandidateSource::SentenceDecoded,
                        score: decoded.total_score,
                        consumed_chars: full_consumed,
                    };
                    seen_words.insert(sentence_cand.word.clone());
                    combined.push(sentence_cand);

                    for p_cand in decoded.prefix_candidates {
                        if seen_words.insert(p_cand.word.clone()) {
                            combined.push(p_cand);
                        }
                    }
                    for cand in candidates {
                        if seen_words.insert(cand.word.clone()) {
                            combined.push(cand);
                        }
                    }
                } else {
                    // 情況 A（完整詞命中）與情況 B2（2 音節未登入詞保留觀察期與刪除記憶）
                    for cand in candidates {
                        if seen_words.insert(cand.word.clone()) {
                            combined.push(cand);
                        }
                    }
                    for p_cand in decoded.prefix_candidates {
                        if seen_words.insert(p_cand.word.clone()) {
                            combined.push(p_cand);
                        }
                    }
                }

                combined.truncate(limit);
                return (combined, segs_record);
            }
        }

        candidates.truncate(limit);
        (candidates, None)
    }

    /// 當使用者選中第 `index` 個候選詞（0-based）時，自動更新 `user_dict`、維護 `last_committed_word`，
    /// 並透過 `PhraseComposer` 執行單字與多字詞滑動視窗合成與廣東話虛詞過濾
    pub fn commit_candidate(&mut self, input: &str, index: usize) -> Option<String> {
        let cached = self
            .last_lookup_cache
            .borrow()
            .as_ref()
            .and_then(|cache| {
                if cache.raw_input == input
                    && cache.output_mode == self.output_mode
                    && cache.en_sentence_mode == self.en_sentence_mode
                    && cache.fuzzy_config == self.fuzzy_config
                    && cache.last_committed_word == self.last_committed_word
                    && index < cache.candidates.len()
                {
                    Some((
                        cache.candidates[index].clone(),
                        cache.sentence_segments.clone(),
                    ))
                } else {
                    None
                }
            });

        let (chosen, cached_segments) = match cached {
            Some(pair) => pair,
            None => {
                let fetch_limit = (index + 1).max(60);
                let (candidates, segs) = self.lookup_with_limit_uncached_inner(input, fetch_limit);
                (candidates.into_iter().nth(index)?, segs)
            }
        };
        self.invalidate_lookup_cache();

        // 英譯粵整句上屏不寫入個人詞庫，避免整句英文原文污染 user_unigrams
        if self.is_en_sentence_input(input) {
            self.phrase_composer.break_sequence();
            self.last_committed_word = None;
            return Some(chosen.word);
        }

        // 無痕模式下不上寫個人詞庫與自造詞觀察
        if self.incognito_mode {
            self.phrase_composer.break_sequence();
            self.last_committed_word = None;
            return Some(chosen.word);
        }

        let consumed = chosen.consumed_chars.min(input.len());
        let consumed_slice = if consumed > 0 {
            &input[..consumed]
        } else {
            input
        };
        let cleaned = sanitize_input(consumed_slice);
        let code = if cleaned.is_empty() {
            consumed_slice.trim()
        } else {
            &cleaned
        };

        // 若選中 SentenceDecoded 整句候選，將各分段詞彙分別寫入 Unigram 與相鄰 Bigram，並將 last_committed_word 設為尾詞
        if chosen.source == CandidateSource::SentenceDecoded {
            if let Some((ref full_str, ref segs)) = cached_segments {
                if full_str == &chosen.word && !segs.is_empty() {
                    let sp = self.user_dict.begin_savepoint();
                    let mut prev = self.last_committed_word.clone();
                    for (seg_word, seg_code) in segs {
                        let clean_seg_code = sanitize_input(seg_code);
                        let code_to_record = if clean_seg_code.is_empty() {
                            code
                        } else {
                            clean_seg_code.as_str()
                        };
                        self.user_dict.record_selection(
                            code_to_record,
                            seg_word,
                            prev.as_deref(),
                        );
                        prev = Some(seg_word.clone());
                    }
                    if sp {
                        self.user_dict.release_savepoint();
                    }
                    self.last_committed_word = prev;
                    self.phrase_composer.break_sequence();
                    return Some(chosen.word);
                }
            }
        }

        let sp = self.user_dict.begin_savepoint();
        self.user_dict
            .record_selection(code, &chosen.word, self.last_committed_word.as_deref());
        self.last_committed_word = Some(chosen.word.clone());

        // 整合 PhraseComposer 智慧自造詞自動合成：
        // - 英文反查詞或整句連打或 >=4 字長詞不進入滑動視窗
        // - 1~3 字粵拼選詞送入滑動視窗，支援「單字 + 單字」與「陳 + 大文」「香港 + 仔」等多字組合造詞
        let char_count = chosen.word.chars().count();
        if chosen.source == CandidateSource::English
            || chosen.source == CandidateSource::SentenceDecoded
            || char_count == 0
            || char_count >= 4
        {
            self.phrase_composer.break_sequence();
        } else {
            self.phrase_composer.on_word_selected(
                &chosen.word,
                &chosen.matched_code,
                code,
                &mut self.user_dict,
                Some(&self.conn),
            );
        }
        if sp {
            self.user_dict.release_savepoint();
        }

        Some(chosen.word)
    }

    /// 當使用者直接點選無碼聯想詞 (`BigramContext`) 時，更新 Bigram 次數與 `last_committed_word` 以推進下一層聯想
    pub fn commit_prediction(&mut self, zh_word: &str, matched_code: &str) {
        let word = zh_word.trim();
        if word.is_empty() {
            return;
        }
        if self.incognito_mode {
            self.phrase_composer.break_sequence();
            self.last_committed_word = None;
            self.invalidate_lookup_cache();
            return;
        }
        let code = matched_code.trim();
        if !code.is_empty() {
            self.user_dict
                .record_selection(code, word, self.last_committed_word.as_deref());
        }
        self.last_committed_word = Some(word.to_string());
        self.phrase_composer.break_sequence();
        self.invalidate_lookup_cache();
    }

    /// 當目前沒有輸入任何拼音，但 `last_committed_word` 存在時，直接從 `user_bigrams` 撈出最常接在該詞後面的聯想詞
    pub fn get_predictions(&self, limit: usize) -> Vec<Candidate> {
        if limit == 0 || self.incognito_mode {
            return Vec::new();
        }
        let prev_word = match self.last_committed_word.as_deref() {
            Some(w) if !w.trim().is_empty() => w,
            _ => return Vec::new(),
        };

        let entries = self.user_dict.query_predictions(prev_word, limit * 2);
        let mut results = Vec::with_capacity(entries.len().min(limit));
        let mut seen = HashSet::new();

        for entry in entries {
            if seen.insert(entry.zh_word.clone()) {
                let score = 8_000 + (entry.freq * 500).min(4_000);
                results.push(Candidate {
                    word: entry.zh_word,
                    matched_code: entry.next_code,
                    source: CandidateSource::BigramContext,
                    score,
                    consumed_chars: 0,
                });
                if results.len() >= limit {
                    break;
                }
            }
        }
        results
    }

    /// 便捷轉發：記錄使用者選字並同步更新 `last_committed_word`
    pub fn record_selection(&mut self, input_code: &str, zh_word: &str, prev_word: Option<&str>) {
        if self.incognito_mode {
            return;
        }
        self.user_dict
            .record_selection(input_code, zh_word, prev_word);
        self.last_committed_word = Some(zh_word.trim().to_string());
        self.invalidate_lookup_cache();
    }

    /// 便捷轉發：註冊使用者自造詞（同時支援全拼 `toneless_code` 與簡拼 `abbr_code`）
    pub fn record_custom_phrase(&self, toneless_code: &str, abbr_code: &str, zh_phrase: &str) {
        if self.incognito_mode {
            return;
        }
        self.user_dict
            .record_custom_phrase(toneless_code, abbr_code, zh_phrase);
        self.invalidate_lookup_cache();
    }

    /// 便捷轉發：刪除誤選的個人記憶詞條
    pub fn remove_user_word(&self, input_code: &str, zh_word: &str) {
        self.user_dict.remove_user_word(input_code, zh_word);
        self.invalidate_lookup_cache();
    }

    /// 套用個人詞頻 (`user_unigrams`) 與上下文連帶 (`user_bigrams`) 動態加權公式（含時間衰減 `latest_bonus`）
    fn apply_user_learning(&self, cleaned: &str, candidates: &mut Vec<Candidate>) {
        let uni_entries = self.user_dict.query_unigrams(cleaned);
        let bi_entries = match self.last_committed_word.as_deref() {
            Some(prev) if !prev.is_empty() => self.user_dict.query_bigrams(prev, cleaned),
            _ => Vec::new(),
        };

        if uni_entries.is_empty() && bi_entries.is_empty() {
            return;
        }

        let now_micros = current_unix_micros();
        let max_last_used = uni_entries.iter().map(|e| e.last_used).max();
        let mut uni_map: HashMap<String, (i32, bool)> = HashMap::with_capacity(uni_entries.len());
        for entry in &uni_entries {
            let freq_bonus = (entry.freq * 400).min(5_000);
            let latest_bonus = if Some(entry.last_used) == max_last_used && entry.last_used > 0 {
                compute_latest_bonus(entry.last_used, now_micros)
            } else {
                0
            };
            let custom_bonus = if entry.is_custom && entry.freq >= 2 {
                5_500
            } else {
                0
            };
            uni_map.insert(
                entry.zh_word.clone(),
                (
                    freq_bonus + latest_bonus + custom_bonus,
                    entry.is_custom,
                ),
            );
        }

        let mut bi_map: HashMap<String, i32> = HashMap::with_capacity(bi_entries.len());
        for entry in &bi_entries {
            let bi_bonus = 8_000 + (entry.freq * 500).min(4_000);
            bi_map.insert(entry.zh_word.clone(), bi_bonus);
        }

        let mut existing_words = HashSet::with_capacity(candidates.len());
        for cand in candidates.iter_mut() {
            existing_words.insert(cand.word.clone());
            if let Some(&(uni_bonus, is_custom)) = uni_map.get(&cand.word) {
                cand.score += uni_bonus;
                if is_custom && cand.source != CandidateSource::BigramContext {
                    cand.source = CandidateSource::UserCustom;
                }
            }
            if let Some(&bi_bonus) = bi_map.get(&cand.word) {
                cand.score += bi_bonus;
                cand.source = CandidateSource::BigramContext;
            }
        }

        // 將尚未出現在系統候選清單中的使用者自造詞或記憶詞條補入候選池
        for entry in &uni_entries {
            if existing_words.insert(entry.zh_word.clone()) {
                let (uni_bonus, is_custom) = uni_map[&entry.zh_word];
                let bi_bonus = bi_map.get(&entry.zh_word).copied().unwrap_or(0);
                let base_score = 20_000;
                let source = if bi_bonus > 0 {
                    CandidateSource::BigramContext
                } else if is_custom {
                    CandidateSource::UserCustom
                } else {
                    CandidateSource::Jyutping
                };
                candidates.push(Candidate {
                    word: entry.zh_word.clone(),
                    matched_code: cleaned.to_string(),
                    source,
                    score: base_score + uni_bonus + bi_bonus,
                    consumed_chars: cleaned.len(),
                });
            }
        }

        for entry in &bi_entries {
            if existing_words.insert(entry.zh_word.clone()) {
                let bi_bonus = bi_map[&entry.zh_word];
                let base_score = 20_000;
                candidates.push(Candidate {
                    word: entry.zh_word.clone(),
                    matched_code: cleaned.to_string(),
                    source: CandidateSource::BigramContext,
                    score: base_score + bi_bonus,
                    consumed_chars: cleaned.len(),
                });
            }
        }

        candidates.sort_by(|a, b| b.score.cmp(&a.score));
    }

    /// 判斷 `jyutping_toned` 是否符合指定的聲調數字（1..=6）
    #[inline]
    fn matches_tone_filter(toned_jp: &str, tone: u8) -> bool {
        let target_byte = b'0' + tone;
        toned_jp
            .split_whitespace()
            .last()
            .is_some_and(|syl| syl.as_bytes().last().copied() == Some(target_byte))
    }

    /// 為簡拼字串產生雙向 `n <-> l` 懶音變體（最多展開前 2 個 n/l 位置，避免組合爆炸）
    fn expand_abbr_nl_variants(cleaned: &str) -> Vec<String> {
        let mut variants = vec![cleaned.to_string()];
        let mut positions = Vec::new();
        for (idx, b) in cleaned.bytes().enumerate() {
            if b == b'n' || b == b'l' {
                positions.push(idx);
                if positions.len() >= 2 {
                    break;
                }
            }
        }
        for pos in positions {
            let current_len = variants.len();
            for i in 0..current_len {
                let mut bytes = variants[i].as_bytes().to_vec();
                bytes[pos] = if bytes[pos] == b'n' { b'l' } else { b'n' };
                if let Ok(swapped) = String::from_utf8(bytes) {
                    if !variants.contains(&swapped) {
                        variants.push(swapped);
                    }
                }
            }
        }
        variants.into_iter().skip(1).collect()
    }

    /// 查詢粵語軌：包含標準粵拼、多方案正規化、可配置懶音容錯、首字母簡拼、聲調篩選與高頻前綴匹配
    fn query_cantonese_track(
        &self,
        cleaned: &str,
        tone_filter: Option<u8>,
    ) -> CantoneseTrackResult {
        let mut raw_candidates: Vec<Candidate> = Vec::new();
        let mut has_exact_or_normalized_full = false;
        let mut has_any_full_syllable = false;
        let mut has_strong_abbr_match = false;

        // 1. 展開多拼音正規化 + 可配置懶音容錯變體
        let expanded_queries = expand_phonetic_queries_with_config(cleaned, &self.fuzzy_config);

        // 1a. 若處於書面語模式 (OutputMode::Written)，優先將高頻「粵音直出書面語」注入候選清單第 1~2 名
        if self.output_mode == OutputMode::Written {
            for pq in &expanded_queries {
                if let Some(written_words) = written_cantonese_mapping(&pq.jyutping) {
                    has_any_full_syllable = true;
                    let source = if pq.is_fuzzy {
                        CandidateSource::Fuzzy
                    } else {
                        has_exact_or_normalized_full = true;
                        CandidateSource::Jyutping
                    };
                    for (idx, &w_word) in written_words.iter().enumerate() {
                        raw_candidates.push(Candidate {
                            word: w_word.to_string(),
                            matched_code: pq.jyutping.clone(),
                            source,
                            score: 25_000 - (idx as i32 * 100) + pq.penalty,
                            consumed_chars: cleaned.len(),
                        });
                    }
                }
            }
        }

        let toneless_sql = if self.has_canto_colloquial {
            "SELECT zh_word, jyutping_toned, weight, COALESCE(is_colloquial, 0) FROM cantonese_dict WHERE toneless = ?1 ORDER BY weight DESC LIMIT 30"
        } else {
            "SELECT zh_word, jyutping_toned, weight, 0 FROM cantonese_dict WHERE toneless = ?1 ORDER BY weight DESC LIMIT 30"
        };
        if let Ok(mut stmt) = self.conn.prepare_cached(toneless_sql) {
            for pq in &expanded_queries {
                if let Ok(rows) = stmt.query_map(params![&pq.jyutping], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i32>(2)?,
                        row.get::<_, i32>(3)?,
                    ))
                }) {
                    for (word, toned_jp, freq, is_colloquial) in rows.flatten() {
                        has_any_full_syllable = true;
                        let (source, base_bonus) = if pq.is_fuzzy {
                            (CandidateSource::Fuzzy, 8_000)
                        } else {
                            has_exact_or_normalized_full = true;
                            (CandidateSource::Jyutping, 10_000)
                        };
                        let tone_bonus = match tone_filter {
                            Some(t) if Self::matches_tone_filter(&toned_jp, t) => 4_000,
                            Some(_) => -2_500,
                            None => 0,
                        };
                        let written_penalty =
                            if self.output_mode == OutputMode::Written && is_colloquial != 0 {
                                -1_500
                            } else {
                                0
                            };
                        raw_candidates.push(Candidate {
                            word,
                            matched_code: toned_jp,
                            source,
                            score: freq + pq.penalty + base_bonus + tone_bonus + written_penalty,
                            consumed_chars: cleaned.len(),
                        });
                    }
                }
            }
        }

        // 2. 首字母簡拼查詢 (abbr = cleaned，含雙向 n<->l 與非首字位置支援)
        let abbr_sql = if self.has_canto_colloquial {
            "SELECT zh_word, jyutping_toned, weight, COALESCE(is_colloquial, 0) FROM cantonese_dict WHERE abbr = ?1 ORDER BY weight DESC LIMIT 15"
        } else {
            "SELECT zh_word, jyutping_toned, weight, 0 FROM cantonese_dict WHERE abbr = ?1 ORDER BY weight DESC LIMIT 15"
        };
        if let Ok(mut stmt) = self.conn.prepare_cached(abbr_sql) {
            // 2a. 直接簡拼匹配
            if let Ok(rows) = stmt.query_map(params![cleaned], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i32>(2)?,
                    row.get::<_, i32>(3)?,
                ))
            }) {
                for (word, toned_jp, freq, is_colloquial) in rows.flatten() {
                    if freq >= 8_000 {
                        has_strong_abbr_match = true;
                    }
                    let written_penalty =
                        if self.output_mode == OutputMode::Written && is_colloquial != 0 {
                            -1_500
                        } else {
                            0
                        };
                    raw_candidates.push(Candidate {
                        word,
                        matched_code: toned_jp,
                        source: CandidateSource::Jyutping,
                        score: freq + 5_000 + written_penalty,
                        consumed_chars: cleaned.len(),
                    });
                }
            }

            // 2b. 雙向 n <-> l 簡拼懶音容錯（含非首字位置）
            if self.fuzzy_config.n_l {
                for fuzzy_abbr in Self::expand_abbr_nl_variants(cleaned) {
                    if let Ok(rows) = stmt.query_map(params![&fuzzy_abbr], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i32>(2)?,
                            row.get::<_, i32>(3)?,
                        ))
                    }) {
                        for (word, toned_jp, freq, is_colloquial) in rows.flatten() {
                            let written_penalty =
                                if self.output_mode == OutputMode::Written && is_colloquial != 0 {
                                    -1_500
                                } else {
                                    0
                                };
                            raw_candidates.push(Candidate {
                                word,
                                matched_code: toned_jp,
                                source: CandidateSource::Fuzzy,
                                score: freq + 4_000 + written_penalty,
                                consumed_chars: cleaned.len(),
                            });
                        }
                    }
                }
            }
        }

        // 3. 粵拼前綴查詢（優先走記憶體高頻前綴索引，不足再補 B-Tree 範圍掃描）
        if cleaned.len() >= 2 && raw_candidates.len() < 15 {
            let norm_queries = normalize_to_jyutping(cleaned);
            let mut prefix_hits = 0usize;
            for nq in &norm_queries {
                for entry in self.prefix_index.query_canto_prefix(&nq.jyutping, 15) {
                    let written_penalty =
                        if self.output_mode == OutputMode::Written && entry.is_colloquial != 0 {
                            -1_500
                        } else {
                            0
                        };
                    raw_candidates.push(Candidate {
                        word: entry.zh_word.clone(),
                        matched_code: entry.jyutping_toned.clone(),
                        source: CandidateSource::Jyutping,
                        score: entry.weight + nq.penalty + 1_000 + written_penalty,
                        consumed_chars: cleaned.len(),
                    });
                    prefix_hits += 1;
                }
            }

            if prefix_hits < 10 {
                if let Ok(mut stmt) = self.conn.prepare_cached(
                    "SELECT zh_word, jyutping_toned, weight FROM (SELECT zh_word, jyutping_toned, weight FROM cantonese_dict WHERE toneless > ?1 AND toneless < ?2 LIMIT 300) ORDER BY weight DESC LIMIT 15",
                ) {
                    for nq in &norm_queries {
                        if let Some(upper) = next_prefix_bound(&nq.jyutping) {
                            if let Ok(rows) = stmt.query_map(params![&nq.jyutping, &upper], |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, String>(1)?,
                                    row.get::<_, i32>(2)?,
                                ))
                            }) {
                                for (word, toned_jp, freq) in rows.flatten() {
                                    raw_candidates.push(Candidate {
                                        word,
                                        matched_code: toned_jp,
                                        source: CandidateSource::Jyutping,
                                        score: freq + nq.penalty + 1_000,
                                        consumed_chars: cleaned.len(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        // 依分數高低排序並針對相同字詞去重（保留最高分與對應來源）
        raw_candidates.sort_by(|a, b| b.score.cmp(&a.score));
        let mut deduped = Vec::with_capacity(raw_candidates.len());
        let mut seen = HashSet::new();
        for cand in raw_candidates {
            if seen.insert(cand.word.clone()) {
                deduped.push(cand);
            }
        }

        CantoneseTrackResult {
            candidates: deduped,
            has_exact_or_normalized_full,
            has_any_full_syllable,
            has_strong_abbr_match,
        }
    }

    /// 查詢英文反查軌：支援精確英文單字匹配與高頻記憶體前綴索引 + SQLite fallback
    fn query_english_track(
        &self,
        cleaned: &str,
        has_canto_full_syllable: bool,
    ) -> EnglishTrackResult {
        let mut raw_candidates = Vec::new();
        let mut has_exact_match = false;

        // 1. 精確英文單字匹配
        if let Ok(mut stmt) = self.conn.prepare_cached(
            "SELECT zh_word, en_word, weight, is_colloquial FROM english_dict
             WHERE en_word = ?1
             ORDER BY weight DESC LIMIT 10",
        ) {
            if let Ok(rows) = stmt.query_map(params![cleaned], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i32>(2)?,
                    row.get::<_, i32>(3)?,
                ))
            }) {
                for (canto_word, eng_word, priority, is_colloquial) in rows.flatten() {
                    has_exact_match = true;
                    let written_bonus =
                        if self.output_mode == OutputMode::Written && is_colloquial == 0 {
                            1_500
                        } else {
                            0
                        };
                    raw_candidates.push(Candidate {
                        word: canto_word,
                        matched_code: eng_word,
                        source: CandidateSource::English,
                        score: priority + 9_800 + written_bonus,
                        consumed_chars: cleaned.len(),
                    });
                }
            }
        }

        // 2. 英文單字前綴匹配（優先使用記憶體高頻前綴索引，再以 SQLite 範圍查詢保底）
        if cleaned.len() >= 4
            || (cleaned.len() == 3 && !has_canto_full_syllable && !has_exact_match)
        {
            let mut mem_hits = 0usize;
            for entry in self.prefix_index.query_english_prefix(cleaned, 12) {
                let written_bonus =
                    if self.output_mode == OutputMode::Written && entry.is_colloquial == 0 {
                        1_500
                    } else {
                        0
                    };
                raw_candidates.push(Candidate {
                    word: entry.zh_word.clone(),
                    matched_code: entry.en_word.clone(),
                    source: CandidateSource::English,
                    score: entry.weight + 5_000 + written_bonus,
                    consumed_chars: cleaned.len(),
                });
                mem_hits += 1;
            }

            if mem_hits < 6 {
                if let Some(upper) = next_prefix_bound(cleaned) {
                    if let Ok(mut stmt) = self.conn.prepare_cached(
                        "SELECT zh_word, en_word, weight, is_colloquial FROM (SELECT zh_word, en_word, weight, is_colloquial FROM english_dict WHERE en_word > ?1 AND en_word < ?2 LIMIT 200) ORDER BY weight DESC LIMIT 10",
                    ) {
                        if let Ok(rows) = stmt.query_map(params![cleaned, &upper], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, i32>(2)?,
                                row.get::<_, i32>(3)?,
                            ))
                        }) {
                            for (canto_word, eng_word, priority, is_colloquial) in rows.flatten() {
                                let written_bonus =
                                    if self.output_mode == OutputMode::Written && is_colloquial == 0 {
                                        1_500
                                    } else {
                                        0
                                    };
                                raw_candidates.push(Candidate {
                                    word: canto_word,
                                    matched_code: eng_word,
                                    source: CandidateSource::English,
                                    score: priority + 5_000 + written_bonus,
                                    consumed_chars: cleaned.len(),
                                });
                            }
                        }
                    }
                }
            }
        }

        // 依據分數降序排列並去重
        raw_candidates.sort_by(|a, b| b.score.cmp(&a.score));
        let mut deduped = Vec::with_capacity(raw_candidates.len());
        let mut seen = HashSet::new();
        for cand in raw_candidates {
            if seen.insert(cand.word.clone()) {
                deduped.push(cand);
            }
        }
        EnglishTrackResult {
            candidates: deduped,
            has_exact_match,
        }
    }

    /// 實作 GEMINI.md 規範之「粵拼 + 英文反查雙軌混排演算法」
    fn merge_dual_tracks(
        &self,
        _cleaned: &str,
        canto_res: CantoneseTrackResult,
        eng_res: EnglishTrackResult,
        is_short_collision: bool,
        is_pure_or_long_english: bool,
        limit: usize,
    ) -> Vec<Candidate> {
        let mut final_list = Vec::with_capacity(limit);
        let mut seen_words = HashSet::new();

        let mut push_unique = |cand: Candidate, out: &mut Vec<Candidate>| {
            if out.len() < limit && seen_words.insert(cand.word.clone()) {
                out.push(cand);
            }
        };

        if is_short_collision {
            let mut canto_iter = canto_res.candidates.into_iter();
            let mut eng_iter = eng_res.candidates.into_iter();

            for _ in 0..2 {
                if let Some(c) = canto_iter.next() {
                    push_unique(c, &mut final_list);
                }
            }
            for _ in 0..2 {
                if let Some(e) = eng_iter.next() {
                    push_unique(e, &mut final_list);
                }
            }
            for c in canto_iter {
                push_unique(c, &mut final_list);
            }
            for e in eng_iter {
                push_unique(e, &mut final_list);
            }
        } else if is_pure_or_long_english {
            for e in eng_res.candidates {
                push_unique(e, &mut final_list);
            }
            for c in canto_res.candidates {
                push_unique(c, &mut final_list);
            }
        } else {
            for c in canto_res.candidates {
                push_unique(c, &mut final_list);
            }
            for e in eng_res.candidates {
                push_unique(e, &mut final_list);
            }
        }

        final_list
    }
}

/// 計算字串前綴查詢的上界（例如 `"aftern"` -> `"aftero"`、`"z"` -> `"{"`），支援全 `'z'` 字串的 B-Tree 範圍掃描
pub(crate) fn next_prefix_bound(prefix: &str) -> Option<String> {
    if prefix.is_empty() {
        return None;
    }
    let mut bytes = prefix.as_bytes().to_vec();
    while let Some(last) = bytes.pop() {
        if last < b'z' {
            bytes.push(last + 1);
            return String::from_utf8(bytes).ok();
        }
    }
    // 當整個前綴皆為 'z'（如 "z"、"zz"）時，ASCII '{' (123) 緊接在 'z' (122) 之後，大於所有 "z..." 小寫字串
    Some("{".to_string())
}
