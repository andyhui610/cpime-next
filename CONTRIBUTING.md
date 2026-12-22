# Contributing to CPIME-Next / 貢獻指南

感謝你對 **CPIME-Next** 的興趣與支持！無論是回報錯誤、補充粵語詞庫、改善英譯粵規則，或是提交程式碼與文件改進，我們都非常歡迎。

Thank you for your interest in contributing to **CPIME-Next**! Bug reports, Cantonese lexicon improvements, English-to-Cantonese grammar rules, code contributions, and documentation updates are all welcome.

---

## 1. 專案架構 / Monorepo Architecture

```text
cpime/
├── core/      # Rust 核心引擎 (cpime-core: rlib + cdylib JNI bridge)
├── windows/   # Windows 桌面端獨立浮動視窗輸入法 (cpime-win)
├── android/   # Android Jetpack Compose 軟鍵盤前端 (Kotlin)
└── tools/     # Python 詞庫編譯腳本與種子資料庫產生器
```

- **`/core` (`cpime-core`)**: 跨平台輸入法核心引擎，負責多制式粵拼正規化、模糊音展開、全拼／簡拼混合 DAG 詞圖與 Viterbi 長句解碼、英漢反查雙軌檢索、英文整句直出廣東話（`EnSentenceTranslator`），以及 `user_dict.db`（WAL 模式）個人學習詞庫。
- **`/windows` (`cpime-win`)**: 使用 Win32 API（`WH_KEYBOARD_LL`、`SendInput`、`Shell_NotifyIconW`）實作的獨立可攜式桌面端輸入法前端。
- **`/android`**: 透過 JNI（`libcpime_core.so`）呼叫 `cpime-core` 的 Android `InputMethodService` 與 Jetpack Compose 軟鍵盤介面。
- **`/tools`**: 負責將 `rime-cantonese` 與 `ECDICT` 編譯為 `core/assets/cpime_dict.db`（以及測試用輕量種子資料庫）。

---

## 2. 本地開發環境建置 / Local Development Setup

### 前置需求 / Prerequisites

- **Rust 工具鏈**（穩定版 `rustc` 與 `cargo`）：[rustup.rs](https://rustup.rs/)
- **Python 3.9+**（用於產生詞庫與種子資料庫）
- **Git**
- *（選配，僅建置 Android APK 需要）*：JDK 17、Android SDK / NDK（API 34）、`aarch64-linux-android` 與 `x86_64-linux-android` Rust targets、以及 `cargo-ndk`

### 建置與測試指令 / Build & Test Commands

1. **產生輕量種子詞庫（開發與 CI 測試用）** / Generate the seed lexicon database:
   ```bash
   python tools/init_seed_db.py
   ```
   *(若需編譯完整詞庫，請先安裝 `pip install -r tools/requirements.txt`，再執行 `python tools/build_full_lexicon.py`。)*

2. **執行 Workspace 單元與整合測試** / Run workspace tests:
   ```bash
   cargo test --workspace
   ```

3. **執行 JNI Feature 測試** / Run `cpime-core` tests with JNI feature enabled:
   ```bash
   cargo test -p cpime-core --features jni
   ```

4. **啟動 CLI REPL 互動測試工具** / Launch the interactive CLI REPL:
   ```bash
   cargo run --bin repl
   ```

5. **編譯 Windows 桌面端 Release 版** / Build the Windows overlay IME in release mode:
   ```bash
   cargo build --release -p cpime-win
   ```

---

## 3. 品質與效能規範 / Quality & Performance Guidelines

提交 PR 前，請確認你的變更符合以下標準：

- **查詢延遲（Latency）**：單次按鍵查詢延遲應維持低於 **10ms**（避免在熱路徑中加入不必要的磁碟 I/O 或全表掃描）。
- **字集安全（Unicode Safety）**：必須完整支援 UTF-8 四位元組及 UTF-16 Surrogate Pairs 香港口語擴展漢字（例如：`嘅`、`喺`、`咗`、`唔`、`啲`、`𨋢`、`𥄫`、`㗎`），切勿以位元組索引或單一 `char`/`u16` 假設切分字串。
- **程式碼與識別符慣例**：程式碼中的識別符（變數、函式、型別）維持英文；錯誤訊息與日誌可為英文。
- **雙庫分離**：系統詞庫 `cpime_dict.db` 為唯讀資產；個人學習資料僅寫入獨立的 `user_dict.db`（WAL 模式），且請勿將 `.db` 二進位詞庫檔提交至 Git。
- **CI 通過**：所有修改必須通過 GitHub Actions CI（Windows 測試與建置、Android Debug APK 建置）。

---

## 4. Issue 回報與 Pull Request 流程 / Issue & PR Workflow

### 回報問題或提出建議 / Reporting Issues & Suggestions

- 回報錯誤請使用 [Bug Report 範本](.github/ISSUE_TEMPLATE/bug_report.yml)，附上平台、版本、輸入字串、預期候選詞與實際結果。
- 提出新功能或粵拼詞庫建議請使用 [Feature Request 範本](.github/ISSUE_TEMPLATE/feature_request.yml)。
- **安全漏洞**：請**勿**透過公開 Issue 回報，詳情請參閱 [SECURITY.md](SECURITY.md)。

### 提交 Pull Request / Submitting a Pull Request

1. Fork 本儲存庫並從 `main` 建立新的功能分支（例如 `feat/your-feature` 或 `fix/issue-name`）。
2. 提交訊息建議採用 **Conventional Commits** 格式：
   - `feat:` 新功能（如 `feat(core): add fuzzy initial rule`）
   - `fix:` 錯誤修正（如 `fix(win): preserve surrogate pairs on backspace`）
   - `docs:` 文件更新
   - `refactor:` 重構（不改變外部行為）
   - `test:` 補充或修正測試
   - `chore:` / `ci:` 建置、依賴或 CI 調整
3. 在本地執行測試並確認全數通過：
   - `python tools/init_seed_db.py`
   - `cargo test --workspace`
   - `cargo test -p cpime-core --features jni`
4. 開啟 Pull Request 並完整填寫 [PR 範本](.github/pull_request_template.md)，簡述變更內容與測試方式。

---

## 5. 行為準則 / Code of Conduct

所有參與本專案社群的成員均需遵守 [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)，共同維持友善、尊重且具建設性的協作環境。

## 6. 授權 / License

透過向本儲存庫提交 Pull Request，你同意你的貢獻將依照本專案的 [MIT License](LICENSE) 授權發布。
