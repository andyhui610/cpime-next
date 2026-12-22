# Changelog / 版本紀錄

本文件記錄 **CPIME-Next** 的重要變更與發布版本（格式參考 [Keep a Changelog](https://keepachangelog.com/zh-TW/1.1.0/)）。

All notable changes to **CPIME-Next** are documented in this file.

## [0.4.0] - 2026-12-23

### Added / 新增
- **Core (`cpime-core`)**：新增可自訂的模糊音設定（`FuzzyConfig`），涵蓋 `n/l`、`ng/零聲母`、`gw/g`、`kw/k`、`-n/-ng`、`-t/-k` 六項開關；將 `jni` 依賴改為選用 feature（`--features jni`），讓純桌面與核心開發建置更輕量。
- **Windows (`cpime-win`)**：新增 `config.toml` 設定檔支援（`windows/src/config.rs`），可自訂熱鍵（`toggle_output_hotkey`、`toggle_en_sentence_hotkey`）、全／半形標點與 6 項懶音模糊音開關；於 workspace 啟用 `[profile.release]` 最佳化（`lto = "thin"`、`codegen-units = 1`、`opt-level = 3`、`strip = "symbols"`）。
- **Android (`android`)**：新增 `ImePrefs.kt` 偏好設定儲存、TSV 個人學習詞庫匯出／匯入、ProGuard 規則（`proguard-rules.pro`）與 Android 備份規則（`backup_rules.xml`、`data_extraction_rules.xml`），並同步更新 JNI 介面與鍵盤人體工學體驗。
- **OSS Governance / 開源治理文件**：補齊 MIT `LICENSE`、`SECURITY.md`、`CONTRIBUTING.md`、`CODE_OF_CONDUCT.md` 與 GitHub issue/PR 範本。

### Changed / 變更
- **Core (`cpime-core`)**：優化音節切分 DAG 與混合全／簡拼長句解碼、英文整句直出廣東話、個人學習詞庫與自造詞合成邏輯，並同步擴充測試案例。
- **Versioning / 版本同步**：統一 `core/Cargo.toml`、`windows/Cargo.toml` 與 `android/app/build.gradle.kts` 版本號為 `0.4.0`。
- **Scripts**：將 `run_win_ime.bat` 啟動指令改為 `cargo run --release -p cpime-win`。

## [0.3.0] - 2026-11-16

### Added / 新增
- **Branding / 品牌識別**：設計全新 Keycap-「粵」應用程式圖示，同步套用至 Windows `.ico` 與 Android adaptive icons。

## [0.2.0] - 2026-11-16

### Added / 新增
- **Android (`android`)**：新增按鍵浮動預覽氣泡、空白鍵水平滑動游標觸控板、第一排上滑／長按輸入數字，以及可展開式 4 欄大候選字網格。

## [0.1.0] - 2026-11-16

### Added / 新增
- **Core (`cpime-core`)**：首版跨平台 Rust 粵語輸入法核心引擎，支援多拼音方案正規化、懶音模糊音容錯、全拼／簡拼混合 Viterbi 長句解碼與剝洋蔥式分步選字、英漢雙軌反查、英文整句直出廣東話（`EnSentenceTranslator`）、口語／書面語雙語體切換，以及分離式 `user_dict.db`（WAL）個人學習與自造詞系統。
- **Windows (`cpime-win`)**：獨立無焦點浮動視窗桌面端輸入法，支援 `WH_KEYBOARD_LL` 全域鍵盤攔截、動態 GDI 系統列圖示（「粵 / 書 / 譯 / 英」）與 UTF-16 Surrogate Pairs 安全上屏。
- **Android (`android`)**：基於 Jetpack Compose 與 Rust JNI 橋接的軟鍵盤應用。
- **CI/CD**：建立 GitHub Actions 自動化測試與雙平台 Release 打包發布流程（`CPIME-Next-Windows-x64.zip` 與 `CPIME-Next-Android-universal.apk`）。
