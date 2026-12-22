//! CPIME-Next 智慧自造詞滑動視窗與廣東話虛詞防火牆 (`phrase_composer.rs`)
//!
//! 實作 `GEMINI.md` 第 5 節規範之「智慧自造詞自動合成（Auto-Phrase Composition）」演算法：
//! 1. 內建 `CANTONESE_STOPWORDS` 廣東話高頻虛詞、語氣詞、代名詞與結構字過濾表。
//! 2. 維護最多 4 個實詞漢字的滑動視窗 `buffer: Vec<CharToken>`，支援單字與多字詞組合造詞（如「陳 + 大文」「香港 + 仔」）。
//! 3. 優先使用候選詞實際帶有的 `matched_code` 音節去聲調還原讀音（避免「行」「長」「重」等多音字反查誤判），再輔以系統詞庫反查。
//! 4. 支援超過 `4000ms` 自動斷詞、遇到廣東話虛詞時立即結算前序緩衝區並阻擋虛詞入列、
//!    以及選中英文反查詞/長詞/Backspace 時透過 `break_sequence()` 切斷序列。
//! 5. 結合 `UserDict::observe_custom_phrase_with_conn` 實作兩階段自造詞觀察（1 次暫存觀察、2 次正式轉正）。

use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use crate::phonetics::{sanitize_input, segment_hybrid_syllables, SyllableKind};
use crate::user_dict::UserDict;

/// 滑動視窗最大漢字容量（2~4 字自造詞）
pub const MAX_BUFFER_LEN: usize = 4;

/// 連續選字最大允許時間間隔（毫秒），超過則視為不同輸入片段並先結算清空舊緩衝區
pub const MAX_CHAR_INTERVAL_MS: u64 = 4_000;

/// 廣東話虛詞、語氣詞、代名詞與高頻結構字防火牆集合
pub const CANTONESE_STOPWORDS: [char; 47] = [
    '我', '你', '佢', '哋', '呢', '嗰', '邊', '嘅', '喺', '係', '唔', '咗', '啲', '咁', '咩', '嘢',
    '㗎', '啦', '囉', '喎', '啫', '吖', '呀', '吧', '嗎', '有', '冇', '去', '嚟', '睇', '食', '做',
    '好', '同', '和', '與', '但', '就', '都', '仲', '又', '會', '要', '個', '隻', '件', '次',
];

/// 判斷指定字元是否屬於廣東話虛詞/語氣詞/代名詞/高頻結構字
#[inline]
pub fn is_cantonese_stopword(ch: char) -> bool {
    CANTONESE_STOPWORDS.contains(&ch)
}

/// 判斷是否為有效中日韓統一表意文字（含擴展區如香港口語字 𨋢、𥄫、㗎）
#[inline]
pub fn is_cjk_ideograph(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0x20000..=0x323AF
    )
}

/// 取得當前系統毫秒時間戳
pub fn current_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 滑動視窗中的單字節點
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharToken {
    /// 選中的單字
    pub ch: char,
    /// 標準無聲調全拼（如 `"hing"`）
    pub toneless: String,
    /// 聲母簡拼（如 `"h"`）
    pub abbr: String,
    /// 選字當下的毫秒時間戳
    pub timestamp_ms: u64,
}

/// 自造詞觀察或轉正通知事件（供 REPL 或前端顯示提示）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhraseCompositionEvent {
    /// 合成的中文詞組（如 `"興如"`）
    pub zh_phrase: String,
    /// 合成的標準無聲調全拼（如 `"hingjyu"`）
    pub toneless: String,
    /// 合成的首字母簡拼（如 `"hj"`）
    pub abbr: String,
    /// 是否已在此次觀察後正式轉正（`freq >= 2`）
    pub promoted: bool,
    /// 當前累計觀察次數
    pub freq: i32,
}

/// 智慧自造詞滑動視窗合成器
#[derive(Debug, Clone, Default)]
pub struct PhraseComposer {
    /// 當前連續實詞漢字滑動視窗（上限 4 個字）
    pub buffer: Vec<CharToken>,
    /// 記錄 `buffer` 中已完成後綴子序列觀察的進度索引，避免 `flush()` 時重複計算同一組字
    settled_len: usize,
    /// 最近一次操作產生的自造詞觀察與轉正事件
    pub last_events: Vec<PhraseCompositionEvent>,
}

impl PhraseComposer {
    /// 建立新的 `PhraseComposer`
    pub fn new() -> Self {
        Self::default()
    }

    /// 當使用者透過粵拼（含全拼、簡拼、多制式或懶音）選中 1 個單字時呼叫（自動取當前時間戳）
    pub fn on_char_selected(
        &mut self,
        ch: char,
        hint_input: &str,
        fallback_code: &str,
        user_dict: &mut UserDict,
    ) -> Vec<PhraseCompositionEvent> {
        let now_ms = current_timestamp_ms();
        self.on_char_selected_at(ch, hint_input, fallback_code, now_ms, user_dict)
    }

    /// 當使用者透過粵拼選中 1 個單字時呼叫（可指定時間戳 `timestamp_ms`，方便單元測試驗證 4000ms 超時邊界）
    pub fn on_char_selected_at(
        &mut self,
        ch: char,
        hint_input: &str,
        fallback_code: &str,
        timestamp_ms: u64,
        user_dict: &mut UserDict,
    ) -> Vec<PhraseCompositionEvent> {
        let mut s = [0u8; 4];
        let word = ch.encode_utf8(&mut s);
        self.on_word_selected_at(
            word,
            fallback_code,
            hint_input,
            timestamp_ms,
            user_dict,
            None,
        )
    }

    /// 當使用者選中 1~3 字粵拼詞彙時呼叫（支援單字與「陳 + 大文」「香港 + 仔」等多字詞組合造詞，並共享外部系統詞庫連線）
    pub fn on_word_selected(
        &mut self,
        word: &str,
        matched_code: &str,
        hint_input: &str,
        user_dict: &mut UserDict,
        sys_conn: Option<&Connection>,
    ) -> Vec<PhraseCompositionEvent> {
        let now_ms = current_timestamp_ms();
        self.on_word_selected_at(word, matched_code, hint_input, now_ms, user_dict, sys_conn)
    }

    /// 當使用者選中 1~3 字粵拼詞彙時呼叫（可指定時間戳與共享系統詞庫連線）
    pub fn on_word_selected_at(
        &mut self,
        word: &str,
        matched_code: &str,
        hint_input: &str,
        timestamp_ms: u64,
        user_dict: &mut UserDict,
        sys_conn: Option<&Connection>,
    ) -> Vec<PhraseCompositionEvent> {
        self.last_events.clear();

        // 1. 若距離上一個詞超過 4000ms，先結算並清空舊緩衝區
        if let Some(prev_token) = self.buffer.last() {
            if timestamp_ms.saturating_sub(prev_token.timestamp_ms) > MAX_CHAR_INTERVAL_MS {
                let mut flushed_events = self.flush_with_conn(user_dict, sys_conn);
                self.last_events.append(&mut flushed_events);
            }
        }

        let chars: Vec<char> = word.trim().chars().collect();
        if chars.is_empty()
            || chars.len() >= MAX_BUFFER_LEN
            || chars
                .iter()
                .any(|&c| !is_cjk_ideograph(c) || is_cantonese_stopword(c))
        {
            let mut flushed_events = self.flush_with_conn(user_dict, sys_conn);
            self.last_events.append(&mut flushed_events);
            return self.last_events.clone();
        }

        // 2. 提取詞內每個漢字的標準無聲調粵拼（優先採用 matched_code 的帶調空格音節以正確處理多音字）
        let spaced_syllables: Vec<String> = matched_code
            .split_whitespace()
            .map(sanitize_input)
            .filter(|s| !s.is_empty())
            .collect();

        let hint_syllables: Vec<String> = if spaced_syllables.len() == chars.len() {
            spaced_syllables
        } else if chars.len() == 1 {
            let clean_hint = sanitize_input(hint_input);
            let clean_matched = sanitize_input(matched_code);
            // 僅當 matched_code 本身為完整讀音（非單字母簡拼，或實際音節就是完整）時優先採用
            if clean_matched.len() >= 2 {
                vec![clean_matched]
            } else if clean_hint.len() >= 2 {
                vec![clean_hint]
            } else {
                Vec::new()
            }
        } else {
            let spans = segment_hybrid_syllables(hint_input);
            if spans.len() == chars.len()
                && spans
                    .iter()
                    .all(|sp| matches!(sp.kind, SyllableKind::Full(_)))
            {
                spans
                    .into_iter()
                    .map(|sp| sp.normalized_jyutping)
                    .collect()
            } else {
                Vec::new()
            }
        };

        let mut new_tokens = Vec::with_capacity(chars.len());
        for (idx, &ch) in chars.iter().enumerate() {
            let resolved = if let Some(syl) = hint_syllables.get(idx) {
                let first_char = syl
                    .chars()
                    .next()
                    .map(|c| c.to_string())
                    .unwrap_or_default();
                if syl.len() >= 2 || syl == "m" {
                    Some((syl.clone(), first_char))
                } else {
                    None
                }
            } else {
                None
            };

            let (toneless, abbr) = resolved
                .or_else(|| {
                    let single_hint = if chars.len() == 1 { hint_input } else { "" };
                    user_dict.lookup_canonical_char_phonetics_with_conn(ch, single_hint, sys_conn)
                })
                .unwrap_or_else(|| {
                    let fb = sanitize_input(matched_code);
                    let clean = if !fb.is_empty() && chars.len() == 1 {
                        fb
                    } else if chars.len() == 1 {
                        sanitize_input(hint_input)
                    } else {
                        String::new()
                    };
                    let first_char = clean
                        .chars()
                        .next()
                        .map(|c| c.to_string())
                        .unwrap_or_default();
                    (clean, first_char)
                });

            if toneless.is_empty() {
                self.break_sequence();
                return Vec::new();
            }

            let abbr_str = if !abbr.is_empty() {
                abbr
            } else {
                toneless
                    .chars()
                    .next()
                    .map(|c| c.to_string())
                    .unwrap_or_default()
            };

            new_tokens.push(CharToken {
                ch,
                toneless,
                abbr: abbr_str,
                timestamp_ms,
            });
        }

        // 若選中一個多字詞且它接在前序緩衝後面，避免僅重覆觀察多字詞本身內部已經存在的子詞
        let prev_len = self.buffer.len();
        self.buffer.extend(new_tokens);
        while self.buffer.len() > MAX_BUFFER_LEN {
            self.buffer.remove(0);
            self.settled_len = self.settled_len.saturating_sub(1);
        }

        // 若單次加入多字詞，確保跨詞邊界也會被結算
        if chars.len() > 1 && prev_len == 0 {
            self.settled_len = self.buffer.len();
            return self.last_events.clone();
        }

        let mut suffix_events = self.settle_pending_spans(user_dict, sys_conn);
        self.last_events.append(&mut suffix_events);
        self.last_events.clone()
    }

    /// 結算 `buffer` 中連續 2~4 個單字的組合，呼叫 `user_dict.observe_custom_phrase(...)` 並清空緩衝區
    pub fn flush(&mut self, user_dict: &mut UserDict) -> Vec<PhraseCompositionEvent> {
        self.flush_with_conn(user_dict, None)
    }

    /// 結算 `buffer` 並共享外部系統詞庫連線檢查是否已存在於 `cantonese_dict`
    pub fn flush_with_conn(
        &mut self,
        user_dict: &mut UserDict,
        sys_conn: Option<&Connection>,
    ) -> Vec<PhraseCompositionEvent> {
        let events = self.settle_pending_spans(user_dict, sys_conn);
        self.buffer.clear();
        self.settled_len = 0;
        events
    }

    /// 當使用者按 Backspace、輸入英文反查詞或選中過長多字詞時呼叫，立即清空緩衝區切斷合成序列
    pub fn break_sequence(&mut self) {
        self.buffer.clear();
        self.settled_len = 0;
        self.last_events.clear();
    }

    /// 內部輔助：將 `buffer` 中尚未結算的連續 2~4 字後綴組合送入 `user_dict.observe_custom_phrase_with_conn`
    fn settle_pending_spans(
        &mut self,
        user_dict: &mut UserDict,
        sys_conn: Option<&Connection>,
    ) -> Vec<PhraseCompositionEvent> {
        let mut events = Vec::new();
        if self.buffer.len() < 2 {
            self.settled_len = self.buffer.len();
            return events;
        }

        let start_end = (self.settled_len + 1).max(2);
        for end in start_end..=self.buffer.len() {
            for span_len in 2..=MAX_BUFFER_LEN {
                if end < span_len {
                    continue;
                }
                let slice = &self.buffer[end - span_len..end];
                let zh_phrase: String = slice.iter().map(|t| t.ch).collect();
                let toneless: String = slice.iter().map(|t| t.toneless.as_str()).collect();
                let abbr: String = slice.iter().map(|t| t.abbr.as_str()).collect();

                if let Some((promoted, freq)) = user_dict.observe_custom_phrase_with_conn(
                    &toneless,
                    &abbr,
                    &zh_phrase,
                    sys_conn,
                ) {
                    events.push(PhraseCompositionEvent {
                        zh_phrase,
                        toneless,
                        abbr,
                        promoted,
                        freq,
                    });
                }
            }
        }

        self.settled_len = self.buffer.len();
        events
    }
}
