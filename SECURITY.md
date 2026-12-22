# Security Policy / 安全政策

輸入法直接處理使用者的日常文字輸入，我們非常重視 **CPIME-Next** 的安全性與隱私保護。

Because an input method directly handles sensitive user keystrokes, security and privacy are core priorities for **CPIME-Next**.

---

## 1. 支援版本 / Supported Versions

以下版本目前持續接收安全性更新：

| 版本 / Version | 支援狀態 / Supported |
| :--- | :---: |
| `0.3.x`（最新發布版本 / Latest Release） | :white_check_mark: |
| `main` 分支 / branch | :white_check_mark: |
| `< 0.3.0` | :x: |

---

## 2. 隱私與離線優先架構 / Privacy & Offline-First Architecture

- **100% 本機離線運算**：核心引擎（`cpime-core`）、Windows 前端（`cpime-win`）與 Android 前端均完全於本機運作，**不包含任何遙測（Telemetry）、分析追蹤或網路上傳功能**。
- **本機個人詞庫**：所有個人學習記錄（Unigram / Bigram / 自造詞）僅儲存於使用者裝置本機的 `user_dict.db`（Windows 與執行檔同目錄；Android 位於應用程式私有目錄 `filesDir`）。
- **密碼欄位無痕保護**：Android 端會自動偵測密碼與敏感輸入框屬性，切換至純英文無痕模式並停用學習記錄。

---

## 3. 安全重點範圍 / Security Scope

若你發現以下任一領域存在安全隱患，歡迎向我們回報：

1. **Windows 鍵盤攔截與文字注入（`/windows`）**：
   - `WH_KEYBOARD_LL` 全域 Hook 狀態機異常、權限問題或輸入法繞過風險
   - `SendInput` Unicode 注入與 `CPIME_EXTRA_INFO` 防迴圈保護機制漏洞
   - `config.toml` 解析異常或本機執行風險
2. **SQLite 詞庫查詢與匯入／匯出（`/core`、`/android`）**：
   - SQL 注入、畸形資料庫／TSV 匯入檔導致的崩潰（DoS / Panic）或記憶體安全問題
   - JNI 橋接層（`jni_bridge.rs`）之空指標、生命週期或未定義行為
3. **Android `InputMethodService` 權限與輸入隱私（`/android`）**：
   - 密碼欄位未正確停用學習或意外留存敏感輸入內容
   - 不當的檔案存取權限或外部組件暴露風險
4. **建置與詞庫編譯腳本（`/tools`、`.github/workflows`）**：
   - 詞庫資料下載、驗證或 CI/CD 發布流程中的供應鏈風險

---

## 4. 如何私密回報漏洞 / Reporting a Vulnerability

**請勿在公開的 GitHub Issue、Discussion 或 Pull Request 中揭露安全漏洞細節。**

**Please DO NOT report security vulnerabilities through public GitHub issues, discussions, or pull requests.**

請透過 **GitHub Security Advisories** 私密提交漏洞報告：

- 私密回報連結：[Submit a Security Advisory](https://github.com/andyhui610/cpime-next/security/advisories/new)

提交時請盡量包含以下資訊，以協助我們快速重現與修復：

- 受影響的平台與版本（例如 `Windows v0.3.0`、`Android v0.3.0` 或特定 commit SHA）
- 漏洞類型與潛在影響說明
- 重現步驟（PoC）、輸入範例或相關日誌片段
- （選填）建議的修補方向

### 回應時程 / Response Timeline

- 維護者將於收到回報後的 **7 天內** 提供初步確認與評估回覆。
- 若確認為有效漏洞，我們將與你協調修復與驗證時程，並在發布修補版本後於公告中致謝（若你願意公開署名）。
