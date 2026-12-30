// src/windows/manual/ManualTranslateWindow.tsx
// 翻译工作区（`#manual` 路由）：贴右边缘的输入型面板。
//
// 两条路径：
//   1. 快速文本 —— 输入/粘贴后直接翻译，走 translate_text（单次 5000 字符）；
//      超出上限时改用文稿任务（分段），因此长文本也能翻。
//   2. 文稿 —— 从本机文件导入，逐段翻译，可暂停/继续/取消/重试，导出译文。
//
// 与剪贴板路径的关系：共用翻译引擎、术语表与缓存，但不共用浮窗与代际
// 闸门 —— 工作区是输入型窗口，不是被动浮窗。
//
// 隐私：文稿全文只留在后端内存（任务管理器），不写历史、不写日志。
// 用户要保存译文必须显式导出。
//
// 布局约定：根是 `h-full` 的纵向 flex；`header` / `footer` 固定，
// `main` 是唯一的滚动容器（scroll-stable：预留滚动条槽，切模式不抖动）。
// 文本模式下书写区 `flex-1` 吃掉全部剩余高度，结果卡片跟在下方。
// 文稿模式下文件卡片与任务操作 sticky 在 main 顶部（滚动长译文时进度、
// 暂停/取消/导出与状态徽标始终可达），译文列表随 main 一起滚动。

import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import {
  translateText,
  pickDocumentFile,
  importDocumentFromPath,
  createTextDocumentJob,
  startDocumentJob,
  pauseDocumentJob,
  resumeDocumentJob,
  cancelDocumentJob,
  retryDocumentJob,
  allowDocumentSensitive,
  getDocumentJob,
  getDocumentSegments,
  listDocumentJobs,
  discardDocumentJob,
  exportDocumentToFile,
  type TranslationResult,
  type AppError,
  type AppConfig,
  type DocumentWarning,
  type ImportedDocumentInfo,
  type DocumentJobSnapshot,
  type DocumentSegmentView,
} from "@/lib/commands";
import {
  ERROR_MESSAGES,
  EVENTS,
  PROVIDER_LABELS,
  SUPPORTED_LANGUAGES,
} from "@/lib/constants";
import {
  documentErrorMessage,
  segmentSourceBadge,
  summarizeErrorReasons,
  summarizeSegmentSources,
} from "@/lib/documentSourceSummary";
import { isMacPlatform } from "@/lib/hotkeys";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { CopyButton } from "@/components/CopyButton";
import { ConfirmDialog } from "@/components/ConfirmDialog";
import { useTauriEvent } from "@/hooks/useTauriEvent";
import { mergeExternalConfig } from "@/lib/configSync";
import { useConfigStore } from "@/stores/configStore";
import { toast } from "@/components/ToastManager";

/** 单次（非分段）翻译的文本长度上限，与 Rust MAX_TEXT_CHARS 一致。
 *  超过这个长度改走文稿任务，而不是截断。 */
export const MANUAL_MAX_CHARS = 5000;

/** 文稿分段流式刷新节流间隔（运行中最多每 500ms 拉取一次分段视图，终态立即拉取）。 */
const SEGMENT_REFRESH_INTERVAL_MS = 500;
/** 首屏最多挂载的分段卡片数，防止超大文档一次性创建数万个 DOM 节点。 */
const SEGMENT_INITIAL_VISIBLE = 300;
/** 每次点击「再显示」追加挂载的分段数（大文档上限 2,000，避免一次渲染过多 DOM）。 */
const SEGMENT_VISIBLE_STEP = 2_000;
/** 自动分组边界常量，仅用于决定何时显示「共 N 组」提示（实际组划分以后端快照为准）。 */
const GROUPED_TRANSLATION_MIN_SEGMENTS = 2_000;

type Mode = "text" | "document";
type ViewMode = "translated" | "source" | "compare";

/** 任务状态 → 中文标签。 */
const STATE_LABELS: Record<DocumentJobSnapshot["state"], string> = {
  pending: "待开始",
  running: "翻译中",
  paused: "已暂停",
  completed: "已完成",
  partial: "部分完成",
  cancelled: "已取消",
  failed: "失败",
};

/** 状态徽标配色（浅色 / 深色成对）。
 *  浅色用 700/800 档：10% 同色底纹上 600 档只有 3.9–4.3:1，达不到 4.5:1；
 *  深色沿用 400 档，在深色表面上均有 5:1 以上。 */
const STATE_TONES: Record<DocumentJobSnapshot["state"], string> = {
  pending: "bg-[var(--surface-tertiary)] text-[var(--text-secondary)]",
  running: "bg-blue-500/10 text-blue-700 dark:text-blue-400",
  paused: "bg-amber-500/10 text-amber-800 dark:text-amber-400",
  completed: "bg-green-500/10 text-green-800 dark:text-green-400",
  partial: "bg-orange-500/10 text-orange-800 dark:text-orange-400",
  cancelled: "bg-[var(--surface-tertiary)] text-[var(--text-secondary)]",
  failed: "bg-red-500/10 text-red-700 dark:text-red-400",
};

/** 结构保留等级 → 徽标（输出格式由徽标统一后缀展示）与一句边界说明。 */
function preservationSummary(
  format: string,
  exportExt: string,
  level: ImportedDocumentInfo["structure_preservation"] | null
): { badge: string; detail: string } {
  if (format === "pdf" || exportExt === "pdf") {
    return {
      badge: "保留原页面位置",
      detail: "译文放在原位置，较长时自动缩小字号；个别文字仍可能超出页面，导出后请核对。",
    };
  }
  if (level === "structure_preserved") {
    if (format === "txt") {
      return {
        badge: "保留换行格式",
        detail: "保留原编码与换行方式，仅翻译正文段落。",
      };
    }
    return {
      badge: "保留格式与排版",
      detail: "保留字体、样式和排版结构；译文变长时换行或分页可能略有变化，文本框内的长文字可能超出边框。",
    };
  }
  if (level === "partial") {
    return {
      badge: "保留主要格式",
      detail: "保留主要结构与样式；译文变长时可能出现局部换行或缩放。",
    };
  }
  return {
    badge: "纯文本",
    detail: "仅导出文字内容，不含字体、颜色与原版式。",
  };
}

/** 合并导入与任务快照里的说明提示：同一 code（含 part）只保留最新的一条，
 *  避免导入分析与任务快照中同一告警因补充了段数统计而重复出现两行。 */
const GENERIC_REFLOW_WARNING_CODES = new Set([
  "pdf_layout_partial",
  "docx_reflow",
  "odt_reflow",
  "rtf_reflow",
]);

function mergeWarnings(
  doc: ImportedDocumentInfo | null,
  job: DocumentJobSnapshot | null
): DocumentWarning[] {
  const indexByKey = new Map<string, number>();
  const out: DocumentWarning[] = [];
  for (const w of [...(doc?.warnings ?? []), ...(job?.warnings ?? [])]) {
    // 这四种版式重排提示每份对应格式都会固定发出，其含义已由上方徽标下的
    // 「保留格式/换行说明」一句概括；不再在下方逐条重复展示，后端数据保持不变。
    if (GENERIC_REFLOW_WARNING_CODES.has(w.code)) continue;
    const key = `${w.code}\u0001${w.part ?? ""}`;
    const existing = indexByKey.get(key);
    if (existing !== undefined) {
      out[existing] = w;
      continue;
    }
    indexByKey.set(key, out.length);
    out.push(w);
  }
  return out;
}

/** 目标语言代码 → 展示名（未知代码原样显示）。 */
function languageLabel(code: string): string {
  return SUPPORTED_LANGUAGES.find((l) => l.code === code)?.name ?? code;
}

const BTN_SECONDARY =
  "inline-flex items-center justify-center h-7 px-2.5 rounded-md text-[11.5px] font-medium " +
  "bg-[var(--surface-primary)] border border-[var(--border-primary)] " +
  "hover:bg-[var(--hover-bg)] transition-[background-color,transform] active:scale-95";
const BTN_DISABLED =
  "disabled:opacity-100 disabled:bg-[var(--surface-tertiary)] " +
  "disabled:text-[var(--text-secondary)] disabled:shadow-none " +
  "disabled:hover:bg-[var(--surface-tertiary)] disabled:cursor-not-allowed disabled:active:scale-100";
const BTN_PRIMARY =
  "inline-flex items-center justify-center h-7 px-2.5 rounded-md text-[11.5px] font-medium " +
  "bg-[var(--accent-fill)] text-white hover:bg-[var(--accent-fill-hover)] " +
  `transition-[background-color,transform] active:scale-95 ${BTN_DISABLED}`;
const BTN_DANGER =
  "inline-flex items-center justify-center h-7 px-2.5 rounded-md text-[11.5px] font-medium " +
  "text-red-700 dark:text-red-400 hover:bg-[var(--hover-bg)] transition-[background-color,transform] active:scale-95";

const KBD_CHIP =
  "px-1.5 py-0.5 rounded-md border border-[var(--border-secondary)] " +
  "bg-[var(--surface-secondary)] text-[11px] leading-none text-[var(--text-secondary)]";

/** 从 IPC 错误对象里取稳定的错误码（不读上游原始 message）。 */
function errorCode(err: unknown): string {
  return typeof err === "object" && err && "code" in err
    ? String((err as AppError).code)
    : "UNKNOWN";
}

/** 错误码 → 用户可读文案。
 *
 *  `DOCUMENT_IMPORT_FAILED` 的 message 由后端 ImportError 构造（格式不支持、
 *  文件过大、扫描件无文本层等，不含文档内容），比通用文案更能指明原因。
 *  `DOCUMENT_EXPORT_FAILED` 同理：磁盘空间不足、目录权限、不能覆盖源文件等
 *  具体原因由后端给出（同样不含文档内容与绝对路径），通用文案只在
 *  message 缺失时兜底。 */
function errorText(err: unknown): string {
  const code = errorCode(err);
  if (
    (code === "DOCUMENT_IMPORT_FAILED" || code === "DOCUMENT_EXPORT_FAILED") &&
    typeof err === "object" &&
    err
  ) {
    const message = (err as AppError).message;
    if (typeof message === "string" && message.trim().length > 0) {
      return message;
    }
  }
  return ERROR_MESSAGES[code] ?? ERROR_MESSAGES["UNKNOWN"];
}

/** tablist 的方向键 / Home / End 键盘导航（ARIA tabs 模式）。 */
function onTablistKeyDown(
  e: ReactKeyboardEvent<HTMLDivElement>,
  index: number,
  count: number,
  select: (index: number) => void
) {
  let next = -1;
  if (e.key === "ArrowRight" || e.key === "ArrowDown") next = (index + 1) % count;
  else if (e.key === "ArrowLeft" || e.key === "ArrowUp")
    next = (index - 1 + count) % count;
  else if (e.key === "Home") next = 0;
  else if (e.key === "End") next = count - 1;
  if (next < 0) return;
  e.preventDefault();
  select(next);
  const tabs = e.currentTarget.querySelectorAll<HTMLButtonElement>('[role="tab"]');
  tabs[next]?.focus();
}

/** 错误告警条（文本 / 文稿共用同一套配色与结构）。 */
function ErrorBanner({
  message,
  className = "",
}: {
  message: string;
  className?: string;
}) {
  return (
    <div
      className={[
        "flex items-start gap-2 rounded-lg border border-red-200 bg-red-50 px-3 py-2.5 text-[12.5px] leading-relaxed text-red-700 dark:border-red-900/60 dark:bg-red-950/30 dark:text-red-300",
        className,
      ].join(" ")}
    >
      <svg
        className="mt-[2px] w-3.5 h-3.5 shrink-0"
        viewBox="0 0 16 16"
        fill="none"
        aria-hidden="true"
      >
        <circle cx="8" cy="8" r="6.2" stroke="currentColor" strokeWidth="1.4" />
        <path
          d="M8 4.8v3.9M8 11.05v.15"
          stroke="currentColor"
          strokeWidth="1.5"
          strokeLinecap="round"
        />
      </svg>
      <span>{message}</span>
    </div>
  );
}

/** 导入或长文本建任务后，在后端首个进度事件到达前展示的初始快照。 */
function initialDocumentJobSnapshot(
  info: ImportedDocumentInfo,
  targetLang: string
): DocumentJobSnapshot {
  const translatable = info.translatable_segments;
  const groupCount = translatable === 0 ? 0 : Math.ceil(translatable / GROUPED_TRANSLATION_MIN_SEGMENTS);
  return {
    job_id: info.job_id,
    revision: 1,
    state: "pending",
    total: info.total_segments,
    translatable,
    done: 0,
    failed: 0,
    progress: 0,
    group_index: groupCount === 0 ? 0 : 1,
    group_count: groupCount,
    group_size: translatable === 0 ? 0 : Math.min(GROUPED_TRANSLATION_MIN_SEGMENTS, translatable),
    group_processed: 0,
    group_progress: 0,
    file_name: info.file_name,
    target_lang: targetLang,
    format: info.format,
    export_extension: info.export_extension,
    structure_preservation: info.structure_preservation,
    supports_same_format_export: info.supports_same_format_export,
    warnings: info.warnings,
    total_chars: info.total_chars,
    page_count: info.page_count,
    primary_provider: null,
    providers: [],
    error_reasons: [],
  };
}

/** 挂载恢复挑选任务：优先正在运行/暂停/待启动的活跃任务（running > paused > pending），
 *  再按快照 revision 高者优先，最后按 job_id 字典序兜底 —— 绝不依赖后端 HashMap 随机遍历顺序。 */
function pickRecoveryJob(jobs: DocumentJobSnapshot[]): DocumentJobSnapshot {
  const rank = (s: DocumentJobSnapshot["state"]): number =>
    s === "running" ? 0 : s === "paused" ? 1 : s === "pending" ? 2 : 3;
  return [...jobs].sort((a, b) => {
    const dr = rank(a.state) - rank(b.state);
    if (dr !== 0) return dr;
    if (b.revision !== a.revision) return b.revision - a.revision;
    return a.job_id < b.job_id ? -1 : a.job_id > b.job_id ? 1 : 0;
  })[0];
}

export function ManualTranslateWindow() {
  const config = useConfigStore((s) => s.config);
  const [mode, setMode] = useState<Mode>("text");

  // 显式源语言是 DeepL 术语表生效的前提（自动检测路径不应用术语表）
  const [sourceLang, setSourceLang] = useState<string>("auto");
  // 目标语言初值跟随配置 store；用户主动选择后固定
  const [targetLangChoice, setTargetLangChoice] = useState<string | null>(null);
  const targetLang = targetLangChoice ?? config?.target_lang ?? "zh";

  // ── 文本模式 ──
  const [text, setText] = useState("");
  const [result, setResult] = useState<TranslationResult | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // 敏感内容拦截待确认；ref 固定「用户看到并同意放行的那一版文本」
  const [pendingSensitive, setPendingSensitive] = useState(false);
  const pendingSensitiveText = useRef<string | null>(null);
  // 「不存历史」开关仅驻留当前窗口内存（默认关闭，不写配置；关闭窗口只是隐藏，
  // 重开窗口仍保留本次勾选，重启应用后恢复默认关闭），避免用户忘记自己开过隐私模式。
  const [noHistory, setNoHistory] = useState(false);
  const [lastResultEphemeral, setLastResultEphemeral] = useState(false);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  /** 文本翻译 / 长文本建任务的请求代数：文本或语言变更后，迟到的旧响应一律丢弃。 */
  const textReq = useRef(0);
  const longTextReq = useRef(0);
  /** 长文本建任务在途（与 importFile 的 importing 区分，文本编辑只取消前者）。 */
  const longTextPending = useRef(false);

  // ── 文稿模式 ──
  const [doc, setDoc] = useState<ImportedDocumentInfo | null>(null);
  const [job, setJob] = useState<DocumentJobSnapshot | null>(null);
  const [segments, setSegments] = useState<DocumentSegmentView[]>([]);
  /** 当前已挂载的分段卡片数上限：控制按需从后端分页拉取的前缀长度。 */
  const [visibleSegmentLimit, setVisibleSegmentLimit] = useState(SEGMENT_INITIAL_VISIBLE);
  const [viewMode, setViewMode] = useState<ViewMode>("translated");
  const [importing, setImporting] = useState(false);
  const [docError, setDocError] = useState<string | null>(null);
  const [exporting, setExporting] = useState(false);
  /** 文稿被敏感门拦截，等待用户显式放行 */
  const [docSensitive, setDocSensitive] = useState(false);
  /** 最近一次已应用的 revision：低于它的进度事件一律丢弃。 */
  const lastRevision = useRef(0);
  /** 分段拉取请求序号：迟到的旧响应不得覆盖新状态。 */
  const segmentsReq = useRef(0);
  /** 上次完成分段拉取的时间戳与已完成的 done 计数（用于节流）。 */
  const lastSegmentFetchAt = useRef(0);
  const lastSegmentFetchDone = useRef(0);
  const segmentRefreshTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  /** 文件拖入窗口时的落点高亮（原生拖放事件）。 */
  const [dragActive, setDragActive] = useState(false);
  /** 破坏性操作确认：清除当前任务 / 导入新文档替换当前任务。 */
  const [confirm, setConfirm] = useState<
    | null
    | { kind: "discard" }
    | { kind: "replace"; path: string | null }
  >(null);

  const isMac = useMemo(() => isMacPlatform(), []);

  const charCount = [...text].length;
  const overLimit = charCount > MANUAL_MAX_CHARS;
  const hasText = text.trim().length > 0;
  const submitting = busy || importing;
  const hasSomethingToClear = text.length > 0 || result !== null || error !== null;

  const providerLabel = result
    ? (PROVIDER_LABELS[result.provider] ?? result.provider)
    : "";

  // 卸载时清理节流定时器
  useEffect(() => {
    return () => {
      if (segmentRefreshTimer.current !== null) {
        clearTimeout(segmentRefreshTimer.current);
        segmentRefreshTimer.current = null;
      }
    };
  }, []);

  // 切回文本模式时把焦点还给书写区（打开窗口即直接可输入）
  useEffect(() => {
    if (mode === "text") textareaRef.current?.focus();
  }, [mode]);

  // config-changed：本窗口 hide 而非销毁、configStore 只在 App.tsx 挂载时
  // 加载一次 —— 不合并的话「目标语言跟随配置」会跟随首次加载的旧值。
  useTauriEvent<AppConfig>("config-changed", (event) => {
    const current = useConfigStore.getState().config;
    if (!current) return;
    const { merged, changed } = mergeExternalConfig(current, event.payload);
    if (changed) useConfigStore.getState().setConfig(merged);
  });

  // 文稿进度事件：只接受当前任务、且 revision 不比已应用的旧。
  useTauriEvent<DocumentJobSnapshot>(EVENTS.DOCUMENT_PROGRESS, (event) => {
    const snap = event.payload;
    setJob((current) => {
      if (!current || current.job_id !== snap.job_id) return current;
      if (snap.revision < lastRevision.current) return current;
      lastRevision.current = snap.revision;
      return snap;
    });
  });

  // 切换任务或阅读方式时把分段窗口收回首屏大小，避免带着上一个任务的几万段窗口拉取。
  useEffect(() => {
    setVisibleSegmentLimit(SEGMENT_INITIAL_VISIBLE);
  }, [job?.job_id, viewMode]);

  // 分段视图：只拉取当前展示窗口附近的前缀 `[0, windowLimit)`，流式查看译文按 500ms 节流。
  // 这样数万段文档在翻译过程中每次 IPC 只克隆/序列化已展示的几百段，而不是整份原文+译文。
  useEffect(() => {
    if (!job || !doc) return;
    const terminal = ["completed", "partial", "cancelled", "failed"].includes(job.state);
    if (!terminal && job.done === 0 && job.failed === 0) return;

    const windowLimit = Math.min(job.total, visibleSegmentLimit + SEGMENT_VISIBLE_STEP);
    // 用户主动点「再显示」后若已加载的分段填不满新窗口，立即补拉而不受节流延迟影响。
    const needsImmediateFill = segments.length < Math.min(windowLimit, visibleSegmentLimit);

    const clearPendingTimer = () => {
      if (segmentRefreshTimer.current !== null) {
        clearTimeout(segmentRefreshTimer.current);
        segmentRefreshTimer.current = null;
      }
    };

    const pull = () => {
      segmentRefreshTimer.current = null;
      const req = ++segmentsReq.current;
      lastSegmentFetchAt.current = Date.now();
      lastSegmentFetchDone.current = job.done;
      void getDocumentSegments(job.job_id, 0, windowLimit)
        .then((views) => {
          if (req !== segmentsReq.current) return;
          setSegments(views);
        })
        .catch(() => {
          /* 分段拉取失败不影响进度显示 */
        });
    };

    clearPendingTimer();
    const now = Date.now();
    const isFirstContent = lastSegmentFetchDone.current === 0;
    if (needsImmediateFill || terminal || isFirstContent || now - lastSegmentFetchAt.current >= SEGMENT_REFRESH_INTERVAL_MS) {
      pull();
    } else {
      const delay = Math.max(10, SEGMENT_REFRESH_INTERVAL_MS - (now - lastSegmentFetchAt.current));
      segmentRefreshTimer.current = setTimeout(() => {
        pull();
      }, delay);
    }
    return () => {
      clearPendingTimer();
      // 取消可能未落定的旧请求结果写回
      segmentsReq.current += 1;
    };
    // segments.length 只用于判断用户手动扩窗是否需要立即补拉，不纳入依赖以免拉取后自触发。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [job?.job_id, job?.state, job?.done, job?.failed, doc, visibleSegmentLimit]);

  // 打开窗口时恢复任务（窗口隐藏而非销毁，但重开也应能看到）：
  // 用确定性优先级选恢复对象，自动切到文稿页并补全文件格式 / 字符数元信息。
  useEffect(() => {
    let cancelled = false;
    void listDocumentJobs()
      .then((jobs) => {
        if (cancelled || jobs.length === 0) return;
        const latest = pickRecoveryJob(jobs);
        setJob(latest);
        lastRevision.current = latest.revision;
        const format =
          latest.format ??
          (latest.export_extension === "txt" ? "text" : latest.export_extension ?? "");
        setDoc({
          job_id: latest.job_id,
          file_name: latest.file_name,
          format,
          page_count: latest.page_count ?? null,
          total_segments: latest.total,
          translatable_segments: latest.translatable,
          total_chars: latest.total_chars ?? 0,
          lossy: !latest.supports_same_format_export,
          export_extension: latest.export_extension ?? "txt",
          structure_preservation: latest.structure_preservation ?? "text_only",
          supports_same_format_export: latest.supports_same_format_export,
          warnings: latest.warnings ?? [],
          notes: [],
        });
        setMode("document");
      })
      .catch(() => {
        /* 没有任务时后端返回空数组，这里不该抛错；静默即可 */
      });
    return () => {
      cancelled = true;
    };
  }, []);

  /** 原文或语言变化时作废进行中的文本任务，并清掉与新输入不再对应的旧译文和错误。 */
  const invalidateTextWork = useCallback(() => {
    textReq.current += 1;
    setBusy(false);
    setResult(null);
    setLastResultEphemeral(false);
    setError(null);
    if (longTextPending.current) {
      longTextPending.current = false;
      longTextReq.current += 1;
      setImporting(false);
    }
  }, []);

  // 语言切换后旧语言的结果已不适用：作废在途请求并清掉旧译文，避免误复制。
  useEffect(() => {
    invalidateTextWork();
  }, [sourceLang, targetLang, invalidateTextWork]);

  const runText = useCallback(
    async (force = false) => {
      if (text.trim().length === 0 || busy) return;
      const req = ++textReq.current;
      setBusy(true);
      setError(null);
      try {
        const r = await translateText(
          text.trim(),
          targetLang,
          sourceLang === "auto" ? undefined : sourceLang,
          force || undefined,
          noHistory || undefined
        );
        if (req !== textReq.current) return;
        setResult(r);
        setLastResultEphemeral(noHistory);
        setPendingSensitive(false);
        pendingSensitiveText.current = null;
      } catch (err) {
        if (req !== textReq.current) return;
        const code = errorCode(err);
        if (code === "SENSITIVE_CONTENT_BLOCKED" && !force) {
          pendingSensitiveText.current = text.trim();
          setPendingSensitive(true);
        } else {
          pendingSensitiveText.current = null;
          setError(errorText(err));
        }
        setResult(null);
        setLastResultEphemeral(false);
      } finally {
        if (req === textReq.current) setBusy(false);
      }
    },
    [text, targetLang, sourceLang, noHistory, busy]
  );

  /** 启动任务；命中敏感门时改为弹确认，而不是报错。 */
  const startJob = useCallback(async (jobId: string) => {
    try {
      await startDocumentJob(jobId);
    } catch (err) {
      if (errorCode(err) === "SENSITIVE_CONTENT_BLOCKED") {
        setDocSensitive(true);
      } else {
        setDocError(errorText(err));
      }
    }
  }, []);

  /** 长文本走文稿任务（不截断、分段处理）。 */
  const runLongText = useCallback(async () => {
    if (text.trim().length === 0 || importing) return;
    const req = ++longTextReq.current;
    longTextPending.current = true;
    setImporting(true);
    setDocError(null);
    try {
      const info = await createTextDocumentJob(
        text.trim(),
        targetLang,
        sourceLang === "auto" ? undefined : sourceLang
      );
      if (req !== longTextReq.current) {
        // 创建期间文本或语言已变更：丢弃刚创建的任务，不切到文稿模式。
        void Promise.resolve(discardDocumentJob(info.job_id)).catch(
          () => undefined
        );
        return;
      }
      longTextPending.current = false;
      setDoc(info);
      lastRevision.current = 0;
      segmentsReq.current += 1;
      setSegments([]);
      setVisibleSegmentLimit(SEGMENT_INITIAL_VISIBLE);
      setJob(initialDocumentJobSnapshot(info, targetLang));
      await startJob(info.job_id);
      setMode("document");
    } catch (err) {
      if (req !== longTextReq.current) return;
      longTextPending.current = false;
      // 仍停留在文本页时错误必须落在文本页可见的 error 上，否则用户点了「分段翻译」毫无反馈。
      setError(errorText(err));
    } finally {
      if (req === longTextReq.current) {
        longTextPending.current = false;
        setImporting(false);
      }
    }
  }, [text, targetLang, sourceLang, importing, startJob]);

  /**
   * 导入文稿并启动任务。
   * `path` 缺省时弹系统原生文件选择器；拖放路径由原生拖放事件传入。
   */
  const importFile = useCallback(
    async (path?: string) => {
      if (importing) return;
      setImporting(true);
      setDocError(null);
      try {
        const chosen = path ?? (await pickDocumentFile());
        if (!chosen) return;
        const info = await importDocumentFromPath(
          chosen,
          targetLang,
          sourceLang === "auto" ? undefined : sourceLang
        );
        setDoc(info);
        lastRevision.current = 0;
        segmentsReq.current += 1;
        setSegments([]);
        setVisibleSegmentLimit(SEGMENT_INITIAL_VISIBLE);
        setViewMode("translated");
        setJob(initialDocumentJobSnapshot(info, targetLang));
        await startJob(info.job_id);
      } catch (err) {
        setDocError(errorText(err));
      } finally {
        setImporting(false);
      }
    },
    [importing, targetLang, sourceLang, startJob]
  );

  /** 丢弃当前文稿任务：后端取消并释放内存，前端清空显示。 */
  const discardJob = useCallback(async () => {
    if (job) await discardDocumentJob(job.job_id).catch(() => undefined);
    segmentsReq.current += 1;
    setJob(null);
    setDoc(null);
    setSegments([]);
    lastRevision.current = 0;
  }, [job]);

  const onPause = useCallback(async () => {
    if (!job) return;
    // 暂停/取消都是工具条上的主操作：失败时静默会让状态徽标纹丝不动，
    // 读起来就是按钮坏了。与 onRetry 一致地把后端原因说出来。
    try {
      await pauseDocumentJob(job.job_id);
    } catch (err) {
      toast(errorText(err), "error");
    }
  }, [job]);

  const onResume = useCallback(async () => {
    if (!job) return;
    try {
      await resumeDocumentJob(job.job_id);
    } catch (err) {
      if (errorCode(err) === "SENSITIVE_CONTENT_BLOCKED") setDocSensitive(true);
      else setDocError(errorText(err));
    }
  }, [job]);

  /** 已取消任务「继续翻译」：优先 resumeDocumentJob（后端已支持 Cancelled 换新 token
   *  续跑剩余 Pending 段）；若任务同时含失败段，resume 只会跑 Pending，随后失败段仍在
   *  终态 Partial 中显示，用户可再点「重试失败段」，或这里直接用 retryFailed：
   *  选择语义最清晰的 resumeDocumentJob 续跑未译段，成功段不重译。 */
  const onContinueCancelled = useCallback(async () => {
    if (!job) return;
    try {
      await resumeDocumentJob(job.job_id);
    } catch (err) {
      if (errorCode(err) === "SENSITIVE_CONTENT_BLOCKED") setDocSensitive(true);
      else setDocError(errorText(err));
    }
  }, [job]);

  const onCancel = useCallback(async () => {
    if (!job) return;
    // 与暂停同理：取消失败时必须说出来，否则按钮看起来毫无反应。
    try {
      await cancelDocumentJob(job.job_id);
    } catch (err) {
      toast(errorText(err), "error");
    }
  }, [job]);

  const onRetry = useCallback(async () => {
    if (!job) return;
    try {
      const ok = await retryDocumentJob(job.job_id);
      if (!ok) toast("当前没有需要重试的段落", "info");
    } catch (err) {
      if (errorCode(err) === "SENSITIVE_CONTENT_BLOCKED") setDocSensitive(true);
      else toast(errorText(err), "error");
    }
  }, [job]);

  const onExport = useCallback(async () => {
    if (!job) return;
    setExporting(true);
    try {
      const base = doc?.file_name?.replace(/\.[^.]+$/, "") || "译文";
      const ext = doc?.export_extension || job.export_extension || "txt";
      const fileName = `${base}-译文.${ext}`;
      const written = await exportDocumentToFile(job.job_id, fileName);
      // 只给出目录末级与文件名：导出位置由设置页决定、窗口内不可见，
      // 成功提示若不给出处，用户仍要自己去猜文件落在哪；完整磁盘路径
      // 会把这个短命浮层撑成一行满屏目录，不如只留最后一层。
      if (written) {
        const parts = written.split(/[\\/]/);
        const savedName = parts.pop() || fileName;
        const dirTail = parts.pop();
        toast(
          dirTail
            ? `已导出到「${dirTail}」文件夹：${savedName}`
            : `已导出 ${savedName}`,
          "success",
          5000
        );
      }
    } catch (err) {
      toast(errorText(err), "error");
    } finally {
      setExporting(false);
    }
  }, [job, doc]);

  const isTerminal = job
    ? ["completed", "partial", "cancelled", "failed"].includes(job.state)
    : false;
  /** 后端只允许 Completed/Partial 导出：清除确认里的「先导出」提示
   *  必须与屏幕上真实存在的按钮一致，否则把用户指向一个不存在的出路。 */
  const jobCanExport = job
    ? job.state === "completed" || job.state === "partial"
    : false;
  /** 当前任务是否已有值得确认的进展：正在运行/排队暂停、或已产出译文/失败段。
   *  从未启动的 pending 任务（如敏感门取消后停在待开始）不算「正在进行的翻译」。 */
  const jobHasWork =
    !!job &&
    (job.state === "running" ||
      job.state === "paused" ||
      job.done > 0 ||
      job.failed > 0);

  /** 清除当前任务：有进展时先确认，避免误触丢掉已完成的译文。 */
  const requestDiscard = useCallback(() => {
    if (jobHasWork) setConfirm({ kind: "discard" });
    else void discardJob();
  }, [jobHasWork, discardJob]);

  /** 导入入口（按钮 / 拖放共用）：已有任务时先确认替换。 */
  const requestImport = useCallback(
    (path?: string) => {
      if (importing) return;
      if (jobHasWork) setConfirm({ kind: "replace", path: path ?? null });
      else void importFile(path);
    },
    [importing, jobHasWork, importFile]
  );

  // 原生拖放：文件拖到窗口上即导入（走与「选择文件」相同的后端校验）。
  // 非 Tauri 环境（浏览器预览 / jsdom 单测）没有拖放事件，静默跳过。
  const requestImportRef = useRef(requestImport);
  requestImportRef.current = requestImport;
  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | null = null;
    void (async () => {
      try {
        const un = await getCurrentWebviewWindow().onDragDropEvent((event) => {
          const p = event.payload;
          if (p.type === "enter" || p.type === "over") {
            setDragActive(true);
          } else if (p.type === "leave") {
            setDragActive(false);
          } else if (p.type === "drop") {
            setDragActive(false);
            const path = p.paths.find(Boolean);
            if (!path) return;
            setMode("document");
            requestImportRef.current(path);
          }
        });
        if (cancelled) un();
        else unlisten = un;
      } catch {
        /* 非 Tauri 环境：忽略拖放 */
      }
    })();
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, []);

  /** 清空文本模式：输入、结果与错误一并清掉，焦点回到书写区。 */
  const clearText = useCallback(() => {
    invalidateTextWork();
    setText("");
    pendingSensitiveText.current = null;
    setPendingSensitive(false);
    textareaRef.current?.focus();
  }, [invalidateTextWork]);

  /** 交换源 / 目标语言。源为「自动检测」时无法交换（没有可交换的源语言）。 */
  const swapLanguages = useCallback(() => {
    if (sourceLang === "auto") return;
    const prevSource = sourceLang;
    setSourceLang(targetLang);
    setTargetLangChoice(prevSource);
  }, [sourceLang, targetLang]);

  // 稳定的 live region 文案：动态插入的 role 在部分读屏里不可靠，这里始终
  // 渲染空区域、只更新文本，让状态与错误在变化时被播报。
  const liveAlert = (mode === "text" ? error : docError) ?? "";
  const sourceLangName = SUPPORTED_LANGUAGES.find((l) => l.code === sourceLang)?.name ?? sourceLang;
  const liveStatus = dragActive
    ? "松开以导入文档"
    : mode === "text"
      ? busy
        ? "正在翻译…"
        : result && !error
          ? "翻译完成"
          : ""
      : importing
        ? "正在读取文档…"
        : job
          ? // 只播报状态跃迁（开始/暂停/完成/失败），不逐段播报 X/Y 段，避免读屏被进度刷屏。
            STATE_LABELS[job.state]
          : "";

  return (
    <div className="relative overflow-hidden flex flex-col h-full bg-[var(--surface-primary)] text-[var(--text-primary)]">
      {/* 窗口的文档标题：视觉上重复了顶栏的页签名，但对读屏用户是唯一的
          标题导航入口 —— 此前整个工作区没有 h1–h6，几百段的文稿页只能
          从头线性读。 */}
      <h1 className="sr-only">翻译工作区</h1>
      <div className="sr-only" role="status">
        {liveStatus}
      </div>
      <div className="sr-only" role="alert">
        {liveAlert}
      </div>

      {/* ── 顶栏：模式切换 + 语言控制 ── */}
      <header className="px-4 pt-3 pb-3 shrink-0 border-b border-[var(--border-secondary)]">
        <div
          role="tablist"
          aria-label="翻译模式"
          className="flex items-center gap-1 p-0.5 rounded-lg bg-[var(--surface-secondary)]"
          onKeyDown={(e) =>
            onTablistKeyDown(e, mode === "text" ? 0 : 1, 2, (i) =>
              setMode(i === 0 ? "text" : "document")
            )
          }
        >
          {(
            [
              ["text", "文本翻译"],
              ["document", "文稿翻译"],
            ] as const
          ).map(([key, label]) => (
            // 非当前页签的面板整块卸载：只在选中的页签上保留 aria-controls，
            // 否则 IDREF 指向不存在的元素，读屏会读到「控制一个不存在的区域」。
            <button
              key={key}
              id={`workspace-mode-tab-${key}`}
              role="tab"
              aria-selected={mode === key}
              aria-controls={
                mode === key ? `workspace-mode-panel-${key}` : undefined
              }
              tabIndex={mode === key ? 0 : -1}
              type="button"
              onClick={() => setMode(key)}
              className={[
                "flex-1 px-3 py-1.5 rounded-md text-[12.5px] font-medium transition-colors",
                mode === key
                  ? "bg-[var(--surface-primary)] text-[var(--text-primary)] shadow-sm"
                  : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]",
              ].join(" ")}
            >
              {label}
            </button>
          ))}
        </div>

        <div className="mt-3 grid grid-cols-[minmax(0,1fr)_auto_minmax(0,1fr)] items-end gap-1.5">
          <div className="min-w-0">
            <label
              htmlFor="workspace-source-lang"
              className="block mb-1 px-0.5 text-[12px] font-medium text-[var(--text-tertiary)]"
            >
              源语言
            </label>
            <select
              id="workspace-source-lang"
              value={sourceLang}
              onChange={(e) => setSourceLang(e.target.value)}
              className="input-field workspace-select w-full"
            >
              <option value="auto">自动检测</option>
              {SUPPORTED_LANGUAGES.map((lang) => (
                <option key={lang.code} value={lang.code}>
                  {lang.name}
                </option>
              ))}
            </select>
          </div>

          <button
            type="button"
            onClick={swapLanguages}
            aria-disabled={sourceLang === "auto" || undefined}
            aria-describedby={
              sourceLang === "auto" ? "workspace-swap-hint" : undefined
            }
            aria-label="交换源语言与目标语言"
            title={
              sourceLang === "auto"
                ? "当前源语言为自动检测，选择具体源语言后可交换"
                : `交换源语言（${sourceLangName}）与目标语言`
            }
            className={[
              "mb-0.5 inline-flex items-center justify-center w-9 h-9 rounded-lg text-[var(--text-secondary)] transition-colors",
              sourceLang === "auto"
                ? "opacity-60 cursor-not-allowed"
                : "hover:bg-[var(--hover-bg)] hover:text-[var(--text-primary)]",
            ].join(" ")}
          >
            <svg
              className="w-4 h-4"
              viewBox="0 0 16 16"
              fill="none"
              aria-hidden="true"
            >
              <path
                d="M2.5 5.5h10.5m0 0L10.2 2.7M13 5.5l-2.8 2.8M13.5 10.5H3m0 0l2.8-2.8M3 10.5l2.8 2.8"
                stroke="currentColor"
                strokeWidth="1.3"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </svg>
          </button>

          <div className="min-w-0">
            <label
              htmlFor="workspace-target-lang"
              className="block mb-1 px-0.5 text-[12px] font-medium text-[var(--text-tertiary)]"
            >
              目标语言
            </label>
            <select
              id="workspace-target-lang"
              value={targetLang}
              onChange={(e) => setTargetLangChoice(e.target.value)}
              className="input-field workspace-select w-full"
            >
              {SUPPORTED_LANGUAGES.map((lang) => (
                <option key={lang.code} value={lang.code}>
                  {lang.name}
                </option>
              ))}
            </select>
          </div>
        </div>
      </header>

      {/* 交换按钮禁用原因：不依赖 title 悬停，读屏与键盘用户同样可获知 */}
      <span id="workspace-swap-hint" className="sr-only">
        {sourceLang === "auto"
          ? "源语言为自动检测时不能交换；把源语言选成具体语言后即可交换"
          : `当前源语言为${sourceLangName}，目标语言为${SUPPORTED_LANGUAGES.find((l) => l.code === targetLang)?.name ?? targetLang}`}
      </span>

      {/* ── 内容区：唯一滚动容器（scroll-stable 预留滚动条槽，切模式不抖动） ── */}
      <main className="flex-1 min-h-0 scroll-stable">
        {mode === "text" ? (
          <section
            id="workspace-mode-panel-text"
            role="tabpanel"
            aria-labelledby="workspace-mode-tab-text"
            className="flex flex-col min-h-full gap-2 px-4 pt-3 pb-3"
            aria-label="文本翻译"
          >
            <textarea
              ref={textareaRef}
              value={text}
              onChange={(e) => {
                setText(e.target.value);
                invalidateTextWork();
              }}
              onKeyDown={(e) => {
                if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
                  e.preventDefault();
                  if (submitting) return;
                  if (overLimit) void runLongText();
                  else void runText();
                }
              }}
              aria-label="要翻译的文本"
              aria-describedby="workspace-char-count"
              placeholder="输入或粘贴要翻译的文本…"
              rows={3}
              className="input-field workspace-input flex-1 min-h-[140px] w-full font-normal"
              spellCheck={false}
            />

            <div className="flex items-center justify-between gap-2 px-0.5 min-h-[20px]">
              <span
                id="workspace-char-count"
                className={[
                  "text-[12px] tabular-nums",
                  overLimit
                    ? "text-orange-700 dark:text-orange-400 font-medium"
                    : "text-[var(--text-tertiary)]",
                ].join(" ")}
              >
                {charCount} / {MANUAL_MAX_CHARS} 字符
                {overLimit && " · 将分段翻译，不截断内容"}
              </span>
              {hasSomethingToClear && (
                <button
                  type="button"
                  onClick={clearText}
                  className="inline-flex items-center min-h-[24px] px-2 -mr-1.5 rounded-md text-[12px] text-[var(--text-secondary)] hover:text-[var(--text-primary)] hover:bg-[var(--hover-bg)] transition-colors"
                >
                  清空
                </button>
              )}
            </div>

            {error && <ErrorBanner message={error} />}

            {busy && !error && (
              <div className="flex items-center gap-2 rounded-lg bg-[var(--surface-secondary)] px-3 py-2.5 text-[12.5px] text-[var(--text-secondary)]">
                <span
                  className="w-3.5 h-3.5 rounded-full border-2 border-current border-t-transparent animate-spin"
                  aria-hidden="true"
                />
                正在翻译…
              </div>
            )}

            {!busy && result && !error && (
              <div className="rounded-lg bg-[var(--surface-secondary)] overflow-hidden animate-fade-in shrink-0">
                <div className="flex flex-wrap items-center gap-x-2 gap-y-1 px-3 pt-2.5 pb-1">
                  <span className="text-[12px] font-semibold text-[var(--text-secondary)]">
                    译文
                  </span>
                  <span className="text-[12px] text-[var(--text-tertiary)]">
                    · 来自 {providerLabel}
                  </span>
                  {result.truncated && (
                    <span className="text-[11px] font-medium px-1.5 py-0.5 rounded-md bg-orange-50 dark:bg-orange-950/30 text-orange-700 dark:text-orange-400">
                      内容较长，仅翻译了前半部分
                    </span>
                  )}
                  {lastResultEphemeral && (
                    <span className="text-[11px] font-medium px-1.5 py-0.5 rounded-md bg-emerald-500/10 text-emerald-700 dark:text-emerald-400">
                      未保存到历史
                    </span>
                  )}
                  <div className="-mr-1 ml-auto">
                    <CopyButton text={result.translated_text} label="复制译文" />
                  </div>
                </div>
                <div className="px-3 pb-3 text-[13.5px] leading-[1.8] text-[var(--text-primary)] whitespace-pre-wrap break-words selectable">
                  {result.translated_text}
                </div>
              </div>
            )}
          </section>
        ) : (
          <DocumentPanel
            doc={doc}
            job={job}
            segments={segments}
            visibleSegmentLimit={visibleSegmentLimit}
            onVisibleSegmentLimitChange={setVisibleSegmentLimit}
            viewMode={viewMode}
            setViewMode={setViewMode}
            importing={importing}
            exporting={exporting}
            error={docError}
            isTerminal={isTerminal}
            dragActive={dragActive}
            onImport={() => requestImport()}
            onStart={() => {
              if (job) void startJob(job.job_id);
            }}
            onPause={onPause}
            onResume={onResume}
            onContinueCancelled={() => {
              void onContinueCancelled();
            }}
            onCancel={onCancel}
            onRetry={onRetry}
            onExport={onExport}
            onDiscard={requestDiscard}
          />
        )}
      </main>

      {/* ── 底部主操作（文本模式）── */}
      {mode === "text" && (
        <footer className="px-4 py-2.5 flex flex-wrap items-center gap-x-3 gap-y-1.5 shrink-0 border-t border-[var(--border-secondary)]">
          <button
            type="button"
            onClick={() => {
              // 忙时由 aria-disabled 提示并忽略重复点击（保留焦点与标签宽度）
              if (submitting) return;
              if (overLimit) void runLongText();
              else void runText();
            }}
            disabled={!hasText}
            aria-disabled={submitting || undefined}
            className={[
              "inline-flex items-center justify-center h-9 px-5 rounded-lg text-[13px] font-medium bg-[var(--accent-fill)] text-white shadow-sm transition-[background-color,transform,opacity] hover:bg-[var(--accent-fill-hover)] active:scale-95",
              BTN_DISABLED,
              submitting ? "opacity-70 cursor-progress active:scale-100" : "",
            ].join(" ")}
          >
            {submitting && (
              <span
                className="w-3.5 h-3.5 mr-1.5 rounded-full border-2 border-white/40 border-t-white animate-spin"
                aria-hidden="true"
              />
            )}
            {submitting ? (overLimit ? "正在准备…" : "翻译中…") : overLimit ? "分段翻译" : "翻译"}
          </button>
          <span className="hidden min-[440px]:flex items-center gap-1 text-[11.5px] text-[var(--text-tertiary)]">
            <kbd className={KBD_CHIP}>{isMac ? "⌘" : "Ctrl"}</kbd>
            {!isMac && <span className="opacity-60">+</span>}
            <kbd className={KBD_CHIP}>{isMac ? "↵" : "Enter"}</kbd>
            <span className="ml-1">{overLimit ? "分段翻译" : "翻译"}</span>
          </span>
          <label
            className="ml-auto inline-flex items-center gap-1.5 text-[12px] text-[var(--text-secondary)] cursor-pointer select-none min-h-[24px]"
            title="开启后不保存这次翻译到历史记录，关闭窗口再打开仍保留勾选，重启应用后恢复关闭"
          >
            <input
              type="checkbox"
              checked={noHistory}
              onChange={(e) => setNoHistory(e.target.checked)}
              aria-describedby="workspace-no-history-hint"
              className="w-3.5 h-3.5 accent-[var(--accent-fill)] cursor-pointer"
            />
            <span className={noHistory ? "font-medium text-[var(--text-primary)]" : ""}>
              不保存到历史
            </span>
          </label>
          <span id="workspace-no-history-hint" className="sr-only">
            开启后不保存本次翻译到历史记录。关闭窗口再打开仍保留勾选，重启应用后自动关闭。超过 5000 字符的分段翻译本身就不会写入历史。
          </span>
        </footer>
      )}

      {/* 拖放落点高亮：原生拖放事件进入窗口时显示 */}
      {dragActive && (
        <div className="pointer-events-none absolute inset-0 z-40 flex items-center justify-center drag-overlay p-4">
          <div className="w-full h-full rounded-xl border-2 border-dashed border-[var(--system-blue)] flex flex-col items-center justify-center gap-2 text-[var(--text-primary)]">
            <svg
              className="w-6 h-6 text-[var(--system-blue)]"
              viewBox="0 0 24 24"
              fill="none"
              aria-hidden="true"
            >
              <path
                d="M12 16V5m0 0L8 9m4-4 4 4M5 19h14"
                stroke="currentColor"
                strokeWidth="1.6"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </svg>
            <p className="text-[13px] font-medium">松开以导入文档</p>
          </div>
        </div>
      )}

      {confirm && (
        <ConfirmDialog
          title={
            confirm.kind === "discard" ? "放弃当前文稿的翻译进度？" : "用新文档替换当前文稿？"
          }
          description={
            confirm.kind === "discard"
              ? isTerminal
                ? jobCanExport
                  ? "当前的译文和任务记录将被清除且无法恢复。如需保留译文，请先点击导出。"
                  : (job?.done ?? 0) > 0
                    ? "当前的译文和任务记录将被清除且无法恢复。如需保留译文，请先用「复制全部译文」。"
                    : "当前的任务记录将被清除且无法恢复。"
                : "正在进行的翻译会停止，已翻译的内容不会保存到历史记录，也无法找回。"
              : jobHasWork
                ? "当前文稿尚未导出的译文和翻译进度将被丢弃，且无法恢复。"
                : "当前尚未开始翻译的文稿将被替换。"
          }
          confirmLabel={confirm.kind === "discard" ? "放弃翻译" : "丢弃并导入新文档"}
          onConfirm={() => {
            const c = confirm;
            setConfirm(null);
            void (async () => {
              await discardJob();
              if (c.kind === "replace") await importFile(c.path ?? undefined);
            })();
          }}
          onCancel={() => setConfirm(null)}
        />
      )}

      {docSensitive && job && (
        <ConfirmDialog
          tone="warning"
          title="文稿包含疑似敏感信息"
          description="检测到这份文稿可能包含密码、密钥等敏感内容，目前尚未发送到网络。翻译需要把内容发送给第三方翻译服务，确定继续吗？"
          confirmLabel="仍要翻译"
          cancelLabel="暂不翻译"
          onConfirm={() => {
            const jobId = job.job_id;
            setDocSensitive(false);
            void allowDocumentSensitive(jobId)
              .then((ok) => {
                if (!ok) toast("暂时无法开始翻译，请重新点击「开始翻译」", "error");
              })
              .catch(() => toast("开始翻译失败，请稍后重试", "error"));
          }}
          onCancel={() => setDocSensitive(false)}
        />
      )}

      {pendingSensitive && (
        <ConfirmDialog
          tone="warning"
          title="内容包含疑似敏感信息"
          description="检测到这段内容可能包含密码、密钥等敏感信息，目前尚未发送。翻译需要把它发送给第三方翻译服务，确定继续吗？"
          confirmLabel="仍要翻译"
          cancelLabel="暂不翻译"
          onConfirm={() => {
            const approved = pendingSensitiveText.current;
            pendingSensitiveText.current = null;
            setPendingSensitive(false);
            if (approved !== null && approved === text.trim()) {
              void runText(true);
            } else {
              void runText(false);
            }
          }}
          onCancel={() => {
            pendingSensitiveText.current = null;
            setPendingSensitive(false);
          }}
        />
      )}
    </div>
  );
}

interface DocumentPanelProps {
  doc: ImportedDocumentInfo | null;
  job: DocumentJobSnapshot | null;
  segments: DocumentSegmentView[];
  visibleSegmentLimit: number;
  onVisibleSegmentLimitChange: React.Dispatch<React.SetStateAction<number>>;
  viewMode: ViewMode;
  setViewMode: (m: ViewMode) => void;
  importing: boolean;
  exporting: boolean;
  error: string | null;
  isTerminal: boolean;
  dragActive: boolean;
  onImport: () => void;
  onStart: () => void;
  onPause: () => void;
  onResume: () => void;
  onContinueCancelled: () => void;
  onCancel: () => void;
  onRetry: () => void;
  onExport: () => void;
  onDiscard: () => void;
}

/** 文稿模式面板：导入 → 进度 → 阅读/导出。 */
function DocumentPanel({
  doc,
  job,
  segments,
  visibleSegmentLimit,
  onVisibleSegmentLimitChange: setVisibleSegmentLimit,
  viewMode,
  setViewMode,
  importing,
  exporting,
  error,
  isTerminal,
  dragActive,
  onImport,
  onStart,
  onPause,
  onResume,
  onContinueCancelled,
  onCancel,
  onRetry,
  onExport,
  onDiscard,
}: DocumentPanelProps) {
  // 「复制全部」按钮文案与点击时取全量：不在每次 render 拼接 MB 级字符串。
  // 点击时重新拉一次后端全量分段（显式不传 offset/limit），保证复制的是最新全文而非展示窗口。
  const copyAllLabel =
    viewMode === "source"
      ? "复制全部原文"
      : viewMode === "translated"
        ? "复制全部译文"
        : "复制全部对照";
  const copyAllDisabled =
    !job || (viewMode !== "source" && job.done === 0 && segments.every((s) => !s.translated_text));

  const handleCopyAllLoad = useCallback(async (): Promise<string> => {
    if (!job) return "";
    const all = await getDocumentSegments(job.job_id).catch(() => segments);
    if (viewMode === "source") {
      return all.map((s) => s.source_text).join("\n\n");
    }
    if (viewMode === "translated") {
      return all
        .map((s) => s.translated_text)
        .filter((t): t is string => Boolean(t))
        .join("\n\n");
    }
    return all
      .map((s) => [s.translated_text, s.source_text].filter(Boolean).join("\n"))
      .join("\n\n");
  }, [job, viewMode, segments]);

  const displayedSegments = segments.slice(0, visibleSegmentLimit);


  if (!job) {
    return (
      <section
        id="workspace-mode-panel-document"
        role="tabpanel"
        aria-labelledby="workspace-mode-tab-document"
        className="flex flex-col min-h-full px-4 py-4"
        aria-label="文稿翻译"
      >
        <div
          className={[
            "flex-1 min-h-[240px] flex flex-col items-center justify-center rounded-xl border border-dashed px-5 py-8 text-center transition-colors duration-200",
            dragActive
              ? "border-[var(--system-blue)] bg-[var(--surface-secondary)]"
              : "border-[var(--border-primary)]",
          ].join(" ")}
        >
            <div className="w-11 h-11 rounded-full bg-[var(--surface-secondary)] flex items-center justify-center text-[var(--text-secondary)]">
              <svg
                className="w-5 h-5"
                viewBox="0 0 20 20"
                fill="none"
                aria-hidden="true"
              >
                <path
                  d="M5 2.5h6.5L15 6v11.5H5V2.5Z"
                  stroke="currentColor"
                  strokeWidth="1.4"
                  strokeLinejoin="round"
                />
                <path
                  d="M11.5 2.5V6H15"
                  stroke="currentColor"
                  strokeWidth="1.4"
                  strokeLinejoin="round"
                />
                <path
                  d="M7.5 10.5h5M7.5 13h3.5"
                  stroke="currentColor"
                  strokeWidth="1.4"
                  strokeLinecap="round"
                />
              </svg>
            </div>
            <p className="mt-3 text-[13px] font-medium text-[var(--text-primary)]">
              从本机导入文档开始翻译
            </p>
            <p className="mt-1.5 text-[12px] text-[var(--text-tertiary)] leading-relaxed">
              支持 Word、PDF、PPT、Excel、TXT、Markdown、HTML、EPUB 等格式（单个文件不超过 <span className="whitespace-nowrap">32 MB</span>）
            </p>
            <p className="mt-0.5 text-[12px] text-[var(--text-tertiary)] leading-relaxed">
              点击选择文件，或将文件拖放到此窗口
            </p>
            <button
              type="button"
              onClick={onImport}
              disabled={importing}
              aria-busy={importing || undefined}
              className={`mt-4 h-8 px-4 rounded-lg text-[12.5px] font-medium bg-[var(--accent-fill)] text-white shadow-sm transition-[background-color,transform,opacity] hover:bg-[var(--accent-fill-hover)] active:scale-95 ${BTN_DISABLED}`}
            >
              {importing ? "正在打开…" : "选择文件…"}
            </button>
            {importing && (
              <p className="mt-3 flex items-center gap-2 text-[12px] text-[var(--text-secondary)]">
                <span
                  className="w-3.5 h-3.5 rounded-full border-2 border-current border-t-transparent animate-spin"
                  aria-hidden="true"
                />
                正在读取文档…
              </p>
            )}
            <p className="mt-4 max-w-[36ch] text-[11.5px] text-[var(--text-tertiary)] leading-relaxed text-pretty">
              文稿只在内存中处理，不写入历史记录。扫描版 PDF 中的图片文字暂不识别。
            </p>
            {error && (
              <div className="mt-3 w-full max-w-[360px] text-left">
                <ErrorBanner message={error} />
              </div>
            )}
        </div>
      </section>
    );
  }

  const stateLabel = STATE_LABELS[job.state];
  const canExport = job.state === "completed" || job.state === "partial";
  const sourceFormat = doc?.format || job.format || "";
  const exportExt = doc?.export_extension || job.export_extension || "txt";
  const preservation = preservationSummary(
    sourceFormat,
    exportExt,
    doc?.structure_preservation ?? job.structure_preservation
  );
  const warnings = mergeWarnings(doc, job);
  const skipped = Math.max(0, job.total - job.translatable);
  const metaParts = [
    sourceFormat && sourceFormat !== "text" ? `${sourceFormat.toUpperCase()} 文件` : null,
    `译为${languageLabel(job.target_lang)}`,
    doc?.page_count ? `共 ${doc.page_count} 页` : null,
    doc?.total_chars ? `共 ${doc.total_chars.toLocaleString("en-US")} 字符` : null,
  ].filter(Boolean);

  return (
    <section
      id="workspace-mode-panel-document"
      role="tabpanel"
      aria-labelledby="workspace-mode-tab-document"
      className="px-4 pb-4"
      aria-label="文稿翻译"
    >
      {/* 紧凑固定工具条：只保留状态/进度与主操作（开始/暂停/取消/导出等）以及阅读方式。
          高度受控（约两行按钮以内），不再把整版式详情/风险说明一起钉在 sticky 里，
          避免在 150% DPI 或较小工作区高度下固定区超过滚动区高度、底部按钮被永久挤出视口。
          详情、版式风险与来源分布移到下方正文区，随滚动完整查看。 */}
      <div
        data-testid="doc-sticky-toolbar"
        className="sticky top-0 z-10 -mx-4 px-4 pt-2 pb-2 max-h-[calc(100dvh-150px)] overflow-y-auto bg-[var(--surface-primary)] border-b border-[var(--border-secondary)] shadow-sm"
      >
        <div className="flex items-center gap-2">
          <p
            className="min-w-0 flex-1 text-[12.5px] font-medium [overflow-wrap:anywhere]"
            title={job.file_name}
          >
            {job.file_name}
          </p>
          <span
            className={[
              "inline-flex items-center gap-1.5 shrink-0 rounded-full px-2 py-0.5 text-[11px] font-medium",
              STATE_TONES[job.state],
            ].join(" ")}
          >
            {job.state === "running" && (
              <span
                className="w-1.5 h-1.5 rounded-full bg-current animate-pulse"
                aria-hidden="true"
              />
            )}
            {stateLabel}
          </span>
          <button
            type="button"
            onClick={onDiscard}
            title="清除当前文稿任务"
            className="shrink-0 inline-flex items-center min-h-[28px] px-2 -mr-1 rounded-md text-[12px] text-[var(--text-secondary)] hover:bg-[var(--hover-bg)] hover:text-[var(--text-primary)] transition-colors"
          >
            清除
          </button>
        </div>

        <div className="mt-1.5 flex items-center gap-2 text-[12px] text-[var(--text-tertiary)]">
          <span className="tabular-nums shrink-0">
            {job.done} / {job.translatable} 段
            {job.failed > 0 && ` · ${job.failed} 段失败`}
            {skipped > 0 && ` · ${skipped} 段跳过`}
          </span>
          <div
            role="progressbar"
            aria-valuenow={job.progress}
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuetext={`已完成 ${job.done} / ${job.translatable} 段`}
            aria-label="翻译进度"
            className="flex-1 h-1.5 rounded-full bg-[var(--bg-tertiary)] overflow-hidden"
          >
            <div
              className="h-full rounded-full bg-[var(--system-blue)] transition-[width] duration-200"
              style={{ width: `${job.progress}%` }}
            />
          </div>
          <span className="tabular-nums font-medium text-[var(--text-secondary)] shrink-0">
            {job.progress}%
          </span>
        </div>

        {job.group_count > 1 && (
          <p className="mt-1 text-[12px] tabular-nums text-[var(--text-tertiary)]">
            {job.state === "pending" ? (
              <>
                将按 {job.group_count.toLocaleString("en-US")} 组依次翻译（每组最多{" "}
                {job.group_size.toLocaleString("en-US")} 段），可在翻译过程中随时暂停或取消
              </>
            ) : (
              <>
                第 {job.group_index} / {job.group_count} 组 · 本组{" "}
                {job.group_processed.toLocaleString("en-US")} /{" "}
                {job.group_size.toLocaleString("en-US")} 段已处理
              </>
            )}
          </p>
        )}

        {/* 任务操作：紧凑按钮尺寸，保持可见可点 */}
        <div className="mt-2 flex flex-wrap items-center gap-1.5 [&>button]:px-2.5 [&>button]:text-[12px]">
          {job.state === "pending" && (
            <button type="button" onClick={onStart} className={BTN_PRIMARY}>
              开始翻译
            </button>
          )}
          {job.state === "running" && (
            <button type="button" onClick={onPause} className={BTN_SECONDARY}>
              暂停
            </button>
          )}
          {job.state === "paused" && (
            <button type="button" onClick={onResume} className={BTN_PRIMARY}>
              继续翻译
            </button>
          )}
          {job.state === "cancelled" && job.done + job.failed < job.translatable && (
            <button
              type="button"
              onClick={onContinueCancelled}
              className={BTN_PRIMARY}
            >
              继续翻译
            </button>
          )}
          {!isTerminal && (
            <button type="button" onClick={onCancel} className={BTN_DANGER}>
              取消
            </button>
          )}
          {job.failed > 0 && (
            <button type="button" onClick={onRetry} className={BTN_SECONDARY}>
              重试失败段
            </button>
          )}
          {canExport && (
            <button
              type="button"
              onClick={onExport}
              disabled={exporting}
              aria-busy={exporting || undefined}
              className={BTN_PRIMARY}
            >
              {exporting ? "导出中…" : `导出 ${exportExt.toUpperCase()}`}
            </button>
          )}
          <button
            type="button"
            onClick={onImport}
            disabled={importing}
            title="导入另一份文档替换当前任务"
            className={BTN_SECONDARY}
          >
            {importing ? "正在打开…" : "导入新文档"}
          </button>
        </div>

        {/* 阅读方式工具条随任务常驻：分段还没回来时也保留视图切换骨架，
            与下方常驻的 workspace-view-panel 构成稳定的 tab ↔ tabpanel 关系。 */}
        <div className="mt-2 flex flex-wrap items-center gap-2">
          <div
            role="tablist"
            aria-label="阅读方式"
            className="inline-flex items-center gap-0.5 p-0.5 rounded-lg bg-[var(--surface-secondary)]"
            onKeyDown={(e) =>
              onTablistKeyDown(
                e,
                viewMode === "translated" ? 0 : viewMode === "source" ? 1 : 2,
                3,
                (i) => setViewMode(i === 0 ? "translated" : i === 1 ? "source" : "compare")
              )
            }
          >
            {(
              [
                ["translated", "译文"],
                ["source", "原文"],
                ["compare", "对照"],
              ] as const
            ).map(([key, label]) => (
              <button
                key={key}
                id={`workspace-view-tab-${key}`}
                role="tab"
                aria-selected={viewMode === key}
                aria-controls="workspace-view-panel"
                tabIndex={viewMode === key ? 0 : -1}
                type="button"
                onClick={() => setViewMode(key)}
                className={[
                  "px-2.5 py-1.5 rounded-md text-[12px] font-medium transition-colors",
                  viewMode === key
                    ? "bg-[var(--surface-primary)] text-[var(--text-primary)] shadow-sm"
                    : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]",
                ].join(" ")}
              >
                {label}
              </button>
            ))}
          </div>
          <span className="text-[12px] tabular-nums text-[var(--text-tertiary)]">
            共 {job.total} 段
          </span>
          <div className="-mr-1 ml-auto">
            <CopyButton
              key={viewMode}
              text=""
              loadText={handleCopyAllLoad}
              disabled={copyAllDisabled}
              label={copyAllLabel}
            />
          </div>
        </div>
      </div>

      {/* 文稿详情（随正文滚动）：一行元信息 + 输出格式徽标 + 一句边界说明 + 按需提示 */}
      <div className="mt-3 rounded-xl border border-[var(--border-secondary)] bg-[var(--surface-secondary)] p-3">
        {metaParts.length > 0 && (
          <p className="text-[12px] text-[var(--text-tertiary)]">{metaParts.join(" · ")}</p>
        )}
        <div className="mt-2 flex flex-wrap items-center gap-1.5">
          <span
            className={[
              "inline-flex items-center rounded-full px-2 py-0.5 text-[11px] font-medium",
              doc !== null && !doc.supports_same_format_export
                ? "bg-amber-500/10 text-amber-800 dark:text-amber-400"
                : "bg-[var(--surface-tertiary)] text-[var(--text-secondary)]",
            ].join(" ")}
          >
            {preservation.badge} · 导出 {exportExt.toUpperCase()}
          </span>
        </div>
        <p className="mt-1.5 text-[12px] leading-relaxed text-[var(--text-secondary)]">
          {preservation.detail}
        </p>
        {warnings.length > 0 && (
          <div className="mt-2 rounded-lg bg-[var(--surface-primary)] px-2.5 py-2">
            <h2 className="text-[12px] font-medium text-[var(--text-secondary)]">
              原文与导出说明
            </h2>
            <ul className="mt-1 space-y-1 pl-4 list-disc text-[12px] leading-relaxed text-[var(--text-secondary)]">
              {warnings.map((w) => (
                <li key={`${w.code}:${w.part ?? ""}`}>{w.message}</li>
              ))}
            </ul>
          </div>
        )}
        <DocumentSourceSummaryBlock job={job} />
        {job.state === "paused" && (
          <p className="mt-2 text-[12px] text-[var(--text-secondary)]">
            翻译已暂停，点「继续翻译」将从下一段接着翻译，已完成的段落不会重译。
          </p>
        )}
        {job.state === "cancelled" && (
          <p className="mt-2 text-[12px] text-[var(--text-secondary)]">
            {job.done + job.failed < job.translatable
              ? "翻译已取消。点「继续翻译」接着处理剩余段落，已完成的段落不会重译。"
              : "翻译已取消，已完成的译文仍可查看。"}
          </p>
        )}
        {job.state === "failed" && (
          <p className="mt-2 text-[12px] text-red-700 dark:text-red-400">
            所有段落都未翻译成功。请检查网络或到「设置 → 翻译源」检查翻译源后，点「重试失败段」。
          </p>
        )}
        {job.state === "partial" && (
          <p className="mt-2 text-[12px] text-orange-700 dark:text-orange-400">
            部分段落翻译失败。导出时未译段落会保留原文，可点「重试失败段」补齐后再导出。
          </p>
        )}
      </div>
      {error && <ErrorBanner message={error} className="mt-2" />}

      {/* 阅读区：译文 / 原文 / 对照（随 main 滚动，上方紧凑工具条始终可见）。
          尚未产出分段时不留一片空白：主内容区什么都不显示，用户无法判断
          是没开始、还在跑，还是已经坏了；同时保留 tabpanel 容器让上方
          阅读方式页签的 aria-controls 始终指向真实存在的面板。 */}
      <div
        id="workspace-view-panel"
        role="tabpanel"
        aria-labelledby={`workspace-view-tab-${viewMode}`}
        className={segments.length > 0 ? "space-y-2 pt-3" : "pt-3"}
      >
        {segments.length === 0 ? (
          <p className="rounded-lg border border-dashed border-[var(--border-secondary)] px-3 py-4 text-[12px] leading-relaxed text-[var(--text-tertiary)] text-pretty">
            {job.state === "pending"
              ? "点上方「开始翻译」，译文会按段落显示在这里。"
              : viewMode === "source"
                ? "文稿分段会陆续显示在这里。"
                : "译文会按段落陆续显示在这里。"}
          </p>
        ) : (
          <>
            {displayedSegments.map((seg) => {
                  const copyText =
                    viewMode === "source" ? seg.source_text : seg.translated_text;
                  const sourceBadge = segmentSourceBadge(seg, job.primary_provider);
                  return (
                    <article
                      key={seg.index}
                      className="rounded-lg bg-[var(--surface-secondary)] px-3 py-2.5"
                    >
                      <div className="flex items-start gap-1.5">
                        <div className="min-w-0 flex-1">
                          {sourceBadge && (
                            <span
                              className={[
                                "mb-1 inline-flex items-center rounded-full px-2 py-0.5 text-[11px] font-medium",
                                sourceBadge.tone === "cache"
                                  ? "bg-amber-500/10 text-amber-800 dark:text-amber-400"
                                  : "bg-blue-500/10 text-blue-700 dark:text-blue-400",
                              ].join(" ")}
                            >
                              {sourceBadge.text}
                            </span>
                          )}
                          {seg.status === "failed" && (
                            <p className="mb-1 text-[12px] font-medium text-red-700 dark:text-red-400">
                              此段翻译失败：
                              {documentErrorMessage(seg.error_code ?? "UNKNOWN")}
                            </p>
                          )}
                          {viewMode !== "source" && seg.translated_text && (
                            <p className="text-[13px] leading-[1.8] text-[var(--text-primary)] whitespace-pre-wrap break-words selectable">
                              {seg.translated_text}
                            </p>
                          )}
                          {viewMode === "translated" && !seg.translated_text && (
                            <p className="text-[12px] text-[var(--text-tertiary)]">
                              {seg.status === "preserved"
                                ? "（无需翻译的内容，保留原文）"
                                : seg.status === "failed"
                                  ? "（未翻译）"
                                  : "（待翻译）"}
                            </p>
                          )}
                          {(viewMode === "source" || viewMode === "compare") && (
                            <p
                              className={[
                                "text-[12.5px] leading-[1.75] whitespace-pre-wrap break-words selectable",
                                viewMode === "compare"
                                  ? "mt-1.5 pt-1.5 border-t border-[var(--border-tertiary)] text-[var(--text-secondary)]"
                                  : "text-[var(--text-primary)]",
                              ].join(" ")}
                            >
                              {seg.source_text}
                            </p>
                          )}
                        </div>
                        {copyText && (
                          <CopyButton
                            compact
                            text={copyText}
                            label={`第 ${seg.index + 1} 段${
                              viewMode === "source" ? "原文" : "译文"
                            }`}
                            className="-mr-1 -mt-1 shrink-0"
                          />
                        )}
                      </div>
                    </article>
                  );
                })}
              {segments.length > displayedSegments.length || job.total > displayedSegments.length ? (
                <div className="flex flex-wrap items-center justify-between gap-2 pt-1 pb-2 text-[12px] text-[var(--text-secondary)]">
                  <span className="tabular-nums">
                    已显示前 {displayedSegments.length} 段，共 {job.total} 段
                  </span>
                  <div className="flex items-center gap-2">
                    <button
                      type="button"
                      className={BTN_SECONDARY}
                      onClick={() =>
                        setVisibleSegmentLimit((n) =>
                          Math.min(job.total, n + SEGMENT_VISIBLE_STEP)
                        )
                      }
                    >
                      再显示{" "}
                      {Math.min(
                        SEGMENT_VISIBLE_STEP,
                        job.total - displayedSegments.length
                      )}{" "}
                      段
                    </button>
                    {job.total <= SEGMENT_VISIBLE_STEP * 2 && (
                      <button
                        type="button"
                        className={BTN_SECONDARY}
                        onClick={() => setVisibleSegmentLimit(job.total)}
                      >
                        显示全部
                      </button>
                    )}
                  </div>
                </div>
              ) : null}
          </>
        )}
      </div>
    </section>
  );
}

/** 翻译来源偏离说明（仅在发生备用源接替或离线缓存结果时展示）与失败原因聚合。
 *  全部段落正常由默认翻译源完成时不展示来源统计，避免把内部调度细节平铺给用户。 */
function DocumentSourceSummaryBlock({ job }: { job: DocumentJobSnapshot }) {
  const summary = summarizeSegmentSources(job.providers, job.primary_provider);
  const errorReasons = summarizeErrorReasons(job.error_reasons);
  const hasDeviations = summary.fallbackCount > 0 || summary.cacheCount > 0;

  return (
    <>
      {hasDeviations && (
        <div
          role="group"
          className="mt-2.5 rounded-lg bg-[var(--surface-primary)] px-2.5 py-2 text-[12px]"
          aria-label="翻译来源分布"
        >
          <p className="font-medium text-[var(--text-secondary)]">部分段落使用了备选来源</p>
          <ul className="mt-1 space-y-0.5 tabular-nums text-[var(--text-secondary)]">
            {summary.fallbackCount > 0 && (
              <li>
                自动切换备选翻译源 {summary.fallbackCount} 段（
                {summary.fallbackSources
                  .map((s) => `${s.label} ${s.count}`)
                  .join("、")}
                ）
              </li>
            )}
            {summary.cacheCount > 0 && (
              <li className="text-amber-800 dark:text-amber-400">
                使用此前翻译结果 {summary.cacheCount} 段
              </li>
            )}
            {summary.noneCount > 0 && (
              <li className="text-[var(--text-tertiary)]">
                原文已是目标语言，保持原样 {summary.noneCount} 段
              </li>
            )}
          </ul>
          {summary.fallbackCount > 0 && (
            <p className="mt-1 text-[11.5px] leading-relaxed text-[var(--text-tertiary)]">
              首选翻译源暂时繁忙或额度不足时，会自动改用其他翻译源完成翻译。
            </p>
          )}
          {summary.cacheCount > 0 && (
            <p className="mt-1 text-[11.5px] leading-relaxed text-amber-800 dark:text-amber-400">
              在线翻译暂时不可用，这些段落使用了之前保存的翻译结果，可能与本次最新翻译略有差异。
            </p>
          )}
        </div>
      )}

      {errorReasons.length > 0 && (
        <div
          role="group"
          className="mt-2 rounded-lg bg-[var(--surface-primary)] px-2.5 py-2 text-[12px]"
          aria-label="失败原因统计"
        >
          <p className="font-medium text-[var(--text-secondary)]">失败原因</p>
          <ul className="mt-1 space-y-0.5 text-[var(--text-secondary)]">
            {errorReasons.map((r) => (
              <li key={r.code} className="tabular-nums">
                {r.label}（{r.count} 段）
              </li>
            ))}
          </ul>
        </div>
      )}
    </>
  );
}
