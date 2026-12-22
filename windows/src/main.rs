//! CPIME-Next Windows 桌面端廣東話雙軌輸入法前端 (`cpime-win`)
//!
//! 啟動後常駐於背景，透過單例互斥鎖保護、`WH_KEYBOARD_LL` 全域鍵盤攔截、
//! `EVENT_SYSTEM_FOREGROUND` 前景視窗切換監聽與無焦點 GDI 雙緩衝浮動視窗，
//! 讓使用者可直接在任意 Windows 應用程式中流暢輸入廣東話。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

pub mod config;
pub mod hook;
pub mod injector;
pub mod overlay;
pub mod tray;

use std::env;
use std::mem::zeroed;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use cpime_core::{CpimeEngine, OutputMode};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HWND,
};
use windows_sys::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MessageBoxW, PostMessageW, SetProcessDPIAware,
    TranslateMessage, EVENT_SYSTEM_FOREGROUND, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MSG,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};

use crate::config::WindowsConfig;
use crate::hook::{install_keyboard_hook_with_config, uninstall_keyboard_hook};
use crate::overlay::{
    get_overlay_hwnd, init_overlay_window, update_overlay, ImeMode, OverlayDisplay,
    WM_CPIME_FOREGROUND_CHANGED,
};
use crate::tray::{init_tray_icon, remove_tray_icon};

/// 將 Rust `&str` 轉為以 `\0` 結尾的 UTF-16 `Vec<u16>`
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 以 GUI `MessageBoxW` 顯示錯誤或提示（確保 Release 無主控台模式亦能清晰回報）
fn show_message_box(title: &str, body: &str, is_error: bool) {
    let w_title = to_wide_null(title);
    let w_body = to_wide_null(body);
    let flags = MB_OK | if is_error { MB_ICONERROR } else { MB_ICONINFORMATION };
    unsafe {
        MessageBoxW(null_mut(), w_body.as_ptr(), w_title.as_ptr(), flags);
    }
}

/// 取得目前執行檔 (`.exe`) 所在的資料夾路徑
fn exe_dir() -> Option<PathBuf> {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|parent| parent.to_path_buf()))
}

/// 依可攜式優先順序解析系統詞庫 (`cpime_dict.db`) 路徑
fn resolve_sys_db_path_from(
    exe_dir: Option<&Path>,
    cwd: Option<&Path>,
    fallback_default: PathBuf,
) -> PathBuf {
    if let Some(dir) = exe_dir {
        let portable_candidates = [
            dir.join("assets").join("cpime_dict.db"),
            dir.join("cpime_dict.db"),
        ];
        for path in portable_candidates {
            if path.exists() {
                return path;
            }
        }
    }

    if let Some(wd) = cwd {
        let cwd_candidates = [
            wd.join("assets").join("cpime_dict.db"),
            wd.join("cpime_dict.db"),
            wd.join("core").join("assets").join("cpime_dict.db"),
            wd.join("..").join("core").join("assets").join("cpime_dict.db"),
        ];
        for path in cwd_candidates {
            if path.exists() {
                return path;
            }
        }
    }

    if fallback_default.exists() {
        return fallback_default;
    }

    fallback_default
}

/// 自動解析系統詞庫 (`cpime_dict.db`) 路徑
fn resolve_sys_db_path() -> PathBuf {
    resolve_sys_db_path_from(
        exe_dir().as_deref(),
        env::current_dir().ok().as_deref(),
        CpimeEngine::default_db_path(),
    )
}

/// 依可攜式優先順序解析個人學習詞庫 (`user_dict.db`) 路徑
fn resolve_user_db_path_from(exe_dir: Option<&Path>, default_user_path: PathBuf) -> PathBuf {
    if let Some(dir) = exe_dir {
        let portable_user_db = dir.join("user_dict.db");
        let has_portable_sys_db =
            dir.join("assets").join("cpime_dict.db").exists() || dir.join("cpime_dict.db").exists();
        if portable_user_db.exists() || has_portable_sys_db {
            return portable_user_db;
        }
    }

    if let Some(parent) = default_user_path.parent() {
        if parent.exists() {
            return default_user_path;
        }
    }

    if let Some(dir) = exe_dir {
        return dir.join("user_dict.db");
    }

    if let Ok(profile) = env::var("USERPROFILE") {
        let user_dir = PathBuf::from(profile).join(".cpime");
        let _ = std::fs::create_dir_all(&user_dir);
        return user_dir.join("user_dict.db");
    }

    PathBuf::from("user_dict.db")
}

/// 自動解析個人學習詞庫 (`user_dict.db`) 路徑
fn resolve_user_db_path() -> PathBuf {
    resolve_user_db_path_from(exe_dir().as_deref(), CpimeEngine::default_user_db_path())
}

/// 前景視窗切換監聽回呼：通知主視窗清空未完成拼音緩衝並隱藏浮動視窗
unsafe extern "system" fn foreground_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    if event == EVENT_SYSTEM_FOREGROUND {
        let overlay_hwnd = get_overlay_hwnd();
        if !overlay_hwnd.is_null() {
            PostMessageW(overlay_hwnd, WM_CPIME_FOREGROUND_CHANGED, 0, 0);
        }
    }
}

fn main() {
    // 1. 單例互斥鎖保護，避免重複雙擊開啟多個互搶全域鍵盤 Hook 的實例
    let mutex_name = to_wide_null("Local\\CPIME_Next_SingleInstance_Mutex");
    let single_mutex = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        if !single_mutex.is_null() {
            unsafe {
                CloseHandle(single_mutex);
            }
        }
        show_message_box(
            "CPIME-Next 廣東話輸入法",
            "CPIME-Next 已經在背景執行中，請於右下角系統工作列圖示操作或切換輸入法。",
            false,
        );
        return;
    }

    unsafe {
        // 2. 初始化 COM STA（供 MSAA IAccessible 游標位置查詢使用）
        let _ = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);

        // 3. 啟用 Per-Monitor V2 高 DPI 感知，若舊版 Windows 不支援則回退至 SetProcessDPIAware
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            SetProcessDPIAware();
        }
    }

    let config = WindowsConfig::load_or_default();
    let sys_db_path = resolve_sys_db_path();
    let user_db_path = resolve_user_db_path();

    let mut engine = match CpimeEngine::open_with_user_dict(&sys_db_path, &user_db_path) {
        Ok(eng) => eng,
        Err(err) => {
            let msg = format!(
                "無法載入 CPIME 詞庫資料庫:\n\n系統詞庫: {}\n個人詞庫: {}\n原因: {}",
                sys_db_path.display(),
                user_db_path.display(),
                err
            );
            eprintln!("[錯誤] {}", msg);
            show_message_box("CPIME-Next 啟動失敗", &msg, true);
            unsafe {
                CoUninitialize();
                if !single_mutex.is_null() {
                    CloseHandle(single_mutex);
                }
            }
            std::process::exit(1);
        }
    };
    engine.set_fuzzy_config(config.to_fuzzy_config());

    let overlay_hwnd = match init_overlay_window() {
        Ok(hwnd) => hwnd,
        Err(err) => {
            eprintln!("[錯誤] {}", err);
            show_message_box("CPIME-Next 啟動失敗", &err, true);
            unsafe {
                CoUninitialize();
                if !single_mutex.is_null() {
                    CloseHandle(single_mutex);
                }
            }
            std::process::exit(1);
        }
    };

    if let Err(err) = init_tray_icon(overlay_hwnd) {
        eprintln!("[錯誤] {}", err);
        show_message_box("CPIME-Next 啟動失敗", &err, true);
        unsafe {
            CoUninitialize();
            if !single_mutex.is_null() {
                CloseHandle(single_mutex);
            }
        }
        std::process::exit(1);
    }

    let hhook = match install_keyboard_hook_with_config(engine, config.clone()) {
        Ok(h) => h,
        Err(err) => {
            remove_tray_icon();
            eprintln!("[錯誤] {}", err);
            show_message_box("CPIME-Next 啟動失敗", &err, true);
            unsafe {
                CoUninitialize();
                if !single_mutex.is_null() {
                    CloseHandle(single_mutex);
                }
            }
            std::process::exit(1);
        }
    };

    let fg_hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            null_mut(),
            Some(foreground_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };

    println!("======================================================================");
    println!("  CPIME-Next Windows 桌面端廣東話輸入法已啟動！");
    println!("  系統詞庫 : {}", sys_db_path.display());
    println!("  個人詞庫 : {}", user_db_path.display());
    println!("  當前狀態 : [粵·口語] 廣東話雙軌模式（粵拼 + 英文反查 + 智慧自造詞）");
    println!("----------------------------------------------------------------------");
    println!("  【按鍵與系統列操作指南】");
    println!("  • 中/英切換 : 單按 [Left Shift]、[Ctrl + Space] 或左鍵點擊右下角圖示");
    println!(
        "  • 英譯粵整句: 按 [{}]（顯示「譯」）或直接輸入 ';' / '/' 前綴 + 英文句子",
        config.en_sentence_hotkey().display_label()
    );
    println!(
        "  • 口語/書面 : 按 [{}] 秒速切換 [粵·口語] / [粵·書面]",
        config.output_hotkey().display_label()
    );
    println!("  • 全/半形標點: 按 [Ctrl + .] 或透過系統列右鍵選單切換");
    println!("  • 選字/導覽 : [Space] 上屏高亮詞、[←/→] 移動高亮、[1~9/小鍵盤] 選字、[Ctrl+1~9] 忘記詞條");
    println!("  • 英文直出  : [Enter] 將目前輸入的英文字母直接上屏（如打英文單字）");
    println!("  • 候選翻頁  : [-] / [=] 或 [PageUp] / [PageDown] 或 [↑/↓] 切換上/下一頁");
    println!("  • 修正/取消 : [Backspace] 刪除拼音字元、[Esc] 清空當前輸入");
    println!("  • 結束程式  : 右鍵選單「結束 CPIME-Next」、[Ctrl + Alt + Q]");
    println!("======================================================================\n");

    update_overlay(OverlayDisplay::ModeToast {
        mode: ImeMode::Cantonese,
        output_mode: OutputMode::Colloquial,
    });

    unsafe {
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !fg_hook.is_null() {
            UnhookWinEvent(fg_hook);
        }
    }

    uninstall_keyboard_hook(hhook);
    remove_tray_icon();
    unsafe {
        CoUninitialize();
        if !single_mutex.is_null() {
            CloseHandle(single_mutex);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_portable_path_resolution_priority() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = env::temp_dir().join(format!(
            "cpime_portable_test_{}_{}",
            std::process::id(),
            nanos
        ));
        let portable_dir = base.join("portable");
        let portable_assets = portable_dir.join("assets");
        let empty_cwd = base.join("empty_cwd");
        let dev_assets = base.join("dev_core").join("assets");

        fs::create_dir_all(&portable_assets).unwrap();
        fs::create_dir_all(&empty_cwd).unwrap();
        fs::create_dir_all(&dev_assets).unwrap();

        let portable_assets_db = portable_assets.join("cpime_dict.db");
        let portable_root_db = portable_dir.join("cpime_dict.db");
        let dev_sys_db = dev_assets.join("cpime_dict.db");
        let dev_user_db = dev_assets.join("user_dict.db");

        fs::write(&dev_sys_db, b"dev").unwrap();
        fs::write(&portable_assets_db, b"portable_assets").unwrap();
        fs::write(&portable_root_db, b"portable_root").unwrap();

        assert_eq!(
            resolve_sys_db_path_from(Some(&portable_dir), Some(&empty_cwd), dev_sys_db.clone()),
            portable_assets_db
        );
        assert_eq!(
            resolve_user_db_path_from(Some(&portable_dir), dev_user_db.clone()),
            portable_dir.join("user_dict.db")
        );

        fs::remove_file(&portable_assets_db).unwrap();
        assert_eq!(
            resolve_sys_db_path_from(Some(&portable_dir), Some(&empty_cwd), dev_sys_db.clone()),
            portable_root_db
        );
        assert_eq!(
            resolve_user_db_path_from(Some(&portable_dir), dev_user_db.clone()),
            portable_dir.join("user_dict.db")
        );

        fs::remove_file(&portable_root_db).unwrap();
        assert_eq!(
            resolve_sys_db_path_from(Some(&portable_dir), Some(&empty_cwd), dev_sys_db.clone()),
            dev_sys_db
        );
        assert_eq!(
            resolve_user_db_path_from(Some(&portable_dir), dev_user_db.clone()),
            dev_user_db
        );

        let _ = fs::remove_dir_all(&base);
    }
}
