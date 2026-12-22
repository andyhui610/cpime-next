//! CPIME-Next Windows 低階鍵盤攔截器與輸入法狀態機 (`hook.rs`)
//!
//! 透過 `SetWindowsHookExW(WH_KEYBOARD_LL, ...)` 實作全域鍵盤狀態機：
//! 1. 檢查 `dwExtraInfo == CPIME_EXTRA_INFO (0x4350494D)` 忽略自發送事件，杜絕自我攔截迴圈。
//! 2. 支援 `Ctrl + Space` 或單按 `Left Shift`（<= 400ms 且無滑鼠點擊/其他按鍵）切換「粵語模式 `[粵]`」與「英文模式 `[英]`」。
//! 3. 偵測 `Caps Lock` 大寫鎖定自動直通大寫英文；支援方向鍵 `Left`/`Right` 移動高亮候選詞、Numpad `1~9` 選字、`Ctrl + 1~9` 刪除誤學詞條、`Ctrl + .` 切換全/半形標點。
//! 4. 上屏後自動顯示 Bigram 聯想提示條，支援 `1~5` 快速選取或滑鼠點擊候選詞上屏。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ptr::null_mut;
use std::time::Instant;

use cpime_core::{format_segmented_pinyin, Candidate, CpimeEngine, OutputMode};
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, VK_BACK, VK_CAPITAL, VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_LBUTTON,
    VK_LEFT, VK_LSHIFT, VK_LWIN, VK_MENU, VK_NEXT, VK_NUMPAD1, VK_NUMPAD9, VK_OEM_1, VK_OEM_2,
    VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD,
    VK_OEM_PLUS, VK_PRIOR, VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB,
    VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, PostMessageW, PostQuitMessage, SetWindowsHookExW, UnhookWindowsHookEx,
    HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, WH_KEYBOARD_LL, WM_COMMAND, WM_KEYDOWN, WM_KEYUP,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::config::{HotkeySpec, WindowsConfig};
use crate::injector::{send_unicode_string, CPIME_EXTRA_INFO};
use crate::overlay::{
    get_overlay_hwnd, update_overlay, ImeMode, OverlayDisplay, WM_CPIME_FLUSH_ACTIONS,
};
use crate::tray::{remove_tray_icon, update_tray_icon, ID_EXIT};

/// 每頁顯示候選詞數量（設定為 9 讓數字鍵 1~9 完整對應當頁每一項）
pub const PAGE_SIZE: usize = 9;

/// 單次查詢向 `CpimeEngine` 取回的最大候選詞池大小（支援多頁翻頁）
const MAX_CANDIDATE_POOL: usize = 54;

/// 單按 Left Shift 允許切換模式的最大按住時間（毫秒），超過視為組合操作或拖曳選字
const LSHIFT_TAP_MAX_MS: u128 = 400;

/// 低階鍵盤攔截器內部狀態機
pub struct ImeHookState {
    pub engine: CpimeEngine,
    pub mode: ImeMode,
    pub input_buffer: String,
    pub candidates: Vec<Candidate>,
    pub prediction_candidates: Vec<Candidate>,
    pub current_page: usize,
    pub highlighted_idx: usize,
    pub full_width_punctuation: bool,
    pub output_hotkey: HotkeySpec,
    pub en_sentence_hotkey: HotkeySpec,
    /// 追蹤 `Left Shift` 是否正被按下
    lshift_down: bool,
    /// 追蹤 `Left Shift` 按下期間是否未曾觸發任何其他按鍵或滑鼠點擊
    lshift_pure: bool,
    /// 追蹤 `Left Shift` 按下時刻
    lshift_down_at: Option<Instant>,
    /// 記錄哪些虛擬鍵碼 (`0..256`) 的 `WM_KEYDOWN` 已被本輸入法攔截，以便同步吞掉對應的 `WM_KEYUP`
    swallowed_keys: [bool; 256],
}

impl ImeHookState {
    pub fn new(engine: CpimeEngine) -> Self {
        Self::with_config(engine, WindowsConfig::default())
    }

    pub fn with_config(engine: CpimeEngine, config: WindowsConfig) -> Self {
        let output_hotkey = config.output_hotkey();
        let en_sentence_hotkey = config.en_sentence_hotkey();
        Self {
            engine,
            mode: ImeMode::Cantonese,
            input_buffer: String::with_capacity(32),
            candidates: Vec::new(),
            prediction_candidates: Vec::new(),
            current_page: 0,
            highlighted_idx: 0,
            full_width_punctuation: config.full_width_punctuation,
            output_hotkey,
            en_sentence_hotkey,
            lshift_down: false,
            lshift_pure: false,
            lshift_down_at: None,
            swallowed_keys: [false; 256],
        }
    }

    /// 重新向 `CpimeEngine` 查詢候選詞清單
    fn refresh_candidates(&mut self) {
        self.prediction_candidates.clear();
        if self.input_buffer.is_empty() {
            self.candidates.clear();
            self.current_page = 0;
            self.highlighted_idx = 0;
        } else {
            self.candidates = self
                .engine
                .lookup_with_limit(&self.input_buffer, MAX_CANDIDATE_POOL);
            let total = self.total_pages();
            if self.current_page >= total {
                self.current_page = 0;
            }
            let page_len = self.current_page_len();
            if self.highlighted_idx >= page_len {
                self.highlighted_idx = 0;
            }
        }
    }

    /// 計算目前候選詞總頁數
    fn total_pages(&self) -> usize {
        if self.candidates.is_empty() {
            1
        } else {
            (self.candidates.len() + PAGE_SIZE - 1) / PAGE_SIZE
        }
    }

    /// 目前分頁實際擁有的候選詞數
    fn current_page_len(&self) -> usize {
        let start = self.current_page * PAGE_SIZE;
        let end = (start + PAGE_SIZE).min(self.candidates.len());
        end.saturating_sub(start)
    }

    /// 移動高亮索引（支援左／右方向鍵在當頁內或跨頁移動）
    pub fn move_highlight(&mut self, delta: isize) {
        if self.candidates.is_empty() {
            return;
        }
        let page_len = self.current_page_len();
        if page_len == 0 {
            return;
        }
        if delta > 0 {
            if self.highlighted_idx + 1 < page_len {
                self.highlighted_idx += 1;
            } else if self.current_page + 1 < self.total_pages() {
                self.current_page += 1;
                self.highlighted_idx = 0;
            }
        } else if delta < 0 {
            if self.highlighted_idx > 0 {
                self.highlighted_idx -= 1;
            } else if self.current_page > 0 {
                self.current_page -= 1;
                self.highlighted_idx = self.current_page_len().saturating_sub(1);
            }
        }
    }

    /// 取得當前分頁應顯示的 `OverlayDisplay::Composing` 快照
    fn build_composing_display(&self) -> OverlayDisplay {
        if self.input_buffer.is_empty() && !self.prediction_candidates.is_empty() {
            return OverlayDisplay::Composing {
                mode: self.mode,
                output_mode: self.engine.get_output_mode(),
                input_buffer: String::new(),
                segmented_pinyin: String::new(),
                page_candidates: self.prediction_candidates.clone(),
                current_page: 0,
                total_pages: 1,
                highlighted_idx: 0,
                is_prediction: true,
            };
        }

        let start = self.current_page * PAGE_SIZE;
        let end = (start + PAGE_SIZE).min(self.candidates.len());
        let page_candidates = if start < end {
            self.candidates[start..end].to_vec()
        } else {
            Vec::new()
        };
        let hl = if page_candidates.is_empty() {
            0
        } else {
            self.highlighted_idx.min(page_candidates.len() - 1)
        };

        OverlayDisplay::Composing {
            mode: self.mode,
            output_mode: self.engine.get_output_mode(),
            input_buffer: self.input_buffer.clone(),
            segmented_pinyin: format_segmented_pinyin(&self.input_buffer),
            page_candidates,
            current_page: self.current_page,
            total_pages: self.total_pages(),
            highlighted_idx: hl,
            is_prediction: false,
        }
    }

    /// 決定選字後應顯示的新 Overlay 狀態（若已清空緩衝且有 Bigram 聯想，顯示聯想提示條）
    fn overlay_after_commit(&mut self) -> OverlayDisplay {
        if !self.input_buffer.is_empty() {
            self.build_composing_display()
        } else if !self.is_en_sentence_active() && self.mode == ImeMode::Cantonese {
            let preds = self.engine.get_predictions(5);
            if preds.is_empty() {
                self.prediction_candidates.clear();
                OverlayDisplay::Hidden
            } else {
                self.prediction_candidates = preds;
                self.build_composing_display()
            }
        } else {
            self.prediction_candidates.clear();
            OverlayDisplay::Hidden
        }
    }

    /// 切換「口語模式」與「書面語模式」（若正在拼字中則即時重新查詢候選詞）
    fn toggle_output_mode(&mut self) -> OutputMode {
        let next = match self.engine.get_output_mode() {
            OutputMode::Colloquial => OutputMode::Written,
            OutputMode::Written => OutputMode::Colloquial,
        };
        self.engine.set_output_mode(next);
        if !self.input_buffer.is_empty() {
            self.refresh_candidates();
        }
        next
    }

    /// 選取全域索引 `global_idx` 的候選詞並觸發個人詞庫學習與自造詞滑動視窗更新（支援步進式部分選字）
    fn commit_candidate_at(&mut self, global_idx: usize) -> Option<(String, String)> {
        if global_idx >= self.candidates.len() {
            return None;
        }
        let raw_input = self.input_buffer.clone();
        let consumed = self.candidates[global_idx]
            .consumed_chars
            .min(raw_input.len());
        let chosen = self
            .engine
            .commit_candidate(&raw_input, global_idx)
            .or_else(|| Some(self.candidates[global_idx].word.clone()))?;

        let mut log_str = format!("  [上屏] \"{}\" -> 「{}」", raw_input, chosen);
        for ev in &self.engine.phrase_composer.last_events {
            if ev.promoted {
                log_str.push_str(&format!(
                    " | ✨ 已學會新詞：{} ({} / {})",
                    ev.zh_phrase, ev.toneless, ev.abbr
                ));
            } else {
                log_str.push_str(&format!(
                    " | 👀 自造詞觀察中 ({}/2)：{} ({} / {})",
                    ev.freq, ev.zh_phrase, ev.toneless, ev.abbr
                ));
            }
        }

        if consumed > 0
            && consumed < self.input_buffer.len()
            && self.input_buffer.is_char_boundary(consumed)
        {
            self.input_buffer.drain(..consumed);
            self.current_page = 0;
            self.highlighted_idx = 0;
            self.refresh_candidates();
            log_str.push_str(&format!(" | [剩餘拼音] \"{}\"", self.input_buffer));
        } else {
            self.input_buffer.clear();
            self.candidates.clear();
            self.current_page = 0;
            self.highlighted_idx = 0;
        }

        Some((chosen, log_str))
    }

    /// 選取 Bigram 聯想詞條上屏並遞推下一層聯想
    fn commit_prediction_at(&mut self, idx: usize) -> Option<String> {
        let pred = self.prediction_candidates.get(idx)?.clone();
        self.engine
            .commit_prediction(&pred.word, &pred.matched_code);
        self.prediction_candidates = self.engine.get_predictions(5);
        Some(pred.word)
    }

    /// 刪除當頁第 `offset` 順位的個人記憶詞條並立即刷新候選清單
    pub fn remove_user_word_at_page_offset(&mut self, offset: usize) -> Option<String> {
        let global_idx = self.current_page * PAGE_SIZE + offset;
        let cand = self.candidates.get(global_idx)?.clone();
        self.engine.remove_user_word(&self.input_buffer, &cand.word);
        self.refresh_candidates();
        Some(cand.word)
    }

    /// 判斷目前是否處於英文整句直出廣東話輸入狀態（`ImeMode::EnSentence` 或 `;` / `/` 前綴）
    #[inline]
    fn is_en_sentence_active(&self) -> bool {
        let trimmed = self.input_buffer.trim_start();
        self.mode == ImeMode::EnSentence
            || trimmed.starts_with(';')
            || trimmed.starts_with('/')
    }

    /// 切換「粵語模式 `[粵]`」與「英文模式 `[英]`」（若目前為 `[譯]` 則切回 `[英]`）
    fn toggle_mode(&mut self) -> ImeMode {
        self.mode = match self.mode {
            ImeMode::Cantonese | ImeMode::EnSentence => ImeMode::English,
            ImeMode::English => ImeMode::Cantonese,
        };
        self.engine.set_en_sentence_mode(false);
        self.input_buffer.clear();
        self.candidates.clear();
        self.prediction_candidates.clear();
        self.current_page = 0;
        self.highlighted_idx = 0;
        self.engine.clear_context();
        self.mode
    }

    /// 切換「粵語雙軌模式 `[粵]`」與「英文整句直出廣東話模式 `[譯]`」
    fn toggle_en_sentence_mode(&mut self) -> ImeMode {
        self.mode = match self.mode {
            ImeMode::EnSentence => {
                self.engine.set_en_sentence_mode(false);
                ImeMode::Cantonese
            }
            ImeMode::Cantonese | ImeMode::English => {
                self.engine.set_en_sentence_mode(true);
                ImeMode::EnSentence
            }
        };
        self.input_buffer.clear();
        self.candidates.clear();
        self.prediction_candidates.clear();
        self.current_page = 0;
        self.highlighted_idx = 0;
        self.engine.clear_context();
        self.mode
    }

    /// 連按兩下 `;` 或 `/` 時取消前綴模式並上屏字面符號
    pub fn try_commit_literal_prefix(&mut self, vkey: u16, shift_down: bool) -> Option<String> {
        if shift_down {
            return None;
        }
        let literal = if self.input_buffer == ";" && vkey == VK_OEM_1 {
            ";"
        } else if self.input_buffer == "/" && vkey == VK_OEM_2 {
            "/"
        } else {
            return None;
        };
        self.input_buffer.clear();
        self.candidates.clear();
        self.prediction_candidates.clear();
        self.current_page = 0;
        self.highlighted_idx = 0;
        self.engine.clear_context();
        Some(literal.to_string())
    }

    /// 組字中按下標點符號：先將當前高亮候選詞（或原文）上屏，再附加對應標點並清空緩衝
    pub fn commit_with_punctuation(&mut self, punct: &str) -> (String, String) {
        let hl_idx = self.current_page * PAGE_SIZE + self.highlighted_idx;
        let first_idx = if hl_idx < self.candidates.len() {
            hl_idx
        } else {
            self.current_page * PAGE_SIZE
        };
        let (word, log_str) = if let Some((w, l)) = self.commit_candidate_at(first_idx) {
            (w, l)
        } else {
            let raw = std::mem::take(&mut self.input_buffer);
            self.candidates.clear();
            self.current_page = 0;
            self.highlighted_idx = 0;
            (raw.clone(), format!("  [英文+標點] \"{}{}\"", raw, punct))
        };
        self.input_buffer.clear();
        self.candidates.clear();
        self.prediction_candidates.clear();
        self.current_page = 0;
        self.highlighted_idx = 0;
        self.engine.clear_context();
        (format!("{}{}", word, punct), format!("{}{}", log_str, punct))
    }
}

/// 將組字期間按下的常見標點虛擬鍵碼映射為全形廣東話標點或半形英文標點（保留 `-` / `=` 供翻頁使用）
fn map_composing_punctuation(
    vkey: u16,
    shift_down: bool,
    full_width: bool,
) -> Option<&'static str> {
    if full_width {
        match vkey {
            VK_OEM_COMMA => Some(if shift_down { "《" } else { "，" }),
            VK_OEM_PERIOD => Some(if shift_down { "》" } else { "。" }),
            VK_OEM_1 => Some(if shift_down { "：" } else { "；" }),
            VK_OEM_2 => Some(if shift_down { "？" } else { "、" }),
            0x31 if shift_down => Some("！"),
            0x39 if shift_down => Some("（"),
            0x30 if shift_down => Some("）"),
            VK_OEM_4 if !shift_down => Some("「"),
            VK_OEM_6 if !shift_down => Some("」"),
            _ => None,
        }
    } else {
        match vkey {
            VK_OEM_COMMA => Some(if shift_down { "<" } else { "," }),
            VK_OEM_PERIOD => Some(if shift_down { ">" } else { "." }),
            VK_OEM_1 => Some(if shift_down { ":" } else { ";" }),
            VK_OEM_2 => Some(if shift_down { "?" } else { "/" }),
            0x31 if shift_down => Some("!"),
            0x39 if shift_down => Some("("),
            0x30 if shift_down => Some(")"),
            VK_OEM_4 if !shift_down => Some("["),
            VK_OEM_6 if !shift_down => Some("]"),
            _ => None,
        }
    }
}

/// 將主數字鍵 `1..=9` 或小鍵盤 `Numpad 1..=9` 轉為 0-based 偏移量 (`0..=8`)
#[inline]
fn digit_key_to_offset(vkey: u16) -> Option<usize> {
    if (0x31..=0x39).contains(&vkey) {
        Some((vkey - 0x31) as usize)
    } else if (VK_NUMPAD1..=VK_NUMPAD9).contains(&vkey) {
        Some((vkey - VK_NUMPAD1) as usize)
    } else {
        None
    }
}

/// 延遲至視窗訊息迴圈非同步執行的 UI / SendInput / Tray 動作，避免阻塞 `WH_KEYBOARD_LL` 造成系統超時卸載 Hook
struct PendingUiAction {
    overlay: Option<OverlayDisplay>,
    tray_state: Option<(ImeMode, OutputMode)>,
    commit_text: Option<String>,
    log_msg: Option<String>,
}

thread_local! {
    static PENDING_ACTIONS: RefCell<VecDeque<PendingUiAction>> = const { RefCell::new(VecDeque::new()) };
}

fn enqueue_ui_action(action: PendingUiAction) {
    PENDING_ACTIONS.with(|q| {
        q.borrow_mut().push_back(action);
    });
    let hwnd = get_overlay_hwnd();
    if !hwnd.is_null() {
        unsafe {
            PostMessageW(hwnd, WM_CPIME_FLUSH_ACTIONS, 0, 0);
        }
    }
}

/// 由 `overlay_wnd_proc` (`WM_CPIME_FLUSH_ACTIONS`) 呼叫，依序執行上屏並合併相鄰 UI / Tray 更新
pub fn flush_pending_ui_actions() {
    let actions: Vec<PendingUiAction> =
        PENDING_ACTIONS.with(|q| q.borrow_mut().drain(..).collect());
    if actions.is_empty() {
        return;
    }

    let mut pending_tray: Option<(ImeMode, OutputMode)> = None;
    let mut pending_overlay: Option<OverlayDisplay> = None;

    for act in actions {
        if let Some(ts) = act.tray_state {
            pending_tray = Some(ts);
        }
        if let Some(ov) = act.overlay {
            pending_overlay = Some(ov);
        }
        if let Some(ref text) = act.commit_text {
            if let Some((mode, out_mode)) = pending_tray.take() {
                update_tray_icon(mode, out_mode);
            }
            if let Some(ov) = pending_overlay.take() {
                update_overlay(ov);
            }
            send_unicode_string(text);
        }
        if let Some(ref msg) = act.log_msg {
            println!("{}", msg);
        }
    }

    if let Some((mode, out_mode)) = pending_tray {
        update_tray_icon(mode, out_mode);
    }
    if let Some(ov) = pending_overlay {
        update_overlay(ov);
    }
}

/// 鍵盤事件處理決策
enum HookAction {
    PassThrough,
    PassThroughWithSideEffect {
        overlay: Option<OverlayDisplay>,
        tray_state: Option<(ImeMode, OutputMode)>,
        log_msg: Option<String>,
    },
    Intercept {
        overlay: Option<OverlayDisplay>,
        tray_state: Option<(ImeMode, OutputMode)>,
        commit_text: Option<String>,
        log_msg: Option<String>,
    },
}

thread_local! {
    static HOOK_STATE: RefCell<Option<ImeHookState>> = const { RefCell::new(None) };
}

/// 取得目前的輸入模式、口語/書面語模式、全形標點設定與自訂熱鍵標籤（供系統列右鍵選單使用）
pub fn get_ui_menu_state() -> (ImeMode, OutputMode, bool, String, String) {
    HOOK_STATE.with(|cell| {
        let borrow = cell.borrow();
        if let Some(st) = borrow.as_ref() {
            (
                st.mode,
                st.engine.get_output_mode(),
                st.full_width_punctuation,
                st.output_hotkey.display_label(),
                st.en_sentence_hotkey.display_label(),
            )
        } else {
            (
                ImeMode::Cantonese,
                OutputMode::Colloquial,
                true,
                "Ctrl+Alt+S".to_string(),
                "Ctrl+Alt+E".to_string(),
            )
        }
    })
}

/// 供 `overlay.rs` 滑鼠點選候選詞直接上屏呼叫
pub fn commit_candidate_from_ui(local_idx: usize) {
    let outcome = HOOK_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let state = borrow.as_mut()?;
        if state.input_buffer.is_empty() && !state.prediction_candidates.is_empty() {
            let word = state.commit_prediction_at(local_idx)?;
            let next_overlay = if state.prediction_candidates.is_empty() {
                OverlayDisplay::Hidden
            } else {
                state.build_composing_display()
            };
            return Some((word, next_overlay, None));
        }

        let target_idx = state.current_page * PAGE_SIZE + local_idx;
        let (word, log_str) = state.commit_candidate_at(target_idx)?;
        let next_overlay = state.overlay_after_commit();
        Some((word, next_overlay, Some(log_str)))
    });

    if let Some((word, overlay, log_opt)) = outcome {
        if let Some(log_str) = log_opt {
            println!("{}", log_str);
        }
        update_overlay(overlay);
        send_unicode_string(&word);
    }
}

/// 前景應用程式視窗切換時清空當前組字緩衝與聯想詞並隱藏浮動視窗
pub fn clear_on_foreground_change_from_ui() {
    let changed = HOOK_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(state) = borrow.as_mut() else {
            return false;
        };
        let had_ui = !state.input_buffer.is_empty() || !state.prediction_candidates.is_empty();
        state.input_buffer.clear();
        state.candidates.clear();
        state.prediction_candidates.clear();
        state.current_page = 0;
        state.highlighted_idx = 0;
        state.engine.clear_context();
        had_ui
    });
    if changed {
        update_overlay(OverlayDisplay::Hidden);
    }
}

/// 供系統列左鍵或右鍵選單呼叫：切換「粵語模式」與「英文模式」
pub fn toggle_ime_mode_from_ui() {
    let result = HOOK_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let state = borrow.as_mut()?;
        let new_mode = state.toggle_mode();
        let output_mode = state.engine.get_output_mode();
        Some((new_mode, output_mode))
    });

    if let Some((new_mode, output_mode)) = result {
        println!(
            "[模式切換] 系統列 -> {}",
            new_mode.toast_label(output_mode)
        );
        update_tray_icon(new_mode, output_mode);
        update_overlay(OverlayDisplay::ModeToast {
            mode: new_mode,
            output_mode,
        });
    }
}

/// 供系統列右鍵選單呼叫：切換「英文整句直出廣東話模式」
pub fn toggle_en_sentence_mode_from_ui() {
    let result = HOOK_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let state = borrow.as_mut()?;
        let new_mode = state.toggle_en_sentence_mode();
        let output_mode = state.engine.get_output_mode();
        Some((new_mode, output_mode))
    });

    if let Some((new_mode, output_mode)) = result {
        println!(
            "[模式切換] 系統列 -> {}",
            new_mode.toast_label(output_mode)
        );
        update_tray_icon(new_mode, output_mode);
        update_overlay(OverlayDisplay::ModeToast {
            mode: new_mode,
            output_mode,
        });
    }
}

/// 供系統列右鍵選單呼叫：指定切換至「口語模式」或「書面語模式」
pub fn set_output_mode_from_ui(output_mode: OutputMode) {
    let result = HOOK_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let state = borrow.as_mut()?;
        if state.mode == ImeMode::English {
            state.mode = ImeMode::Cantonese;
            state.engine.set_en_sentence_mode(false);
        }
        state.engine.set_output_mode(output_mode);
        let overlay = if state.input_buffer.is_empty() {
            OverlayDisplay::ModeToast {
                mode: state.mode,
                output_mode,
            }
        } else {
            state.refresh_candidates();
            state.build_composing_display()
        };
        Some((state.mode, output_mode, overlay))
    });

    if let Some((mode, out_mode, overlay)) = result {
        println!("[語體切換] 系統列 -> {}", mode.toast_label(out_mode));
        update_tray_icon(mode, out_mode);
        update_overlay(overlay);
    }
}

/// 供系統列右鍵選單呼叫：切換全形／半形標點
pub fn toggle_fullwidth_punct_from_ui() {
    let full = HOOK_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let state = borrow.as_mut()?;
        state.full_width_punctuation = !state.full_width_punctuation;
        Some(state.full_width_punctuation)
    });
    if let Some(enabled) = full {
        println!(
            "[標點切換] 系統列 -> {}",
            if enabled { "全形標點 (，。？！)" } else { "半形標點 (,.?!)" }
        );
    }
}

/// 供系統列右鍵選單呼叫：重新載入個人詞庫 (`user_dict.db`)
pub fn reload_user_dict_from_ui() {
    let result = HOOK_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let state = borrow.as_mut()?;
        let res = state.engine.reload_user_dict();
        let overlay = if res.is_ok() && !state.input_buffer.is_empty() {
            state.refresh_candidates();
            Some(state.build_composing_display())
        } else {
            None
        };
        Some((res, overlay))
    });

    if let Some((res, overlay)) = result {
        match res {
            Ok(()) => {
                println!("[個人詞庫] 已重新載入 user_dict.db");
                if let Some(ov) = overlay {
                    update_overlay(ov);
                }
            }
            Err(err) => {
                eprintln!("[錯誤] 重新載入個人詞庫失敗: {}", err);
            }
        }
    }
}

/// 檢查指定的虛擬鍵碼目前是否處於按下狀態
#[inline]
unsafe fn is_vk_down(vk: u16) -> bool {
    (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0
}

/// 安裝 `WH_KEYBOARD_LL` 全域低階鍵盤攔截器（預設設定）
pub fn install_keyboard_hook(engine: CpimeEngine) -> Result<HHOOK, String> {
    install_keyboard_hook_with_config(engine, WindowsConfig::default())
}

/// 安裝 `WH_KEYBOARD_LL` 全域低階鍵盤攔截器（使用指定 `WindowsConfig`）
pub fn install_keyboard_hook_with_config(
    engine: CpimeEngine,
    config: WindowsConfig,
) -> Result<HHOOK, String> {
    HOOK_STATE.with(|cell| {
        *cell.borrow_mut() = Some(ImeHookState::with_config(engine, config));
    });

    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let hhook = SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(low_level_keyboard_proc),
            hinstance,
            0,
        );
        if hhook.is_null() {
            return Err("安裝 WH_KEYBOARD_LL 低階鍵盤攔截器 (SetWindowsHookExW) 失敗".to_string());
        }
        Ok(hhook)
    }
}

/// 卸載 `WH_KEYBOARD_LL` 攔截器
pub fn uninstall_keyboard_hook(hhook: HHOOK) {
    if !hhook.is_null() {
        unsafe {
            UnhookWindowsHookEx(hhook);
        }
    }
}

/// `WH_KEYBOARD_LL` 全域鍵盤事件回呼常式
unsafe extern "system" fn low_level_keyboard_proc(
    n_code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if n_code != HC_ACTION as i32 || lparam == 0 {
        return CallNextHookEx(null_mut(), n_code, wparam, lparam);
    }

    let kb = &*(lparam as *const KBDLLHOOKSTRUCT);

    // 1. 忽略 dwExtraInfo == 0x4350494D ("CPIM") 的自發送 Unicode 上屏事件
    if kb.dwExtraInfo == CPIME_EXTRA_INFO {
        return CallNextHookEx(null_mut(), n_code, wparam, lparam);
    }

    let msg = wparam as u32;
    let vk = kb.vkCode;
    let is_key_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    let is_key_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

    if !is_key_down && !is_key_up {
        return CallNextHookEx(null_mut(), n_code, wparam, lparam);
    }

    let ctrl_down = is_vk_down(VK_CONTROL);
    let alt_down = is_vk_down(VK_MENU);
    let win_down = is_vk_down(VK_LWIN) || is_vk_down(VK_RWIN);
    let shift_down = is_vk_down(VK_SHIFT) || is_vk_down(VK_LSHIFT);
    let mouse_down = is_vk_down(VK_LBUTTON) || is_vk_down(VK_RBUTTON);
    let caps_lock_on = (GetKeyState(VK_CAPITAL as i32) & 1) != 0;

    // 安全退出快捷鍵：Ctrl + Alt + Q
    if is_key_down && ctrl_down && alt_down && vk == 0x51 {
        println!("\n[結束] 偵測到 Ctrl + Alt + Q，正在關閉 CPIME-Next Windows 輸入法...");
        let hwnd = get_overlay_hwnd();
        if !hwnd.is_null() {
            PostMessageW(hwnd, WM_COMMAND, ID_EXIT, 0);
        } else {
            remove_tray_icon();
            PostQuitMessage(0);
        }
        return 1;
    }

    let action = HOOK_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(state) = borrow.as_mut() else {
            return HookAction::PassThrough;
        };

        // ── A. 處理按鍵放開事件 (WM_KEYUP / WM_SYSKEYUP) ──────────────────────
        if is_key_up {
            if vk == VK_LSHIFT as u32 {
                let within_tap = state
                    .lshift_down_at
                    .is_some_and(|t| t.elapsed().as_millis() <= LSHIFT_TAP_MAX_MS);
                let should_toggle = state.lshift_down
                    && state.lshift_pure
                    && within_tap
                    && !mouse_down
                    && !ctrl_down
                    && !alt_down
                    && !win_down;
                state.lshift_down = false;
                state.lshift_pure = false;
                state.lshift_down_at = None;

                if should_toggle {
                    let new_mode = state.toggle_mode();
                    let output_mode = state.engine.get_output_mode();
                    return HookAction::PassThroughWithSideEffect {
                        overlay: Some(OverlayDisplay::ModeToast {
                            mode: new_mode,
                            output_mode,
                        }),
                        tray_state: Some((new_mode, output_mode)),
                        log_msg: Some(format!(
                            "[模式切換] Left Shift -> {}",
                            new_mode.toast_label(output_mode)
                        )),
                    };
                }
                return HookAction::PassThrough;
            }

            if (vk as usize) < 256 && state.swallowed_keys[vk as usize] {
                state.swallowed_keys[vk as usize] = false;
                return HookAction::Intercept {
                    overlay: None,
                    tray_state: None,
                    commit_text: None,
                    log_msg: None,
                };
            }

            return HookAction::PassThrough;
        }

        // ── B. 處理按鍵按下事件 (WM_KEYDOWN / WM_SYSKEYDOWN) ─────────────────
        if vk == VK_LSHIFT as u32 {
            if !state.lshift_down {
                state.lshift_down = true;
                state.lshift_pure = !ctrl_down && !alt_down && !win_down && !mouse_down;
                state.lshift_down_at = Some(Instant::now());
            } else if mouse_down {
                state.lshift_pure = false;
            }
            return HookAction::PassThrough;
        } else if vk != VK_SHIFT as u32 {
            state.lshift_pure = false;
        }

        // 2. Ctrl + Space 切換「粵語模式 [粵]」與「英文模式 [英]」
        if vk == VK_SPACE as u32 && ctrl_down && !alt_down && !win_down {
            let new_mode = state.toggle_mode();
            let output_mode = state.engine.get_output_mode();
            if (vk as usize) < 256 {
                state.swallowed_keys[vk as usize] = true;
            }
            return HookAction::Intercept {
                overlay: Some(OverlayDisplay::ModeToast {
                    mode: new_mode,
                    output_mode,
                }),
                tray_state: Some((new_mode, output_mode)),
                commit_text: None,
                log_msg: Some(format!(
                    "[模式切換] Ctrl+Space -> {}",
                    new_mode.toast_label(output_mode)
                )),
            };
        }

        // 2b. 可配置熱鍵切換「英文整句直出廣東話模式 [譯]」（預設 Ctrl + Alt + E）
        if state
            .en_sentence_hotkey
            .matches(ctrl_down, alt_down, shift_down, vk)
            && !win_down
        {
            let new_mode = state.toggle_en_sentence_mode();
            let output_mode = state.engine.get_output_mode();
            if (vk as usize) < 256 {
                state.swallowed_keys[vk as usize] = true;
            }
            return HookAction::Intercept {
                overlay: Some(OverlayDisplay::ModeToast {
                    mode: new_mode,
                    output_mode,
                }),
                tray_state: Some((new_mode, output_mode)),
                commit_text: None,
                log_msg: Some(format!(
                    "[模式切換] {} -> {}",
                    state.en_sentence_hotkey.display_label(),
                    new_mode.toast_label(output_mode)
                )),
            };
        }

        // 2c. 可配置熱鍵切換「口語模式」與「書面語模式」（預設 Ctrl + Alt + S）
        if state.mode != ImeMode::English
            && state
                .output_hotkey
                .matches(ctrl_down, alt_down, shift_down, vk)
            && !win_down
        {
            let new_output_mode = state.toggle_output_mode();
            if (vk as usize) < 256 {
                state.swallowed_keys[vk as usize] = true;
            }
            let overlay = if state.input_buffer.is_empty() {
                OverlayDisplay::ModeToast {
                    mode: state.mode,
                    output_mode: new_output_mode,
                }
            } else {
                state.build_composing_display()
            };
            return HookAction::Intercept {
                overlay: Some(overlay),
                tray_state: Some((state.mode, new_output_mode)),
                commit_text: None,
                log_msg: Some(format!(
                    "[語體切換] {} -> {}",
                    state.output_hotkey.display_label(),
                    state.mode.toast_label(new_output_mode)
                )),
            };
        }

        // 2d. Ctrl + . 切換全形／半形標點
        if ctrl_down && !alt_down && !win_down && !shift_down && vk == VK_OEM_PERIOD as u32 {
            state.full_width_punctuation = !state.full_width_punctuation;
            if (vk as usize) < 256 {
                state.swallowed_keys[vk as usize] = true;
            }
            return HookAction::Intercept {
                overlay: None,
                tray_state: None,
                commit_text: None,
                log_msg: Some(format!(
                    "[標點切換] Ctrl+. -> {}",
                    if state.full_width_punctuation {
                        "全形標點"
                    } else {
                        "半形標點"
                    }
                )),
            };
        }

        // 3. 若處於「英文模式 [英]」，所有按鍵直接放行
        if state.mode == ImeMode::English {
            return HookAction::PassThrough;
        }

        // 3b. Ctrl + 1~9（組字中）：刪除誤學個人詞條並立即刷新候選詞
        if ctrl_down && !alt_down && !win_down && !shift_down && !state.input_buffer.is_empty() {
            if let Some(offset) = digit_key_to_offset(vk as u16) {
                if let Some(removed) = state.remove_user_word_at_page_offset(offset) {
                    if (vk as usize) < 256 {
                        state.swallowed_keys[vk as usize] = true;
                    }
                    return HookAction::Intercept {
                        overlay: Some(state.build_composing_display()),
                        tray_state: None,
                        commit_text: None,
                        log_msg: Some(format!("  [忘記詞條] 已刪除個人記憶：「{}」", removed)),
                    };
                }
            }
        }

        // 4. 在「粵語模式 [粵]」或「英譯粵整句模式 [譯]」下：若同時按住 Ctrl、Alt 或 Win 鍵，直接放行以保留系統快捷鍵
        if ctrl_down || alt_down || win_down {
            return HookAction::PassThrough;
        }

        // 4a. 若緩衝為空且正在顯示 Bigram 聯想提示條，處理 1~5 選取與 Esc 隱藏
        if state.input_buffer.is_empty() && !state.prediction_candidates.is_empty() {
            let vkey = vk as u16;
            if !shift_down {
                if let Some(offset) = digit_key_to_offset(vkey) {
                    if offset < state.prediction_candidates.len() {
                        if let Some(word) = state.commit_prediction_at(offset) {
                            if (vk as usize) < 256 {
                                state.swallowed_keys[vk as usize] = true;
                            }
                            let next_overlay = if state.prediction_candidates.is_empty() {
                                OverlayDisplay::Hidden
                            } else {
                                state.build_composing_display()
                            };
                            return HookAction::Intercept {
                                overlay: Some(next_overlay),
                                tray_state: None,
                                commit_text: Some(word.clone()),
                                log_msg: Some(format!("  [聯想上屏] 「{}」", word)),
                            };
                        }
                    }
                }
            }
            if vkey == VK_ESCAPE {
                state.prediction_candidates.clear();
                if (vk as usize) < 256 {
                    state.swallowed_keys[vk as usize] = true;
                }
                return HookAction::Intercept {
                    overlay: Some(OverlayDisplay::Hidden),
                    tray_state: None,
                    commit_text: None,
                    log_msg: None,
                };
            }
            // 其他任何鍵盤動作：先收起聯想提示條並繼續正常處理
            state.prediction_candidates.clear();
            let _ = vkey;
        }

        // 4b. 在粵拼模式下，於緩衝區為空時攔截 `;` (VK_OEM_1) 或 `/` (VK_OEM_2) 作為免切換前綴進入英譯粵整句輸入
        if state.input_buffer.is_empty()
            && !shift_down
            && (vk == VK_OEM_1 as u32 || vk == VK_OEM_2 as u32)
        {
            let prefix_ch = if vk == VK_OEM_1 as u32 { ';' } else { '/' };
            state.input_buffer.push(prefix_ch);
            state.current_page = 0;
            state.highlighted_idx = 0;
            state.refresh_candidates();
            if (vk as usize) < 256 {
                state.swallowed_keys[vk as usize] = true;
            }
            return HookAction::Intercept {
                overlay: Some(state.build_composing_display()),
                tray_state: None,
                commit_text: None,
                log_msg: None,
            };
        }

        let is_en_sentence = state.is_en_sentence_active();

        // 5. 單純按下 a-z 時攔截按鍵（大寫鎖定 Caps Lock 且未在組字中時自動放行大寫英文）
        if (0x41..=0x5A).contains(&vk) {
            if (shift_down || caps_lock_on) && state.input_buffer.is_empty() && !is_en_sentence {
                state.engine.break_sequence();
                return HookAction::PassThroughWithSideEffect {
                    overlay: Some(OverlayDisplay::Hidden),
                    tray_state: None,
                    log_msg: None,
                };
            }

            let raw_ch = vk as u8 as char;
            let ch = if is_en_sentence && (shift_down ^ caps_lock_on) {
                raw_ch.to_ascii_uppercase()
            } else {
                raw_ch.to_ascii_lowercase()
            };
            state.input_buffer.push(ch);
            state.current_page = 0;
            state.highlighted_idx = 0;
            state.refresh_candidates();
            if (vk as usize) < 256 {
                state.swallowed_keys[vk as usize] = true;
            }

            return HookAction::Intercept {
                overlay: Some(state.build_composing_display()),
                tray_state: None,
                commit_text: None,
                log_msg: None,
            };
        }

        // 6. 當 input_buffer 有內容時，攔截並處理選字、空格組句、標點連帶上屏、方向鍵高亮、翻頁與取消
        if !state.input_buffer.is_empty() {
            let mark_swallowed = |st: &mut ImeHookState| {
                if (vk as usize) < 256 {
                    st.swallowed_keys[vk as usize] = true;
                }
            };

            let vkey = vk as u16;
            if let Some(literal) = state.try_commit_literal_prefix(vkey, shift_down) {
                mark_swallowed(state);
                return HookAction::Intercept {
                    overlay: Some(OverlayDisplay::Hidden),
                    tray_state: None,
                    commit_text: Some(literal.clone()),
                    log_msg: Some(format!("  [符號直出] \"{}\"", literal)),
                };
            }
            if is_en_sentence && !shift_down && vkey == VK_OEM_7 {
                mark_swallowed(state);
                state.input_buffer.push('\'');
                state.current_page = 0;
                state.highlighted_idx = 0;
                state.refresh_candidates();
                return HookAction::Intercept {
                    overlay: Some(state.build_composing_display()),
                    tray_state: None,
                    commit_text: None,
                    log_msg: None,
                };
            }
            if !is_en_sentence {
                if let Some(punct) =
                    map_composing_punctuation(vkey, shift_down, state.full_width_punctuation)
                {
                    mark_swallowed(state);
                    let (text, log_str) = state.commit_with_punctuation(punct);
                    return HookAction::Intercept {
                        overlay: Some(OverlayDisplay::Hidden),
                        tray_state: None,
                        commit_text: Some(text),
                        log_msg: Some(log_str),
                    };
                }
            }

            // 主鍵盤 1~9 或小鍵盤 Numpad 1~9 選字
            if !shift_down {
                if let Some(offset) = digit_key_to_offset(vkey) {
                    mark_swallowed(state);
                    if offset < PAGE_SIZE {
                        let target_idx = state.current_page * PAGE_SIZE + offset;
                        if let Some((word, log_str)) = state.commit_candidate_at(target_idx) {
                            let next_overlay = state.overlay_after_commit();
                            return HookAction::Intercept {
                                overlay: Some(next_overlay),
                                tray_state: None,
                                commit_text: Some(word),
                                log_msg: Some(log_str),
                            };
                        }
                    }
                    return HookAction::Intercept {
                        overlay: None,
                        tray_state: None,
                        commit_text: None,
                        log_msg: None,
                    };
                }
            }

            match vkey {
                // Space：在整句模式下單按插入空白 `' '`，若剛已是空白尾或一般粵拼模式則將目前高亮候選詞上屏
                VK_SPACE => {
                    mark_swallowed(state);
                    if is_en_sentence && !state.input_buffer.ends_with(' ') {
                        state.input_buffer.push(' ');
                        state.current_page = 0;
                        state.highlighted_idx = 0;
                        state.refresh_candidates();
                        return HookAction::Intercept {
                            overlay: Some(state.build_composing_display()),
                            tray_state: None,
                            commit_text: None,
                            log_msg: None,
                        };
                    }

                    let target_idx = state.current_page * PAGE_SIZE + state.highlighted_idx;
                    if let Some((word, log_str)) = state.commit_candidate_at(target_idx) {
                        let next_overlay = state.overlay_after_commit();
                        return HookAction::Intercept {
                            overlay: Some(next_overlay),
                            tray_state: None,
                            commit_text: Some(word),
                            log_msg: Some(log_str),
                        };
                    } else {
                        let raw = std::mem::take(&mut state.input_buffer);
                        state.candidates.clear();
                        state.current_page = 0;
                        state.highlighted_idx = 0;
                        state.engine.break_sequence();
                        return HookAction::Intercept {
                            overlay: Some(OverlayDisplay::Hidden),
                            tray_state: None,
                            commit_text: Some(raw),
                            log_msg: None,
                        };
                    }
                }

                // Left / Right 方向鍵：切換目前高亮候選詞（支援跨頁）
                VK_LEFT => {
                    mark_swallowed(state);
                    state.move_highlight(-1);
                    return HookAction::Intercept {
                        overlay: Some(state.build_composing_display()),
                        tray_state: None,
                        commit_text: None,
                        log_msg: None,
                    };
                }
                VK_RIGHT => {
                    mark_swallowed(state);
                    state.move_highlight(1);
                    return HookAction::Intercept {
                        overlay: Some(state.build_composing_display()),
                        tray_state: None,
                        commit_text: None,
                        log_msg: None,
                    };
                }

                // Enter
                VK_RETURN => {
                    mark_swallowed(state);
                    if is_en_sentence && !state.candidates.is_empty() {
                        let target_idx = state.current_page * PAGE_SIZE + state.highlighted_idx;
                        if let Some((word, log_str)) = state.commit_candidate_at(target_idx) {
                            let next_overlay = state.overlay_after_commit();
                            return HookAction::Intercept {
                                overlay: Some(next_overlay),
                                tray_state: None,
                                commit_text: Some(word),
                                log_msg: Some(log_str),
                            };
                        }
                    }

                    let raw = std::mem::take(&mut state.input_buffer);
                    state.candidates.clear();
                    state.current_page = 0;
                    state.highlighted_idx = 0;
                    state.engine.break_sequence();
                    let log_str = format!("  [英文直出] \"{}\"", raw);
                    return HookAction::Intercept {
                        overlay: Some(OverlayDisplay::Hidden),
                        tray_state: None,
                        commit_text: Some(raw),
                        log_msg: Some(log_str),
                    };
                }

                // Backspace
                VK_BACK => {
                    mark_swallowed(state);
                    state.input_buffer.pop();
                    state.current_page = 0;
                    state.highlighted_idx = 0;
                    state.engine.break_sequence();

                    if state.input_buffer.is_empty() {
                        state.candidates.clear();
                        return HookAction::Intercept {
                            overlay: Some(OverlayDisplay::Hidden),
                            tray_state: None,
                            commit_text: None,
                            log_msg: None,
                        };
                    } else {
                        state.refresh_candidates();
                        return HookAction::Intercept {
                            overlay: Some(state.build_composing_display()),
                            tray_state: None,
                            commit_text: None,
                            log_msg: None,
                        };
                    }
                }

                // Escape
                VK_ESCAPE => {
                    mark_swallowed(state);
                    state.input_buffer.clear();
                    state.candidates.clear();
                    state.current_page = 0;
                    state.highlighted_idx = 0;
                    state.engine.break_sequence();
                    return HookAction::Intercept {
                        overlay: Some(OverlayDisplay::Hidden),
                        tray_state: None,
                        commit_text: None,
                        log_msg: None,
                    };
                }

                // '-' 或 PageUp 或 上方向鍵：上一頁
                VK_OEM_MINUS | VK_PRIOR | VK_UP => {
                    mark_swallowed(state);
                    if state.current_page > 0 {
                        state.current_page -= 1;
                        state.highlighted_idx = 0;
                    }
                    return HookAction::Intercept {
                        overlay: Some(state.build_composing_display()),
                        tray_state: None,
                        commit_text: None,
                        log_msg: None,
                    };
                }

                // '=' 或 PageDown 或 下方向鍵：下一頁
                VK_OEM_PLUS | VK_NEXT | VK_DOWN => {
                    mark_swallowed(state);
                    let total = state.total_pages();
                    if state.current_page + 1 < total {
                        state.current_page += 1;
                        state.highlighted_idx = 0;
                    }
                    return HookAction::Intercept {
                        overlay: Some(state.build_composing_display()),
                        tray_state: None,
                        commit_text: None,
                        log_msg: None,
                    };
                }

                _ => {}
            }
        } else {
            // 7. 當 input_buffer 為空時，放行按鍵並維護自造詞邊界與上下文（如有聯想詞收起提示條）
            let vkey = vk as u16;
            match vkey {
                VK_BACK => {
                    state.engine.break_sequence();
                }
                VK_RETURN | VK_ESCAPE | VK_TAB | VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN => {
                    state.engine.clear_context();
                }
                VK_SPACE
                | 0x30..=0x39
                | VK_OEM_1
                | VK_OEM_PLUS
                | VK_OEM_COMMA
                | VK_OEM_MINUS
                | VK_OEM_PERIOD
                | VK_OEM_2
                | VK_OEM_3
                | VK_OEM_4
                | VK_OEM_5
                | VK_OEM_6
                | VK_OEM_7 => {
                    let _ = state.engine.flush_custom_phrases();
                }
                _ => {}
            }
            return HookAction::PassThroughWithSideEffect {
                overlay: Some(OverlayDisplay::Hidden),
                tray_state: None,
                log_msg: None,
            };
        }

        HookAction::PassThrough
    });

    match action {
        HookAction::PassThrough => CallNextHookEx(null_mut(), n_code, wparam, lparam),
        HookAction::PassThroughWithSideEffect {
            overlay,
            tray_state,
            log_msg,
        } => {
            if overlay.is_some() || tray_state.is_some() || log_msg.is_some() {
                enqueue_ui_action(PendingUiAction {
                    overlay,
                    tray_state,
                    commit_text: None,
                    log_msg,
                });
            }
            CallNextHookEx(null_mut(), n_code, wparam, lparam)
        }
        HookAction::Intercept {
            overlay,
            tray_state,
            commit_text,
            log_msg,
        } => {
            if overlay.is_some()
                || tray_state.is_some()
                || commit_text.is_some()
                || log_msg.is_some()
            {
                enqueue_ui_action(PendingUiAction {
                    overlay,
                    tray_state,
                    commit_text,
                    log_msg,
                });
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hook_state_lookup_paging_and_mode_toggle() {
        let engine = CpimeEngine::open_default().expect("應能開啟預設種子資料庫");
        let mut state = ImeHookState::new(engine);

        assert_eq!(state.mode, ImeMode::Cantonese);
        assert_eq!(state.engine.get_output_mode(), OutputMode::Colloquial);

        for ch in "sun".chars() {
            state.input_buffer.push(ch);
        }
        state.refresh_candidates();
        assert!(state.candidates.len() >= 4);
        assert_eq!(state.candidates[0].word, "新");
        assert_eq!(state.candidates[1].word, "身");
        assert_eq!(state.candidates[2].word, "日");
        assert_eq!(state.candidates[3].word, "太陽");

        let (committed, _) = state
            .commit_candidate_at(0)
            .expect("應成功選取第 1 個候選詞");
        assert_eq!(committed, "新");
        assert!(state.input_buffer.is_empty());
        assert!(state.candidates.is_empty());

        let new_mode = state.toggle_mode();
        assert_eq!(new_mode, ImeMode::English);
        let back_mode = state.toggle_mode();
        assert_eq!(back_mode, ImeMode::Cantonese);

        state.input_buffer = "keoidei".to_string();
        state.refresh_candidates();
        assert_eq!(state.candidates[0].word, "佢哋");

        let out_written = state.toggle_output_mode();
        assert_eq!(out_written, OutputMode::Written);
        assert_eq!(state.candidates[0].word, "他們");

        assert_eq!(state.toggle_output_mode(), OutputMode::Colloquial);
        let trans_mode = state.toggle_en_sentence_mode();
        assert_eq!(trans_mode, ImeMode::EnSentence);
        assert!(state.engine.is_en_sentence_mode());
        state.input_buffer = "I go to school by bus".to_string();
        state.refresh_candidates();
        assert!(state.candidates.len() >= 2);
        assert_eq!(state.candidates[0].word, "我搭巴士返學校");
        assert_eq!(state.candidates[1].word, "我搭巴士返學");

        assert_eq!(state.toggle_output_mode(), OutputMode::Written);
        assert_eq!(state.candidates[0].word, "我乘巴士去學校");

        let back_to_canto = state.toggle_en_sentence_mode();
        assert_eq!(back_to_canto, ImeMode::Cantonese);
        assert!(!state.engine.is_en_sentence_mode());
    }

    #[test]
    fn test_composing_punctuation_and_literal_prefix_escape() {
        let engine = CpimeEngine::open_default().expect("應能開啟預設種子資料庫");
        let mut state = ImeHookState::new(engine);

        state.input_buffer = "gamjat".to_string();
        state.refresh_candidates();
        assert_eq!(state.candidates[0].word, "今日");

        let punct =
            map_composing_punctuation(VK_OEM_COMMA, false, true).expect("應映射為全形逗號");
        let (committed, _) = state.commit_with_punctuation(punct);
        assert_eq!(committed, "今日，");
        assert!(state.input_buffer.is_empty());
        assert!(state.candidates.is_empty());

        // 半形標點測試
        state.full_width_punctuation = false;
        state.input_buffer = "gamjat".to_string();
        state.refresh_candidates();
        let half_punct =
            map_composing_punctuation(VK_OEM_COMMA, false, false).expect("應映射為半形逗號");
        let (half_committed, _) = state.commit_with_punctuation(half_punct);
        assert_eq!(half_committed, "今日,");

        // 緩衝區為 ';' 時再按一次 ';' 應直出字面 ';'
        state.input_buffer = ";".to_string();
        assert_eq!(
            state.try_commit_literal_prefix(VK_OEM_1, false).as_deref(),
            Some(";")
        );
        assert!(state.input_buffer.is_empty());
    }

    #[test]
    fn test_highlight_movement_and_remove_user_word() {
        let engine = CpimeEngine::open_default().expect("應能開啟預設種子資料庫");
        engine.record_custom_phrase("hingjyu", "hj", "興如");
        let mut state = ImeHookState::new(engine);

        state.input_buffer = "sun".to_string();
        state.refresh_candidates();
        assert_eq!(state.highlighted_idx, 0);
        state.move_highlight(1);
        assert_eq!(state.highlighted_idx, 1);
        state.move_highlight(1);
        assert_eq!(state.highlighted_idx, 2);
        let (picked, _) = state
            .commit_candidate_at(state.highlighted_idx)
            .expect("應能上屏高亮第 3 項");
        assert_eq!(picked, "日");

        // 驗證 Ctrl+1 刪除誤學自造詞
        state.input_buffer = "hingjyu".to_string();
        state.refresh_candidates();
        assert_eq!(state.candidates[0].word, "興如");
        let removed = state.remove_user_word_at_page_offset(0);
        assert_eq!(removed.as_deref(), Some("興如"));
        assert!(state.candidates.iter().all(|c| c.word != "興如"));
    }
}
