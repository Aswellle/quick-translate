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

import { useCallback, useEffect, useRef, useState } from "react";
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
import { CopyButton } from "@/components/CopyButton";
import { ConfirmDialog } from "@/components/ConfirmDialog";
import { useTauriEvent } from "@/hooks/useTauriEvent";
import { mergeExternalConfig } from "@/lib/configSync";
import { useConfigStore } from "@/stores/configStore";
import { toast } from "@/components/ToastManager";

/** 单次（非分段）翻译的文本长度上限，与 Rust MAX_TEXT_CHARS 一致。
 *  超过这个长度改走文稿任务，而不是截断。 */
export const MANUAL_MAX_CHARS = 5000;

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

  // ── 文稿模式 ──
  const [doc, setDoc] = useState<ImportedDocumentInfo | null>(null);
  const [job, setJob] = useState<DocumentJobSnapshot | null>(null);
  const [segments, setSegments] = useState<DocumentSegmentView[]>([]);
  const [viewMode, setViewMode] = useState<ViewMode>("translated");
  const [importing, setImporting] = useState(false);
  const [docError, setDocError] = useState<string | null>(null);
  const [exporting, setExporting] = useState(false);
  /** 文稿被敏感门拦截，等待用户显式放行 */
  const [docSensitive, setDocSensitive] = useState(false);
  /** 最近一次已应用的 revision：低于它的进度事件一律丢弃。 */
  const lastRevision = useRef(0);

  const charCount = [...text].length;
  const overLimit = charCount > MANUAL_MAX_CHARS;
  const canSubmit = text.trim().length > 0 && !busy;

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

  // 任务进入终态时拉一次分段（译文只在这时才是完整的）
  useEffect(() => {
    if (!job || !doc) return;
    const terminal = ["completed", "partial", "cancelled", "failed"].includes(job.state);
    if (!terminal) return;
    let cancelled = false;
    void getDocumentSegments(job.job_id)
      .then((views) => {
        if (!cancelled) setSegments(views);
      })
      .catch(() => {
        /* 分段拉取失败不影响进度显示 */
      });
    return () => {
      cancelled = true;
    };
  }, [job?.job_id, job?.state, doc]);

  // 打开窗口时恢复未完成任务（窗口隐藏而非销毁，但重开也应能看到）
  useEffect(() => {
    let cancelled = false;
    void listDocumentJobs()
      .then((jobs) => {
        if (cancelled || jobs.length === 0) return;
        const latest = jobs[jobs.length - 1];
        setJob(latest);
        lastRevision.current = latest.revision;
        setDoc({
          job_id: latest.job_id,
          file_name: latest.file_name,
          format: "",
          page_count: null,
          total_segments: latest.total,
          translatable_segments: latest.translatable,
          total_chars: 0,
          lossy: false,
        });
      })
      .catch(() => {
        /* 没有任务时后端返回空数组，这里不该抛错；静默即可 */
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const runText = useCallback(
    async (force = false) => {
      if (text.trim().length === 0 || busy) return;
      setBusy(true);
      setError(null);
      try {
        const r = await translateText(
          text.trim(),
          targetLang,
          sourceLang === "auto" ? undefined : sourceLang,
          force || undefined
        );
        setResult(r);
        setPendingSensitive(false);
        pendingSensitiveText.current = null;
      } catch (err) {
        const code =
          typeof err === "object" && err && "code" in err
            ? String((err as AppError).code)
            : "UNKNOWN";
        if (code === "SENSITIVE_CONTENT_BLOCKED" && !force) {
          pendingSensitiveText.current = text.trim();
          setPendingSensitive(true);
        } else {
          pendingSensitiveText.current = null;
          setError(ERROR_MESSAGES[code] ?? ERROR_MESSAGES["UNKNOWN"]);
        }
        setResult(null);
      } finally {
        setBusy(false);
      }
    },
    [text, targetLang, sourceLang, busy]
  );

  /** 启动任务；命中敏感门时改为弹确认，而不是报错。 */
  const startJob = useCallback(async (jobId: string) => {
    try {
      await startDocumentJob(jobId);
    } catch (err) {
      const code =
        typeof err === "object" && err && "code" in err
          ? String((err as AppError).code)
          : "UNKNOWN";
      if (code === "SENSITIVE_CONTENT_BLOCKED") {
        setDocSensitive(true);
      } else {
        setDocError(ERROR_MESSAGES[code] ?? ERROR_MESSAGES["UNKNOWN"]);
      }
    }
  }, []);

  /** 长文本走文稿任务（不截断、分段处理）。 */
  const runLongText = useCallback(async () => {
    if (text.trim().length === 0 || importing) return;
    setImporting(true);
    setDocError(null);
    try {
      const info = await createTextDocumentJob(
        text.trim(),
        targetLang,
        sourceLang === "auto" ? undefined : sourceLang
      );
      setDoc(info);
      lastRevision.current = 0;
      setJob({
        job_id: info.job_id,
        revision: 1,
        state: "pending",
        total: info.total_segments,
        translatable: info.translatable_segments,
        done: 0,
        failed: 0,
        progress: 0,
        file_name: info.file_name,
        target_lang: targetLang,
      });
      await startJob(info.job_id);
      setMode("document");
    } catch (err) {
      const code =
        typeof err === "object" && err && "code" in err
          ? String((err as AppError).code)
          : "UNKNOWN";
      setDocError(ERROR_MESSAGES[code] ?? ERROR_MESSAGES["UNKNOWN"]);
    } finally {
      setImporting(false);
    }
  }, [text, targetLang, sourceLang, importing, startJob]);

  const importFile = useCallback(async () => {
    setImporting(true);
    setDocError(null);
    try {
      const path = await pickDocumentFile();
      if (!path) return;
      const info = await importDocumentFromPath(
        path,
        targetLang,
        sourceLang === "auto" ? undefined : sourceLang
      );
      setDoc(info);
      lastRevision.current = 0;
      setSegments([]);
      setJob({
        job_id: info.job_id,
        revision: 1,
        state: "pending",
        total: info.total_segments,
        translatable: info.translatable_segments,
        done: 0,
        failed: 0,
        progress: 0,
        file_name: info.file_name,
        target_lang: targetLang,
      });
      await startJob(info.job_id);
    } catch (err) {
      const code =
        typeof err === "object" && err && "code" in err
          ? String((err as AppError).code)
          : "UNKNOWN";
      setDocError(ERROR_MESSAGES[code] ?? ERROR_MESSAGES["UNKNOWN"]);
    } finally {
      setImporting(false);
    }
  }, [targetLang, sourceLang, startJob]);

  const onPause = useCallback(async () => {
    if (!job) return;
    await pauseDocumentJob(job.job_id).catch(() => undefined);
  }, [job]);

  const onResume = useCallback(async () => {
    if (!job) return;
    await resumeDocumentJob(job.job_id).catch(() => undefined);
  }, [job]);

  const onCancel = useCallback(async () => {
    if (!job) return;
    await cancelDocumentJob(job.job_id).catch(() => undefined);
  }, [job]);

  const onRetry = useCallback(async () => {
    if (!job) return;
    const ok = await retryDocumentJob(job.job_id).catch(() => false);
    if (!ok) toast("没有可重试的分段", "info");
  }, [job]);

  const onExport = useCallback(async () => {
    if (!job) return;
    setExporting(true);
    try {
      const base = doc?.file_name?.replace(/\.[^.]+$/, "") || "译文";
      const fileName = `${base}-译文.txt`;
      const written = await exportDocumentToFile(job.job_id, fileName);
      if (written) toast(`已导出到 ${written}`, "success");
    } catch (err) {
      const code =
        typeof err === "object" && err && "code" in err
          ? String((err as AppError).code)
          : "UNKNOWN";
      toast(ERROR_MESSAGES[code] ?? ERROR_MESSAGES["UNKNOWN"], "error");
    } finally {
      setExporting(false);
    }
  }, [job, doc]);

  const onDiscard = useCallback(async () => {
    if (!job) return;
    await discardDocumentJob(job.job_id).catch(() => undefined);
    setJob(null);
    setDoc(null);
    setSegments([]);
    lastRevision.current = 0;
  }, [job]);

  const isTerminal = job
    ? ["completed", "partial", "cancelled", "failed"].includes(job.state)
    : false;

  return (
    <div className="flex flex-col h-full bg-[var(--surface-primary)] text-[var(--text-primary)]">
      {/* ── 顶栏：模式切换 + 语言控制 ── */}
      <header className="px-4 pt-3 pb-2 shrink-0 border-b border-[var(--border-secondary)]">
        <div
          role="tablist"
          aria-label="翻译模式"
          className="flex items-center gap-1 p-0.5 rounded-lg bg-[var(--surface-secondary)]"
        >
          {(
            [
              ["text", "文本翻译"],
              ["document", "文稿翻译"],
            ] as const
          ).map(([key, label]) => (
            <button
              key={key}
              role="tab"
              aria-selected={mode === key}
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

        <div className="mt-2 flex items-center gap-2">
          <label
            className="text-[12px] text-[var(--text-secondary)] shrink-0"
            htmlFor="workspace-source-lang"
          >
            源语言
          </label>
          <select
            id="workspace-source-lang"
            value={sourceLang}
            onChange={(e) => setSourceLang(e.target.value)}
            className="input-field text-xs py-1.5 flex-1 min-w-0"
          >
            <option value="auto">自动检测</option>
            {SUPPORTED_LANGUAGES.map((lang) => (
              <option key={lang.code} value={lang.code}>
                {lang.name}
              </option>
            ))}
          </select>
          <label
            className="text-[12px] text-[var(--text-secondary)] shrink-0"
            htmlFor="workspace-target-lang"
          >
            目标
          </label>
          <select
            id="workspace-target-lang"
            value={targetLang}
            onChange={(e) => setTargetLangChoice(e.target.value)}
            className="input-field text-xs py-1.5 flex-1 min-w-0"
          >
            {SUPPORTED_LANGUAGES.map((lang) => (
              <option key={lang.code} value={lang.code}>
                {lang.name}
              </option>
            ))}
          </select>
        </div>
      </header>

      {/* ── 内容区：独立滚动 ── */}
      <main className="flex-1 min-h-0 overflow-y-auto">
        {mode === "text" ? (
          <section className="px-4 pt-3" aria-label="文本翻译">
            <textarea
              value={text}
              onChange={(e) => setText(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
                  e.preventDefault();
                  if (overLimit) void runLongText();
                  else void runText();
                }
              }}
              aria-label="要翻译的文本"
              placeholder="输入或粘贴要翻译的文本（Ctrl+Enter 翻译；超过 5000 字符会自动分段）"
              rows={7}
              className="input-field w-full font-normal text-[13px] leading-relaxed resize-none"
              spellCheck={false}
            />
            <div className="pt-1 flex items-center justify-between">
              <span
                className={[
                  "text-[11px] tabular-nums",
                  overLimit
                    ? "text-orange-500 dark:text-orange-400 font-medium"
                    : "text-[var(--text-tertiary)]",
                ].join(" ")}
              >
                {charCount} 字符
                {overLimit && " · 将按文稿分段处理"}
              </span>
            </div>

            {error && (
              <p
                role="alert"
                className="mt-2 px-3 py-2.5 text-[13px] font-medium text-[var(--popup-text-primary)] leading-relaxed rounded-lg bg-[var(--surface-secondary)]"
              >
                {error}
              </p>
            )}

            {result && !error && (
              <div className="mt-2">
                <div className="px-1 pb-1.5 flex items-center gap-2">
                  <span className="text-[11px] font-semibold text-[var(--text-secondary)] tracking-wide uppercase">
                    {result.provider === "cache"
                      ? "本地缓存"
                      : `→ ${PROVIDER_LABELS[result.provider] ?? result.provider}`}
                  </span>
                  {result.truncated && (
                    <span className="text-[10px] text-orange-500 dark:text-orange-400 bg-orange-50 dark:bg-orange-950/30 px-1.5 py-0.5 rounded-md font-medium">
                      超出部分未翻译
                    </span>
                  )}
                </div>
                <div
                  role="status"
                  className="px-3 py-2.5 text-[13.5px] font-medium leading-[1.8] text-[var(--popup-text-primary)] rounded-lg bg-[var(--surface-secondary)] whitespace-pre-wrap break-words selectable"
                >
                  {result.translated_text}
                </div>
                <div className="pt-1.5 flex justify-end">
                  <CopyButton text={result.translated_text} label="复制译文" />
                </div>
              </div>
            )}
          </section>
        ) : (
          <DocumentPanel
            doc={doc}
            job={job}
            segments={segments}
            viewMode={viewMode}
            setViewMode={setViewMode}
            importing={importing}
            exporting={exporting}
            error={docError}
            isTerminal={isTerminal}
            onImport={importFile}
            onPause={onPause}
            onResume={onResume}
            onCancel={onCancel}
            onRetry={onRetry}
            onExport={onExport}
            onDiscard={onDiscard}
          />
        )}
      </main>

      {/* ── 底部主操作（文本模式）── */}
      {mode === "text" && (
        <footer className="px-4 pb-4 pt-2 flex items-center gap-3 shrink-0 border-t border-[var(--border-secondary)]">
          <button
            type="button"
            onClick={() => (overLimit ? void runLongText() : void runText())}
            disabled={!canSubmit || importing}
            className="px-4 py-1.5 rounded-lg text-[12.5px] font-medium bg-[var(--system-blue)] text-white transition-all active:scale-95 shadow-sm disabled:opacity-40 disabled:cursor-not-allowed disabled:active:scale-100"
          >
            {busy || importing ? "处理中…" : overLimit ? "分段翻译" : "翻译"}
          </button>
          <span className="text-[11px] text-[var(--text-tertiary)]">
            {overLimit ? "长文本按段落处理，可暂停与续传" : "Ctrl+Enter 快速翻译"}
          </span>
        </footer>
      )}

      {docSensitive && job && (
        <ConfirmDialog
          title="文稿包含疑似敏感内容"
          description="这份文稿可能包含密钥、令牌或鉴权头等敏感信息，尚未发送。仍要把它发送到翻译服务吗？"
          confirmLabel="仍要翻译"
          onConfirm={() => {
            const jobId = job.job_id;
            setDocSensitive(false);
            void allowDocumentSensitive(jobId)
              .then((ok) => {
                if (!ok) toast("无法放行该文稿", "error");
              })
              .catch(() => toast("放行失败，请重试", "error"));
          }}
          onCancel={() => setDocSensitive(false)}
        />
      )}

      {pendingSensitive && (
        <ConfirmDialog
          title="疑似敏感内容"
          description="这段内容可能包含密钥、令牌或鉴权头等敏感信息，尚未发送。仍要把它发送到翻译服务吗？"
          confirmLabel="仍要翻译"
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
  viewMode: ViewMode;
  setViewMode: (m: ViewMode) => void;
  importing: boolean;
  exporting: boolean;
  error: string | null;
  isTerminal: boolean;
  onImport: () => void;
  onPause: () => void;
  onResume: () => void;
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
  viewMode,
  setViewMode,
  importing,
  exporting,
  error,
  isTerminal,
  onImport,
  onPause,
  onResume,
  onCancel,
  onRetry,
  onExport,
  onDiscard,
}: DocumentPanelProps) {
  if (!job) {
    return (
      <section className="px-4 pt-4" aria-label="文稿翻译">
        <div className="rounded-xl border border-dashed border-[var(--border-primary)] px-4 py-10 text-center">
          <p className="text-[13px] text-[var(--text-secondary)]">
            从本机导入文档开始翻译
          </p>
          <p className="mt-1.5 text-[11.5px] text-[var(--text-tertiary)] leading-relaxed">
            支持 TXT、Markdown、DOCX 与带文本层的 PDF
            <br />
            扫描件暂不支持 OCR；DOCX/PDF 不保留原版式
          </p>
          <button
            type="button"
            onClick={onImport}
            disabled={importing}
            className="mt-4 px-4 py-1.5 rounded-lg text-[12.5px] font-medium bg-[var(--system-blue)] text-white transition-all active:scale-95 shadow-sm disabled:opacity-40"
          >
            {importing ? "导入中…" : "选择文件…"}
          </button>
          {error && (
            <p role="alert" className="mt-3 text-[12px] text-[var(--system-red)]">
              {error}
            </p>
          )}
        </div>
      </section>
    );
  }

  const stateLabel = STATE_LABELS[job.state];
  const canExport = job.state === "completed" || job.state === "partial";

  return (
    <section className="px-4 pt-3 pb-4" aria-label="文稿翻译">
      {/* 文件卡片 */}
      <div className="rounded-lg bg-[var(--surface-secondary)] px-3 py-2.5">
        <div className="flex items-start justify-between gap-2">
          <div className="min-w-0">
            <p className="text-[13px] font-medium truncate" title={job.file_name}>
              {job.file_name}
            </p>
            <p className="mt-0.5 text-[11px] text-[var(--text-tertiary)]">
              {doc?.page_count ? `${doc.page_count} 页 · ` : ""}
              {job.translatable} 段待翻译 · {stateLabel}
              {doc?.lossy && " · 不保留原版式"}
            </p>
          </div>
          <button
            type="button"
            onClick={onDiscard}
            className="shrink-0 px-2 py-1 rounded-md text-[11.5px] text-[var(--text-secondary)] hover:bg-[var(--hover-bg)] transition-colors"
          >
            清除
          </button>
        </div>

        {/* 进度 */}
        <div className="mt-2">
          <div className="flex items-center justify-between text-[11px] text-[var(--text-tertiary)]">
            <span>
              {job.done} / {job.translatable} 段
              {job.failed > 0 && ` · ${job.failed} 段失败`}
            </span>
            <span className="tabular-nums">{job.progress}%</span>
          </div>
          <div
            role="progressbar"
            aria-valuenow={job.progress}
            aria-valuemin={0}
            aria-valuemax={100}
            aria-label="翻译进度"
            className="mt-1 h-1.5 rounded-full bg-[var(--bg-tertiary)] overflow-hidden"
          >
            <div
              className="h-full bg-[var(--system-blue)] transition-[width] duration-200"
              style={{ width: `${job.progress}%` }}
            />
          </div>
        </div>

        {/* 任务操作 */}
        <div className="mt-2.5 flex flex-wrap items-center gap-2">
          {job.state === "running" && (
            <button
              type="button"
              onClick={onPause}
              className="px-2.5 py-1 rounded-md text-[11.5px] font-medium bg-[var(--surface-primary)] border border-[var(--border-primary)] hover:bg-[var(--hover-bg)] transition-colors"
            >
              暂停
            </button>
          )}
          {job.state === "paused" && (
            <button
              type="button"
              onClick={onResume}
              className="px-2.5 py-1 rounded-md text-[11.5px] font-medium bg-[var(--system-blue)] text-white"
            >
              继续
            </button>
          )}
          {!isTerminal && (
            <button
              type="button"
              onClick={onCancel}
              className="px-2.5 py-1 rounded-md text-[11.5px] font-medium text-[var(--system-red)] hover:bg-[var(--hover-bg)] transition-colors"
            >
              取消
            </button>
          )}
          {job.failed > 0 && (
            <button
              type="button"
              onClick={onRetry}
              className="px-2.5 py-1 rounded-md text-[11.5px] font-medium bg-[var(--surface-primary)] border border-[var(--border-primary)] hover:bg-[var(--hover-bg)] transition-colors"
            >
              重试失败段
            </button>
          )}
          {canExport && (
            <button
              type="button"
              onClick={onExport}
              disabled={exporting}
              className="px-2.5 py-1 rounded-md text-[11.5px] font-medium bg-[var(--system-blue)] text-white disabled:opacity-40"
            >
              {exporting ? "导出中…" : "导出译文"}
            </button>
          )}
        </div>
        {job.state === "partial" && (
          <p className="mt-1.5 text-[11px] text-orange-600 dark:text-orange-400">
            部分段落未翻译成功，导出的译文会标注这些段落
          </p>
        )}
      </div>

      {/* 阅读区：译文 / 原文 / 对照 */}
      {segments.length > 0 && (
        <div className="mt-3">
          <div
            role="tablist"
            aria-label="阅读方式"
            className="flex items-center gap-1 mb-2"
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
                role="tab"
                aria-selected={viewMode === key}
                type="button"
                onClick={() => setViewMode(key)}
                className={[
                  "px-2.5 py-1 rounded-md text-[11.5px] font-medium transition-colors",
                  viewMode === key
                    ? "bg-[var(--surface-tertiary)] text-[var(--text-primary)]"
                    : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]",
                ].join(" ")}
              >
                {label}
              </button>
            ))}
            <div className="ml-auto">
              <CopyButton
                text={segments
                  .map((s) => s.translated_text ?? s.source_text)
                  .join("\n\n")}
                label="复制全部"
              />
            </div>
          </div>

          <div className="space-y-2">
            {segments.map((seg) => (
              <article
                key={seg.index}
                className="rounded-lg bg-[var(--surface-secondary)] px-3 py-2"
              >
                {seg.status === "failed" && (
                  <p className="mb-1 text-[10.5px] text-[var(--system-red)]">
                    此段翻译失败{seg.error_code ? `（${seg.error_code}）` : ""}
                  </p>
                )}
                {viewMode !== "source" && seg.translated_text && (
                  <p className="text-[13px] leading-[1.8] whitespace-pre-wrap break-words selectable">
                    {seg.translated_text}
                  </p>
                )}
                {viewMode === "translated" && !seg.translated_text && (
                  <p className="text-[12px] text-[var(--text-tertiary)]">
                    {seg.status === "preserved" ? "（结构标记，保留原文）" : "（待翻译）"}
                  </p>
                )}
                {(viewMode === "source" || viewMode === "compare") && (
                  <p
                    className={[
                      "text-[12.5px] leading-[1.75] whitespace-pre-wrap break-words selectable",
                      viewMode === "compare"
                        ? "mt-1.5 pt-1.5 border-t border-[var(--border-tertiary)] text-[var(--text-secondary)]"
                        : "",
                    ].join(" ")}
                  >
                    {seg.source_text}
                  </p>
                )}
              </article>
            ))}
          </div>
        </div>
      )}

      {error && (
        <p role="alert" className="mt-2 text-[12px] text-[var(--system-red)]">
          {error}
        </p>
      )}
    </section>
  );
}
