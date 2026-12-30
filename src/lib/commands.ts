// src/lib/commands.ts
// 类型安全的 Tauri invoke 封装层

import { invoke } from "@tauri-apps/api/core";

// ---- 共享类型 ----

export interface TranslationResult {
  source_text: string;
  translated_text: string;
  detected_source_lang: string;
  target_lang: string;
  provider: string;
  duration_ms: number;
  truncated: boolean;
}

export interface ProviderInfo {
  id: string;
  name: string;
  requires_api_key: boolean;
  is_available: boolean;
}

export interface TranslationRecord {
  id: string;
  source_text: string;
  translated_text: string;
  source_lang: string;
  target_lang: string;
  provider: string;
  created_at: number;
  duration_ms: number | null;
  is_starred: boolean;
  /** 请求来源："clipboard"（自动触发）| "manual"（手动发起）；v7 前的历史统一为 clipboard */
  source: "clipboard" | "manual";
}

export interface StatsResult {
  total_records: number;
  total_chars: number;
  by_provider: Record<string, number>;
  last_7_days: number;
  last_30_days: number;
  last_24h: number;
  /** 逐日计数，升序，末位是今天（部分）；覆盖范围由查询参数决定（getStats 的 days / getStatsRange 的区间）。date_ms 为本地时区当日 0 点 */
  daily: Array<{ date_ms: number; count: number; chars: number }>;
}

export interface AppConfig {
  target_lang: string;
  provider: string;
  // 翻译源凭证（前端收到已脱敏）
  deepl_api_key: string;
  tencent_secret_id: string;
  tencent_secret_key: string;
  baidu_app_id: string;
  baidu_secret_key: string;
  youdao_app_key: string;
  youdao_app_secret: string;
  auto_start: boolean;
  history_limit: number;
  theme: string;
  fallback_enabled: boolean;
  onboarding_completed: boolean;
  clipboard_monitor_enabled: boolean;
  /** 剪贴板敏感内容过滤（默认开启；关闭后疑似凭证不再被本地拦截） */
  sensitive_filter_enabled: boolean;
  /** 应用内「减少透明效果」开关。与系统偏好媒体查询是叠加关系 */
  reduce_transparency: boolean;
  /** 历史导出的默认保存目录；空串 = 每次导出弹原生保存对话框 */
  export_dir: string;
  /** 本地翻译缓存开关（默认开启；关闭只暂停读写，已有条目保留） */
  cache_enabled: boolean;
  /** 全局快捷键加速键（空串 = 禁用该动作） */
  hotkey_translate_clipboard: string;
  hotkey_open_manual: string;
  hotkey_toggle_monitor: string;
  hotkey_toggle_popup: string;
  hotkey_retranslate_last: string;
  /** 术语表总开关（按语言对管理；只对支持原生 glossary 的 Provider 生效） */
  glossary_enabled: boolean;
  /** 百度：使用控制台「我的术语库」（needIntervene=1） */
  baidu_use_term_base: boolean;
  /** 有道：控制台术语表 ID（vocabId，空串 = 不使用） */
  youdao_vocab_id: string;
  /** 腾讯云：控制台术语库 ID 列表（逗号分隔，TermRepoIDList；空串 = 不使用） */
  tencent_term_repo_ids: string;
  /** 翻译风格：natural（默认）/ formal / informal。
   *  只有 DeepL 原生支持且仅部分目标语言生效；其余翻译源忽略。 */
  translation_style: string;
}

/** 单个全局快捷键的注册状态（Rust `system::hotkeys::HotkeyStatus`） */
export interface HotkeyStatus {
  action: string;
  label: string;
  /** 配置里保存的值（空串 = 已禁用） */
  configured: string;
  /** 当前真正注册成功的值；注册失败时保留旧值 */
  active: string | null;
  /** 最近一次注册失败的原因（如被其他应用占用） */
  error: string | null;
}

export interface HistoryQuery {
  search?: string;
  limit: number;
  offset: number;
  starred_only?: boolean;
  /** 按来源类型过滤："clipboard" | "manual"；缺省 = 不过滤 */
  source_type?: "clipboard" | "manual";
  /** 按「源语言→目标语言」对过滤，格式 "en→zh"；缺省 = 不过滤 */
  language_pair?: string;
  /** 按翻译源过滤（provider id）；缺省 = 不过滤 */
  provider?: string;
}

export interface AppError {
  code: string;
  message: string;
}

/** 翻译源运行时状态（计划第 28/50 节：设置页据此显示七态状态词表） */
export interface ProviderStatus {
  id: string;
  name: string;
  requires_api_key: boolean;
  is_available: boolean;
  /** "healthy" | "degraded" | "open" | "half_open" | "unknown"（snake_case，后端 to_snake_case 下发） */
  health_state: string;
  /** 最近一次错误类别："transient" | "rate_limit" | "auth" | "quota" | "permanent" | "same_language" | null */
  last_error_class: string | null;
}

export async function getProviderStatus(): Promise<ProviderStatus[]> {
  return invoke("get_provider_status");
}

/** 运行时状态快照（计划第 4 节：UI 读它，而不是自己推测） */
export interface RuntimeComponentHealth {
  /** "healthy" | "degraded" | "recovering" | "disabled"（snake_case） */
  state: string;
  last_error_code: string | null;
  last_error_at_ms: number | null;
  last_recovery_at_ms: number | null;
}

/** 本地诊断计数（计划第 33 节）：仅供设置面板展示，不上传 */
export interface RuntimeDiagnostics {
  uptime_ms: number;
  clipboard_restart_count: number;
  translation_success_count: number;
  translation_failure_count: number;
  fallback_count: number;
  /** 回声守卫拦下「译文=原文」的次数 */
  echo_count: number;
  /** 敏感内容过滤拦下自动翻译的次数（原文不记录） */
  clipboard_filtered_count: number;
  /** 持久化队列满导致历史/缓存写入被丢弃的次数 */
  persistence_dropped_count: number;
}

export async function getRuntimeDiagnostics(): Promise<RuntimeDiagnostics> {
  return invoke("get_runtime_diagnostics");
}

export interface RuntimeStatusSnapshot {
  overall: string; // "healthy" | "degraded" | "recovering"（Rust RuntimeHealth 带 serde rename_all = "snake_case"）
  uptime_ms: number;
  clipboard: RuntimeComponentHealth;
  network: RuntimeComponentHealth;
  popup: RuntimeComponentHealth;
  storage: RuntimeComponentHealth;
}

export async function getRuntimeStatus(): Promise<RuntimeStatusSnapshot> {
  return invoke("get_runtime_status");
}

/** 订阅运行时状态变化（后端有指纹去重，只在状态真正变化时推送） */
export async function onRuntimeStatusChanged(
  handler: (snapshot: RuntimeStatusSnapshot) => void
): Promise<() => void> {
  const { listen } = await import("@tauri-apps/api/event");
  return listen<RuntimeStatusSnapshot>("runtime-status-changed", (e) =>
    handler(e.payload)
  );
}

export async function validateProvider(providerId: string): Promise<boolean> {
  return invoke("validate_provider", { providerId });
}

/** 用候选凭证临时验证翻译源（不写配置、不改默认源），用于首次向导。 */
export async function validateProviderWithCredentials(
  providerId: string,
  credentials: Record<string, string>
): Promise<boolean> {
  return invoke("validate_provider_with_credentials", { providerId, credentials });
}

/**
 * 手动覆盖敏感过滤：翻译最近一条被拦截的剪贴板内容。
 *
 * 只能消费后端暂存的那一条（不接受文本参数）—— 前端无法借此把任意
 * 内容塞进翻译链路。返回 false 表示没有待覆盖的内容。
 */
export async function translateFilteredText(): Promise<boolean> {
  return invoke("translate_filtered_text");
}

/** 通知所有窗口同步移除带指定业务 key 的 Toast（前端无 allow-emit 权限，由后端广播） */
export async function dismissToast(key: string): Promise<void> {
  return invoke("dismiss_toast", { key });
}

// ---- 配置 Commands ----

export async function getConfig(): Promise<AppConfig> {
  return invoke("get_config");
}

/** 启动时是否有凭证因机器密钥变化/损坏而无法解密（需用户重新输入）。 */
export async function getCredentialRecoveryNeeded(): Promise<boolean> {
  return invoke("get_credential_recovery_needed");
}

export async function setConfigBatch(
  updates: [string, string][]
): Promise<void> {
  return invoke("set_config_batch", { updates });
}

/** 显式清除指定翻译源的全部已存密钥（不影响其它翻译源凭证与加密格式）。 */
export async function clearProviderCredentials(
  providerId: string
): Promise<void> {
  return invoke("clear_provider_credentials", { providerId });
}

/**
 * 手动触发翻译（计划 Task 09）：与剪贴板路径共用同一翻译引擎、
 * 同一落盘管道；历史记录来源标为 manual。结果直接返回，不经事件。
 */
/** 手动翻译（计划 Task 09/10）。
 *  `sourceLang` 省略 = 自动检测；显式源语言是 DeepL 术语表生效的前提。
 *  `force` = 用户已确认敏感内容拦截提示后放行（后端过滤仍先执行）。
 *  `noHistory` = 本次不写入历史与缓存、不覆盖「上一次翻译」，离线回退仅只读查缓存。 */
export async function translateText(
  text: string,
  targetLang?: string,
  sourceLang?: string,
  force?: boolean,
  noHistory?: boolean
): Promise<TranslationResult> {
  return invoke("translate_text", { text, targetLang, sourceLang, force, noHistory });
}

// ---- 历史 Commands ----

export async function queryHistory(
  params: HistoryQuery
): Promise<TranslationRecord[]> {
  return invoke("query_history", { params });
}

export async function countHistory(
  search?: string,
  starredOnly?: boolean,
  sourceType?: "clipboard" | "manual",
  languagePair?: string,
  provider?: string
): Promise<number> {
  return invoke("count_history", {
    search,
    starredOnly,
    sourceType,
    languagePair,
    provider,
  });
}

/** 历史筛选下拉的可选项（库内实际出现过的语言对与翻译源） */
export interface HistoryFilterOptions {
  language_pairs: string[];
  providers: string[];
}

export async function getHistoryFilterOptions(): Promise<HistoryFilterOptions> {
  return invoke("get_history_filter_options");
}

export async function clearHistory(): Promise<void> {
  return invoke("clear_history");
}

/**
 * 清空翻译缓存，返回删除的条数。
 *
 * 与「清空历史」互相独立 —— 缓存条目含原文与译文，用户必须能单独
 * 清除它而不动历史记录。
 */
export async function clearTranslationCache(): Promise<number> {
  return invoke("clear_translation_cache");
}

export async function deleteHistoryRecord(id: string): Promise<void> {
  return invoke("delete_history_record", { id });
}

export async function toggleStarRecord(id: string): Promise<boolean> {
  return invoke("toggle_star_record", { id });
}

/**
 * 导出历史记录为 JSON 字符串。
 * 传入筛选条件（`search` / `starred_only` / `source_type` / `language_pair` / `provider`）
 * 时按当前筛选导出全部匹配记录（不受分页限制）；不传参数导出全库。
 */
export async function exportHistory(
  filters?: Omit<HistoryQuery, "limit" | "offset">
): Promise<string> {
  if (!filters) return invoke("export_history");
  return invoke("export_history", { params: { ...filters, limit: 0, offset: 0 } });
}

/**
 * 把导出内容写入文件。
 *
 * 后端按 `export_dir` 配置解析路径：已设置则直接写入（同名自动加时间戳，
 * 不覆盖），未设置则弹原生保存对话框。返回写入的完整路径（展示在成功
 * toast 里）；`null` = 用户取消了保存对话框。
 */
export async function exportHistoryToFile(
  fileName: string,
  contents: string
): Promise<string | null> {
  return invoke("export_history_to_file", { fileName, contents });
}

/** 弹原生目录选择器，返回所选目录（null = 用户取消）。设置导出默认位置用 */
export async function chooseExportDir(): Promise<string | null> {
  return invoke("choose_export_dir");
}

/** 使用统计（days：逐日趋势天数，1..=90，缺省 7；汇总卡恒为全量口径） */
export async function getStats(days?: number): Promise<StatsResult> {
  return invoke("get_stats", { days: days ?? null });
}

/** 自定义区间统计（两端均含其所在本地日；区间跨度上限 90 天） */
export async function getStatsRange(
  startMs: number,
  endMs: number
): Promise<StatsResult> {
  return invoke("get_stats_range", { startMs, endMs });
}

// ---- 系统 Commands ----

export async function copyToClipboard(text: string): Promise<void> {
  return invoke("copy_to_clipboard", { text });
}

export async function hidePopup(): Promise<void> {
  return invoke("hide_popup");
}

/**
 * 用户点击浮窗后把它转为可交互。
 *
 * 浮窗默认是非激活窗口（`focusable(false)`）：显示时不抢焦点，代价是
 * 也收不到键盘事件 —— Esc / 空格 / Enter 全部失效。只有用户真的点了它，
 * 后端才会把窗口设为可激活并聚焦，这批快捷键随之恢复。
 */
export async function activatePopup(): Promise<void> {
  return invoke("activate_popup");
}

/** 拖拽结束后上报窗口位置：下次翻译沿用它而不是跟随光标 */
export async function rememberPopupPosition(): Promise<void> {
  return invoke("remember_popup_position_now");
}

/** 清除位置记忆，恢复「跟随光标」的默认定位 */
export async function resetPopupPosition(): Promise<void> {
  return invoke("reset_popup_position");
}

/**
 * 让浮窗的系统级材质跟随应用主题明暗。
 *
 * DWM 的 Acrylic backdrop 跟随系统主题而非应用主题；应用深色 + 系统浅色
 * 时浮窗背后是一块浅色亚克力。前端在 `.dark` class 变化时调用
 * （与 CSS 主题单一来源对齐）。
 *
 * `followSystem` 告诉后端"当前主题偏好是不是 system"。macOS 侧据此决定
 * 是清空窗口 appearance（让原生材质跟随系统、并保持 webview 的
 * prefers-color-scheme 可被系统变化刷新），还是钉死成 Aqua / DarkAqua。
 * 若在 system 档位也钉死 appearance，浮窗自己的 matchMedia 会永远读到
 * 旧值，等于自断"跟随系统"的检测链路。
 */
export async function setPopupTheme(
  dark: boolean,
  followSystem: boolean
): Promise<void> {
  return invoke("set_popup_theme", { dark, followSystem });
}

/**
 * 用户开启「降低透明度」时清空浮窗的 OS 原生材质，关闭时重新施加。
 *
 * 只改 CSS 压不住窗口背后的 Acrylic / Liquid Glass —— 那层由系统合成，
 * 边缘反光与亮度调制照旧。`enhanced = true` 表示需要更实的外观
 * （即 prefers-reduced-transparency: reduce 生效）。
 */
export async function setPopupTransparency(enhanced: boolean): Promise<void> {
  return invoke("set_popup_transparency", { enhanced });
}

/** 浮窗材质原生请求在 API 层的状态（`api_accepted` / `requested` 仅代表原生请求已被接受，非视觉验收结论） */
export type PopupMaterialStatus =
  | "api_accepted"
  | "requested"
  | "unsupported"
  | "failed"
  | "disabled_by_user"
  | "fallback";

export interface PopupMaterialReport {
  platform: string;
  os_version: string;
  material: string;
  status: PopupMaterialStatus;
  native_api_code: string | null;
  diagnostic_code: string | null;
  dark: boolean;
  follow_system: boolean;
  reduced_transparency: boolean;
  native_supported: boolean;
}

/** 查询浮窗当前原生材质报告（后端 window_effects 适配层快照，幂等只读） */
export async function getPopupMaterialStatus(): Promise<PopupMaterialReport | null> {
  return invoke<PopupMaterialReport | null>("get_popup_material_status");
}

export async function resizePopup(width: number, height: number): Promise<void> {
  return invoke("resize_popup", { width, height });
}

/// 浮窗尺寸契约（后端 popup_geometry 为唯一来源，C3）
export interface PopupGeometry {
  width_normal: number;
  width_wide: number;
  height_collapsed: number;
  height_loading: number;
  min_width: number;
  max_width: number;
  min_height: number;
  max_height: number;
}

export async function getPopupGeometry(): Promise<PopupGeometry> {
  return invoke("get_popup_geometry");
}

// ---- 开机自启动 ----

export async function getAutostart(): Promise<boolean> {
  return invoke("get_autostart");
}

// ---- 应用信息 ----

/** 当前应用版本号（tauri.conf.json 的 version） */
export async function getAppVersion(): Promise<string> {
  return invoke("get_app_version");
}

// ---- 全局快捷键 ----

/** 各动作的快捷键注册状态（配置值 / 实际生效值 / 失败原因） */
export async function getHotkeyStatus(): Promise<HotkeyStatus[]> {
  return invoke("get_hotkey_status");
}

// ---- 术语表（按语言对管理，计划 Task 10） ----

export interface GlossaryEntry {
  id: number;
  source_lang: string;
  target_lang: string;
  source_term: string;
  target_term: string;
  note: string;
  case_sensitive: boolean;
  created_at: number;
  updated_at: number;
}

export interface GlossaryEntryInput {
  source_lang: string;
  target_lang: string;
  source_term: string;
  target_term: string;
  note?: string;
  case_sensitive?: boolean;
}

export async function listGlossaryEntries(
  sourceLang: string,
  targetLang: string
): Promise<GlossaryEntry[]> {
  return invoke("list_glossary_entries", { sourceLang, targetLang });
}

export async function createGlossaryEntry(
  input: GlossaryEntryInput
): Promise<GlossaryEntry> {
  return invoke("create_glossary_entry", { input });
}

export async function updateGlossaryEntry(
  id: number,
  input: GlossaryEntryInput
): Promise<GlossaryEntry> {
  return invoke("update_glossary_entry", { id, input });
}

export async function deleteGlossaryEntry(id: number): Promise<boolean> {
  return invoke("delete_glossary_entry", { id });
}

export async function clearGlossary(
  sourceLang: string,
  targetLang: string
): Promise<number> {
  return invoke("clear_glossary", { sourceLang, targetLang });
}

/** 导入 JSON/CSV：替换当前语言对的条目（整批校验通过才落库） */
export async function importGlossaryJson(
  sourceLang: string,
  targetLang: string,
  content: string
): Promise<number> {
  return invoke("import_glossary_json", { sourceLang, targetLang, content });
}

export async function importGlossaryCsv(
  sourceLang: string,
  targetLang: string,
  content: string
): Promise<number> {
  return invoke("import_glossary_csv", { sourceLang, targetLang, content });
}

export async function exportGlossaryJson(
  sourceLang: string,
  targetLang: string
): Promise<string> {
  return invoke("export_glossary_json", { sourceLang, targetLang });
}

export async function exportGlossaryCsv(
  sourceLang: string,
  targetLang: string
): Promise<string> {
  return invoke("export_glossary_csv", { sourceLang, targetLang });
}

// ---- 系统浏览器打开链接 ----

export async function openUrl(url: string): Promise<void> {
  return invoke("open_url", { url });
}

/** 打开设置窗口（tab: "provider" 直达翻译源配置页） */
export async function openSettingsWindow(tab?: "provider" | "general"): Promise<void> {
  return invoke("open_settings_window", { tab: tab ?? null });
}

// ---- 剪贴板监控开关 ----

export async function setClipboardMonitorEnabled(enabled: boolean): Promise<void> {
  return invoke("set_clipboard_monitor_enabled", { enabled });
}

// ---- 引导向导 ----

export async function checkOnboarding(): Promise<boolean> {
  return invoke("check_onboarding");
}

export async function completeOnboarding(): Promise<void> {
  return invoke("complete_onboarding");
}

export async function openOnboardingWindow(): Promise<void> {
  return invoke("open_onboarding_window");
}

// ---- 文稿翻译 ----

/** 结构保留等级（与 Rust `StructurePreservation` 的 snake_case 序列化一致）。 */
export type StructurePreservation = "structure_preserved" | "partial" | "text_only";

/** 导入/导出阶段确定的已知限制与版式风险。 */
export interface DocumentWarning {
  code: string;
  message: string;
  part?: string;
}

/** 导入结果：前端据此展示文件卡片、结构保留能力与输出格式。 */
export interface ImportedDocumentInfo {
  job_id: string;
  file_name: string;
  format: string;
  page_count: number | null;
  total_segments: number;
  translatable_segments: number;
  total_chars: number;
  /** 是否只能导出纯文本（不保留原格式的文档类型） */
  lossy: boolean;
  /** 后端控制的导出扩展名（不含点） */
  export_extension: string;
  /** 结构保留等级 */
  structure_preservation: StructurePreservation;
  /** 是否支持同格式结构保留导出 */
  supports_same_format_export: boolean;
  /** 已知版式风险与限制提示 */
  warnings: DocumentWarning[];
  /** 适配器补充说明（如源编码） */
  notes: string[];
}

export interface DocumentProviderCount {
  provider: string;
  count: number;
}

export interface DocumentErrorReasonCount {
  code: string;
  count: number;
}

/** 任务进度快照。`revision` 单调递增，用于丢弃过时事件。 */
export interface DocumentJobSnapshot {
  job_id: string;
  revision: number;
  state: "pending" | "running" | "paused" | "completed" | "partial" | "cancelled" | "failed";
  total: number;
  translatable: number;
  done: number;
  failed: number;
  progress: number;
  /** 当前正在推进的自动分组序号（1-based；纯保留任务为 0） */
  group_index: number;
  /** 自动分组总数（每组最多 2,000 个可翻译段） */
  group_count: number;
  /** 当前分组的可翻译段总数 */
  group_size: number;
  /** 当前分组已送翻处理的段数 */
  group_processed: number;
  /** 当前分组处理进度（0..=100） */
  group_progress: number;
  file_name: string;
  target_lang: string;
  /** 结构保留格式标识（纯文本任务为 null） */
  format: string | null;
  /** 后端控制的导出扩展名（不含点） */
  export_extension: string | null;
  structure_preservation: StructurePreservation | null;
  supports_same_format_export: boolean;
  warnings: DocumentWarning[];
  /** 全文字符数（挂载恢复卡片时展示真实字符数） */
  total_chars: number;
  /** 页数（PDF 等有页数概念的格式；其余为 null） */
  page_count: number | null;
  /** 本次任务参照的主力翻译源 id（未运行过为 null） */
  primary_provider: string | null;
  /** 已完成段按来源分布（`cache` = 本地缓存回退，`none` = 无需翻译） */
  providers: DocumentProviderCount[];
  /** 失败段按错误码聚合 */
  error_reasons: DocumentErrorReasonCount[];
}

export interface DocumentSegmentView {
  index: number;
  status: "pending" | "running" | "done" | "failed" | "preserved";
  source_text: string;
  translated_text: string | null;
  error_code: string | null;
  /** 实际提供译文/原文的来源 id（`cache` = 本地缓存，`none` = 无需翻译） */
  provider?: string | null;
}

/** 弹原生文件选择器（前端没有 dialog 插件，必须由后端发起）。 */
export async function pickDocumentFile(): Promise<string | null> {
  return invoke("pick_document_file");
}

/** 从系统对话框/拖放得到的绝对路径导入文档并建任务。 */
export async function importDocumentFromPath(
  path: string,
  targetLang?: string,
  sourceLang?: string
): Promise<ImportedDocumentInfo> {
  return invoke("import_document_from_path", { path, targetLang, sourceLang });
}

/** 用纯文本建任务（长文本路径，不受单次 5000 字符限制）。 */
export async function createTextDocumentJob(
  text: string,
  targetLang?: string,
  sourceLang?: string
): Promise<ImportedDocumentInfo> {
  return invoke("create_text_document_job", { text, targetLang, sourceLang });
}

export async function startDocumentJob(jobId: string): Promise<void> {
  return invoke("start_document_job", { jobId });
}

/** 用户显式放行文稿中的敏感内容（后端一次性凭证，5 分钟时效）。 */
export async function allowDocumentSensitive(jobId: string): Promise<boolean> {
  return invoke("allow_document_sensitive", { jobId });
}

export async function pauseDocumentJob(jobId: string): Promise<boolean> {
  return invoke("pause_document_job", { jobId });
}

export async function resumeDocumentJob(jobId: string): Promise<void> {
  return invoke("resume_document_job", { jobId });
}

export async function cancelDocumentJob(jobId: string): Promise<void> {
  return invoke("cancel_document_job", { jobId });
}

export async function retryDocumentJob(jobId: string): Promise<boolean> {
  return invoke("retry_document_job", { jobId });
}

export async function getDocumentJob(jobId: string): Promise<DocumentJobSnapshot> {
  return invoke("get_document_job", { jobId });
}

export async function listDocumentJobs(): Promise<DocumentJobSnapshot[]> {
  return invoke("list_document_jobs");
}

export async function discardDocumentJob(jobId: string): Promise<boolean> {
  return invoke("discard_document_job", { jobId });
}

/**
 * 取分段视图。传 offset/limit 时分页拉取（index 仍为全局分段序号）；
 * 不传时返回全部（仅用于用户主动点击“复制全部”等一次性动作）。
 */
export async function getDocumentSegments(
  jobId: string,
  offset?: number,
  limit?: number
): Promise<DocumentSegmentView[]> {
  const params: Record<string, unknown> = { jobId };
  if (offset !== undefined) params.offset = offset;
  if (limit !== undefined) params.limit = limit;
  return invoke("get_document_segments", params);
}

export async function renderDocumentExport(jobId: string): Promise<string> {
  return invoke("render_document_export", { jobId });
}

export async function exportDocumentToFile(
  jobId: string,
  fileName: string
): Promise<string | null> {
  return invoke("export_document_to_file", { jobId, fileName });
}

// ---- 窗口入口 ----

/** 打开翻译工作区（贴右边缘的 manual 窗口）。 */
export async function openManualWindow(): Promise<void> {
  return invoke("open_manual_window");
}
