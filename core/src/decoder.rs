//! CPIME-Next DAG 詞圖與 Viterbi 整句連打解碼器 (`decoder.rs`)
//!
//! 實作 `GEMINI.md` 第 8 節及第 10 節規範之「兩層式混合 DAG 詞圖建構 + 簡拼錨點檢索 + Top-K Beam Viterbi 動態規劃 + 步進式部分選字前綴提取」：
//! 1. 支援多路徑 `SyllableDag`（Character-Offset DAG，解決 `ng`/`n+g`、`m` 獨立成音節與切分歧義）與既有 `SyllableSpan` 序列。
//! 2. 根據區間音節型態分流查詢：
//!    - 情況 A（全為 `Full`）：快取索引 `WHERE toneless = ?1 ORDER BY weight DESC LIMIT 8` 查詢 `idx_yue_toneless`、`user_unigrams` 與書面語映射表。
//!    - 情況 B（全為 `Abbr` 且跨度 >= 2）：以 `abbr_key` 查詢 `cantonese_dict` 與 `user_unigrams`（支援純簡拼 `"ng"` 歧義展開）。
//!    - 情況 C（`Full` + `Abbr` 混合）：以 `idx_yue_abbr` 撈取前 50 筆候選詞後，於記憶體核對 `Full` 音節位置之無聲調拼音（含可配置模糊音容錯）。
//!    - 情況 D（單一 `Abbr`）：查詢 `WHERE abbr = ? AND length(zh_word) = 1` 最高頻單字作為單字節點保底。
//! 3. 套用邊權重公式與動態時間衰減 `latest_bonus`，並整合 `user_bigrams` 與選用靜態 `system_bigrams` 轉移加分。
//! 4. 同步產出從起點開始的前綴候選詞（含 `consumed_chars`）與最佳路徑分段 `segments`，供「剝洋蔥式」部分選字與整句分段學習使用。

use std::collections::{HashMap, HashSet};

use rusqlite::{params, Connection};

use crate::engine::{
    compute_latest_bonus, written_cantonese_mapping, Candidate, CandidateSource, OutputMode,
};
use crate::phonetics::{
    expand_phonetic_queries_with_config, FuzzyConfig, SyllableDag, SyllableKind, SyllableSpan,
};
use crate::user_dict::{current_unix_micros, UserDict, UserUnigramEntry};

/// 單一詞圖邊的最大音節跨度
const MAX_LATTICE_SPAN: usize = 6;

/// 每個音節跨度區間最多保留的候選詞數量
const TOP_K_PER_SPAN: usize = 5;

/// Viterbi 動態規劃每個節點保留的 Beam 寬度
const BEAM_WIDTH: usize = 8;

/// 每個起點字元在 Syllable DAG 中展開的最多音節路徑上限，防止極端長輸入產生組合爆炸
const MAX_DAG_PATHS_PER_START: usize = 64;

/// 3 音節以上純簡拼與混合簡拼區間只保留高頻詞條的最低權重門檻
const ABBR_LONG_SPAN_MIN_WEIGHT: i32 = 8_000;

/// 區間型態分類
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanMode {
    AllFull,
    AllAbbrMulti,
    Hybrid,
    SingleAbbr,
}

/// 詞圖區間查詢摘要
#[derive(Debug, Clone)]
struct SpanDescriptor {
    start_char: usize,
    end_char: usize,
    end_byte: usize,
    mode: SpanMode,
    /// 供 `user_bigrams` 與 `written_cantonese_mapping` 使用的查詢碼（全拼為 `toneless_key`，其餘為 `abbr_key`）
    lookup_key: String,
    /// 若全為 `Full` 且包含短 `-a` 音節（如 `"ma"`），額外準備正規化為 `-aa` 的鍵（如 `"maa"`）
    alt_full_key: Option<String>,
    /// 對應此區間內各音節首字母組成的簡拼字串
    abbr_key: String,
    full_count: i64,
    abbr_count: i64,
    span_len: usize,
    /// 在 `SyllableDag` 模式下為原始音節跨度；供 `Hybrid` 驗證 `Full` 錨點
    spans: Vec<SyllableSpan>,
}

/// 詞圖有向邊中的單一候選詞條
#[derive(Debug, Clone)]
pub struct LatticeWord {
    pub word: String,
    pub matched_code: String,
    pub db_weight: i32,
    pub user_boost: i32,
    pub source: CandidateSource,
}

/// Viterbi 整句解碼結果與部分選字前綴候選清單
#[derive(Debug, Clone)]
pub struct DecodedSentence {
    /// Viterbi 最佳路徑組出的完整漢字長句
    pub full_sentence: String,
    /// 對應的整句拼音字串（以空白分隔各詞/音節）
    pub matched_code: String,
    /// 整句累計總分
    pub total_score: i32,
    /// 最佳路徑是否只由單一整個詞條 `[0..N]` 構成
    pub is_single_whole_word: bool,
    /// 最佳路徑中的分段詞彙 `(zh_word, matched_code)`，供整句上屏後分段學習 Unigram / Bigram
    pub segments: Vec<(String, String)>,
    /// 從第 0 個音節開始的前綴候選詞清單（已依跨度與分數排序，含 `consumed_chars`）
    pub prefix_candidates: Vec<Candidate>,
}

/// 廣東話長句連打解碼器（DAG 詞圖 + Viterbi 演算法）
pub struct SentenceDecoder;

impl SentenceDecoder {
    /// 根據已切分之音節序列 `syllables`（長度 $N \ge 2$）建構詞圖並執行 Viterbi 解碼（預設全開模糊音）
    pub fn decode(
        conn: &Connection,
        user_dict: &UserDict,
        output_mode: OutputMode,
        last_committed_word: Option<&str>,
        raw_input: &str,
        syllables: &[SyllableSpan],
    ) -> Option<DecodedSentence> {
        Self::decode_with_config(
            conn,
            user_dict,
            output_mode,
            last_committed_word,
            raw_input,
            syllables,
            &FuzzyConfig::default(),
        )
    }

    /// 根據已切分之音節序列 `syllables` 與指定 `FuzzyConfig` 建構詞圖並執行 Viterbi 解碼
    pub fn decode_with_config(
        conn: &Connection,
        user_dict: &UserDict,
        output_mode: OutputMode,
        last_committed_word: Option<&str>,
        raw_input: &str,
        syllables: &[SyllableSpan],
        fuzzy_config: &FuzzyConfig,
    ) -> Option<DecodedSentence> {
        let n = syllables.len();
        if n < 2 {
            return None;
        }

        let mut descs = Vec::new();
        for i in 0..n {
            let max_j = (i + MAX_LATTICE_SPAN).min(n);
            for j in (i + 1)..=max_j {
                let slice = &syllables[i..j];
                let end_byte = syllables[j - 1].end_byte;
                descs.push(Self::build_descriptor(i, j, end_byte, slice));
            }
        }

        Self::decode_descriptors(
            conn,
            user_dict,
            output_mode,
            last_committed_word,
            raw_input,
            n,
            descs,
            fuzzy_config,
        )
    }

    /// 根據 Character-Offset Syllable DAG 建構詞圖並執行 Top-K Beam Viterbi 解碼
    pub fn decode_dag(
        conn: &Connection,
        user_dict: &UserDict,
        output_mode: OutputMode,
        last_committed_word: Option<&str>,
        raw_input: &str,
        dag: &SyllableDag,
        fuzzy_config: &FuzzyConfig,
    ) -> Option<DecodedSentence> {
        let n = dag.len;
        if n < 2 {
            return None;
        }

        // 由每個字元起點出發進行有界 DFS，收集所有長度 <= MAX_LATTICE_SPAN 的音節路徑區間
        let mut descs: Vec<SpanDescriptor> = Vec::new();
        let mut dedup: HashSet<(usize, usize, String, bool)> = HashSet::new();

        for start in 0..n {
            let mut stack: Vec<SyllableSpan> = Vec::with_capacity(MAX_LATTICE_SPAN);
            let mut emitted_from_start = 0usize;
            Self::collect_dag_paths(
                dag,
                start,
                start,
                &mut stack,
                &mut descs,
                &mut dedup,
                &mut emitted_from_start,
            );
        }

        Self::decode_descriptors(
            conn,
            user_dict,
            output_mode,
            last_committed_word,
            raw_input,
            n,
            descs,
            fuzzy_config,
        )
    }

    fn collect_dag_paths(
        dag: &SyllableDag,
        origin_char: usize,
        cur_char: usize,
        path: &mut Vec<SyllableSpan>,
        out: &mut Vec<SpanDescriptor>,
        dedup: &mut HashSet<(usize, usize, String, bool)>,
        emitted_count: &mut usize,
    ) {
        if path.len() >= MAX_LATTICE_SPAN
            || cur_char >= dag.len
            || *emitted_count >= MAX_DAG_PATHS_PER_START
        {
            return;
        }

        for (next_char, span) in &dag.edges[cur_char] {
            if *emitted_count >= MAX_DAG_PATHS_PER_START {
                break;
            }
            // 禁止將可合併為單一閉音節的 `Full(CV) + Abbr(coda)` 強行拆開（例如 si+k 應為 sik、ma+n 應為 man）
            if let (Some(prev_span), SyllableKind::Abbr(_)) = (path.last(), &span.kind) {
                if matches!(prev_span.kind, SyllableKind::Full(_)) {
                    let prev_start_byte = prev_span.start_byte;
                    let prev_char_idx = dag
                        .letters
                        .iter()
                        .position(|l| l.0 == prev_start_byte)
                        .unwrap_or(0);
                    let combined_slice = &dag.cleaned[prev_char_idx..*next_char];
                    if crate::phonetics::is_standard_jyutping_syllable(combined_slice) {
                        continue;
                    }
                }
            }
            path.push(span.clone());
            let desc = Self::build_descriptor(origin_char, *next_char, span.end_byte, path);
            let is_all_full = desc.mode == SpanMode::AllFull;
            let key = (origin_char, *next_char, desc.lookup_key.clone(), is_all_full);
            if dedup.insert(key) {
                out.push(desc);
                *emitted_count += 1;
            }
            Self::collect_dag_paths(
                dag,
                origin_char,
                *next_char,
                path,
                out,
                dedup,
                emitted_count,
            );
            path.pop();
        }
    }

    fn build_descriptor(
        start_char: usize,
        end_char: usize,
        end_byte: usize,
        slice: &[SyllableSpan],
    ) -> SpanDescriptor {
        let mut full_count = 0i64;
        let mut abbr_count = 0i64;
        let mut abbr_key = String::with_capacity(slice.len());

        for s in slice {
            abbr_key.push(s.abbr_char);
            match s.kind {
                SyllableKind::Full(_) => full_count += 1,
                SyllableKind::Abbr(_) => abbr_count += 1,
            }
        }

        let mode = if abbr_count == 0 {
            SpanMode::AllFull
        } else if full_count == 0 {
            if slice.len() == 1 {
                SpanMode::SingleAbbr
            } else {
                SpanMode::AllAbbrMulti
            }
        } else {
            SpanMode::Hybrid
        };

        let (lookup_key, alt_full_key) = match mode {
            SpanMode::AllFull => {
                let mut code = String::new();
                let mut alt_code = String::new();
                let mut has_alt = false;
                for s in slice {
                    code.push_str(&s.normalized_jyutping);
                    if s.normalized_jyutping.len() == 2
                        && s.normalized_jyutping.ends_with('a')
                        && !s.normalized_jyutping.ends_with("aa")
                    {
                        alt_code.push_str(&s.normalized_jyutping);
                        alt_code.push('a');
                        has_alt = true;
                    } else {
                        alt_code.push_str(&s.normalized_jyutping);
                    }
                }
                (code, if has_alt { Some(alt_code) } else { None })
            }
            SpanMode::AllAbbrMulti | SpanMode::Hybrid => (abbr_key.clone(), None),
            SpanMode::SingleAbbr => (slice[0].normalized_jyutping.clone(), None),
        };

        SpanDescriptor {
            start_char,
            end_char,
            end_byte,
            mode,
            lookup_key,
            alt_full_key,
            abbr_key,
            full_count,
            abbr_count,
            span_len: slice.len(),
            spans: slice.to_vec(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_descriptors(
        conn: &Connection,
        user_dict: &UserDict,
        output_mode: OutputMode,
        last_committed_word: Option<&str>,
        raw_input: &str,
        node_count: usize,
        descs: Vec<SpanDescriptor>,
        fuzzy_config: &FuzzyConfig,
    ) -> Option<DecodedSentence> {
        if node_count < 2 || descs.is_empty() {
            return None;
        }

        // 1. 收集批次 SQL 查詢鍵
        let mut full_keys: Vec<String> = Vec::new();
        let mut seen_full_keys: HashSet<String> = HashSet::new();
        let mut abbr_specs: HashMap<String, (i32, i32)> = HashMap::new();
        let mut single_abbr_chars: Vec<String> = Vec::new();
        let mut seen_single_abbr: HashSet<String> = HashSet::new();
        let mut all_user_keys: Vec<String> = Vec::new();
        let mut seen_user_keys: HashSet<String> = HashSet::new();

        let mut push_full_key = |key: &str| {
            if !key.is_empty() && seen_full_keys.insert(key.to_string()) {
                full_keys.push(key.to_string());
            }
        };
        let mut push_user_key = |key: &str| {
            if !key.is_empty() && seen_user_keys.insert(key.to_string()) {
                all_user_keys.push(key.to_string());
            }
        };
        let mut record_abbr_spec = |key: &str, min_weight: i32, limit: i32| {
            abbr_specs
                .entry(key.to_string())
                .and_modify(|(mw, lim)| {
                    *mw = (*mw).min(min_weight);
                    *lim = (*lim).max(limit);
                })
                .or_insert((min_weight, limit));
        };

        for desc in &descs {
            match desc.mode {
                SpanMode::AllFull => {
                    push_full_key(&desc.lookup_key);
                    push_user_key(&desc.lookup_key);
                    if let Some(ref alt) = desc.alt_full_key {
                        push_full_key(alt);
                        push_user_key(alt);
                    }
                }
                SpanMode::AllAbbrMulti => {
                    let min_weight = if desc.span_len >= 3 {
                        ABBR_LONG_SPAN_MIN_WEIGHT
                    } else {
                        0
                    };
                    record_abbr_spec(&desc.abbr_key, min_weight, 12);
                    push_user_key(&desc.abbr_key);
                    if desc.span_len == 2 && desc.abbr_key == "ng" {
                        for extra in ["ng", "ngo"] {
                            push_full_key(extra);
                            push_user_key(extra);
                        }
                    }
                }
                SpanMode::Hybrid => {
                    let min_weight = if desc.span_len >= 3 {
                        ABBR_LONG_SPAN_MIN_WEIGHT
                    } else {
                        0
                    };
                    record_abbr_spec(&desc.abbr_key, min_weight, 50);
                    push_user_key(&desc.abbr_key);
                }
                SpanMode::SingleAbbr => {
                    if seen_single_abbr.insert(desc.lookup_key.clone()) {
                        single_abbr_chars.push(desc.lookup_key.clone());
                    }
                    push_user_key(&desc.lookup_key);
                }
            }
        }

        // 2. 批次從系統詞庫 cantonese_dict 撈取四類候選詞條
        let sys_full_map = Self::batch_query_cantonese_dict(conn, &full_keys);
        let sys_abbr_pool = Self::query_abbr_pools(conn, &abbr_specs);
        let single_abbr_map = Self::query_single_abbr_chars(conn, &single_abbr_chars, fuzzy_config);

        // 3. 批次從 user_dict 撈取相關個人詞頻與上下文連帶
        let uni_map = user_dict.query_unigrams_batch(&all_user_keys);
        let bi_map = user_dict.query_bigrams_batch(&all_user_keys);
        let now_micros = current_unix_micros();

        // 4. 組裝每個 Descriptor 邊的候選詞清單，並依終點 end_char 分桶
        struct EdgeGroup {
            desc: SpanDescriptor,
            words: Vec<LatticeWord>,
        }

        let mut incoming_by_end: Vec<Vec<EdgeGroup>> =
            (0..=node_count).map(|_| Vec::new()).collect();
        let mut lattice_words_set: HashSet<String> = HashSet::new();
        if let Some(prev) = last_committed_word {
            if !prev.is_empty() {
                lattice_words_set.insert(prev.to_string());
            }
        }

        for desc in descs {
            let mut words: Vec<LatticeWord> = Vec::with_capacity(TOP_K_PER_SPAN + 2);
            let mut seen_words: HashSet<String> = HashSet::new();

            match desc.mode {
                SpanMode::AllFull => {
                    if output_mode == OutputMode::Written {
                        let written_hits = written_cantonese_mapping(&desc.lookup_key).or_else(
                            || {
                                desc.alt_full_key
                                    .as_deref()
                                    .and_then(written_cantonese_mapping)
                            },
                        );
                        if let Some(written_words) = written_hits {
                            for (idx, &w) in written_words.iter().enumerate() {
                                if seen_words.insert(w.to_string()) {
                                    words.push(LatticeWord {
                                        word: w.to_string(),
                                        matched_code: desc.lookup_key.clone(),
                                        db_weight: 12_000 - (idx as i32 * 100),
                                        user_boost: 0,
                                        source: CandidateSource::Jyutping,
                                    });
                                }
                            }
                        }
                    }

                    if let Some(entries) = sys_full_map.get(&desc.lookup_key) {
                        for lw in entries {
                            if seen_words.insert(lw.word.clone()) {
                                words.push(lw.clone());
                            }
                        }
                    }
                    if let Some(ref alt) = desc.alt_full_key {
                        if let Some(entries) = sys_full_map.get(alt) {
                            for lw in entries {
                                if seen_words.insert(lw.word.clone()) {
                                    words.push(lw.clone());
                                }
                            }
                        }
                    }

                    if desc.span_len == 2 && words.is_empty() {
                        let fuzzy_keys: Vec<_> =
                            expand_phonetic_queries_with_config(&desc.lookup_key, fuzzy_config)
                                .into_iter()
                                .filter(|fq| fq.jyutping != desc.lookup_key)
                                .take(4)
                                .collect();
                        let just_keys: Vec<String> =
                            fuzzy_keys.iter().map(|q| q.jyutping.clone()).collect();
                        let extra_map = Self::batch_query_cantonese_dict(conn, &just_keys);
                        for fq in fuzzy_keys {
                            if let Some(entries) = extra_map.get(&fq.jyutping) {
                                for lw in entries {
                                    if seen_words.insert(lw.word.clone()) {
                                        let mut adjusted = lw.clone();
                                        adjusted.db_weight += fq.penalty;
                                        if fq.is_fuzzy {
                                            adjusted.source = CandidateSource::Fuzzy;
                                            // 模糊音雙音節 fallback 給予額外懲罰，避免罕見模糊詞（如 om=屙唔）壓過精準單字組合（如 ngo+m=我唔）
                                            adjusted.db_weight -= 2_000;
                                        }
                                        words.push(adjusted);
                                    }
                                }
                            }
                        }
                    }

                    Self::merge_user_unigrams(
                        &mut words,
                        &mut seen_words,
                        uni_map.get(&desc.lookup_key),
                        &desc.lookup_key,
                        now_micros,
                    );
                    if let Some(ref alt) = desc.alt_full_key {
                        Self::merge_user_unigrams(
                            &mut words,
                            &mut seen_words,
                            uni_map.get(alt),
                            alt,
                            now_micros,
                        );
                    }
                }

                SpanMode::AllAbbrMulti => {
                    if let Some(pool) = sys_abbr_pool.get(&desc.abbr_key) {
                        for entry in pool {
                            if entry.syllables.len() != desc.span_len {
                                continue;
                            }
                            if desc.span_len >= 3 && entry.weight < ABBR_LONG_SPAN_MIN_WEIGHT {
                                continue;
                            }
                            if seen_words.insert(entry.word.clone()) {
                                words.push(LatticeWord {
                                    word: entry.word.clone(),
                                    matched_code: entry.toned_jp.clone(),
                                    db_weight: entry.weight,
                                    user_boost: 0,
                                    source: CandidateSource::Jyutping,
                                });
                                if words.len() >= TOP_K_PER_SPAN + 2 {
                                    break;
                                }
                            }
                        }
                    }

                    if desc.span_len == 2 && desc.abbr_key == "ng" {
                        for extra in ["ngo", "ng"] {
                            if let Some(entries) = sys_full_map.get(extra) {
                                for lw in entries {
                                    if lw.word.chars().count() == 1
                                        && seen_words.insert(lw.word.clone())
                                    {
                                        words.push(lw.clone());
                                    }
                                }
                            }
                            Self::merge_user_unigrams(
                                &mut words,
                                &mut seen_words,
                                uni_map.get(extra),
                                extra,
                                now_micros,
                            );
                        }
                    }

                    Self::merge_user_unigrams(
                        &mut words,
                        &mut seen_words,
                        uni_map.get(&desc.abbr_key),
                        &desc.abbr_key,
                        now_micros,
                    );
                }

                SpanMode::Hybrid => {
                    let full_variants_slice =
                        Self::build_variants_for_slice(&desc.spans, fuzzy_config);
                    if let Some(pool) = sys_abbr_pool.get(&desc.abbr_key) {
                        for entry in pool {
                            if entry.syllables.len() != desc.span_len {
                                continue;
                            }
                            if desc.span_len >= 3 && entry.weight < ABBR_LONG_SPAN_MIN_WEIGHT {
                                continue;
                            }
                            if Self::matches_hybrid_anchors(&entry.syllables, &full_variants_slice)
                                && seen_words.insert(entry.word.clone())
                            {
                                words.push(LatticeWord {
                                    word: entry.word.clone(),
                                    matched_code: entry.toned_jp.clone(),
                                    db_weight: entry.weight,
                                    user_boost: 0,
                                    source: CandidateSource::Jyutping,
                                });
                                if words.len() >= TOP_K_PER_SPAN + 2 {
                                    break;
                                }
                            }
                        }
                    }

                    if let Some(uni_entries) = uni_map.get(&desc.abbr_key) {
                        let filtered: Vec<UserUnigramEntry> = uni_entries
                            .iter()
                            .filter(|e| {
                                Self::user_entry_matches_hybrid(
                                    e,
                                    &desc.spans,
                                    &full_variants_slice,
                                )
                            })
                            .cloned()
                            .collect();
                        if !filtered.is_empty() {
                            Self::merge_user_unigrams(
                                &mut words,
                                &mut seen_words,
                                Some(&filtered),
                                &desc.abbr_key,
                                now_micros,
                            );
                        }
                    }
                }

                SpanMode::SingleAbbr => {
                    if let Some(entries) = single_abbr_map.get(&desc.lookup_key) {
                        for lw in entries {
                            if seen_words.insert(lw.word.clone()) {
                                words.push(lw.clone());
                            }
                        }
                    }
                    Self::merge_user_unigrams(
                        &mut words,
                        &mut seen_words,
                        uni_map.get(&desc.lookup_key),
                        &desc.lookup_key,
                        now_micros,
                    );
                }
            }

            // 若單步區間仍完全無候選詞，提供原始拼音保底邊確保詞圖連通
            if words.is_empty() && desc.span_len == 1 {
                let fallback = raw_input
                    .get(desc.spans[0].start_byte..desc.spans[0].end_byte)
                    .unwrap_or(desc.lookup_key.as_str())
                    .to_string();
                words.push(LatticeWord {
                    word: fallback,
                    matched_code: desc.lookup_key.clone(),
                    db_weight: 100,
                    user_boost: 0,
                    source: CandidateSource::Jyutping,
                });
            }

            if words.is_empty() {
                continue;
            }

            words.sort_by(|a, b| (b.db_weight + b.user_boost).cmp(&(a.db_weight + a.user_boost)));
            if words.len() > TOP_K_PER_SPAN {
                words.truncate(TOP_K_PER_SPAN);
            }
            for lw in &words {
                lattice_words_set.insert(lw.word.clone());
            }

            let end_c = desc.end_char;
            incoming_by_end[end_c].push(EdgeGroup { desc, words });
        }

        // 預先批次載入詞圖詞彙之間的靜態系統 Bigram（若 system_bigrams 表存在）
        let sys_bigram_map = Self::query_system_bigrams(conn, &lattice_words_set);

        // 5. 執行 Top-K Beam Viterbi 動態規劃
        #[derive(Clone)]
        struct DpState {
            score: i64,
            prev_idx: usize,
            prev_rank: usize,
            chosen_word: String,
            chosen_code: String,
        }

        let mut dp: Vec<Vec<DpState>> = vec![Vec::new(); node_count + 1];
        dp[0].push(DpState {
            score: 0,
            prev_idx: 0,
            prev_rank: 0,
            chosen_word: last_committed_word.unwrap_or("").to_string(),
            chosen_code: String::new(),
        });

        // 同步保存每個起點為 0 的最佳評分前綴候選供部分選字使用
        let mut prefix_edge_groups: Vec<(usize, i32, Vec<LatticeWord>)> = Vec::new();

        for j in 1..=node_count {
            let mut best_by_word: HashMap<String, DpState> = HashMap::new();

            for group in &incoming_by_end[j] {
                let desc = &group.desc;
                let i = desc.start_char;
                if dp[i].is_empty() {
                    continue;
                }

                let span = desc.span_len as i64;
                let is_ng_single_char_span = desc.mode == SpanMode::AllAbbrMulti
                    && desc.abbr_key == "ng"
                    && desc.span_len == 2;
                let effective_span = |lw: &LatticeWord| -> i64 {
                    if is_ng_single_char_span && lw.word.chars().count() == 1 {
                        1
                    } else {
                        span
                    }
                };

                if i == 0 && j < node_count {
                    let kind_bonus =
                        ((desc.full_count * 1_200) + (desc.abbr_count * 300)) as i32;
                    let span_i32 = desc.span_len as i32;
                    let span_bonus = (span_i32 * span_i32 * 3_500) - 2_000 + kind_bonus;
                    prefix_edge_groups.push((desc.end_byte, span_bonus, group.words.clone()));
                }

                for (prev_rank, prev_state) in dp[i].iter().enumerate() {
                    let prev_word = &prev_state.chosen_word;
                    let bigram_hits = if !prev_word.is_empty() {
                        bi_map
                            .get(&(prev_word.clone(), desc.lookup_key.clone()))
                            .or_else(|| {
                                desc.alt_full_key
                                    .as_ref()
                                    .and_then(|alt| bi_map.get(&(prev_word.clone(), alt.clone())))
                            })
                    } else {
                        None
                    };

                    for lw in &group.words {
                        let eff_span = effective_span(lw);
                        let span_bonus = (eff_span * eff_span * 3_500) - 2_000;
                        let kind_bonus = if is_ng_single_char_span && eff_span == 1 {
                            16_200
                        } else if desc.mode == SpanMode::Hybrid {
                            (desc.full_count * 1_200)
                                + (desc.abbr_count * 300)
                                - (desc.abbr_count * 3_500)
                        } else {
                            (desc.full_count * 1_200) + (desc.abbr_count * 300)
                        };
                        let word_weight = (lw.db_weight as i64) * eff_span;
                        let user_boost = lw.user_boost as i64;
                        let bigram_bonus = if bigram_hits.is_some_and(|set| set.contains(&lw.word))
                        {
                            6_000
                        } else {
                            0
                        };
                        let sys_collocation = sys_bigram_map
                            .get(&(prev_word.clone(), lw.word.clone()))
                            .copied()
                            .unwrap_or_else(|| {
                                Self::builtin_collocation_bonus(prev_word, &lw.word)
                            });
                        let edge_score = word_weight
                            + user_boost
                            + span_bonus
                            + kind_bonus
                            + bigram_bonus
                            + sys_collocation;
                        let total = prev_state.score + edge_score;

                        let should_update = match best_by_word.get(&lw.word) {
                            None => true,
                            Some(existing) => total > existing.score,
                        };
                        if should_update {
                            best_by_word.insert(
                                lw.word.clone(),
                                DpState {
                                    score: total,
                                    prev_idx: i,
                                    prev_rank,
                                    chosen_word: lw.word.clone(),
                                    chosen_code: lw.matched_code.clone(),
                                },
                            );
                        }
                    }
                }
            }

            if !best_by_word.is_empty() {
                let mut states: Vec<DpState> = best_by_word.into_values().collect();
                states.sort_by(|a, b| {
                    b.score
                        .cmp(&a.score)
                        .then_with(|| a.chosen_word.cmp(&b.chosen_word))
                });
                if states.len() > BEAM_WIDTH {
                    states.truncate(BEAM_WIDTH);
                }
                dp[j] = states;
            }
        }

        let final_state = dp[node_count].first()?;
        let total_score = final_state.score.clamp(i32::MIN as i64, i32::MAX as i64) as i32;

        // 6. 從 dp[N][0] 反向回溯組出整句漢字與分段詞彙
        let mut word_segments: Vec<String> = Vec::new();
        let mut code_segments: Vec<String> = Vec::new();
        let mut span_bounds: Vec<(usize, usize)> = Vec::new();
        let mut cur_idx = node_count;
        let mut cur_rank = 0usize;
        while cur_idx > 0 {
            let state = dp[cur_idx].get(cur_rank)?;
            word_segments.push(state.chosen_word.clone());
            code_segments.push(state.chosen_code.clone());
            span_bounds.push((state.prev_idx, cur_idx));
            cur_rank = state.prev_rank;
            cur_idx = state.prev_idx;
        }
        word_segments.reverse();
        code_segments.reverse();
        span_bounds.reverse();

        let segments: Vec<(String, String)> = word_segments
            .iter()
            .cloned()
            .zip(code_segments.iter().cloned())
            .collect();
        let full_sentence: String = word_segments.concat();
        let matched_code: String = code_segments.join(" ");
        let is_single_whole_word = span_bounds.len() == 1;

        // 7. 生成從起點開始的前綴候選詞（供步進式部分選字）
        let mut prefix_candidates: Vec<Candidate> = Vec::new();
        let mut seen_prefix_words: HashSet<String> = HashSet::new();
        seen_prefix_words.insert(full_sentence.clone());

        let first_end_byte = span_bounds
            .first()
            .and_then(|&(_, end_c)| {
                incoming_by_end[end_c]
                    .iter()
                    .find(|g| g.desc.start_char == 0)
                    .map(|g| g.desc.end_byte)
            });

        // 若最佳路徑有多段詞，先納入第一段詞（確保如 "gamjathg" 的第 2 順位必為 "今日"）
        if let Some(target_end_byte) = first_end_byte {
            if span_bounds.len() > 1 {
                for (end_byte, span_bonus, words) in &prefix_edge_groups {
                    if *end_byte == target_end_byte {
                        let span_i32 = words
                            .first()
                            .map(|w| w.word.chars().count().max(1) as i32)
                            .unwrap_or(1);
                        for lw in words {
                            if seen_prefix_words.insert(lw.word.clone()) {
                                let score =
                                    (lw.db_weight * span_i32) + lw.user_boost + *span_bonus;
                                prefix_candidates.push(Candidate {
                                    word: lw.word.clone(),
                                    matched_code: lw.matched_code.clone(),
                                    source: lw.source,
                                    score,
                                    consumed_chars: *end_byte,
                                });
                            }
                        }
                    }
                }
            }
        }

        // 其餘前綴依 consumed_chars 由長到短納入
        prefix_edge_groups.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (end_byte, span_bonus, words) in prefix_edge_groups {
            let span_i32 = words
                .first()
                .map(|w| w.word.chars().count().max(1) as i32)
                .unwrap_or(1);
            for lw in words {
                if seen_prefix_words.insert(lw.word.clone()) {
                    let score = (lw.db_weight * span_i32) + lw.user_boost + span_bonus;
                    prefix_candidates.push(Candidate {
                        word: lw.word,
                        matched_code: lw.matched_code,
                        source: lw.source,
                        score,
                        consumed_chars: end_byte,
                    });
                }
            }
        }

        Some(DecodedSentence {
            full_sentence,
            matched_code,
            total_score,
            is_single_whole_word,
            segments,
            prefix_candidates,
        })
    }

    fn build_variants_for_slice(
        slice: &[SyllableSpan],
        fuzzy_config: &FuzzyConfig,
    ) -> Vec<Option<HashSet<String>>> {
        slice
            .iter()
            .map(|s| match &s.kind {
                SyllableKind::Full(jp) => {
                    let mut set: HashSet<String> =
                        expand_phonetic_queries_with_config(jp, fuzzy_config)
                            .into_iter()
                            .map(|q| q.jyutping)
                            .collect();
                    set.insert(jp.clone());
                    Some(set)
                }
                SyllableKind::Abbr(_) => None,
            })
            .collect()
    }

    /// 驗證資料庫候選詞的各音節是否吻合混合區間內的所有 `Full` 音節錨點
    fn matches_hybrid_anchors(
        cand_syllables: &[String],
        full_variants_slice: &[Option<HashSet<String>>],
    ) -> bool {
        if cand_syllables.len() != full_variants_slice.len() {
            return false;
        }
        for (cand_syl, expected_opt) in cand_syllables.iter().zip(full_variants_slice.iter()) {
            if let Some(expected_set) = expected_opt {
                if !expected_set.contains(cand_syl.as_str()) {
                    return false;
                }
            }
        }
        true
    }

    /// 驗證個人詞庫詞條是否吻合混合區間內的 `Full` 音節錨點（完整遞迴回溯版，正確處理前綴重疊如 `ga` / `gaa`）
    fn user_entry_matches_hybrid(
        entry: &UserUnigramEntry,
        slice: &[SyllableSpan],
        full_variants_slice: &[Option<HashSet<String>>],
    ) -> bool {
        if entry.zh_word.chars().count() != slice.len() {
            return false;
        }
        Self::match_hybrid_recursive(&entry.input_code, 0, slice, full_variants_slice, 0)
    }

    fn match_hybrid_recursive(
        input_code: &str,
        cursor: usize,
        slice: &[SyllableSpan],
        full_variants_slice: &[Option<HashSet<String>>],
        idx: usize,
    ) -> bool {
        if idx == slice.len() {
            return cursor == input_code.len();
        }
        if cursor >= input_code.len() {
            return false;
        }
        let rem = &input_code[cursor..];
        let remaining_syllables = slice.len() - 1 - idx;

        match &full_variants_slice[idx] {
            Some(variants) => {
                for v in variants {
                    if rem.starts_with(v.as_str())
                        && Self::match_hybrid_recursive(
                            input_code,
                            cursor + v.len(),
                            slice,
                            full_variants_slice,
                            idx + 1,
                        )
                    {
                        return true;
                    }
                }
                false
            }
            None => {
                if !rem.starts_with(slice[idx].abbr_char) {
                    return false;
                }
                let max_rem_len = input_code.len().saturating_sub(remaining_syllables);
                let max_next = (cursor + 6).min(max_rem_len);
                if remaining_syllables == 0 {
                    return input_code.len() <= cursor + 6;
                }
                for next_cursor in (cursor + 1)..=max_next {
                    if Self::match_hybrid_recursive(
                        input_code,
                        next_cursor,
                        slice,
                        full_variants_slice,
                        idx + 1,
                    ) {
                        return true;
                    }
                }
                false
            }
        }
    }

    /// 將 `user_unigrams` 個人詞頻與轉正自造詞合併至詞圖區間候選清單（含時間衰減 `latest_bonus`）
    fn merge_user_unigrams(
        words: &mut Vec<LatticeWord>,
        seen_words: &mut HashSet<String>,
        uni_opt: Option<&Vec<UserUnigramEntry>>,
        code: &str,
        now_micros: i64,
    ) {
        let Some(uni_entries) = uni_opt else {
            return;
        };
        let max_last_used = uni_entries.iter().map(|e| e.last_used).max();
        let mut boost_by_word: HashMap<&str, (i32, bool)> = HashMap::new();
        for e in uni_entries {
            let freq_bonus = (e.freq * 400).min(5_000);
            let latest_bonus = if Some(e.last_used) == max_last_used && e.last_used > 0 {
                compute_latest_bonus(e.last_used, now_micros)
            } else {
                0
            };
            let custom_bonus = if e.is_custom && e.freq >= 2 { 5_500 } else { 0 };
            boost_by_word.insert(
                e.zh_word.as_str(),
                (freq_bonus + latest_bonus + custom_bonus, e.is_custom),
            );
        }

        for lw in words.iter_mut() {
            if let Some(&(boost, is_custom)) = boost_by_word.get(lw.word.as_str()) {
                lw.user_boost += boost;
                if is_custom {
                    lw.source = CandidateSource::UserCustom;
                }
            }
        }

        for e in uni_entries {
            if seen_words.insert(e.zh_word.clone()) {
                let (boost, is_custom) = boost_by_word[e.zh_word.as_str()];
                words.push(LatticeWord {
                    word: e.zh_word.clone(),
                    matched_code: code.to_string(),
                    db_weight: 10_000,
                    user_boost: boost,
                    source: if is_custom {
                        CandidateSource::UserCustom
                    } else {
                        CandidateSource::Jyutping
                    },
                });
            }
        }
    }

    /// 批次查詢靜態系統 Bigram 表 (`system_bigrams`)，僅執行 1 次 SQLite 批次查詢
    fn query_system_bigrams(
        conn: &Connection,
        lattice_words: &HashSet<String>,
    ) -> HashMap<(String, String), i64> {
        let mut map = HashMap::new();
        if lattice_words.is_empty() {
            return map;
        }
        let words: Vec<&String> = lattice_words.iter().collect();
        let placeholders: String = (1..=words.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT prev_word, next_word, bonus FROM system_bigrams WHERE prev_word IN ({placeholders})"
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return map;
        };
        if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(words.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        }) {
            for (prev_word, next_word, bonus) in rows.flatten() {
                if lattice_words.contains(&next_word) {
                    map.insert((prev_word, next_word), bonus);
                }
            }
        }
        map
    }

    /// 輕量級廣東話常見語法詞性轉移加分（協助純簡拼長句在無 `system_bigrams` 表時依然穩定選出正確動詞）
    #[inline]
    fn builtin_collocation_bonus(prev_word: &str, curr_word: &str) -> i64 {
        match (prev_word, curr_word) {
            ("今日" | "聽日" | "尋日" | "而家" | "我" | "你" | "佢", "去") => 500,
            ("去", "香港" | "屋企" | "返工" | "行街" | "邊度") => 500,
            ("我", "今日" | "聽日" | "尋日") => 400,
            ("你" | "佢", "今日" | "聽日" | "尋日" | "你好") => 200,
            ("你好", "嗎") => 400,
            _ => 0,
        }
    }

    /// 以快取索引查詢從 `cantonese_dict` 撈取每個跨度音節碼的前 `TOP_K_PER_SPAN` 高分詞條
    fn batch_query_cantonese_dict(
        conn: &Connection,
        codes: &[String],
    ) -> HashMap<String, Vec<LatticeWord>> {
        let mut map: HashMap<String, Vec<LatticeWord>> = HashMap::new();
        if codes.is_empty() {
            return map;
        }

        let Ok(mut stmt) = conn.prepare_cached(
            "SELECT zh_word, jyutping_toned, weight
             FROM cantonese_dict
             WHERE toneless = ?1
             ORDER BY weight DESC
             LIMIT 8",
        ) else {
            return map;
        };

        for code in codes {
            let Ok(rows) = stmt.query_map(params![code], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i32>(2)?,
                ))
            }) else {
                continue;
            };

            let mut list = Vec::with_capacity(TOP_K_PER_SPAN);
            let mut seen = HashSet::with_capacity(TOP_K_PER_SPAN);
            for (zh_word, toned_jp, weight) in rows.flatten() {
                if zh_word.is_ascii() {
                    continue;
                }
                if seen.insert(zh_word.clone()) {
                    list.push(LatticeWord {
                        word: zh_word,
                        matched_code: toned_jp,
                        db_weight: weight,
                        user_boost: 0,
                        source: CandidateSource::Jyutping,
                    });
                    if list.len() >= TOP_K_PER_SPAN {
                        break;
                    }
                }
            }
            if !list.is_empty() {
                map.insert(code.clone(), list);
            }
        }

        map
    }

    /// 以 `idx_yue_abbr (abbr, weight DESC)` 高速撈取每個 `abbr_key` 的高頻候選詞條並預先切分無聲調音節陣列
    fn query_abbr_pools(
        conn: &Connection,
        abbr_specs: &HashMap<String, (i32, i32)>,
    ) -> HashMap<String, Vec<AbbrPoolEntry>> {
        let mut map: HashMap<String, Vec<AbbrPoolEntry>> = HashMap::new();
        if abbr_specs.is_empty() {
            return map;
        }

        let Ok(mut stmt) = conn.prepare_cached(
            "SELECT zh_word, jyutping_toned, weight
             FROM cantonese_dict
             WHERE abbr = ?1 AND weight >= ?2
             ORDER BY weight DESC
             LIMIT ?3",
        ) else {
            return map;
        };

        for (abbr, &(min_weight, limit)) in abbr_specs {
            let mut entries = Vec::new();
            if let Ok(rows) = stmt.query_map(params![abbr, min_weight, limit], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i32>(2)?,
                ))
            }) {
                for (zh_word, toned_jp, weight) in rows.flatten() {
                    if zh_word.is_ascii() {
                        continue;
                    }
                    let syllables: Vec<String> = toned_jp
                        .split_whitespace()
                        .map(|syl| {
                            syl.chars()
                                .filter(|c| c.is_ascii_alphabetic())
                                .map(|c| c.to_ascii_lowercase())
                                .collect()
                        })
                        .filter(|s: &String| !s.is_empty())
                        .collect();
                    entries.push(AbbrPoolEntry {
                        word: zh_word,
                        toned_jp,
                        syllables,
                        weight,
                    });
                }
            }
            map.insert(abbr.clone(), entries);
        }

        map
    }

    /// 查詢單一簡拼字母 (`WHERE abbr = ? AND length(zh_word) = 1`) 最高頻單字作為單字節點保底
    fn query_single_abbr_chars(
        conn: &Connection,
        abbr_chars: &[String],
        fuzzy_config: &FuzzyConfig,
    ) -> HashMap<String, Vec<LatticeWord>> {
        let mut map: HashMap<String, Vec<LatticeWord>> = HashMap::new();
        if abbr_chars.is_empty() {
            return map;
        }

        let Ok(mut stmt) = conn.prepare_cached(
            "SELECT zh_word, jyutping_toned, weight
             FROM cantonese_dict
             WHERE abbr = ?1 AND length(zh_word) = 1
             ORDER BY weight DESC
             LIMIT 8",
        ) else {
            return map;
        };

        for ch in abbr_chars {
            let mut words = Vec::new();
            let mut seen = HashSet::new();

            let mut collect_for = |query_abbr: &str, penalty: i32| {
                if let Ok(rows) = stmt.query_map(params![query_abbr], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i32>(2)?,
                    ))
                }) {
                    for (zh_word, toned_jp, weight) in rows.flatten() {
                        if !zh_word.is_ascii() && seen.insert(zh_word.clone()) {
                            words.push(LatticeWord {
                                word: zh_word,
                                matched_code: toned_jp,
                                db_weight: weight + penalty,
                                user_boost: 0,
                                source: if penalty == 0 {
                                    CandidateSource::Jyutping
                                } else {
                                    CandidateSource::Fuzzy
                                },
                            });
                        }
                    }
                }
            };

            collect_for(ch, 0);
            if fuzzy_config.n_l {
                if ch == "l" {
                    collect_for("n", -200);
                } else if ch == "n" {
                    collect_for("l", -200);
                }
            }

            words.sort_by(|a, b| b.db_weight.cmp(&a.db_weight));
            if words.len() > TOP_K_PER_SPAN {
                words.truncate(TOP_K_PER_SPAN);
            }
            map.insert(ch.clone(), words);
        }

        map
    }
}

/// `idx_yue_abbr` 撈取的簡拼錨點候選池項目
struct AbbrPoolEntry {
    word: String,
    toned_jp: String,
    syllables: Vec<String>,
    weight: i32,
}
