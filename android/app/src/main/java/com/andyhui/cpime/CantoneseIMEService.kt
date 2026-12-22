package com.andyhui.cpime

import android.inputmethodservice.InputMethodService
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.ViewCompositionStrategy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.LifecycleRegistry
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import androidx.lifecycle.setViewTreeLifecycleOwner
import androidx.lifecycle.setViewTreeViewModelStoreOwner
import androidx.savedstate.SavedStateRegistry
import androidx.savedstate.SavedStateRegistryController
import androidx.savedstate.SavedStateRegistryOwner
import androidx.savedstate.setViewTreeSavedStateRegistryOwner
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicLong

/**
 * CPIME-Next Android 輸入法服務
 *
 * 實作 `LifecycleOwner`、`ViewModelStoreOwner` 與 `SavedStateRegistryOwner`，
 * 並綁定至 IME `decorView` 與 `ComposeView`，確保 Jetpack Compose 軟鍵盤穩定運行。
 * 所有 Rust FFI / SQLite 操作均透過單執行緒 `engineExecutor` 序列化非同步執行，避免阻塞主執行緒。
 */
class CantoneseIMEService :
    InputMethodService(),
    LifecycleOwner,
    ViewModelStoreOwner,
    SavedStateRegistryOwner {

    private val lifecycleRegistry = LifecycleRegistry(this)
    private val store = ViewModelStore()
    private val savedStateRegistryController = SavedStateRegistryController.create(this)

    override val lifecycle: Lifecycle
        get() = lifecycleRegistry

    override val viewModelStore: ViewModelStore
        get() = store

    override val savedStateRegistry: SavedStateRegistry
        get() = savedStateRegistryController.savedStateRegistry

    private val mainHandler = Handler(Looper.getMainLooper())
    private val engineExecutor = Executors.newSingleThreadExecutor()
    private val querySeq = AtomicLong(0L)

    @Volatile
    private var nativeEngine: NativeEngine? = null

    @Volatile
    private var isDestroyed = false

    private var inputBuffer by mutableStateOf("")
    private var segmentedPinyin by mutableStateOf("")
    private var candidates by mutableStateOf<List<CandidateItem>>(emptyList())
    private var predictions by mutableStateOf<List<CandidateItem>>(emptyList())
    private var isCantoneseMode by mutableStateOf(true)
    private var isWrittenMode by mutableStateOf(false)
    private var isEnSentenceMode by mutableStateOf(false)
    private var isEngineReady by mutableStateOf(false)
    private var keyboardLayoutMode by mutableStateOf(KeyboardLayoutMode.STANDARD)
    private var enterActionLabel by mutableStateOf("↵")
    private var imePrefs by mutableStateOf(ImePrefs())

    private var userPreferredCantoneseMode = true
    private var isSpecialFieldOverride = false
    private var isIncognito = false

    override fun onCreate() {
        super.onCreate()
        savedStateRegistryController.performRestore(null)
        lifecycleRegistry.handleLifecycleEvent(Lifecycle.Event.ON_CREATE)
        imePrefs = ImePrefs.load(applicationContext)

        // 於背景單執行緒複製資產資料庫並初始化 Rust 核心引擎，避免阻塞主執行緒
        engineExecutor.execute {
            val createdEngine = try {
                val paths = AssetHelper.ensureDatabasesReady(applicationContext)
                NativeEngine.create(paths.sysDbPath, paths.userDbPath)
            } catch (_: Throwable) {
                null
            }

            if (createdEngine != null) {
                val prefs = ImePrefs.load(applicationContext)
                createdEngine.setOutputMode(isWrittenMode)
                createdEngine.setEnSentenceMode(isEnSentenceMode)
                createdEngine.setIncognitoMode(isIncognito)
                createdEngine.setFuzzyConfig(
                    nL = prefs.fuzzyNL,
                    ngZero = prefs.fuzzyNgZero,
                    gwG = prefs.fuzzyGwG,
                    kwK = prefs.fuzzyKwK,
                    nNg = prefs.fuzzyNNg,
                    tK = prefs.fuzzyTK,
                )
            }

            mainHandler.post {
                if (isDestroyed || lifecycleRegistry.currentState == Lifecycle.State.DESTROYED) {
                    engineExecutor.execute { createdEngine?.close() }
                    return@post
                }
                nativeEngine = createdEngine
                isEngineReady = createdEngine != null
                if (inputBuffer.isNotEmpty()) {
                    refreshCompositionAndCandidates()
                }
            }
        }
    }

    override fun onCreateInputView(): View {
        val composeView = ComposeView(this).apply {
            setViewCompositionStrategy(ViewCompositionStrategy.DisposeOnViewTreeLifecycleDestroyed)
            setViewTreeLifecycleOwner(this@CantoneseIMEService)
            setViewTreeViewModelStoreOwner(this@CantoneseIMEService)
            setViewTreeSavedStateRegistryOwner(this@CantoneseIMEService)
            setContent {
                KeyboardScreen(
                    inputBuffer = inputBuffer,
                    segmentedPinyin = segmentedPinyin,
                    candidates = candidates,
                    predictions = predictions,
                    isCantoneseMode = isCantoneseMode,
                    isWrittenMode = isWrittenMode,
                    isEnSentenceMode = isEnSentenceMode,
                    isEngineReady = isEngineReady,
                    layoutMode = keyboardLayoutMode,
                    enterActionLabel = enterActionLabel,
                    hapticsEnabled = imePrefs.hapticsEnabled,
                    heightScale = imePrefs.heightScale,
                    onLetterClick = ::handleLetterInput,
                    onDirectUpperLetter = ::handleDirectUpperLetter,
                    onBackspace = ::handleBackspace,
                    onBackspaceSwipeLeft = ::handleBackspaceSwipeLeft,
                    onSpace = ::handleSpace,
                    onMoveCursor = ::handleMoveCursor,
                    onEnter = ::handleEnter,
                    onCandidateClick = ::handleCandidateClick,
                    onCandidateLongClick = { _, item -> handleForgetCandidate(item) },
                    onPunctuationClick = ::handlePunctuationInput,
                    onToggleLanguage = ::handleToggleLanguage,
                    onToggleOutputMode = ::handleToggleOutputMode,
                    onToggleEnSentenceMode = ::handleToggleEnSentenceMode,
                    onClearBuffer = ::clearCurrentBuffer,
                    onSwitchIme = ::handleSwitchToNextIme,
                    onShowImePicker = ::handleShowImePicker,
                    onSwitchToStandardLayout = { keyboardLayoutMode = KeyboardLayoutMode.STANDARD },
                )
            }
        }

        window?.window?.decorView?.let { decor ->
            decor.setViewTreeLifecycleOwner(this)
            decor.setViewTreeViewModelStoreOwner(this)
            decor.setViewTreeSavedStateRegistryOwner(this)
        }

        return composeView
    }

    override fun onEvaluateFullscreenMode(): Boolean = false

    override fun onStartInput(attribute: EditorInfo?, restarting: Boolean) {
        super.onStartInput(attribute, restarting)
        if (!restarting) {
            resetSessionState()
        }
        applyEditorInfoHints(attribute)
    }

    override fun onFinishInput() {
        super.onFinishInput()
        resetSessionState()
    }

    override fun onWindowShown() {
        super.onWindowShown()
        // OEM-safe Lifecycle 狀態檢查，避免部分系統重複或跳階呼叫造成 LifecycleRegistry 崩潰
        if (lifecycleRegistry.currentState == Lifecycle.State.CREATED) {
            lifecycleRegistry.handleLifecycleEvent(Lifecycle.Event.ON_START)
        }
        if (lifecycleRegistry.currentState == Lifecycle.State.STARTED) {
            lifecycleRegistry.handleLifecycleEvent(Lifecycle.Event.ON_RESUME)
        }
        syncPrefsToEngine()
    }

    override fun onWindowHidden() {
        super.onWindowHidden()
        if (lifecycleRegistry.currentState == Lifecycle.State.RESUMED) {
            lifecycleRegistry.handleLifecycleEvent(Lifecycle.Event.ON_PAUSE)
        }
        if (lifecycleRegistry.currentState == Lifecycle.State.STARTED) {
            lifecycleRegistry.handleLifecycleEvent(Lifecycle.Event.ON_STOP)
        }
    }

    override fun onDestroy() {
        isDestroyed = true
        val engineToClose = nativeEngine
        nativeEngine = null
        engineExecutor.execute {
            engineToClose?.close()
        }
        engineExecutor.shutdown()
        if (lifecycleRegistry.currentState != Lifecycle.State.DESTROYED) {
            lifecycleRegistry.handleLifecycleEvent(Lifecycle.Event.ON_DESTROY)
        }
        store.clear()
        super.onDestroy()
    }

    private fun syncPrefsToEngine() {
        val loaded = ImePrefs.load(applicationContext)
        imePrefs = loaded
        engineExecutor.execute {
            nativeEngine?.setFuzzyConfig(
                nL = loaded.fuzzyNL,
                ngZero = loaded.fuzzyNgZero,
                gwG = loaded.fuzzyGwG,
                kwK = loaded.fuzzyKwK,
                nNg = loaded.fuzzyNNg,
                tK = loaded.fuzzyTK,
            )
        }
    }

    private fun applyEditorInfoHints(attribute: EditorInfo?) {
        val rawInputType = attribute?.inputType ?: 0
        val typeClass = rawInputType and InputType.TYPE_MASK_CLASS
        val variation = rawInputType and InputType.TYPE_MASK_VARIATION
        val isMultiLine = (rawInputType and InputType.TYPE_TEXT_FLAG_MULTI_LINE) != 0

        val imeAction = if (isMultiLine) {
            EditorInfo.IME_ACTION_NONE
        } else {
            attribute?.imeOptions?.and(EditorInfo.IME_MASK_ACTION) ?: EditorInfo.IME_ACTION_NONE
        }
        enterActionLabel = when (imeAction) {
            EditorInfo.IME_ACTION_SEARCH -> "搜尋"
            EditorInfo.IME_ACTION_SEND -> "傳送"
            EditorInfo.IME_ACTION_GO -> "前往"
            EditorInfo.IME_ACTION_NEXT -> "下一項"
            EditorInfo.IME_ACTION_DONE -> "完成"
            else -> "↵"
        }

        val isPassword = (
            typeClass == InputType.TYPE_CLASS_TEXT && (
                variation == InputType.TYPE_TEXT_VARIATION_PASSWORD ||
                    variation == InputType.TYPE_TEXT_VARIATION_WEB_PASSWORD ||
                    variation == InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
                )
            ) || (
            typeClass == InputType.TYPE_CLASS_NUMBER &&
                variation == InputType.TYPE_NUMBER_VARIATION_PASSWORD
            )

        val isNumeric = !isPassword && (
            typeClass == InputType.TYPE_CLASS_NUMBER ||
                typeClass == InputType.TYPE_CLASS_PHONE ||
                typeClass == InputType.TYPE_CLASS_DATETIME
            )

        val isUrlOrEmail = typeClass == InputType.TYPE_CLASS_TEXT && (
            variation == InputType.TYPE_TEXT_VARIATION_URI ||
                variation == InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS ||
                variation == InputType.TYPE_TEXT_VARIATION_WEB_EMAIL_ADDRESS
            )

        if (isPassword || isNumeric || isUrlOrEmail) {
            if (!isSpecialFieldOverride) {
                userPreferredCantoneseMode = isCantoneseMode
                isSpecialFieldOverride = true
            }
            isCantoneseMode = false
            if (isEnSentenceMode) {
                isEnSentenceMode = false
                engineExecutor.execute { nativeEngine?.setEnSentenceMode(false) }
            }
            keyboardLayoutMode = when {
                isNumeric -> KeyboardLayoutMode.NUMERIC
                isUrlOrEmail -> KeyboardLayoutMode.URL_EMAIL
                else -> KeyboardLayoutMode.STANDARD
            }
            updateIncognitoState(isPassword)
        } else {
            if (isSpecialFieldOverride) {
                isCantoneseMode = userPreferredCantoneseMode
                isSpecialFieldOverride = false
            }
            keyboardLayoutMode = KeyboardLayoutMode.STANDARD
            updateIncognitoState(false)
        }
    }

    private fun updateIncognitoState(enabled: Boolean) {
        if (isIncognito != enabled) {
            isIncognito = enabled
            engineExecutor.execute {
                nativeEngine?.setIncognitoMode(enabled)
            }
        }
    }

    private fun resetSessionState() {
        querySeq.incrementAndGet()
        inputBuffer = ""
        segmentedPinyin = ""
        candidates = emptyList()
        predictions = emptyList()
        engineExecutor.execute {
            nativeEngine?.clearContext()
        }
    }

    private fun isEnSentenceActive(): Boolean {
        val trimmed = inputBuffer.trimStart()
        return isEnSentenceMode || trimmed.startsWith(";") || trimmed.startsWith("/")
    }

    private fun handleLetterInput(letter: String) {
        val ic = currentInputConnection ?: return
        if (!isCantoneseMode) {
            ic.commitText(letter, 1)
            return
        }
        inputBuffer += if (isEnSentenceActive()) letter else letter.lowercase()
        refreshCompositionAndCandidates()
    }

    private fun handleDirectUpperLetter(upper: String) {
        val ic = currentInputConnection ?: return
        if (inputBuffer.isNotEmpty()) {
            val raw = inputBuffer
            querySeq.incrementAndGet()
            ic.beginBatchEdit()
            ic.commitText(raw + upper, 1)
            ic.finishComposingText()
            ic.endBatchEdit()
            inputBuffer = ""
            segmentedPinyin = ""
            candidates = emptyList()
            predictions = emptyList()
            engineExecutor.execute { nativeEngine?.clearContext() }
        } else {
            ic.commitText(upper, 1)
        }
    }

    private fun handleBackspace() {
        val ic = currentInputConnection ?: return
        if (isCantoneseMode && inputBuffer.isNotEmpty()) {
            inputBuffer = inputBuffer.dropLast(1)
            if (inputBuffer.isEmpty()) {
                val seq = querySeq.incrementAndGet()
                segmentedPinyin = ""
                candidates = emptyList()
                ic.beginBatchEdit()
                ic.setComposingText("", 1)
                ic.finishComposingText()
                ic.endBatchEdit()
                engineExecutor.execute {
                    val preds = nativeEngine?.getPredictions(16).orEmpty()
                    mainHandler.post {
                        if (querySeq.get() == seq && inputBuffer.isEmpty() && !isDestroyed) {
                            predictions = preds
                        }
                    }
                }
            } else {
                refreshCompositionAndCandidates()
            }
            return
        }

        // 無拼音緩衝時安全刪除目標 App 文字，檢查 UTF-16 Surrogate Pairs 避免將「𨋢」等 4-byte 香港字切碎成亂碼
        val selected = ic.getSelectedText(0)
        if (!selected.isNullOrEmpty()) {
            sendDownUpKeyEvents(KeyEvent.KEYCODE_DEL)
        } else {
            val before = ic.getTextBeforeCursor(2, 0)
            when {
                before != null && before.length == 2 &&
                    Character.isSurrogatePair(before[0], before[1]) -> {
                    ic.deleteSurroundingText(2, 0)
                }
                !before.isNullOrEmpty() -> {
                    ic.deleteSurroundingText(1, 0)
                }
                else -> {
                    sendDownUpKeyEvents(KeyEvent.KEYCODE_DEL)
                }
            }
        }
        querySeq.incrementAndGet()
        predictions = emptyList()
        engineExecutor.execute {
            nativeEngine?.cancelContext()
        }
    }

    private fun handleBackspaceSwipeLeft() {
        val ic = currentInputConnection ?: return
        if (isCantoneseMode && inputBuffer.isNotEmpty()) {
            clearCurrentBuffer()
            return
        }

        val selected = ic.getSelectedText(0)
        if (!selected.isNullOrEmpty()) {
            sendDownUpKeyEvents(KeyEvent.KEYCODE_DEL)
            querySeq.incrementAndGet()
            predictions = emptyList()
            engineExecutor.execute { nativeEngine?.cancelContext() }
            return
        }

        val before = ic.getTextBeforeCursor(32, 0)?.toString().orEmpty()
        if (before.isEmpty()) {
            sendDownUpKeyEvents(KeyEvent.KEYCODE_DEL)
        } else {
            var idx = before.length
            while (idx > 0 && before[idx - 1].isWhitespace()) {
                idx--
            }
            if (idx > 0) {
                val lastChar = before[idx - 1]
                if (lastChar.code < 128 && lastChar.isLetterOrDigit()) {
                    while (idx > 0 && before[idx - 1].code < 128 && before[idx - 1].isLetterOrDigit()) {
                        idx--
                    }
                } else if (idx >= 2 && Character.isSurrogatePair(before[idx - 2], before[idx - 1])) {
                    idx -= 2
                } else {
                    idx -= 1
                }
            }
            val deleteChars = (before.length - idx).coerceAtLeast(1)
            ic.deleteSurroundingText(deleteChars, 0)
        }
        querySeq.incrementAndGet()
        predictions = emptyList()
        engineExecutor.execute { nativeEngine?.cancelContext() }
    }

    private fun handleMoveCursor(direction: Int) {
        if (direction < 0) {
            sendDownUpKeyEvents(KeyEvent.KEYCODE_DPAD_LEFT)
        } else if (direction > 0) {
            sendDownUpKeyEvents(KeyEvent.KEYCODE_DPAD_RIGHT)
        }
    }

    private fun handleSpace() {
        val ic = currentInputConnection ?: return
        if (isCantoneseMode && isEnSentenceActive()) {
            // 英文整句直出模式：單按空白鍵於緩衝區加入空格，連按兩下空白鍵 (Double Space) 則將第 1 順位整句上屏
            if (inputBuffer.isNotEmpty() && inputBuffer.endsWith(" ")) {
                val first = candidates.firstOrNull()
                if (first != null) {
                    handleCandidateClick(0, first)
                } else {
                    querySeq.incrementAndGet()
                    ic.commitText(inputBuffer.trimEnd(), 1)
                    inputBuffer = ""
                    segmentedPinyin = ""
                    candidates = emptyList()
                    engineExecutor.execute { nativeEngine?.clearContext() }
                }
            } else {
                inputBuffer += " "
                refreshCompositionAndCandidates()
            }
            return
        }
        if (isCantoneseMode && inputBuffer.isNotEmpty()) {
            val first = candidates.firstOrNull()
            if (first != null) {
                handleCandidateClick(0, first)
            } else {
                querySeq.incrementAndGet()
                ic.beginBatchEdit()
                ic.commitText("$inputBuffer ", 1)
                ic.finishComposingText()
                ic.endBatchEdit()
                inputBuffer = ""
                segmentedPinyin = ""
                candidates = emptyList()
                engineExecutor.execute { nativeEngine?.clearContext() }
            }
            return
        }
        querySeq.incrementAndGet()
        ic.commitText(" ", 1)
        predictions = emptyList()
        engineExecutor.execute { nativeEngine?.clearContext() }
    }

    private fun handleEnter() {
        val ic = currentInputConnection ?: return
        if (isCantoneseMode && inputBuffer.isNotEmpty()) {
            if (isEnSentenceActive() && candidates.isNotEmpty()) {
                // 英文整句直出模式：確認鍵直接將第 1 順位廣東話整句上屏
                handleCandidateClick(0, candidates.first())
                return
            }
            // 一般粵拼模式：Enter 鍵將目前原始英文字串原封不動上屏
            val raw = inputBuffer
            querySeq.incrementAndGet()
            ic.beginBatchEdit()
            ic.commitText(raw, 1)
            ic.finishComposingText()
            ic.endBatchEdit()
            inputBuffer = ""
            segmentedPinyin = ""
            candidates = emptyList()
            predictions = emptyList()
            engineExecutor.execute { nativeEngine?.clearContext() }
            return
        }

        querySeq.incrementAndGet()
        predictions = emptyList()
        engineExecutor.execute { nativeEngine?.clearContext() }

        val editorInfo = currentInputEditorInfo
        val action = editorInfo?.imeOptions?.and(EditorInfo.IME_MASK_ACTION)
            ?: EditorInfo.IME_ACTION_NONE
        val isMultiLine = (editorInfo?.inputType ?: 0) and
            InputType.TYPE_TEXT_FLAG_MULTI_LINE != 0

        if (!isMultiLine && action != EditorInfo.IME_ACTION_NONE &&
            action != EditorInfo.IME_ACTION_UNSPECIFIED
        ) {
            ic.performEditorAction(action)
        } else {
            sendDownUpKeyEvents(KeyEvent.KEYCODE_ENTER)
        }
    }

    private fun handlePunctuationInput(punctuation: String) {
        val ic = currentInputConnection ?: return
        // 免切換前綴：在粵拼模式下緩衝區為空時輸入 `;` 或 `/` 直接進入英譯粵整句模式
        if (isCantoneseMode && inputBuffer.isEmpty() && (punctuation == ";" || punctuation == "/")) {
            inputBuffer = punctuation
            refreshCompositionAndCandidates()
            return
        }
        val currentBuffer = inputBuffer
        val first = if (isCantoneseMode && currentBuffer.isNotEmpty()) candidates.firstOrNull() else null
        querySeq.incrementAndGet()

        ic.beginBatchEdit()
        if (isCantoneseMode && currentBuffer.isNotEmpty()) {
            val textToCommit = first?.word ?: currentBuffer
            ic.commitText(textToCommit, 1)
            ic.finishComposingText()
            inputBuffer = ""
            segmentedPinyin = ""
            candidates = emptyList()
        }
        ic.commitText(punctuation, 1)
        ic.endBatchEdit()

        predictions = emptyList()
        engineExecutor.execute {
            val eng = nativeEngine
            if (isCantoneseMode && currentBuffer.isNotEmpty() && first != null) {
                eng?.commitCandidate(currentBuffer, 0)
            }
            eng?.clearContext()
        }
    }

    private fun handleCandidateClick(index: Int, item: CandidateItem) {
        val ic = currentInputConnection ?: return
        val seq = querySeq.incrementAndGet()

        if (inputBuffer.isEmpty()) {
            // Bigram 語境聯想詞直接上屏，並通知引擎推進 last_committed_word 以更新下一層聯想
            ic.commitText(item.word, 1)
            engineExecutor.execute {
                val eng = nativeEngine
                eng?.commitPrediction(item.word, item.matchedCode)
                val preds = eng?.getPredictions(16).orEmpty()
                mainHandler.post {
                    if (querySeq.get() == seq && inputBuffer.isEmpty() && !isDestroyed) {
                        predictions = preds
                    }
                }
            }
            return
        }

        val currentBuffer = inputBuffer
        val consumed = item.consumedChars.coerceIn(0, currentBuffer.length)
        val remaining = if (consumed in 1 until currentBuffer.length) {
            currentBuffer.substring(consumed)
        } else {
            ""
        }

        ic.beginBatchEdit()
        ic.commitText(item.word, 1)
        if (remaining.isNotEmpty()) {
            // 剝洋蔥式部分選字：立即更新剩餘拼音並於背景重新解碼
            inputBuffer = remaining
            segmentedPinyin = remaining
            predictions = emptyList()
            ic.setComposingText(remaining, 1)
        } else {
            inputBuffer = ""
            segmentedPinyin = ""
            candidates = emptyList()
            ic.finishComposingText()
        }
        ic.endBatchEdit()

        engineExecutor.execute {
            val eng = nativeEngine
            eng?.commitCandidate(currentBuffer, index)
            if (remaining.isNotEmpty()) {
                val res = eng?.query(remaining, 60)
                    ?: QueryResult(segmented = remaining, candidates = emptyList())
                mainHandler.post {
                    if (querySeq.get() == seq && inputBuffer == remaining && !isDestroyed) {
                        segmentedPinyin = res.segmented.ifEmpty { remaining }
                        candidates = res.candidates
                        currentInputConnection?.setComposingText(segmentedPinyin, 1)
                    }
                }
            } else {
                val preds = eng?.getPredictions(16).orEmpty()
                mainHandler.post {
                    if (querySeq.get() == seq && inputBuffer.isEmpty() && !isDestroyed) {
                        predictions = preds
                    }
                }
            }
        }
    }

    private fun handleForgetCandidate(item: CandidateItem) {
        val snapshot = inputBuffer
        val codeToRemove = if (item.matchedCode.isNotEmpty()) item.matchedCode else snapshot
        val seq = querySeq.incrementAndGet()

        engineExecutor.execute {
            val eng = nativeEngine
            eng?.removeUserWord(codeToRemove, item.word)
            if (snapshot.isNotEmpty() && snapshot != codeToRemove) {
                eng?.removeUserWord(snapshot, item.word)
            }
            if (snapshot.isNotEmpty()) {
                val res = eng?.query(snapshot, 60)
                mainHandler.post {
                    if (querySeq.get() == seq && inputBuffer == snapshot && !isDestroyed && res != null) {
                        segmentedPinyin = res.segmented.ifEmpty { snapshot }
                        candidates = res.candidates
                    }
                }
            } else {
                val preds = eng?.getPredictions(16).orEmpty()
                mainHandler.post {
                    if (querySeq.get() == seq && inputBuffer.isEmpty() && !isDestroyed) {
                        predictions = preds
                    }
                }
            }
        }
    }

    private fun handleToggleLanguage() {
        val ic = currentInputConnection
        querySeq.incrementAndGet()
        if (isCantoneseMode && inputBuffer.isNotEmpty()) {
            // 切換至英文直通模式時，保留已敲下的原始字母並上屏
            ic?.beginBatchEdit()
            ic?.commitText(inputBuffer, 1)
            ic?.finishComposingText()
            ic?.endBatchEdit()
            inputBuffer = ""
            segmentedPinyin = ""
            candidates = emptyList()
        }
        isCantoneseMode = !isCantoneseMode
        if (!isSpecialFieldOverride) {
            userPreferredCantoneseMode = isCantoneseMode
        }
        if (!isCantoneseMode && isEnSentenceMode) {
            isEnSentenceMode = false
            engineExecutor.execute { nativeEngine?.setEnSentenceMode(false) }
        }
        predictions = emptyList()
        engineExecutor.execute { nativeEngine?.clearContext() }
    }

    private fun handleToggleOutputMode() {
        val newMode = !isWrittenMode
        isWrittenMode = newMode
        engineExecutor.execute {
            nativeEngine?.setOutputMode(newMode)
        }
        if (inputBuffer.isNotEmpty()) {
            refreshCompositionAndCandidates()
        }
    }

    private fun handleToggleEnSentenceMode() {
        val ic = currentInputConnection
        querySeq.incrementAndGet()
        if (inputBuffer.isNotEmpty()) {
            ic?.beginBatchEdit()
            ic?.commitText(inputBuffer, 1)
            ic?.finishComposingText()
            ic?.endBatchEdit()
            inputBuffer = ""
            segmentedPinyin = ""
            candidates = emptyList()
        }
        if (!isCantoneseMode) {
            isCantoneseMode = true
        }
        val newEnMode = !isEnSentenceMode
        isEnSentenceMode = newEnMode
        predictions = emptyList()
        engineExecutor.execute {
            nativeEngine?.setEnSentenceMode(newEnMode)
            nativeEngine?.clearContext()
        }
    }

    private fun handleSwitchToNextIme() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            val switched = switchToNextInputMethod(false)
            if (!switched) {
                handleShowImePicker()
            }
        } else {
            handleShowImePicker()
        }
    }

    private fun handleShowImePicker() {
        val imm = getSystemService(INPUT_METHOD_SERVICE) as? InputMethodManager
        imm?.showInputMethodPicker()
    }

    private fun clearCurrentBuffer() {
        querySeq.incrementAndGet()
        inputBuffer = ""
        segmentedPinyin = ""
        candidates = emptyList()
        predictions = emptyList()
        currentInputConnection?.let { ic ->
            ic.beginBatchEdit()
            ic.setComposingText("", 1)
            ic.finishComposingText()
            ic.endBatchEdit()
        }
        engineExecutor.execute {
            nativeEngine?.clearContext()
        }
    }

    private fun refreshCompositionAndCandidates() {
        val snapshot = inputBuffer
        val seq = querySeq.incrementAndGet()
        if (snapshot.isEmpty()) {
            segmentedPinyin = ""
            candidates = emptyList()
            currentInputConnection?.finishComposingText()
            engineExecutor.execute {
                val preds = nativeEngine?.getPredictions(16).orEmpty()
                mainHandler.post {
                    if (querySeq.get() == seq && inputBuffer.isEmpty() && !isDestroyed) {
                        predictions = preds
                    }
                }
            }
            return
        }

        predictions = emptyList()
        if (segmentedPinyin.isEmpty()) {
            segmentedPinyin = snapshot
        }
        currentInputConnection?.setComposingText(snapshot, 1)

        engineExecutor.execute {
            val res = nativeEngine?.query(snapshot, 60)
                ?: QueryResult(segmented = snapshot, candidates = emptyList())
            mainHandler.post {
                if (querySeq.get() == seq && inputBuffer == snapshot && !isDestroyed) {
                    val formatted = res.segmented.ifEmpty { snapshot }
                    segmentedPinyin = formatted
                    candidates = res.candidates
                    currentInputConnection?.setComposingText(formatted, 1)
                }
            }
        }
    }
}
