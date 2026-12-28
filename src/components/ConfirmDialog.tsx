// src/components/ConfirmDialog.tsx
// 通用确认浮层（破坏性操作守卫）。
//
// 从 HistoryWindow 内联版本抽出并补齐键盘可及性：打开时焦点落到「取消」
// （破坏性对话框的首选焦点位是安全选项），Escape 触发取消，Tab 在
// 对话框内循环，背景内容设为 inert，关闭时焦点还回触发元素。历史单条
// 删除与「清空全部」共用同一组件，避免两个入口的确认行为各改各的。

import { useId } from "react";
import { useModalDialog } from "./useModalDialog";

interface ConfirmDialogProps {
  title: string;
  description: string;
  confirmLabel: string;
  /** 取消按钮文字：默认「取消」；安全拒绝类确认可写成「暂不翻译」等明确动作。 */
  cancelLabel?: string;
  onConfirm: () => void;
  onCancel: () => void;
  /**
   * danger（默认）：删除/清除等不可逆破坏性操作，红图标 + 红按钮；
   * warning：知情授权确认（如「敏感内容仍要发送」）—— 用琥珀图标 + 主蓝确认按钮，
   * 避免把「允许发送」误导成「删除数据」。
   */
  tone?: "danger" | "warning";
}

export function ConfirmDialog({
  title,
  description,
  confirmLabel,
  cancelLabel = "取消",
  onConfirm,
  onCancel,
  tone = "danger",
}: ConfirmDialogProps) {
  const isWarning = tone === "warning";
  const titleId = useId();
  const descriptionId = useId();
  // 首焦点落在「取消」：误按 Enter/Space 得到的是安全结果
  const { dialogRef, initialFocusRef: cancelRef } = useModalDialog(onCancel);

  return (
    <div
      className="absolute inset-0 z-50 flex items-center justify-center bg-black/20 dark:bg-black/40 backdrop-blur-sm"
      onClick={onCancel}
    >
      <div
        ref={dialogRef}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={titleId}
        aria-describedby={descriptionId}
        className="mx-6 p-5 rounded-2xl shadow-macos-lg w-full max-w-xs animate-scale-in bg-[var(--surface-primary)] dark:bg-[var(--surface-secondary)] border border-[var(--border-secondary)]"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-start gap-3">
          <div
            className={
              isWarning
                ? "w-9 h-9 rounded-full bg-amber-500/10 flex items-center justify-center shrink-0"
                : "w-9 h-9 rounded-full bg-red-50 dark:bg-red-950/30 flex items-center justify-center shrink-0"
            }
          >
            {isWarning ? (
              <svg
                className="w-5 h-5 text-amber-700 dark:text-amber-400"
                viewBox="0 0 20 20"
                fill="none"
                aria-hidden="true"
              >
                <path
                  d="M10 6.5v4m0 3v.01M4.93 15.5h10.14c.75 0 1.22-.81.85-1.47L10.85 4.8a.95.95 0 0 0-1.7 0l-5.07 9.23c-.37.66.1 1.47.85 1.47z"
                  stroke="currentColor"
                  strokeWidth="1.5"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                />
              </svg>
            ) : (
              <svg className="w-5 h-5 text-[var(--status-danger-text)]" viewBox="0 0 20 20" fill="none" aria-hidden="true">
                <path d="M9 11V7m0 6v.5M5.07 16h9.86A2 2 0 0016.8 13L11.9 4a2 2 0 00-3.8 0L3.2 13a2 2 0 001.87 3z" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
              </svg>
            )}
          </div>
          <div className="min-w-0 pt-0.5">
            <p id={titleId} className="text-[13.5px] font-semibold leading-snug text-[var(--text-primary)] text-balance">{title}</p>
            <p id={descriptionId} className="text-[12.5px] leading-relaxed text-[var(--text-secondary)] mt-1.5 text-pretty">{description}</p>
          </div>
        </div>
        <div className="flex flex-wrap gap-2 justify-end mt-4">
          <button
            ref={cancelRef}
            type="button"
            onClick={onCancel}
            className="px-3.5 py-2 min-h-[32px] rounded-lg text-[12.5px] font-medium border border-[var(--border-primary)] text-[var(--text-secondary)] hover:bg-[var(--hover-bg)] transition-colors"
          >
            {cancelLabel}
          </button>
          <button
            type="button"
            onClick={onConfirm}
            className={
              isWarning
                ? "px-3.5 py-2 min-h-[32px] rounded-lg text-[12.5px] font-medium bg-[var(--accent-fill)] hover:bg-[var(--accent-fill-hover)] text-white transition-[background-color,transform] active:scale-95 shadow-sm"
                : "px-3.5 py-2 min-h-[32px] rounded-lg text-[12.5px] font-medium bg-[var(--danger-fill)] hover:bg-[var(--danger-fill-hover)] text-white transition-[background-color,transform] active:scale-95 shadow-sm"
            }
          >
            {confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
