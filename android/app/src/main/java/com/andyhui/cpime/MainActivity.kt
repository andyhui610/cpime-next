package com.andyhui.cpime

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.provider.Settings
import android.view.inputmethod.InputMethodManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.FilterChipDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import java.nio.charset.StandardCharsets
import java.util.concurrent.Executors

class MainActivity : ComponentActivity() {
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var isImeEnabled by mutableStateOf(false)
    private var prefs by mutableStateOf(ImePrefs())
    private var dictStatusMessage by mutableStateOf<String?>(null)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        refreshImeEnabledStatus()
        prefs = ImePrefs.load(applicationContext)

        setContent {
            val exportLauncher = rememberLauncherForActivityResult(
                contract = ActivityResultContracts.CreateDocument("text/tab-separated-values"),
            ) { uri ->
                if (uri != null) {
                    exportUserDictToUri(uri)
                }
            }

            val importLauncher = rememberLauncherForActivityResult(
                contract = ActivityResultContracts.OpenDocument(),
            ) { uri ->
                if (uri != null) {
                    importUserDictFromUri(uri)
                }
            }

            MaterialTheme(
                colorScheme = darkColorScheme(
                    primary = Color(0xFF3B82F6),
                    background = Color(0xFF0F172A),
                    surface = Color(0xFF1E293B),
                ),
            ) {
                Surface(
                    modifier = Modifier.fillMaxSize(),
                    color = Color(0xFF0F172A),
                ) {
                    SetupGuideScreen(
                        isImeEnabled = isImeEnabled,
                        prefs = prefs,
                        dictStatusMessage = dictStatusMessage,
                        onUpdatePrefs = { updated ->
                            prefs = updated
                            ImePrefs.save(applicationContext, updated)
                        },
                        onOpenImeSettings = {
                            startActivity(Intent(Settings.ACTION_INPUT_METHOD_SETTINGS))
                        },
                        onShowImePicker = {
                            val imm = getSystemService(INPUT_METHOD_SERVICE) as InputMethodManager
                            imm.showInputMethodPicker()
                        },
                        onExportDict = {
                            exportLauncher.launch("cpime_user_dict.tsv")
                        },
                        onImportDict = {
                            importLauncher.launch(arrayOf("text/*", "*/*"))
                        },
                    )
                }
            }
        }
    }

    override fun onResume() {
        super.onResume()
        refreshImeEnabledStatus()
        prefs = ImePrefs.load(applicationContext)
    }

    override fun onDestroy() {
        ioExecutor.shutdown()
        super.onDestroy()
    }

    private fun refreshImeEnabledStatus() {
        val imm = getSystemService(INPUT_METHOD_SERVICE) as InputMethodManager
        isImeEnabled = imm.enabledInputMethodList.any { it.packageName == packageName }
    }

    private fun exportUserDictToUri(uri: Uri) {
        dictStatusMessage = "正在匯出個人詞庫..."
        ioExecutor.execute {
            val status = try {
                val paths = AssetHelper.ensureDatabasesReady(applicationContext)
                val engine = NativeEngine.create(paths.sysDbPath, paths.userDbPath)
                    ?: throw IllegalStateException("無法開啟詞庫引擎")
                val tsv = try {
                    engine.exportUserDict()
                } finally {
                    engine.close()
                }
                contentResolver.openOutputStream(uri)?.use { out ->
                    out.write(tsv.toByteArray(StandardCharsets.UTF_8))
                } ?: throw IllegalStateException("無法開啟輸出檔案")
                val lineCount = tsv.lineSequence().count { it.isNotBlank() && !it.startsWith("#") }
                "已成功匯出 $lineCount 筆個人詞庫記錄 ✓"
            } catch (e: Exception) {
                "匯出失敗：${e.message ?: "未知錯誤"}"
            }
            runOnUiThread {
                dictStatusMessage = status
            }
        }
    }

    private fun importUserDictFromUri(uri: Uri) {
        dictStatusMessage = "正在匯入個人詞庫..."
        ioExecutor.execute {
            val status = try {
                val tsv = contentResolver.openInputStream(uri)?.use { input ->
                    input.readBytes().toString(StandardCharsets.UTF_8)
                } ?: throw IllegalStateException("無法讀取選取檔案")
                val paths = AssetHelper.ensureDatabasesReady(applicationContext)
                val engine = NativeEngine.create(paths.sysDbPath, paths.userDbPath)
                    ?: throw IllegalStateException("無法開啟詞庫引擎")
                val imported = try {
                    engine.importUserDict(tsv)
                } finally {
                    engine.close()
                }
                "已成功匯入 $imported 筆個人詞彙 ✓"
            } catch (e: Exception) {
                "匯入失敗：${e.message ?: "未知錯誤"}"
            }
            runOnUiThread {
                dictStatusMessage = status
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun SetupGuideScreen(
    isImeEnabled: Boolean,
    prefs: ImePrefs,
    dictStatusMessage: String?,
    onUpdatePrefs: (ImePrefs) -> Unit,
    onOpenImeSettings: () -> Unit,
    onShowImePicker: () -> Unit,
    onExportDict: () -> Unit,
    onImportDict: () -> Unit,
) {
    var testText by remember { mutableStateOf("") }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(Color(0xFF0F172A))
            .verticalScroll(rememberScrollState())
            .padding(20.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        Spacer(modifier = Modifier.height(8.dp))

        Text(
            text = "CPIME-Next 廣東話輸入法",
            color = Color(0xFFF8FAFC),
            fontSize = 24.sp,
            fontWeight = FontWeight.Bold,
        )
        Text(
            text = "多制式粵拼（標準／教院／耶魯／劉錫祥）‧ 懶音容錯 ‧ 打英文直出中文 ‧ 長句連打與口語／書面語即時切換",
            color = Color(0xFF94A3B8),
            fontSize = 13.sp,
            lineHeight = 19.sp,
        )

        Card(
            colors = CardDefaults.cardColors(containerColor = Color(0xFF1E293B)),
            shape = RoundedCornerShape(12.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(
                modifier = Modifier.padding(16.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = "啟用狀態",
                        color = Color(0xFFCBD5E1),
                        fontSize = 14.sp,
                        fontWeight = FontWeight.Medium,
                    )
                    Text(
                        text = if (isImeEnabled) "已於系統啟用 ✓" else "尚未啟用",
                        color = if (isImeEnabled) Color(0xFF34D399) else Color(0xFFFBBF24),
                        fontSize = 14.sp,
                        fontWeight = FontWeight.Bold,
                    )
                }

                Button(
                    onClick = onOpenImeSettings,
                    modifier = Modifier.fillMaxWidth(),
                    shape = RoundedCornerShape(10.dp),
                    colors = ButtonDefaults.buttonColors(containerColor = Color(0xFF2563EB)),
                ) {
                    Text(
                        text = "1. 前往系統設定啟用 CPIME-Next 鍵盤",
                        color = Color.White,
                        fontSize = 15.sp,
                        modifier = Modifier.padding(vertical = 4.dp),
                    )
                }

                OutlinedButton(
                    onClick = onShowImePicker,
                    modifier = Modifier.fillMaxWidth(),
                    shape = RoundedCornerShape(10.dp),
                ) {
                    Text(
                        text = "2. 切換目前輸入法為 CPIME-Next",
                        color = Color(0xFF93C5FD),
                        fontSize = 15.sp,
                        modifier = Modifier.padding(vertical = 4.dp),
                    )
                }
            }
        }

        // 鍵盤體驗與模糊音設定
        Card(
            colors = CardDefaults.cardColors(containerColor = Color(0xFF1E293B)),
            shape = RoundedCornerShape(12.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(
                modifier = Modifier.padding(16.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Text(
                    text = "鍵盤手感與模糊音設定",
                    color = Color(0xFFE2E8F0),
                    fontSize = 16.sp,
                    fontWeight = FontWeight.SemiBold,
                )

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = "按鍵震動回饋",
                            color = Color(0xFFF8FAFC),
                            fontSize = 14.sp,
                            fontWeight = FontWeight.Medium,
                        )
                        Text(
                            text = "開啟後按下按鍵與滑動游標提供即時觸感回饋",
                            color = Color(0xFF94A3B8),
                            fontSize = 12.sp,
                        )
                    }
                    Switch(
                        checked = prefs.hapticsEnabled,
                        onCheckedChange = { onUpdatePrefs(prefs.copy(hapticsEnabled = it)) },
                        colors = SwitchDefaults.colors(checkedTrackColor = Color(0xFF2563EB)),
                    )
                }

                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Text(
                        text = "鍵盤按鍵高度",
                        color = Color(0xFFF8FAFC),
                        fontSize = 14.sp,
                        fontWeight = FontWeight.Medium,
                    )
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        val heightOptions = listOf(
                            0.90f to "緊湊",
                            1.00f to "標準",
                            1.12f to "舒適",
                        )
                        heightOptions.forEach { (scale, label) ->
                            val selected = kotlin.math.abs(prefs.heightScale - scale) < 0.03f
                            FilterChip(
                                selected = selected,
                                onClick = { onUpdatePrefs(prefs.copy(heightScale = scale)) },
                                label = { Text(label) },
                                colors = FilterChipDefaults.filterChipColors(
                                    selectedContainerColor = Color(0xFF2563EB),
                                    selectedLabelColor = Color.White,
                                ),
                            )
                        }
                    }
                }

                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Text(
                        text = "懶音／模糊音容錯開關",
                        color = Color(0xFFF8FAFC),
                        fontSize = 14.sp,
                        fontWeight = FontWeight.Medium,
                    )
                    FlowRow(
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        val fuzzyItems = listOf(
                            Triple("n ↔ l 聲母", prefs.fuzzyNL) { v: Boolean -> prefs.copy(fuzzyNL = v) },
                            Triple("ng ↔ 零聲母", prefs.fuzzyNgZero) { v: Boolean -> prefs.copy(fuzzyNgZero = v) },
                            Triple("gw ↔ g", prefs.fuzzyGwG) { v: Boolean -> prefs.copy(fuzzyGwG = v) },
                            Triple("kw ↔ k", prefs.fuzzyKwK) { v: Boolean -> prefs.copy(fuzzyKwK = v) },
                            Triple("-n ↔ -ng", prefs.fuzzyNNg) { v: Boolean -> prefs.copy(fuzzyNNg = v) },
                            Triple("-t ↔ -k", prefs.fuzzyTK) { v: Boolean -> prefs.copy(fuzzyTK = v) },
                        )
                        fuzzyItems.forEach { (label, enabled, updater) ->
                            FilterChip(
                                selected = enabled,
                                onClick = { onUpdatePrefs(updater(!enabled)) },
                                label = { Text(label, fontSize = 12.sp) },
                                colors = FilterChipDefaults.filterChipColors(
                                    selectedContainerColor = Color(0xFF059669),
                                    selectedLabelColor = Color.White,
                                ),
                            )
                        }
                    }
                }
            }
        }

        // 個人詞庫備份與還原
        Card(
            colors = CardDefaults.cardColors(containerColor = Color(0xFF1E293B)),
            shape = RoundedCornerShape(12.dp),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Column(
                modifier = Modifier.padding(16.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Text(
                    text = "個人學習詞庫備份與還原 (TSV)",
                    color = Color(0xFFE2E8F0),
                    fontSize = 16.sp,
                    fontWeight = FontWeight.SemiBold,
                )
                Text(
                    text = "匯出或還原您的個人自造詞與選字詞頻記錄（純文字 TSV 格式，可與電腦版互通）。",
                    color = Color(0xFF94A3B8),
                    fontSize = 12.sp,
                )
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    OutlinedButton(
                        onClick = onExportDict,
                        modifier = Modifier.weight(1f),
                        shape = RoundedCornerShape(10.dp),
                    ) {
                        Text("匯出 TSV", color = Color(0xFF93C5FD))
                    }
                    OutlinedButton(
                        onClick = onImportDict,
                        modifier = Modifier.weight(1f),
                        shape = RoundedCornerShape(10.dp),
                    ) {
                        Text("匯入 TSV", color = Color(0xFF34D399))
                    }
                }
                if (!dictStatusMessage.isNullOrBlank()) {
                    Text(
                        text = dictStatusMessage,
                        color = Color(0xFFFBBF24),
                        fontSize = 12.sp,
                    )
                }
            }
        }

        Text(
            text = "即時試打測試區",
            color = Color(0xFFE2E8F0),
            fontSize = 16.sp,
            fontWeight = FontWeight.SemiBold,
        )

        OutlinedTextField(
            value = testText,
            onValueChange = { testText = it },
            modifier = Modifier
                .fillMaxWidth()
                .height(150.dp),
            placeholder = {
                Text(
                    text = "點此測試打字：試下打 nh（你好）、sun（新/太陽）、lift（𨋢）、ngogamjatheoihoenggong（長句連打）...",
                    color = Color(0xFF64748B),
                    fontSize = 14.sp,
                )
            },
            colors = OutlinedTextFieldDefaults.colors(
                focusedTextColor = Color(0xFFF8FAFC),
                unfocusedTextColor = Color(0xFFF8FAFC),
                focusedBorderColor = Color(0xFF3B82F6),
                unfocusedBorderColor = Color(0xFF334155),
                focusedContainerColor = Color(0xFF1E293B),
                unfocusedContainerColor = Color(0xFF1E293B),
            ),
            shape = RoundedCornerShape(12.dp),
        )
    }
}
