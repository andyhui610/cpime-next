//! CPIME-Next Windows 桌面端設定檔模組 (`config.rs`)
//!
//! 以零外部依賴解析與寫入 `config.toml`，支援自訂熱鍵（避免與 Excel F4 / VS Code Ctrl+Shift+S / Ctrl+Shift+E 衝突）、
//! 全形／半形標點預設與模糊音／懶音各項開關。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use cpime_core::FuzzyConfig;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_F4, VK_F8};

/// 單一熱鍵組合定義
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub vk: u32,
}

impl HotkeySpec {
    /// 檢查目前修飾鍵與按鍵碼是否符合此熱鍵定義
    #[inline]
    pub fn matches(&self, ctrl: bool, alt: bool, shift: bool, vk: u32) -> bool {
        self.ctrl == ctrl && self.alt == alt && self.shift == shift && self.vk == vk
    }

    /// 格式化為人類可讀的熱鍵字串（如 `"Ctrl+Alt+S"`）
    pub fn display_label(&self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        let key_name = match self.vk {
            v if v == VK_F4 as u32 => "F4".to_string(),
            v if v == VK_F8 as u32 => "F8".to_string(),
            0x41..=0x5A => ((self.vk as u8) as char).to_string(),
            0x30..=0x39 => ((self.vk as u8) as char).to_string(),
            _ => format!("0x{:X}", self.vk),
        };
        parts.push(&key_name);
        parts.join("+")
    }
}

/// 解析熱鍵描述字串（如 `"ctrl+alt+s"`, `"ctrl+shift+s"`, `"f4"`, `"ctrl+alt+e"`）
pub fn parse_hotkey_spec(spec: &str) -> Option<HotkeySpec> {
    let trimmed = spec.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }

    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut vk: Option<u32> = None;

    for token in trimmed.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        match token {
            "ctrl" | "control" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "f4" => vk = Some(VK_F4 as u32),
            "f8" => vk = Some(VK_F8 as u32),
            s if s.len() == 1 => {
                let ch = s.as_bytes()[0].to_ascii_uppercase();
                if ch.is_ascii_alphanumeric() {
                    vk = Some(ch as u32);
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }

    vk.map(|code| HotkeySpec {
        ctrl,
        alt,
        shift,
        vk: code,
    })
}

/// Windows 桌面端設定結構 (`config.toml`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsConfig {
    /// 切換口語 / 書面語快捷鍵（預設 `"ctrl+alt+s"`，避免撞到 Excel F4 與 VS Code Ctrl+Shift+S）
    pub toggle_output_hotkey: String,
    /// 切換英譯粵整句快捷鍵（預設 `"ctrl+alt+e"`，避免撞到 VS Code Ctrl+Shift+E）
    pub toggle_en_sentence_hotkey: String,
    /// 預設是否使用全形廣東話標點（`true` = ，。？！；`false` = ,.?!）
    pub full_width_punctuation: bool,
    /// 模糊音開關
    pub fuzzy_n_l: bool,
    pub fuzzy_ng_zero: bool,
    pub fuzzy_gw_g: bool,
    pub fuzzy_kw_k: bool,
    pub fuzzy_n_ng: bool,
    pub fuzzy_t_k: bool,
}

impl Default for WindowsConfig {
    fn default() -> Self {
        Self {
            toggle_output_hotkey: "ctrl+alt+s".to_string(),
            toggle_en_sentence_hotkey: "ctrl+alt+e".to_string(),
            full_width_punctuation: true,
            fuzzy_n_l: true,
            fuzzy_ng_zero: true,
            fuzzy_gw_g: true,
            fuzzy_kw_k: true,
            fuzzy_n_ng: true,
            fuzzy_t_k: true,
        }
    }
}

impl WindowsConfig {
    /// 解析 `config.toml` 文字內容（以預設值為底逐欄覆寫）
    pub fn from_toml_str(content: &str) -> Self {
        let mut cfg = Self::default();
        for raw_line in content.lines() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() || line.starts_with('[') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim().trim_matches('"').trim_matches('\'');

            match key {
                "toggle_output_hotkey" if parse_hotkey_spec(val).is_some() => {
                    cfg.toggle_output_hotkey = val.to_ascii_lowercase();
                }
                "toggle_en_sentence_hotkey" if parse_hotkey_spec(val).is_some() => {
                    cfg.toggle_en_sentence_hotkey = val.to_ascii_lowercase();
                }
                "full_width_punctuation" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.full_width_punctuation = b;
                    }
                }
                "fuzzy_n_l" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.fuzzy_n_l = b;
                    }
                }
                "fuzzy_ng_zero" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.fuzzy_ng_zero = b;
                    }
                }
                "fuzzy_gw_g" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.fuzzy_gw_g = b;
                    }
                }
                "fuzzy_kw_k" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.fuzzy_kw_k = b;
                    }
                }
                "fuzzy_n_ng" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.fuzzy_n_ng = b;
                    }
                }
                "fuzzy_t_k" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.fuzzy_t_k = b;
                    }
                }
                _ => {}
            }
        }
        cfg
    }

    /// 轉換為核心引擎所需的 `FuzzyConfig`
    pub fn to_fuzzy_config(&self) -> FuzzyConfig {
        FuzzyConfig {
            n_l: self.fuzzy_n_l,
            ng_zero: self.fuzzy_ng_zero,
            gw_g: self.fuzzy_gw_g,
            kw_k: self.fuzzy_kw_k,
            n_ng: self.fuzzy_n_ng,
            t_k: self.fuzzy_t_k,
        }
    }

    /// 取得口語／書面語熱鍵規格
    pub fn output_hotkey(&self) -> HotkeySpec {
        parse_hotkey_spec(&self.toggle_output_hotkey).unwrap_or(HotkeySpec {
            ctrl: true,
            alt: true,
            shift: false,
            vk: 0x53,
        })
    }

    /// 取得英譯粵整句熱鍵規格
    pub fn en_sentence_hotkey(&self) -> HotkeySpec {
        parse_hotkey_spec(&self.toggle_en_sentence_hotkey).unwrap_or(HotkeySpec {
            ctrl: true,
            alt: true,
            shift: false,
            vk: 0x45,
        })
    }

    /// 依可攜式目錄優先順序尋找 `config.toml` 路徑，若讀取成功則載入，否則回傳預設設定
    pub fn load_or_default() -> Self {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("config.toml"));
            }
        }
        if let Ok(cwd) = env::current_dir() {
            candidates.push(cwd.join("config.toml"));
        }
        if let Ok(profile) = env::var("USERPROFILE") {
            candidates.push(PathBuf::from(profile).join(".cpime").join("config.toml"));
        }
        for path in candidates {
            if let Some(cfg) = Self::load_from_path(&path) {
                return cfg;
            }
        }
        Self::default()
    }

    /// 從指定檔案載入設定
    pub fn load_from_path(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        Some(Self::from_toml_str(&text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_hotkey_and_config_toml() {
        let hk = parse_hotkey_spec("Ctrl+Alt+S").expect("應可解析 Ctrl+Alt+S");
        assert!(hk.ctrl && hk.alt && !hk.shift && hk.vk == 0x53);
        assert_eq!(hk.display_label(), "Ctrl+Alt+S");

        let f4 = parse_hotkey_spec("f4").expect("應可解析 f4");
        assert!(!f4.ctrl && !f4.alt && !f4.shift && f4.vk == VK_F4 as u32);

        let toml = r#"
            # 自訂 CPIME-Next 設定
            toggle_output_hotkey = "ctrl+shift+s"
            toggle_en_sentence_hotkey = "ctrl+alt+e"
            full_width_punctuation = false
            fuzzy_n_l = false
            fuzzy_ng_zero = true
        "#;
        let cfg = WindowsConfig::from_toml_str(toml);
        assert_eq!(cfg.toggle_output_hotkey, "ctrl+shift+s");
        assert_eq!(cfg.toggle_en_sentence_hotkey, "ctrl+alt+e");
        assert!(!cfg.full_width_punctuation);
        assert!(!cfg.fuzzy_n_l);
        assert!(cfg.fuzzy_ng_zero);
        assert!(cfg.to_fuzzy_config().n_ng);
        assert!(!cfg.to_fuzzy_config().n_l);
    }
}
