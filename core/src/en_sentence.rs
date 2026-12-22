//! 英文整句直出廣東話模式引擎 (`en_sentence.rs`)
//!
//! 實作結構化「港式英文片語與語法槽位字典（Slot Grammar Lexicon）」及廣東話語序重組演算法：
//! 1. 將輸入英文句子正規化（支援 `;` 或 `/` 前綴觸發、縮寫展開與小寫 Token 化）。
//! 2. 透過 `OnceLock` 首詞雜湊索引進行單次最長片語優先匹配（Longest Phrase Matching），並支援組合式介詞片語與詞形還原，
//!    將片段歸類為 `[Subject]`、`[Time]`、`[Negation/Aux]`、`[With_Modifier]`、`[Transport_Modifier]`、`[Place_Modifier]`、`[Action]`、`[Particle]`。
//! 3. 自動將伴隨 (`with ...`)、交通工具 (`by ...`/`on foot`) 與地點/時間狀語搬移至核心動詞前，
//!    按道地廣東話語序 `[Subject] + [Time] + [Negation/Aux] + [With] + [Transport] + [Place] + [Action] + [Particle]` 組裝。
//! 4. 一次解析產出雙語體槽位結構，同步渲染口語 (`OutputMode::Colloquial`) 與書面語 (`OutputMode::Written`)，
//!    妥善處理 `won't`、過去否定 (`didn't`)、進行式與靜態係動詞 (`am/is/are`) 及進行式否定。

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use rusqlite::{params, Connection};

use crate::engine::{Candidate, CandidateSource, OutputMode};
use crate::phonetics::is_standard_jyutping_syllable;

/// 英文整句直出廣東話翻譯引擎
pub struct EnSentenceTranslator;

/// 語法槽位分類
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotKind {
    Subject,
    Time,
    NegAux,
    WithModifier,
    TransportModifier,
    PlaceModifier,
    Action,
    Particle,
    StopFiller,
}

/// 單一詞條的多語體對照定義
#[derive(Debug, Clone, Copy)]
struct LexiconEntry {
    phrase: &'static [&'static str],
    slot: SlotKind,
    colloquial: &'static [&'static str],
    written: &'static [&'static str],
    is_past: bool,
}

/// 常見英文寒暄與完整疑問句直出字典
#[derive(Debug, Clone, Copy)]
struct WholeSentenceEntry {
    phrase: &'static [&'static str],
    colloquial: &'static [&'static str],
    written: &'static [&'static str],
}

/// 寒暄與高頻疑問整句表
const WHOLE_SENTENCES: &[WholeSentenceEntry] = &[
    WholeSentenceEntry {
        phrase: &["how", "much", "is", "it"],
        colloquial: &["幾多錢呀", "幾多錢"],
        written: &["多少錢", "幾多錢呀"],
    },
    WholeSentenceEntry {
        phrase: &["how", "much"],
        colloquial: &["幾多錢呀", "幾多錢"],
        written: &["多少錢", "幾多錢呀"],
    },
    WholeSentenceEntry {
        phrase: &["where", "are", "you"],
        colloquial: &["你喺邊度", "你喺邊呀"],
        written: &["你在哪裡", "你喺邊度"],
    },
    WholeSentenceEntry {
        phrase: &["what", "time", "is", "it"],
        colloquial: &["而家幾點", "而家幾點呀"],
        written: &["現在幾點", "而家幾點"],
    },
    WholeSentenceEntry {
        phrase: &["thank", "you", "very", "much"],
        colloquial: &["唔該晒", "多謝晒"],
        written: &["非常感謝", "多謝晒", "唔該晒"],
    },
    WholeSentenceEntry {
        phrase: &["thanks", "a", "lot"],
        colloquial: &["唔該晒", "多謝晒"],
        written: &["非常感謝", "多謝晒"],
    },
    WholeSentenceEntry {
        phrase: &["thank", "you"],
        colloquial: &["唔該", "多謝"],
        written: &["謝謝", "多謝"],
    },
    WholeSentenceEntry {
        phrase: &["wait", "a", "minute"],
        colloquial: &["等陣先", "等一陣"],
        written: &["等一下", "稍等一下"],
    },
    WholeSentenceEntry {
        phrase: &["wait", "a", "moment"],
        colloquial: &["等陣先", "等一陣"],
        written: &["稍等一下", "等一下"],
    },
    WholeSentenceEntry {
        phrase: &["wait", "a", "second"],
        colloquial: &["等陣先", "等一秒"],
        written: &["等一下", "稍等"],
    },
    WholeSentenceEntry {
        phrase: &["see", "you", "tomorrow"],
        colloquial: &["聽日見"],
        written: &["明天見"],
    },
    WholeSentenceEntry {
        phrase: &["see", "you", "later"],
        colloquial: &["遲啲見", "陣間見"],
        written: &["待會見", "回頭見"],
    },
    WholeSentenceEntry {
        phrase: &["good", "morning"],
        colloquial: &["早晨"],
        written: &["早安", "早晨"],
    },
    WholeSentenceEntry {
        phrase: &["good", "night"],
        colloquial: &["早唞"],
        written: &["晚安"],
    },
];

/// 結構化槽位語法字典（按最長片語優先匹配）
const SLOT_LEXICON: &[LexiconEntry] = &[
    // ── 時間狀語 [Time] ─────────────────────────────────────────────────────
    LexiconEntry {
        phrase: &["in", "the", "morning"],
        slot: SlotKind::Time,
        colloquial: &["朝早"],
        written: &["早上"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["in", "the", "afternoon"],
        slot: SlotKind::Time,
        colloquial: &["晏晝"],
        written: &["下午"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["in", "the", "evening"],
        slot: SlotKind::Time,
        colloquial: &["夜晚"],
        written: &["晚上"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["at", "night"],
        slot: SlotKind::Time,
        colloquial: &["夜晚"],
        written: &["晚上"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["right", "now"],
        slot: SlotKind::Time,
        colloquial: &["而家"],
        written: &["現在"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["every", "day"],
        slot: SlotKind::Time,
        colloquial: &["日日"],
        written: &["每天"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["today"],
        slot: SlotKind::Time,
        colloquial: &["今日"],
        written: &["今天"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["tomorrow"],
        slot: SlotKind::Time,
        colloquial: &["聽日"],
        written: &["明天"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["yesterday"],
        slot: SlotKind::Time,
        colloquial: &["尋日"],
        written: &["昨天"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["now"],
        slot: SlotKind::Time,
        colloquial: &["而家"],
        written: &["現在"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["tonight"],
        slot: SlotKind::Time,
        colloquial: &["今晚"],
        written: &["今晚"],
        is_past: false,
    },
    // ── 主詞 [Subject] ──────────────────────────────────────────────────────
    LexiconEntry {
        phrase: &["my", "friend"],
        slot: SlotKind::Subject,
        colloquial: &["我朋友"],
        written: &["我的朋友"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["my", "friends"],
        slot: SlotKind::Subject,
        colloquial: &["我班朋友", "我朋友"],
        written: &["我的朋友們"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["i"],
        slot: SlotKind::Subject,
        colloquial: &["我"],
        written: &["我"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["you"],
        slot: SlotKind::Subject,
        colloquial: &["你"],
        written: &["你"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["he"],
        slot: SlotKind::Subject,
        colloquial: &["佢"],
        written: &["他"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["she"],
        slot: SlotKind::Subject,
        colloquial: &["佢"],
        written: &["她"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["we"],
        slot: SlotKind::Subject,
        colloquial: &["我哋"],
        written: &["我們"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["they"],
        slot: SlotKind::Subject,
        colloquial: &["佢哋"],
        written: &["他們"],
        is_past: false,
    },
    // ── 否定與助動詞 [NegAux] ───────────────────────────────────────────────
    LexiconEntry {
        phrase: &["will", "not"],
        slot: SlotKind::NegAux,
        colloquial: &["唔會"],
        written: &["不會"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["do", "not"],
        slot: SlotKind::NegAux,
        colloquial: &["唔"],
        written: &["不"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["does", "not"],
        slot: SlotKind::NegAux,
        colloquial: &["唔"],
        written: &["不"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["did", "not"],
        slot: SlotKind::NegAux,
        colloquial: &["冇"],
        written: &["沒有"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["can", "not"],
        slot: SlotKind::NegAux,
        colloquial: &["唔可以"],
        written: &["不能"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["cannot"],
        slot: SlotKind::NegAux,
        colloquial: &["唔可以"],
        written: &["不能"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["want", "to"],
        slot: SlotKind::NegAux,
        colloquial: &["想"],
        written: &["想"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["need", "to"],
        slot: SlotKind::NegAux,
        colloquial: &["要"],
        written: &["需要"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["have", "to"],
        slot: SlotKind::NegAux,
        colloquial: &["要"],
        written: &["必須"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["going", "to"],
        slot: SlotKind::NegAux,
        colloquial: &["將會", "打算"],
        written: &["將會", "打算"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["not"],
        slot: SlotKind::NegAux,
        colloquial: &["唔"],
        written: &["不"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["can"],
        slot: SlotKind::NegAux,
        colloquial: &["可以"],
        written: &["可以"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["will"],
        slot: SlotKind::NegAux,
        colloquial: &["會"],
        written: &["會"],
        is_past: false,
    },
    // ── 伴隨修飾語 [WithModifier]（搬移至動詞前）────────────────────────────
    LexiconEntry {
        phrase: &["with", "my", "friend"],
        slot: SlotKind::WithModifier,
        colloquial: &["同我朋友", "同朋友"],
        written: &["和我的朋友", "跟朋友"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["with", "my", "friends"],
        slot: SlotKind::WithModifier,
        colloquial: &["同我班朋友", "同朋友"],
        written: &["和我的朋友們", "和朋友"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["with", "my", "family"],
        slot: SlotKind::WithModifier,
        colloquial: &["同屋企人"],
        written: &["和家人"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["with", "friends"],
        slot: SlotKind::WithModifier,
        colloquial: &["同朋友"],
        written: &["和朋友"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["with", "family"],
        slot: SlotKind::WithModifier,
        colloquial: &["同屋企人"],
        written: &["和家人"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["with", "you"],
        slot: SlotKind::WithModifier,
        colloquial: &["同你"],
        written: &["和你"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["with", "him"],
        slot: SlotKind::WithModifier,
        colloquial: &["同佢"],
        written: &["和他"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["with", "her"],
        slot: SlotKind::WithModifier,
        colloquial: &["同佢"],
        written: &["和她"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["with", "them"],
        slot: SlotKind::WithModifier,
        colloquial: &["同佢哋"],
        written: &["和他們"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["with", "me"],
        slot: SlotKind::WithModifier,
        colloquial: &["同我"],
        written: &["和我"],
        is_past: false,
    },
    // ── 交通工具修飾語 [TransportModifier]（搬移至動詞前）───────────────────
    LexiconEntry {
        phrase: &["by", "bus"],
        slot: SlotKind::TransportModifier,
        colloquial: &["搭巴士"],
        written: &["乘巴士", "坐巴士"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["by", "mtr"],
        slot: SlotKind::TransportModifier,
        colloquial: &["搭地鐵"],
        written: &["乘地鐵", "坐地鐵"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["by", "subway"],
        slot: SlotKind::TransportModifier,
        colloquial: &["搭地鐵"],
        written: &["乘地鐵", "坐地鐵"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["by", "taxi"],
        slot: SlotKind::TransportModifier,
        colloquial: &["搭的士"],
        written: &["乘計程車", "坐的士"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["by", "train"],
        slot: SlotKind::TransportModifier,
        colloquial: &["搭火車"],
        written: &["乘火車", "坐火車"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["by", "plane"],
        slot: SlotKind::TransportModifier,
        colloquial: &["搭飛機"],
        written: &["乘飛機", "坐飛機"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["by", "car"],
        slot: SlotKind::TransportModifier,
        colloquial: &["坐車", "揸車"],
        written: &["乘車", "開車"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["on", "foot"],
        slot: SlotKind::TransportModifier,
        colloquial: &["行路"],
        written: &["走路", "步行"],
        is_past: false,
    },
    // ── 地點修飾語 [PlaceModifier]（搬移至動詞前）───────────────────────────
    LexiconEntry {
        phrase: &["in", "the", "office"],
        slot: SlotKind::PlaceModifier,
        colloquial: &["喺寫字樓"],
        written: &["在辦公室"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["at", "the", "office"],
        slot: SlotKind::PlaceModifier,
        colloquial: &["喺寫字樓"],
        written: &["在辦公室"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["in", "hong", "kong"],
        slot: SlotKind::PlaceModifier,
        colloquial: &["喺香港"],
        written: &["在香港"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["at", "home"],
        slot: SlotKind::PlaceModifier,
        colloquial: &["喺屋企"],
        written: &["在家裡", "在家"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["at", "school"],
        slot: SlotKind::PlaceModifier,
        colloquial: &["喺學校"],
        written: &["在學校"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["at", "work"],
        slot: SlotKind::PlaceModifier,
        colloquial: &["喺公司"],
        written: &["在公司"],
        is_past: false,
    },
    // ── 核心動詞與香港慣用片語 [Action] ─────────────────────────────────────
    LexiconEntry {
        phrase: &["go", "to", "school"],
        slot: SlotKind::Action,
        colloquial: &["返學校", "返學"],
        written: &["去學校", "上學"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["went", "to", "school"],
        slot: SlotKind::Action,
        colloquial: &["返咗學校", "返咗學"],
        written: &["去了學校", "上了學"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["go", "to", "work"],
        slot: SlotKind::Action,
        colloquial: &["返工"],
        written: &["去上班", "上班"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["went", "to", "work"],
        slot: SlotKind::Action,
        colloquial: &["返咗工"],
        written: &["去上班了", "上班了"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["get", "off", "work"],
        slot: SlotKind::Action,
        colloquial: &["收工", "放工"],
        written: &["下班"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["got", "off", "work"],
        slot: SlotKind::Action,
        colloquial: &["收咗工", "放咗工"],
        written: &["下班了"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["go", "to", "sleep"],
        slot: SlotKind::Action,
        colloquial: &["瞓覺"],
        written: &["睡覺"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["went", "to", "sleep"],
        slot: SlotKind::Action,
        colloquial: &["瞓咗覺"],
        written: &["睡覺了"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["watch", "a", "movie"],
        slot: SlotKind::Action,
        colloquial: &["睇戲"],
        written: &["看電影"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["watched", "a", "movie"],
        slot: SlotKind::Action,
        colloquial: &["睇咗戲"],
        written: &["看了電影"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["watch", "movie"],
        slot: SlotKind::Action,
        colloquial: &["睇戲"],
        written: &["看電影"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["watched", "movie"],
        slot: SlotKind::Action,
        colloquial: &["睇咗戲"],
        written: &["看了電影"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["go", "home"],
        slot: SlotKind::Action,
        colloquial: &["返屋企"],
        written: &["回家"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["went", "home"],
        slot: SlotKind::Action,
        colloquial: &["返咗屋企"],
        written: &["回家了", "回了家"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["have", "breakfast"],
        slot: SlotKind::Action,
        colloquial: &["食早餐"],
        written: &["吃早餐"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["had", "breakfast"],
        slot: SlotKind::Action,
        colloquial: &["食咗早餐"],
        written: &["吃了早餐"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["have", "lunch"],
        slot: SlotKind::Action,
        colloquial: &["食晏", "食午餐"],
        written: &["吃午餐", "吃午飯"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["had", "lunch"],
        slot: SlotKind::Action,
        colloquial: &["食咗晏", "食咗午餐"],
        written: &["吃了午餐", "吃了午飯"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["have", "dinner"],
        slot: SlotKind::Action,
        colloquial: &["食晚飯"],
        written: &["吃晚餐", "吃晚飯"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["had", "dinner"],
        slot: SlotKind::Action,
        colloquial: &["食咗晚飯"],
        written: &["吃了晚餐", "吃了晚飯"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["go", "shopping"],
        slot: SlotKind::Action,
        colloquial: &["行街", "買嘢"],
        written: &["逛街", "購物"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["went", "shopping"],
        slot: SlotKind::Action,
        colloquial: &["行咗街", "買咗嘢"],
        written: &["逛街了", "購物了"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["sleep"],
        slot: SlotKind::Action,
        colloquial: &["瞓覺"],
        written: &["睡覺"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["slept"],
        slot: SlotKind::Action,
        colloquial: &["瞓咗覺"],
        written: &["睡了覺"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["chat"],
        slot: SlotKind::Action,
        colloquial: &["傾偈"],
        written: &["聊天"],
        is_past: false,
    },
    LexiconEntry {
        phrase: &["chatted"],
        slot: SlotKind::Action,
        colloquial: &["傾咗偈"],
        written: &["聊了天"],
        is_past: true,
    },
    // ── 時態助詞 / 填充詞 ───────────────────────────────────────────────────
    LexiconEntry {
        phrase: &["already"],
        slot: SlotKind::Particle,
        colloquial: &["已經"],
        written: &["已經"],
        is_past: true,
    },
    LexiconEntry {
        phrase: &["please"],
        slot: SlotKind::StopFiller,
        colloquial: &[],
        written: &[],
        is_past: false,
    },
];

/// 以首詞建立 `SLOT_LEXICON` 雜湊索引（每桶依片語長度由長到短排序，消除線性掃描）
fn lexicon_index() -> &'static HashMap<&'static str, Vec<usize>> {
    static INDEX: OnceLock<HashMap<&'static str, Vec<usize>>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut map: HashMap<&'static str, Vec<usize>> = HashMap::new();
        for (idx, entry) in SLOT_LEXICON.iter().enumerate() {
            if let Some(&first) = entry.phrase.first() {
                map.entry(first).or_default().push(idx);
            }
        }
        for bucket in map.values_mut() {
            bucket.sort_by(|&a, &b| SLOT_LEXICON[b].phrase.len().cmp(&SLOT_LEXICON[a].phrase.len()));
        }
        map
    })
}

/// 一般單字動詞表（用於動賓動態組合，例如 `eat apple` -> `食蘋果`）
struct VerbSpec {
    colloquial: &'static str,
    written: &'static str,
    is_past: bool,
    is_prog: bool,
    default_obj_colloquial: Option<&'static str>,
    default_obj_written: Option<&'static str>,
}

fn lookup_verb(token: &str) -> Option<VerbSpec> {
    match token {
        "eat" | "eats" => Some(VerbSpec {
            colloquial: "食",
            written: "吃",
            is_past: false,
            is_prog: false,
            default_obj_colloquial: Some("嘢"),
            default_obj_written: Some("東西"),
        }),
        "ate" => Some(VerbSpec {
            colloquial: "食",
            written: "吃",
            is_past: true,
            is_prog: false,
            default_obj_colloquial: Some("嘢"),
            default_obj_written: Some("東西"),
        }),
        "eating" => Some(VerbSpec {
            colloquial: "食",
            written: "吃",
            is_past: false,
            is_prog: true,
            default_obj_colloquial: Some("嘢"),
            default_obj_written: Some("東西"),
        }),
        "drink" | "drinks" => Some(VerbSpec {
            colloquial: "飲",
            written: "喝",
            is_past: false,
            is_prog: false,
            default_obj_colloquial: Some("嘢"),
            default_obj_written: Some("東西"),
        }),
        "drank" => Some(VerbSpec {
            colloquial: "飲",
            written: "喝",
            is_past: true,
            is_prog: false,
            default_obj_colloquial: Some("嘢"),
            default_obj_written: Some("東西"),
        }),
        "drinking" => Some(VerbSpec {
            colloquial: "飲",
            written: "喝",
            is_past: false,
            is_prog: true,
            default_obj_colloquial: Some("嘢"),
            default_obj_written: Some("東西"),
        }),
        "buy" | "buys" => Some(VerbSpec {
            colloquial: "買",
            written: "買",
            is_past: false,
            is_prog: false,
            default_obj_colloquial: Some("嘢"),
            default_obj_written: Some("東西"),
        }),
        "bought" => Some(VerbSpec {
            colloquial: "買",
            written: "買",
            is_past: true,
            is_prog: false,
            default_obj_colloquial: Some("嘢"),
            default_obj_written: Some("東西"),
        }),
        "buying" => Some(VerbSpec {
            colloquial: "買",
            written: "買",
            is_past: false,
            is_prog: true,
            default_obj_colloquial: Some("嘢"),
            default_obj_written: Some("東西"),
        }),
        "watch" | "watches" | "see" | "sees" => Some(VerbSpec {
            colloquial: "睇",
            written: "看",
            is_past: false,
            is_prog: false,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "watched" | "saw" => Some(VerbSpec {
            colloquial: "睇",
            written: "看",
            is_past: true,
            is_prog: false,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "watching" => Some(VerbSpec {
            colloquial: "睇",
            written: "看",
            is_past: false,
            is_prog: true,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "read" | "reads" => Some(VerbSpec {
            colloquial: "睇",
            written: "讀",
            is_past: false,
            is_prog: false,
            default_obj_colloquial: Some("書"),
            default_obj_written: Some("書"),
        }),
        "reading" => Some(VerbSpec {
            colloquial: "睇",
            written: "讀",
            is_past: false,
            is_prog: true,
            default_obj_colloquial: Some("書"),
            default_obj_written: Some("書"),
        }),
        "write" | "writes" => Some(VerbSpec {
            colloquial: "寫",
            written: "寫",
            is_past: false,
            is_prog: false,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "wrote" => Some(VerbSpec {
            colloquial: "寫",
            written: "寫",
            is_past: true,
            is_prog: false,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "writing" => Some(VerbSpec {
            colloquial: "寫",
            written: "寫",
            is_past: false,
            is_prog: true,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "sleeping" => Some(VerbSpec {
            colloquial: "瞓",
            written: "睡",
            is_past: false,
            is_prog: true,
            default_obj_colloquial: Some("覺"),
            default_obj_written: Some("覺"),
        }),
        "working" => Some(VerbSpec {
            colloquial: "返",
            written: "上",
            is_past: false,
            is_prog: true,
            default_obj_colloquial: Some("工"),
            default_obj_written: Some("班"),
        }),
        "work" | "works" => Some(VerbSpec {
            colloquial: "返",
            written: "工作",
            is_past: false,
            is_prog: false,
            default_obj_colloquial: Some("工"),
            default_obj_written: None,
        }),
        "worked" => Some(VerbSpec {
            colloquial: "返",
            written: "工作",
            is_past: true,
            is_prog: false,
            default_obj_colloquial: Some("工"),
            default_obj_written: None,
        }),
        "play" | "plays" => Some(VerbSpec {
            colloquial: "玩",
            written: "玩",
            is_past: false,
            is_prog: false,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "played" => Some(VerbSpec {
            colloquial: "玩",
            written: "玩",
            is_past: true,
            is_prog: false,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "playing" => Some(VerbSpec {
            colloquial: "玩",
            written: "玩",
            is_past: false,
            is_prog: true,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "like" | "likes" => Some(VerbSpec {
            colloquial: "鍾意",
            written: "喜歡",
            is_past: false,
            is_prog: false,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "love" | "loves" => Some(VerbSpec {
            colloquial: "愛",
            written: "愛",
            is_past: false,
            is_prog: false,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "go" | "goes" => Some(VerbSpec {
            colloquial: "去",
            written: "去",
            is_past: false,
            is_prog: false,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "went" => Some(VerbSpec {
            colloquial: "去",
            written: "去",
            is_past: true,
            is_prog: false,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "going" => Some(VerbSpec {
            colloquial: "去",
            written: "去",
            is_past: false,
            is_prog: true,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "wait" | "waits" => Some(VerbSpec {
            colloquial: "等",
            written: "等",
            is_past: false,
            is_prog: false,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        "waiting" => Some(VerbSpec {
            colloquial: "等",
            written: "等",
            is_past: false,
            is_prog: true,
            default_obj_colloquial: None,
            default_obj_written: None,
        }),
        _ => None,
    }
}

/// 內建高頻受詞名詞（在無 DB 連線時亦可立即運作，並優先於模糊詞義）
fn lookup_builtin_noun(token: &str) -> Option<(&'static str, &'static str)> {
    match token {
        "apple" | "apples" => Some(("蘋果", "蘋果")),
        "coffee" => Some(("咖啡", "咖啡")),
        "tea" => Some(("茶", "茶")),
        "water" => Some(("水", "水")),
        "orange" | "oranges" => Some(("橙", "橙")),
        "strawberry" | "strawberries" => Some(("士多啤梨", "草莓")),
        "chocolate" => Some(("朱古力", "巧克力")),
        "cheese" => Some(("芝士", "起司")),
        "breakfast" => Some(("早餐", "早餐")),
        "lunch" => Some(("晏", "午餐")),
        "dinner" => Some(("晚飯", "晚餐")),
        "bus" => Some(("巴士", "巴士")),
        "mtr" | "subway" => Some(("地鐵", "地鐵")),
        "taxi" => Some(("的士", "計程車")),
        "school" => Some(("學校", "學校")),
        "work" => Some(("工", "上班")),
        "home" => Some(("屋企", "家")),
        "movie" | "movies" => Some(("戲", "電影")),
        "phone" => Some(("電話", "電話")),
        "computer" => Some(("電腦", "電腦")),
        "book" | "books" => Some(("書", "書")),
        "friend" | "friends" => Some(("朋友", "朋友")),
        "food" => Some(("嘢食", "食物")),
        "student" | "students" => Some(("學生", "學生")),
        "teacher" | "teachers" => Some(("老師", "老師")),
        "doctor" | "doctors" => Some(("醫生", "醫生")),
        "happy" => Some(("開心", "開心")),
        "tired" => Some(("攰", "累")),
        "busy" => Some(("忙", "忙")),
        "hungry" => Some(("肚餓", "餓")),
        "park" => Some(("公園", "公園")),
        "library" => Some(("圖書館", "圖書館")),
        "hospital" => Some(("醫院", "醫院")),
        "office" => Some(("寫字樓", "辦公室")),
        "restaurant" => Some(("餐廳", "餐廳")),
        _ => None,
    }
}

/// 產生英文單字詞形還原候選清單（處理複數 `-s/-es/-ies`、過去式 `-ed/-ied` 與進行式 `-ing`）
fn lemmatize_candidates(token: &str) -> Vec<String> {
    let mut cands = vec![token.to_string()];
    if token.len() > 4 && token.ends_with("ies") {
        cands.push(format!("{}y", &token[..token.len() - 3]));
    }
    if token.len() > 4 && token.ends_with("es") {
        cands.push(token[..token.len() - 2].to_string());
    }
    if token.len() > 3 && token.ends_with('s') && !token.ends_with("ss") {
        cands.push(token[..token.len() - 1].to_string());
    }
    if token.len() > 4 && token.ends_with("ied") {
        cands.push(format!("{}y", &token[..token.len() - 3]));
    }
    if token.len() > 4 && token.ends_with("ed") {
        cands.push(token[..token.len() - 2].to_string());
        cands.push(format!("{}e", &token[..token.len() - 2]));
    }
    if token.len() > 5 && token.ends_with("ing") {
        cands.push(token[..token.len() - 3].to_string());
        cands.push(format!("{}e", &token[..token.len() - 3]));
    }
    cands
}

/// 一次查詢取得未知英文單字的 `(口語首選, 書面語首選)`，支援基礎詞形還原
fn query_english_dict_dual(
    conn: Option<&Connection>,
    token: &str,
) -> Option<(String, String)> {
    let candidates = lemmatize_candidates(token);
    for cand in &candidates {
        if let Some((c, w)) = lookup_builtin_noun(cand) {
            return Some((c.to_string(), w.to_string()));
        }
    }

    let conn = conn?;
    let mut stmt = conn
        .prepare_cached(
            "SELECT zh_word, is_colloquial FROM english_dict WHERE en_word = ?1 ORDER BY weight DESC LIMIT 8",
        )
        .ok()?;

    for cand in &candidates {
        let Ok(rows) = stmt.query_map(params![cand], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i32>(1)?))
        }) else {
            continue;
        };
        let mut best_colloquial: Option<String> = None;
        let mut best_written: Option<String> = None;
        let mut fallback_first: Option<String> = None;

        for (zh, is_colloq) in rows.flatten() {
            if fallback_first.is_none() {
                fallback_first = Some(zh.clone());
            }
            if is_colloq != 0 && best_colloquial.is_none() {
                best_colloquial = Some(zh.clone());
            }
            if is_colloq == 0 && best_written.is_none() {
                best_written = Some(zh.clone());
            }
        }

        if let Some(first) = fallback_first {
            let col = best_colloquial.unwrap_or_else(|| first.clone());
            let writ = best_written.unwrap_or(first);
            return Some((col, writ));
        }
    }

    None
}

/// 判斷 token 是否屬於常見英文功能詞（用於防止將 `gam jat` 等帶空格粵拼誤判為英文整句）
#[inline]
fn is_common_english_function_or_pronoun(tok: &str) -> bool {
    matches!(
        tok,
        "i" | "we"
            | "you"
            | "he"
            | "she"
            | "they"
            | "it"
            | "my"
            | "your"
            | "his"
            | "her"
            | "our"
            | "their"
            | "am"
            | "is"
            | "are"
            | "was"
            | "were"
            | "the"
            | "a"
            | "an"
            | "to"
            | "by"
            | "at"
            | "in"
            | "on"
            | "with"
            | "for"
            | "from"
            | "of"
            | "not"
            | "do"
            | "does"
            | "did"
            | "can"
            | "will"
            | "go"
            | "have"
            | "has"
            | "had"
            | "eat"
            | "drink"
    )
}

/// 判斷是否應該啟動「英文整句直出廣東話模式」
/// - `en_sentence_mode` 為 `true` 時一律觸發
/// - 輸入以 `;` 或 `/` 開頭（免切換前綴）
/// - 含空白字元的多單字輸入，且非純帶空格標準粵拼（如 `"gam jat"` 不會誤觸，而英文句子會正常觸發）
pub fn is_en_sentence_trigger(raw_input: &str, en_sentence_mode: bool) -> bool {
    let trimmed = raw_input.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    if en_sentence_mode || trimmed.starts_with(';') || trimmed.starts_with('/') {
        return true;
    }
    let body = raw_input.trim();
    if !body.contains(' ') {
        return false;
    }
    let words: Vec<&str> = body.split_whitespace().collect();
    if words.len() < 2 {
        return false;
    }
    let all_jyutping = words.iter().all(|w| {
        let alpha: String = w
            .chars()
            .filter(|c| c.is_ascii_alphabetic())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        !alpha.is_empty() && is_standard_jyutping_syllable(&alpha)
    });
    let has_en_marker = words
        .iter()
        .any(|w| is_common_english_function_or_pronoun(&w.to_ascii_lowercase()));

    !(all_jyutping && !has_en_marker)
}

/// 剝除觸發前綴（`;` 或 `/`）並回傳乾淨的原始英文展示文字與小寫 Token 清單
fn preprocess_input(raw_input: &str) -> (String, Vec<String>) {
    let trimmed = raw_input.trim();
    let without_prefix = trimmed
        .strip_prefix(';')
        .or_else(|| trimmed.strip_prefix('/'))
        .unwrap_or(trimmed)
        .trim();

    let display_original = without_prefix.to_string();
    let mut tokens = Vec::new();

    for raw_tok in without_prefix.split_whitespace() {
        let cleaned = raw_tok
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
            .to_ascii_lowercase();
        if cleaned.is_empty() {
            continue;
        }
        match cleaned.as_str() {
            "i'm" => {
                tokens.push("i".to_string());
                tokens.push("am".to_string());
            }
            "you're" => {
                tokens.push("you".to_string());
                tokens.push("are".to_string());
            }
            "he's" => {
                tokens.push("he".to_string());
                tokens.push("is".to_string());
            }
            "she's" => {
                tokens.push("she".to_string());
                tokens.push("is".to_string());
            }
            "we're" => {
                tokens.push("we".to_string());
                tokens.push("are".to_string());
            }
            "they're" => {
                tokens.push("they".to_string());
                tokens.push("are".to_string());
            }
            "don't" => {
                tokens.push("do".to_string());
                tokens.push("not".to_string());
            }
            "doesn't" => {
                tokens.push("does".to_string());
                tokens.push("not".to_string());
            }
            "didn't" => {
                tokens.push("did".to_string());
                tokens.push("not".to_string());
            }
            "can't" => {
                tokens.push("can".to_string());
                tokens.push("not".to_string());
            }
            "won't" => {
                tokens.push("will".to_string());
                tokens.push("not".to_string());
            }
            "isn't" => {
                tokens.push("is".to_string());
                tokens.push("not".to_string());
            }
            "aren't" => {
                tokens.push("are".to_string());
                tokens.push("not".to_string());
            }
            "wasn't" => {
                tokens.push("was".to_string());
                tokens.push("not".to_string());
            }
            "weren't" => {
                tokens.push("were".to_string());
                tokens.push("not".to_string());
            }
            "wanna" => {
                tokens.push("want".to_string());
                tokens.push("to".to_string());
            }
            "gonna" => {
                tokens.push("going".to_string());
                tokens.push("to".to_string());
            }
            _ => {
                let alpha_only: String = cleaned
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .collect();
                if !alpha_only.is_empty() {
                    tokens.push(alpha_only);
                }
            }
        }
    }

    (display_original, tokens)
}

/// 針對片語清單執行笛卡兒組合（達上限僅截斷當前槽位展開以免截斷後續動作槽位）
fn combine_slots(parts: &[Vec<String>], max_out: usize) -> Vec<String> {
    let mut results = vec![String::new()];
    for options in parts {
        if options.is_empty() {
            continue;
        }
        let mut next = Vec::new();
        'slot_fill: for prefix in &results {
            for opt in options {
                let mut s = prefix.clone();
                s.push_str(opt);
                next.push(s);
                if next.len() >= max_out {
                    break 'slot_fill;
                }
            }
        }
        if !next.is_empty() {
            results = next;
        }
    }
    results.into_iter().filter(|s| !s.is_empty()).collect()
}

/// 將過去式助詞 `咗` / `了` 補入動詞片段
fn inject_past_marker(action: &str, is_written: bool) -> String {
    let marker = if is_written { '了' } else { '咗' };
    if action.contains('咗') || action.contains('了') || action.contains('緊') {
        return action.to_string();
    }
    let mut chars = action.chars();
    let Some(first_ch) = chars.next() else {
        return action.to_string();
    };
    let rest: String = chars.collect();
    if is_written && rest.is_empty() {
        format!("{first_ch}了")
    } else {
        format!("{first_ch}{marker}{rest}")
    }
}

/// 將進行式標記 `緊` / `喺度...緊`（書面語 `正在...` / `在...`）套用至動作片段
fn format_progressive_action(verb: &str, obj: Option<&str>, is_written: bool) -> Vec<String> {
    if is_written {
        match obj {
            Some(o) => vec![format!("在{verb}{o}"), format!("正在{verb}{o}")],
            None => vec![format!("正在{verb}"), format!("在{verb}")],
        }
    } else {
        match obj {
            Some(o) => vec![format!("{verb}緊{o}"), format!("喺度{verb}緊{o}")],
            None => vec![format!("喺度{verb}緊"), format!("{verb}緊")],
        }
    }
}

/// 雙語體槽位候選項目 `(口語候選清單, 書面語候選清單)`
type DualSlot = (Vec<String>, Vec<String>);

/// 單次解析產出的結構化語法槽位 AST
struct ParsedSlots {
    subjects: Vec<DualSlot>,
    times: Vec<DualSlot>,
    neg_auxs: Vec<DualSlot>,
    with_mods: Vec<DualSlot>,
    transport_mods: Vec<DualSlot>,
    place_mods: Vec<DualSlot>,
    actions: Vec<DualSlot>,
    has_past: bool,
    has_neg_past: bool,
}

impl ParsedSlots {
    fn render(&self, is_written: bool) -> Vec<String> {
        let pick = |slots: &[DualSlot]| -> Vec<Vec<String>> {
            slots
                .iter()
                .map(|(col, writ)| if is_written { writ.clone() } else { col.clone() })
                .filter(|v| !v.is_empty())
                .collect()
        };

        let mut actions_vec = pick(&self.actions);
        // 僅在帶有過去式標記且非否定過去式（如 did not -> 冇）時才補上「咗」/「了」
        if self.has_past && !self.has_neg_past {
            if let Some(first_action) = actions_vec.first_mut() {
                for act in first_action.iter_mut() {
                    *act = inject_past_marker(act, is_written);
                }
            }
        }

        let mut ordered_slots: Vec<Vec<String>> = Vec::new();
        ordered_slots.extend(pick(&self.subjects));
        ordered_slots.extend(pick(&self.times));
        ordered_slots.extend(pick(&self.neg_auxs));
        ordered_slots.extend(pick(&self.with_mods));
        ordered_slots.extend(pick(&self.transport_mods));
        ordered_slots.extend(pick(&self.place_mods));
        ordered_slots.extend(actions_vec);

        if ordered_slots.is_empty() {
            return Vec::new();
        }
        combine_slots(&ordered_slots, 6)
    }
}

/// 檢查位置 `start` 之後是否存在進行式 `-ing` 動詞（決定 `am/is/are` 為進行式助動詞或靜態係動詞）
fn has_upcoming_progressive(tokens: &[String], start: usize) -> bool {
    for tok in tokens.iter().skip(start) {
        if matches!(tok.as_str(), "not" | "really" | "still" | "currently") {
            continue;
        }
        if let Some(v) = lookup_verb(tok) {
            return v.is_prog;
        }
        return tok.ends_with("ing") && tok.len() > 4;
    }
    false
}

/// 檢查位置 `start` 之後是否緊接地名介詞片語（如 `at home` / `in hong kong`）
fn has_upcoming_place_prep(tokens: &[String], start: usize) -> bool {
    let mut i = start;
    while i < tokens.len() && tokens[i] == "not" {
        i += 1;
    }
    tokens
        .get(i)
        .is_some_and(|t| matches!(t.as_str(), "at" | "in"))
}

/// 解析介詞片語後的名詞片語 (`with <NP>`, `by <NP>`, `at/in <NP>`, `to <NP>`)
fn parse_noun_phrase(
    tokens: &[String],
    start: usize,
    conn: Option<&Connection>,
) -> Option<(String, String, usize)> {
    let mut idx = start;
    let mut poss_c = "";
    let mut poss_w = "";

    while idx < tokens.len() {
        match tokens[idx].as_str() {
            "a" | "an" | "the" => idx += 1,
            "my" => {
                poss_c = "我";
                poss_w = "我的";
                idx += 1;
                break;
            }
            "your" => {
                poss_c = "你";
                poss_w = "你的";
                idx += 1;
                break;
            }
            "his" | "her" => {
                poss_c = "佢";
                poss_w = "他的";
                idx += 1;
                break;
            }
            _ => break,
        }
    }

    while idx < tokens.len() && matches!(tokens[idx].as_str(), "a" | "an" | "the") {
        idx += 1;
    }

    let head = tokens.get(idx)?;
    if matches!(
        head.as_str(),
        "with" | "by" | "at" | "in" | "on" | "to" | "today" | "tomorrow" | "yesterday"
    ) {
        return None;
    }
    let (head_c, head_w) = query_english_dict_dual(conn, head)?;
    Some((
        format!("{poss_c}{head_c}"),
        format!("{poss_w}{head_w}"),
        idx + 1,
    ))
}

/// 單次解析英文 Token 序列為結構化雙語體 `ParsedSlots`
fn parse_slots(tokens: &[String], conn: Option<&Connection>) -> ParsedSlots {
    let mut parsed = ParsedSlots {
        subjects: Vec::new(),
        times: Vec::new(),
        neg_auxs: Vec::new(),
        with_mods: Vec::new(),
        transport_mods: Vec::new(),
        place_mods: Vec::new(),
        actions: Vec::new(),
        has_past: false,
        has_neg_past: false,
    };

    if tokens.is_empty() {
        return parsed;
    }

    let lex_idx = lexicon_index();
    let mut has_progressive_be = false;
    let mut idx = 0usize;

    while idx < tokens.len() {
        let tok = tokens[idx].as_str();

        // 1. 透過首詞雜湊索引進行最長片語優先匹配 SLOT_LEXICON
        let mut best_entry: Option<&LexiconEntry> = None;
        if let Some(bucket) = lex_idx.get(tok) {
            for &entry_idx in bucket {
                let entry = &SLOT_LEXICON[entry_idx];
                let len = entry.phrase.len();
                if idx + len <= tokens.len()
                    && tokens[idx..idx + len]
                        .iter()
                        .zip(entry.phrase.iter())
                        .all(|(a, b)| a == b)
                {
                    best_entry = Some(entry);
                    break;
                }
            }
        }

        if let Some(entry) = best_entry {
            if entry.is_past {
                parsed.has_past = true;
            }
            if entry.slot == SlotKind::NegAux
                && (entry.colloquial.contains(&"冇") || entry.written.contains(&"沒有"))
            {
                parsed.has_neg_past = true;
            }

            let col: Vec<String> = entry.colloquial.iter().map(|s| (*s).to_string()).collect();
            let writ: Vec<String> = entry.written.iter().map(|s| (*s).to_string()).collect();
            if !col.is_empty() || !writ.is_empty() {
                match entry.slot {
                    SlotKind::Subject => parsed.subjects.push((col, writ)),
                    SlotKind::Time => parsed.times.push((col, writ)),
                    SlotKind::NegAux => {
                        // 進行式否定修正（如 "I am not eating" -> 我冇食緊嘢 / 我唔係食緊嘢）
                        if entry.phrase == ["not"] && has_progressive_be {
                            parsed.neg_auxs.push((
                                vec!["冇".to_string(), "唔係".to_string()],
                                vec!["沒有".to_string(), "不是".to_string()],
                            ));
                        } else {
                            parsed.neg_auxs.push((col, writ));
                        }
                    }
                    SlotKind::WithModifier => parsed.with_mods.push((col, writ)),
                    SlotKind::TransportModifier => parsed.transport_mods.push((col, writ)),
                    SlotKind::PlaceModifier => parsed.place_mods.push((col, writ)),
                    SlotKind::Action => parsed.actions.push((col, writ)),
                    SlotKind::Particle => {
                        if entry.phrase != ["already"] {
                            parsed.actions.push((col, writ));
                        }
                    }
                    SlotKind::StopFiller => {}
                }
            }
            idx += entry.phrase.len();
            continue;
        }

        // 2. 處理 be 動詞：區分「進行式助動詞」與「靜態係動詞（係 / 是）」
        if matches!(tok, "am" | "is" | "are" | "was" | "were") {
            if matches!(tok, "was" | "were") {
                parsed.has_past = true;
            }
            if has_upcoming_progressive(tokens, idx + 1) {
                has_progressive_be = true;
            } else if !has_upcoming_place_prep(tokens, idx + 1) {
                // 靜態係動詞句（例如 "I am a student" -> "我係學生"）
                parsed
                    .actions
                    .push((vec!["係".to_string()], vec!["是".to_string()]));
            }
            idx += 1;
            continue;
        }

        // 3. 組合式介詞片語規則（with <NP> / by <NP> / at|in <NP> / to <NP>）
        if matches!(tok, "with" | "by" | "at" | "in" | "to") {
            if let Some((np_c, np_w, next_idx)) = parse_noun_phrase(tokens, idx + 1, conn) {
                match tok {
                    "with" => parsed
                        .with_mods
                        .push((vec![format!("同{np_c}")], vec![format!("和{np_w}")])),
                    "by" => parsed
                        .transport_mods
                        .push((vec![format!("搭{np_c}")], vec![format!("乘{np_w}")])),
                    "at" | "in" => parsed
                        .place_mods
                        .push((vec![format!("喺{np_c}")], vec![format!("在{np_w}")])),
                    "to" => parsed
                        .actions
                        .push((vec![format!("去{np_c}")], vec![format!("去{np_w}")])),
                    _ => {}
                }
                idx = next_idx;
                continue;
            }
        }

        if matches!(tok, "a" | "an" | "the" | "to") {
            idx += 1;
            continue;
        }

        // 4. 一般單字動詞 + 可選受詞（支援詞形還原）
        if let Some(vspec) = lookup_verb(tok) {
            if vspec.is_past {
                parsed.has_past = true;
            }
            let mut next_idx = idx + 1;
            while next_idx < tokens.len()
                && matches!(tokens[next_idx].as_str(), "a" | "an" | "the")
            {
                next_idx += 1;
            }

            let mut obj_dual: Option<(String, String)> = None;
            if next_idx < tokens.len() {
                let next_tok = tokens[next_idx].as_str();
                let is_preposition_or_time = matches!(
                    next_tok,
                    "by" | "on"
                        | "with"
                        | "at"
                        | "in"
                        | "today"
                        | "tomorrow"
                        | "yesterday"
                        | "now"
                        | "already"
                        | "every"
                );
                if !is_preposition_or_time {
                    if let Some(pair) = query_english_dict_dual(conn, next_tok) {
                        obj_dual = Some(pair);
                        idx = next_idx + 1;
                    } else {
                        idx += 1;
                    }
                } else {
                    idx += 1;
                }
            } else {
                idx += 1;
            }

            let eff_col_obj = obj_dual
                .as_ref()
                .map(|p| p.0.as_str())
                .or(vspec.default_obj_colloquial);
            let eff_writ_obj = obj_dual
                .as_ref()
                .map(|p| p.1.as_str())
                .or(vspec.default_obj_written);

            if vspec.is_prog || has_progressive_be {
                parsed.actions.push((
                    format_progressive_action(vspec.colloquial, eff_col_obj, false),
                    format_progressive_action(vspec.written, eff_writ_obj, true),
                ));
            } else {
                let col = match eff_col_obj {
                    Some(o) => format!("{}{}", vspec.colloquial, o),
                    None => vspec.colloquial.to_string(),
                };
                let writ = match eff_writ_obj {
                    Some(o) => format!("{}{}", vspec.written, o),
                    None => vspec.written.to_string(),
                };
                parsed.actions.push((vec![col], vec![writ]));
            }
            continue;
        }

        // 5. 退回查詢內建名詞或 SQLite `english_dict`（含詞形還原）
        if let Some((col, writ)) = query_english_dict_dual(conn, tok) {
            parsed.actions.push((vec![col], vec![writ]));
        }
        idx += 1;
    }

    parsed
}

impl EnSentenceTranslator {
    /// 翻譯英文整句為廣東話候選詞清單（不依賴外部 SQLite 連線的獨立 API）
    pub fn translate_en_sentence(input: &str, mode: OutputMode) -> Vec<Candidate> {
        Self::translate_en_sentence_with_conn(input, mode, None)
    }

    /// 翻譯英文整句為廣東話候選詞清單（單次解析產出結構化槽位，再雙語體渲染）
    pub fn translate_en_sentence_with_conn(
        input: &str,
        mode: OutputMode,
        conn: Option<&Connection>,
    ) -> Vec<Candidate> {
        let (display_original, tokens) = preprocess_input(input);
        if tokens.is_empty() {
            return Vec::new();
        }

        let consumed_chars = input.len();
        let mut colloquial_list = Vec::new();
        let mut written_list = Vec::new();

        // 1. 優先檢查常用整句寒暄與疑問句
        for ws in WHOLE_SENTENCES {
            if tokens.len() == ws.phrase.len()
                && tokens
                    .iter()
                    .zip(ws.phrase.iter())
                    .all(|(a, b)| a == b)
            {
                colloquial_list.extend(ws.colloquial.iter().map(|s| (*s).to_string()));
                written_list.extend(ws.written.iter().map(|s| (*s).to_string()));
                break;
            }
        }

        // 2. 若未命中整句寒暄，單次解析槽位結構後分別渲染口語與書面語
        if colloquial_list.is_empty() && written_list.is_empty() {
            let parsed = parse_slots(&tokens, conn);
            colloquial_list = parsed.render(false);
            written_list = parsed.render(true);
        }

        let (primary_list, secondary_list) = match mode {
            OutputMode::Colloquial => (colloquial_list, written_list),
            OutputMode::Written => (written_list, colloquial_list),
        };

        let mut results = Vec::new();
        let mut seen = HashSet::new();
        let mut rank_score = 30_000;

        for sentence in primary_list {
            if seen.insert(sentence.clone()) {
                results.push(Candidate {
                    word: sentence,
                    matched_code: display_original.clone(),
                    source: CandidateSource::English,
                    score: rank_score,
                    consumed_chars,
                });
                rank_score -= 500;
            }
        }

        for sentence in secondary_list {
            if seen.insert(sentence.clone()) {
                results.push(Candidate {
                    word: sentence,
                    matched_code: display_original.clone(),
                    source: CandidateSource::English,
                    score: rank_score - 3_000,
                    consumed_chars,
                });
                rank_score -= 500;
            }
        }

        if !display_original.is_empty() && seen.insert(display_original.clone()) {
            results.push(Candidate {
                word: display_original.clone(),
                matched_code: display_original,
                source: CandidateSource::English,
                score: 1_000,
                consumed_chars,
            });
        }

        results
    }
}

/// 便捷函式：轉發至 `EnSentenceTranslator::translate_en_sentence`
pub fn translate_en_sentence(input: &str, mode: OutputMode) -> Vec<Candidate> {
    EnSentenceTranslator::translate_en_sentence(input, mode)
}
