//! CPIME-Next 無焦點浮動候選字視窗 (`overlay.rs`)
//!
//! 實作具備 `WS_POPUP` 與 `WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`
//! 屬性的自繪浮動視窗，確保在記事本、瀏覽器、VS Code 等任何目標應用程式打字時絕對不搶奪焦點。
//! 內建：
//! 1. `GetGUIThreadInfo` 游標追蹤 -> MSAA `AccessibleObjectFromWindow(OBJID_CARET)` 追蹤 -> `GetCursorPos` fallback，
//!    搭配 `MonitorFromPoint` + `GetMonitorInfoW` 支援多螢幕負座標與自動避讓工作列。
//! 2. Per-Monitor DPI 動態縮放與 GDI 資源快取（字型、筆刷、畫筆僅於 DPI 變更時重建）。
//! 3. 支援方向鍵高亮切換、來源標籤顯示 (`[英]` / `[自]` / `[懶]` / `[聯]`)、Bigram 聯想提示條與滑鼠點選候選詞上屏。

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

use cpime_core::{Candidate, CandidateSource, OutputMode};
use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
    CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, EndPaint, FillRect, GetDC,
    GetMonitorInfoW, GetTextExtentPoint32W, InvalidateRect, LineTo, MonitorFromPoint, MoveToEx,
    ReleaseDC, RoundRect, SelectObject, SetBkMode, SetTextColor, TextOutW, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, FF_DONTCARE, FW_BOLD, FW_MEDIUM,
    FW_SEMIBOLD, HBRUSH, HFONT, HPEN, MONITORINFO, MONITOR_DEFAULTTONEAREST, OUT_TT_PRECIS,
    PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_I4};
use windows_sys::Win32::UI::Accessibility::AccessibleObjectFromWindow;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetCursorPos, GetGUIThreadInfo, GetSystemMetrics, KillTimer,
    PostQuitMessage, RegisterClassW, SetTimer, SetWindowPos, ShowWindow, CHILDID_SELF, CS_HREDRAW,
    CS_VREDRAW, GUITHREADINFO, HWND_TOPMOST, MA_NOACTIVATE, OBJID_CARET, SM_CXSCREEN, SM_CYSCREEN,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, WM_COMMAND, WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_PAINT, WM_TIMER, WM_USER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::tray::{
    get_taskbar_created_msg, handle_taskbar_created, ID_EXIT, ID_MODE_COLLOQUIAL,
    ID_MODE_EN_SENTENCE, ID_MODE_WRITTEN, ID_RELOAD_USER_DICT, ID_TOGGLE_FULLWIDTH_PUNCT,
    ID_TOGGLE_IME, WM_TRAYICON,
};

/// 狀態提示計時器 ID（切換模式時短暫顯示 1000ms 後自動隱藏）
const TIMER_ID_TOAST: usize = 1001;
const TOAST_DURATION_MS: u32 = 1000;

/// 非同步刷新 Hook 累積的 UI / SendInput / Tray 操作訊息 ID
pub const WM_CPIME_FLUSH_ACTIONS: u32 = WM_USER + 101;
/// 前景視窗切換時清空組字緩衝並隱藏浮動視窗訊息 ID
pub const WM_CPIME_FOREGROUND_CHANGED: u32 = WM_USER + 102;

/// `IID_IAccessible` (`{618736E0-3C3D-11CF-810C-00AA00389B71}`)
const IID_IACCESSIBLE: GUID = GUID::from_u128(0x618736e0_3c3d_11cf_810c_00aa00389b71);

/// 將 R, G, B 轉換為 Win32 `COLORREF` (`0x00BBGGRR`)
#[inline]
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

// 深色現代化主題色票 (Catppuccin Mocha Dark Theme)
const COLOR_BG: COLORREF = rgb(0x1E, 0x1E, 0x2E); // #1E1E2E 深灰背景
const COLOR_BORDER: COLORREF = rgb(0x58, 0x5B, 0x70); // #585B70 外框邊線
const COLOR_DIVIDER: COLORREF = rgb(0x31, 0x32, 0x44); // #313244 分隔線
const COLOR_PINYIN: COLORREF = rgb(0xCD, 0xD6, 0xF4); // #CDD6F4 第一行拼音亮白字
const COLOR_SUBTEXT: COLORREF = rgb(0xA6, 0xAD, 0xC8); // #A6ADC8 頁碼與狀態輔助字
const COLOR_FIRST_CAND: COLORREF = rgb(0x00, 0xE5, 0xFF); // #00E5FF 高亮順位醒目亮青藍色
const COLOR_FIRST_BG: COLORREF = rgb(0x28, 0x34, 0x4A); // #28344A 高亮順位底色膠囊
const COLOR_OTHER_CAND: COLORREF = rgb(0xEC, 0xEF, 0xF4); // #ECEFF4 其他候選詞亮白色
const COLOR_ENG_MODE: COLORREF = rgb(0xA6, 0xE3, 0xA1); // #A6E3A1 [英] 模式提示亮綠色
const COLOR_WRITTEN_ACCENT: COLORREF = rgb(0x34, 0xD3, 0x99); // #34D399 [粵·書面] 模式翠綠色
const COLOR_TRANS_ACCENT: COLORREF = rgb(0xC0, 0x84, 0xFC); // #C084FC [譯] 英譯粵整句亮紫色
const COLOR_TAG_BADGE: COLORREF = rgb(0xF9, 0xE2, 0xAF); // #F9E2AF 來源標籤淡金色

/// 輸入法當前模式（粵語模式 / 英譯粵整句模式 / 英文模式）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImeMode {
    /// 粵語雙軌輸入模式（粵拼 + 英文反查）
    Cantonese,
    /// 英文整句直出廣東話模式
    EnSentence,
    /// 英文直通模式
    English,
}

impl ImeMode {
    /// 簡短模式標記（顯示於浮動候選窗標題列：`[粵·口語]` / `[粵·書面]` / `[譯·口語]` / `[譯·書面]` / `[英]`）
    pub fn short_badge(self, output_mode: OutputMode) -> &'static str {
        match (self, output_mode) {
            (ImeMode::Cantonese, OutputMode::Colloquial) => "[粵·口語]",
            (ImeMode::Cantonese, OutputMode::Written) => "[粵·書面]",
            (ImeMode::EnSentence, OutputMode::Colloquial) => "[譯·口語]",
            (ImeMode::EnSentence, OutputMode::Written) => "[譯·書面]",
            (ImeMode::English, _) => "[英]",
        }
    }

    /// 切換模式時的浮動提示文字
    pub fn toast_label(self, output_mode: OutputMode) -> &'static str {
        match (self, output_mode) {
            (ImeMode::Cantonese, OutputMode::Colloquial) => "[粵·口語] 廣東話口語模式",
            (ImeMode::Cantonese, OutputMode::Written) => "[粵·書面] 標準書面語模式",
            (ImeMode::EnSentence, OutputMode::Colloquial) => "[譯·口語] 英文整句直出廣東話模式",
            (ImeMode::EnSentence, OutputMode::Written) => "[譯·書面] 英文整句轉書面語模式",
            (ImeMode::English, _) => "[英] 英文直通模式",
        }
    }
}

/// 浮動候選字視窗的顯示內容狀態
#[derive(Debug, Clone)]
pub enum OverlayDisplay {
    /// 隱藏視窗
    Hidden,
    /// 短暫顯示 `[粵·口語]` / `[粵·書面]` / `[英]` 模式切換提示
    ModeToast {
        mode: ImeMode,
        output_mode: OutputMode,
    },
    /// 顯示當前拼音與分頁候選詞清單（或無碼 Bigram 聯想詞條）
    Composing {
        mode: ImeMode,
        output_mode: OutputMode,
        input_buffer: String,
        segmented_pinyin: String,
        page_candidates: Vec<Candidate>,
        current_page: usize,
        total_pages: usize,
        highlighted_idx: usize,
        is_prediction: bool,
    },
}

struct GdiCache {
    dpi: u32,
    font_top: HFONT,
    font_cand_first: HFONT,
    font_cand_other: HFONT,
    font_badge: HFONT,
    font_toast: HFONT,
    bg_brush: HBRUSH,
    first_bg_brush: HBRUSH,
    border_pen: HPEN,
    first_pen: HPEN,
    div_pen: HPEN,
}

impl GdiCache {
    const fn empty() -> Self {
        Self {
            dpi: 0,
            font_top: null_mut(),
            font_cand_first: null_mut(),
            font_cand_other: null_mut(),
            font_badge: null_mut(),
            font_toast: null_mut(),
            bg_brush: null_mut(),
            first_bg_brush: null_mut(),
            border_pen: null_mut(),
            first_pen: null_mut(),
            div_pen: null_mut(),
        }
    }

    unsafe fn destroy(&mut self) {
        for obj in [
            self.font_top,
            self.font_cand_first,
            self.font_cand_other,
            self.font_badge,
            self.font_toast,
            self.bg_brush,
            self.first_bg_brush,
            self.border_pen,
            self.first_pen,
            self.div_pen,
        ] {
            if !obj.is_null() {
                DeleteObject(obj);
            }
        }
        *self = Self::empty();
    }

    unsafe fn ensure(&mut self, dpi: u32) {
        let target_dpi = dpi.max(96);
        if self.dpi == target_dpi && !self.font_top.is_null() {
            return;
        }
        self.destroy();
        self.dpi = target_dpi;

        let scale = target_dpi as f32 / 96.0;
        let scaled = |px: i32| -> i32 { -((px as f32 * scale).round() as i32).max(10) };

        self.font_top = create_jhenghei_font(scaled(17), FW_SEMIBOLD as i32);
        self.font_cand_first = create_jhenghei_font(scaled(20), FW_BOLD as i32);
        self.font_cand_other = create_jhenghei_font(scaled(20), FW_MEDIUM as i32);
        self.font_badge = create_jhenghei_font(scaled(12), FW_MEDIUM as i32);
        self.font_toast = create_jhenghei_font(scaled(19), FW_BOLD as i32);

        self.bg_brush = CreateSolidBrush(COLOR_BG);
        self.first_bg_brush = CreateSolidBrush(COLOR_FIRST_BG);
        self.border_pen = CreatePen(PS_SOLID, 1, COLOR_BORDER);
        self.first_pen = CreatePen(PS_SOLID, 1, COLOR_FIRST_CAND);
        self.div_pen = CreatePen(PS_SOLID, 1, COLOR_DIVIDER);
    }
}

struct OverlayContext {
    hwnd: HWND,
    display: OverlayDisplay,
    gdi: GdiCache,
    /// 最近一次繪製之各候選詞命中區域 `(RECT, 當頁 local_idx)`，供滑鼠點擊上屏使用
    hit_rects: Vec<(RECT, usize)>,
}

thread_local! {
    static OVERLAY_CTX: RefCell<OverlayContext> = const {
        RefCell::new(OverlayContext {
            hwnd: null_mut(),
            display: OverlayDisplay::Hidden,
            gdi: GdiCache::empty(),
            hit_rects: Vec::new(),
        })
    };
}

/// 取得浮動候選視窗控制代碼（供 `hook.rs` 透過 `PostMessageW` 非同步派發 UI / 上屏任務）
pub fn get_overlay_hwnd() -> HWND {
    OVERLAY_CTX.with(|ctx| ctx.borrow().hwnd)
}

/// 依候選詞來源取得精簡顯示標籤
#[inline]
fn candidate_source_tag(source: CandidateSource) -> &'static str {
    match source {
        CandidateSource::English => "[英]",
        CandidateSource::UserCustom => "[自]",
        CandidateSource::Fuzzy => "[懶]",
        CandidateSource::BigramContext => "[聯]",
        CandidateSource::Jyutping | CandidateSource::SentenceDecoded => "",
    }
}

/// 計算指定 DPI 下的縮放像素值
#[inline]
fn scale_px(base_px: i32, dpi: u32) -> i32 {
    ((base_px as f32) * (dpi.max(96) as f32 / 96.0)).round() as i32
}

/// 將 Rust `&str` 轉為以 `\0` 結尾的 UTF-16 `Vec<u16>`
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 建立 `"Microsoft JhengHei UI"` 微軟正黑體字型物件
unsafe fn create_jhenghei_font(height: i32, weight: i32) -> HFONT {
    let face = to_wide_null("Microsoft JhengHei UI");
    CreateFontW(
        height,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_TT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        (DEFAULT_PITCH | FF_DONTCARE) as u32,
        face.as_ptr(),
    )
}

/// 計算 UTF-16 字串在指定 `HDC` 下的像素寬高
unsafe fn measure_text(hdc: *mut c_void, text: &str) -> (i32, i32) {
    if text.is_empty() {
        return (0, 0);
    }
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let mut size: windows_sys::Win32::Foundation::SIZE = zeroed();
    GetTextExtentPoint32W(hdc, utf16.as_ptr(), utf16.len() as i32, &mut size);
    (size.cx, size.cy)
}

/// 輸出 UTF-8 字串（自動轉為 UTF-16 支援香港四位元組擴展漢字如「𨋢」）
unsafe fn draw_text_utf16(hdc: *mut c_void, x: i32, y: i32, text: &str) {
    if text.is_empty() {
        return;
    }
    let utf16: Vec<u16> = text.encode_utf16().collect();
    TextOutW(hdc, x, y, utf16.as_ptr(), utf16.len() as i32);
}

/// 註冊並建立無焦點浮動候選字視窗 (`WS_POPUP` + `WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`)
pub fn init_overlay_window() -> Result<HWND, String> {
    unsafe {
        let hinstance = GetModuleHandleW(null());
        let class_name = to_wide_null("CpimeOverlayWindowClass");

        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(overlay_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
        };

        RegisterClassW(&wc);

        let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let style = WS_POPUP;
        let title = to_wide_null("CPIME Candidate Overlay");

        let hwnd = CreateWindowExW(
            ex_style,
            class_name.as_ptr(),
            title.as_ptr(),
            style,
            100,
            100,
            320,
            78,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        );

        if hwnd.is_null() {
            return Err("建立無焦點浮動候選字視窗 (CreateWindowExW) 失敗".to_string());
        }

        let dpi = GetDpiForWindow(hwnd).max(96);
        OVERLAY_CTX.with(|ctx| {
            let mut st = ctx.borrow_mut();
            st.hwnd = hwnd;
            st.gdi.ensure(dpi);
        });

        Ok(hwnd)
    }
}

/// 透過 MSAA `AccessibleObjectFromWindow(OBJID_CARET)` 取得 Chromium / Electron / VS Code 等自繪游標位置
unsafe fn query_msaa_caret_rect(hwnd_focus: HWND) -> Option<(i32, i32, i32, i32)> {
    if hwnd_focus.is_null() {
        return None;
    }
    let mut acc_ptr: *mut c_void = null_mut();
    let hr = AccessibleObjectFromWindow(
        hwnd_focus,
        OBJID_CARET as u32,
        &IID_IACCESSIBLE,
        &mut acc_ptr,
    );
    if hr < 0 || acc_ptr.is_null() {
        return None;
    }

    // 呼叫 IAccessible::accLocation (vtable index 22) 與 IUnknown::Release (vtable index 2)
    let vtable = *(acc_ptr as *const *const usize);
    let acc_location: unsafe extern "system" fn(
        *mut c_void,
        *mut i32,
        *mut i32,
        *mut i32,
        *mut i32,
        VARIANT,
    ) -> i32 = std::mem::transmute(*vtable.add(22));
    let release_fn: unsafe extern "system" fn(*mut c_void) -> u32 =
        std::mem::transmute(*vtable.add(2));

    let var_self = VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: VARIANT_0_0 {
                vt: VT_I4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    lVal: CHILDID_SELF as i32,
                },
            },
        },
    };

    let mut left = 0i32;
    let mut top = 0i32;
    let mut cx = 0i32;
    let mut cy = 0i32;
    let loc_hr = acc_location(acc_ptr, &mut left, &mut top, &mut cx, &mut cy, var_self);
    release_fn(acc_ptr);

    if loc_hr >= 0 && (left != 0 || top != 0) && (cx > 0 || cy > 0) {
        Some((left, top, cx, cy))
    } else {
        None
    }
}

/// 追蹤當前前景視窗輸入游標位置並回傳 `(x, y, 所在螢幕工作區 RECT)`，完整支援多螢幕負座標與自動避讓工作列
unsafe fn get_target_screen_position_and_work(
    win_w: i32,
    win_h: i32,
) -> (i32, i32, RECT) {
    let primary_w = GetSystemMetrics(SM_CXSCREEN).max(800);
    let primary_h = GetSystemMetrics(SM_CYSCREEN).max(600);

    let mut pos: Option<(i32, i32)> = None;
    let mut anchor_pt = POINT {
        x: primary_w / 2,
        y: primary_h / 2,
    };

    // 1. 優先透過 GetGUIThreadInfo 取得標準 Win32 Caret 位置
    let mut gui_info: GUITHREADINFO = zeroed();
    gui_info.cbSize = size_of::<GUITHREADINFO>() as u32;
    if GetGUIThreadInfo(0, &mut gui_info) != 0 {
        let rc = gui_info.rcCaret;
        let has_caret_rect = rc.left != 0 || rc.top != 0 || rc.right != 0 || rc.bottom != 0;
        let target_hwnd = if !gui_info.hwndCaret.is_null() {
            gui_info.hwndCaret
        } else {
            gui_info.hwndFocus
        };

        if !target_hwnd.is_null() && has_caret_rect {
            let mut pt = POINT {
                x: rc.left,
                y: rc.bottom,
            };
            if ClientToScreen(target_hwnd, &mut pt) != 0 && (pt.x != 0 || pt.y != 0) {
                anchor_pt = pt;
                pos = Some((pt.x, pt.y + 6));
            }
        }

        // 2. 若標準 Caret 無座標（Chrome/Edge/VS Code/Electron），改用 MSAA OBJID_CARET 查詢
        if pos.is_none() && !gui_info.hwndFocus.is_null() {
            if let Some((left, top, _cx, cy)) = query_msaa_caret_rect(gui_info.hwndFocus) {
                anchor_pt = POINT {
                    x: left,
                    y: top + cy.max(16),
                };
                pos = Some((left, top + cy.max(16) + 6));
            }
        }
    }

    // 3. Fallback：改用滑鼠游標右下方 20px
    if pos.is_none() {
        let mut cursor_pt: POINT = zeroed();
        if GetCursorPos(&mut cursor_pt) != 0 && (cursor_pt.x != 0 || cursor_pt.y != 0) {
            anchor_pt = cursor_pt;
            pos = Some((cursor_pt.x + 20, cursor_pt.y + 20));
        }
    }

    // 4. 取得錨點所在螢幕的工作區 (`rcWork`)
    let mut work = RECT {
        left: 0,
        top: 0,
        right: primary_w,
        bottom: primary_h,
    };
    let hmon = MonitorFromPoint(anchor_pt, MONITOR_DEFAULTTONEAREST);
    if !hmon.is_null() {
        let mut mi: MONITORINFO = zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) != 0 {
            work = mi.rcWork;
        }
    }

    let (mut x, mut y) = pos.unwrap_or((
        work.left + ((work.right - work.left - win_w) / 2),
        work.bottom - win_h - 80,
    ));

    if x + win_w + 12 > work.right {
        x = (work.right - win_w - 12).max(work.left + 8);
    }
    if x < work.left + 8 {
        x = work.left + 8;
    }
    if y + win_h + 12 > work.bottom {
        y = (y - win_h - 36).max(work.top + 8);
    }
    if y < work.top + 8 {
        y = work.top + 8;
    }

    (x, y, work)
}

/// 計算給定 `OverlayDisplay` 所需的最佳視窗寬高（已依視窗 DPI 縮放並避免 `FW_BOLD` 截字）
unsafe fn compute_window_size(hwnd: HWND, display: &OverlayDisplay) -> (i32, i32, u32) {
    let dpi = GetDpiForWindow(hwnd).max(96);
    let hdc = GetDC(hwnd);
    if hdc.is_null() {
        return (scale_px(320, dpi), scale_px(78, dpi), dpi);
    }

    let size = OVERLAY_CTX.with(|ctx| {
        let mut st = ctx.borrow_mut();
        st.gdi.ensure(dpi);
        let gdi = &st.gdi;

        match display {
            OverlayDisplay::Hidden => (0, 0),
            OverlayDisplay::ModeToast { mode, output_mode } => {
                let old_font = SelectObject(hdc, gdi.font_toast);
                let (tw, _) = measure_text(hdc, mode.toast_label(*output_mode));
                SelectObject(hdc, old_font);
                (
                    (tw + scale_px(36, dpi)).max(scale_px(172, dpi)),
                    scale_px(44, dpi),
                )
            }
            OverlayDisplay::Composing {
                mode,
                output_mode,
                segmented_pinyin,
                page_candidates,
                current_page,
                total_pages,
                highlighted_idx,
                is_prediction,
                ..
            } => {
                let old_font = SelectObject(hdc, gdi.font_top);
                let top_left = if *is_prediction {
                    "聯想詞推薦 (按 1-5 或點擊選字)".to_string()
                } else {
                    format!("> {}", segmented_pinyin)
                };
                let top_right = if *is_prediction {
                    mode.short_badge(*output_mode).to_string()
                } else {
                    format!(
                        "{}  {}/{}",
                        mode.short_badge(*output_mode),
                        current_page + 1,
                        (*total_pages).max(1)
                    )
                };
                let (w_left, _) = measure_text(hdc, &top_left);
                let (w_right, _) = measure_text(hdc, &top_right);
                let line1_w = w_left + w_right + scale_px(52, dpi);

                let mut line2_w = scale_px(32, dpi);
                if page_candidates.is_empty() {
                    SelectObject(hdc, gdi.font_cand_other);
                    let (empty_w, _) = measure_text(hdc, "(無匹配候選詞 — 按 Enter 直接出英文)");
                    line2_w += empty_w;
                } else {
                    for (idx, cand) in page_candidates.iter().enumerate() {
                        let is_hl = idx == *highlighted_idx;
                        SelectObject(
                            hdc,
                            if is_hl {
                                gdi.font_cand_first
                            } else {
                                gdi.font_cand_other
                            },
                        );
                        let label = format!("{}.{}", idx + 1, cand.word);
                        let (cw, _) = measure_text(hdc, &label);

                        let tag = candidate_source_tag(cand.source);
                        let tag_w = if tag.is_empty() {
                            0
                        } else {
                            SelectObject(hdc, gdi.font_badge);
                            let (tw, _) = measure_text(hdc, tag);
                            tw + scale_px(4, dpi)
                        };

                        let pad = if is_hl {
                            scale_px(26, dpi)
                        } else {
                            scale_px(20, dpi)
                        };
                        line2_w += cw + tag_w + pad;
                    }
                }

                SelectObject(hdc, old_font);
                let width = line1_w.max(line2_w).max(scale_px(240, dpi));
                (width, scale_px(82, dpi))
            }
        }
    });

    ReleaseDC(hwnd, hdc);
    (size.0, size.1, dpi)
}

/// 更新浮動視窗顯示內容並自動移動至游標旁重繪
pub fn update_overlay(display: OverlayDisplay) {
    let hwnd = OVERLAY_CTX.with(|ctx| {
        let mut guard = ctx.borrow_mut();
        guard.display = display.clone();
        if matches!(display, OverlayDisplay::Hidden) {
            guard.hit_rects.clear();
        }
        guard.hwnd
    });

    if hwnd.is_null() {
        return;
    }

    unsafe {
        match display {
            OverlayDisplay::Hidden => {
                KillTimer(hwnd, TIMER_ID_TOAST);
                ShowWindow(hwnd, SW_HIDE);
            }
            OverlayDisplay::ModeToast { .. } => {
                let (win_w, win_h, _dpi) = compute_window_size(hwnd, &display);
                let (x, y, _work) = get_target_screen_position_and_work(win_w, win_h);
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    x,
                    y,
                    win_w,
                    win_h,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                InvalidateRect(hwnd, null(), 0);
                SetTimer(hwnd, TIMER_ID_TOAST, TOAST_DURATION_MS, None);
            }
            OverlayDisplay::Composing { .. } => {
                KillTimer(hwnd, TIMER_ID_TOAST);
                let (mut win_w, win_h, dpi) = compute_window_size(hwnd, &display);
                let (x, y, work) = get_target_screen_position_and_work(win_w, win_h);
                let max_work_w = (work.right - work.left - scale_px(24, dpi)).max(scale_px(320, dpi));
                win_w = win_w.min(max_work_w);
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    x,
                    y,
                    win_w,
                    win_h,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                InvalidateRect(hwnd, null(), 0);
            }
        }
    }
}

/// GDI 雙緩衝繪製（Double-Buffered Dark UI + 快取字型筆刷 + 點選區域紀錄）
unsafe fn paint_overlay(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    if hdc.is_null() {
        return;
    }

    let width = (ps.rcPaint.right - ps.rcPaint.left).max(1);
    let height = (ps.rcPaint.bottom - ps.rcPaint.top).max(1);
    let dpi = GetDpiForWindow(hwnd).max(96);

    let mem_dc = CreateCompatibleDC(hdc);
    let mem_bmp = CreateCompatibleBitmap(hdc, width, height);
    let old_bmp = SelectObject(mem_dc, mem_bmp);

    let (display, new_hit_rects) = OVERLAY_CTX.with(|ctx| {
        let mut st = ctx.borrow_mut();
        st.gdi.ensure(dpi);
        let disp = st.display.clone();
        let gdi = &st.gdi;

        let bg_rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        FillRect(mem_dc, &bg_rect, gdi.bg_brush);

        let old_pen = SelectObject(mem_dc, gdi.border_pen);
        let old_brush = SelectObject(mem_dc, gdi.bg_brush);
        let radius = scale_px(10, dpi);
        RoundRect(mem_dc, 0, 0, width, height, radius, radius);
        SetBkMode(mem_dc, TRANSPARENT as i32);

        let mut hit_rects: Vec<(RECT, usize)> = Vec::new();
        let old_font = SelectObject(mem_dc, gdi.font_top);

        match &disp {
            OverlayDisplay::Hidden => {}
            OverlayDisplay::ModeToast { mode, output_mode } => {
                SelectObject(mem_dc, gdi.font_toast);
                let color = match (mode, output_mode) {
                    (ImeMode::Cantonese, OutputMode::Colloquial) => COLOR_FIRST_CAND,
                    (ImeMode::Cantonese, OutputMode::Written) => COLOR_WRITTEN_ACCENT,
                    (ImeMode::EnSentence, _) => COLOR_TRANS_ACCENT,
                    (ImeMode::English, _) => COLOR_ENG_MODE,
                };
                SetTextColor(mem_dc, color);
                let label = mode.toast_label(*output_mode);
                let (tw, th) = measure_text(mem_dc, label);
                let tx = ((width - tw) / 2).max(scale_px(10, dpi));
                let ty = ((height - th) / 2).max(scale_px(6, dpi));
                draw_text_utf16(mem_dc, tx, ty, label);
            }
            OverlayDisplay::Composing {
                mode,
                output_mode,
                segmented_pinyin,
                page_candidates,
                current_page,
                total_pages,
                highlighted_idx,
                is_prediction,
                ..
            } => {
                SelectObject(mem_dc, gdi.font_top);
                let top_left = if *is_prediction {
                    "聯想詞推薦 (1-5 / 點擊)".to_string()
                } else {
                    format!("> {}", segmented_pinyin)
                };
                SetTextColor(
                    mem_dc,
                    if *is_prediction {
                        COLOR_TAG_BADGE
                    } else {
                        COLOR_PINYIN
                    },
                );
                draw_text_utf16(mem_dc, scale_px(14, dpi), scale_px(9, dpi), &top_left);

                let badge_text = mode.short_badge(*output_mode);
                let page_text = if *is_prediction {
                    String::new()
                } else {
                    format!("  {}/{}", current_page + 1, (*total_pages).max(1))
                };
                let (bw, _) = measure_text(mem_dc, badge_text);
                let (pw, _) = measure_text(mem_dc, &page_text);
                let right_start = (width - (bw + pw) - scale_px(14, dpi)).max(scale_px(100, dpi));

                let badge_color = match (mode, output_mode) {
                    (ImeMode::Cantonese, OutputMode::Written) => COLOR_WRITTEN_ACCENT,
                    (ImeMode::Cantonese, OutputMode::Colloquial) => COLOR_FIRST_CAND,
                    (ImeMode::EnSentence, _) => COLOR_TRANS_ACCENT,
                    (ImeMode::English, _) => COLOR_ENG_MODE,
                };
                SetTextColor(mem_dc, badge_color);
                draw_text_utf16(mem_dc, right_start, scale_px(9, dpi), badge_text);

                if !page_text.is_empty() {
                    SetTextColor(mem_dc, COLOR_SUBTEXT);
                    draw_text_utf16(mem_dc, right_start + bw, scale_px(9, dpi), &page_text);
                }

                // 分隔線
                let div_y = scale_px(37, dpi);
                SelectObject(mem_dc, gdi.div_pen);
                MoveToEx(mem_dc, scale_px(10, dpi), div_y, null_mut());
                LineTo(mem_dc, width - scale_px(10, dpi), div_y);
                SelectObject(mem_dc, gdi.border_pen);

                let cand_y = scale_px(45, dpi);
                if page_candidates.is_empty() {
                    SelectObject(mem_dc, gdi.font_cand_other);
                    SetTextColor(mem_dc, COLOR_SUBTEXT);
                    draw_text_utf16(
                        mem_dc,
                        scale_px(14, dpi),
                        cand_y,
                        "(無匹配候選詞 — 按 Enter 直接出英文)",
                    );
                } else {
                    let mut cur_x = scale_px(14, dpi);
                    let pill_r = scale_px(6, dpi);
                    let max_x = width - scale_px(10, dpi);

                    for (idx, cand) in page_candidates.iter().enumerate() {
                        if cur_x >= max_x {
                            break;
                        }
                        let is_hl = idx == *highlighted_idx;
                        let item_text = format!("{}.{}", idx + 1, cand.word);
                        let tag = candidate_source_tag(cand.source);

                        SelectObject(
                            mem_dc,
                            if is_hl {
                                gdi.font_cand_first
                            } else {
                                gdi.font_cand_other
                            },
                        );
                        let (cw, ch) = measure_text(mem_dc, &item_text);

                        let tag_w = if tag.is_empty() {
                            0
                        } else {
                            SelectObject(mem_dc, gdi.font_badge);
                            let (tw, _) = measure_text(mem_dc, tag);
                            tw + scale_px(4, dpi)
                        };

                        let total_item_w = cw + tag_w;
                        let item_rect = RECT {
                            left: cur_x - scale_px(5, dpi),
                            top: cand_y - scale_px(2, dpi),
                            right: cur_x + total_item_w + scale_px(7, dpi),
                            bottom: cand_y + ch + scale_px(3, dpi),
                        };
                        hit_rects.push((item_rect, idx));

                        if is_hl {
                            SelectObject(mem_dc, gdi.first_bg_brush);
                            SelectObject(mem_dc, gdi.first_pen);
                            RoundRect(
                                mem_dc,
                                item_rect.left,
                                item_rect.top,
                                item_rect.right,
                                item_rect.bottom,
                                pill_r,
                                pill_r,
                            );
                            SelectObject(mem_dc, gdi.bg_brush);
                            SelectObject(mem_dc, gdi.border_pen);

                            SelectObject(mem_dc, gdi.font_cand_first);
                            SetTextColor(mem_dc, COLOR_FIRST_CAND);
                            draw_text_utf16(mem_dc, cur_x + 1, cand_y, &item_text);

                            if !tag.is_empty() {
                                SelectObject(mem_dc, gdi.font_badge);
                                SetTextColor(mem_dc, COLOR_TAG_BADGE);
                                draw_text_utf16(
                                    mem_dc,
                                    cur_x + cw + scale_px(4, dpi),
                                    cand_y + scale_px(5, dpi),
                                    tag,
                                );
                            }
                            cur_x += total_item_w + scale_px(26, dpi);
                        } else {
                            SelectObject(mem_dc, gdi.font_cand_other);
                            SetTextColor(mem_dc, COLOR_OTHER_CAND);
                            draw_text_utf16(mem_dc, cur_x, cand_y, &item_text);

                            if !tag.is_empty() {
                                SelectObject(mem_dc, gdi.font_badge);
                                SetTextColor(mem_dc, COLOR_TAG_BADGE);
                                draw_text_utf16(
                                    mem_dc,
                                    cur_x + cw + scale_px(3, dpi),
                                    cand_y + scale_px(5, dpi),
                                    tag,
                                );
                            }
                            cur_x += total_item_w + scale_px(20, dpi);
                        }
                    }
                }
            }
        }

        SelectObject(mem_dc, old_font);
        SelectObject(mem_dc, old_pen);
        SelectObject(mem_dc, old_brush);

        (disp, hit_rects)
    });

    let _ = display;
    OVERLAY_CTX.with(|ctx| {
        ctx.borrow_mut().hit_rects = new_hit_rects;
    });

    // 將雙緩衝記憶體畫布一次性複製至螢幕 DC
    BitBlt(hdc, 0, 0, width, height, mem_dc, 0, 0, SRCCOPY);

    SelectObject(mem_dc, old_bmp);
    DeleteObject(mem_bmp);
    DeleteDC(mem_dc);

    EndPaint(hwnd, &ps);
}

/// 浮動候選字視窗訊息處理常式 (`WndProc`)
unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = get_taskbar_created_msg();
    if taskbar_msg != 0 && msg == taskbar_msg {
        handle_taskbar_created();
        return 0;
    }

    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        WM_TIMER => {
            if wparam == TIMER_ID_TOAST {
                KillTimer(hwnd, TIMER_ID_TOAST);
                let is_toast = OVERLAY_CTX.with(|ctx| {
                    matches!(ctx.borrow().display, OverlayDisplay::ModeToast { .. })
                });
                if is_toast {
                    update_overlay(OverlayDisplay::Hidden);
                }
            }
            0
        }
        WM_PAINT => {
            paint_overlay(hwnd);
            0
        }
        WM_LBUTTONUP => {
            let click_x = (lparam as u32 & 0xFFFF) as i16 as i32;
            let click_y = ((lparam as u32 >> 16) & 0xFFFF) as i16 as i32;
            let hit = OVERLAY_CTX.with(|ctx| {
                ctx.borrow()
                    .hit_rects
                    .iter()
                    .find(|(rc, _)| {
                        click_x >= rc.left
                            && click_x <= rc.right
                            && click_y >= rc.top
                            && click_y <= rc.bottom
                    })
                    .map(|(_, idx)| *idx)
            });
            if let Some(local_idx) = hit {
                crate::hook::commit_candidate_from_ui(local_idx);
            }
            0
        }
        WM_CPIME_FLUSH_ACTIONS => {
            crate::hook::flush_pending_ui_actions();
            0
        }
        WM_CPIME_FOREGROUND_CHANGED => {
            crate::hook::clear_on_foreground_change_from_ui();
            0
        }
        WM_TRAYICON => {
            let tray_event = (lparam as u32) & 0xFFFF;
            match tray_event {
                WM_LBUTTONUP => {
                    crate::hook::toggle_ime_mode_from_ui();
                }
                windows_sys::Win32::UI::WindowsAndMessaging::WM_RBUTTONUP => {
                    let (mode, output_mode, full_punct, out_lbl, en_lbl) =
                        crate::hook::get_ui_menu_state();
                    crate::tray::show_tray_context_menu(
                        hwnd,
                        mode,
                        output_mode,
                        full_punct,
                        &out_lbl,
                        &en_lbl,
                    );
                }
                _ => {}
            }
            0
        }
        WM_COMMAND => {
            let cmd_id = (wparam & 0xFFFF) as usize;
            match cmd_id {
                ID_TOGGLE_IME => {
                    crate::hook::toggle_ime_mode_from_ui();
                }
                ID_MODE_EN_SENTENCE => {
                    crate::hook::toggle_en_sentence_mode_from_ui();
                }
                ID_MODE_COLLOQUIAL => {
                    crate::hook::set_output_mode_from_ui(OutputMode::Colloquial);
                }
                ID_MODE_WRITTEN => {
                    crate::hook::set_output_mode_from_ui(OutputMode::Written);
                }
                ID_TOGGLE_FULLWIDTH_PUNCT => {
                    crate::hook::toggle_fullwidth_punct_from_ui();
                }
                ID_RELOAD_USER_DICT => {
                    crate::hook::reload_user_dict_from_ui();
                }
                ID_EXIT => {
                    crate::tray::remove_tray_icon();
                    PostQuitMessage(0);
                }
                _ => {}
            }
            0
        }
        WM_DESTROY => {
            OVERLAY_CTX.with(|ctx| {
                ctx.borrow_mut().gdi.destroy();
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
