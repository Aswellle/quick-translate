// src/components/Toast.tsx
// 单条 Toast 组件（macOS 风格 — 灵动有活力）

import { useEffect, useRef, useState } from "react";

export type ToastType = "error" | "success" | "warning" | "info";

/** Toast 上的动作按钮（Rust 侧 ToastAction 的前端镜像） */
export interface ToastAction {
  /** 动作标识，目前只有 "translate_filtered" */
  id: string;
  label: string;
}

interface ToastProps {
  id: number;
  message: string;
  type?: ToastType;
  duration?: number;
  action?: ToastAction;
  onAction?: (id: string) => void;
  onClose: (id: number) => void;
  /** 错误类条目由管理器标为 alert：assertive 播报，不被 polite 队列拖延 */
  role?: "alert";
}

const TOAST_ICONS: Record<ToastType, React.ReactNode> = {
  error: (
    <svg className="w-4 h-4 shrink-0" viewBox="0 0 16 16" fill="none">
      <circle cx="8" cy="8" r="6.5" stroke="currentColor" strokeWidth="1.3" />
      <path d="M8 5v3M8 10.5v.5" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" />
    </svg>
  ),
  success: (
    <svg className="w-4 h-4 shrink-0" viewBox="0 0 16 16" fill="none">
      <circle cx="8" cy="8" r="6.5" stroke="currentColor" strokeWidth="1.3" />
      <path d="M5 8l2 2 4-4" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  ),
  warning: (
    <svg className="w-4 h-4 shrink-0" viewBox="0 0 16 16" fill="none">
      <path d="M8 2L14.5 13H1.5L8 2z" stroke="currentColor" strokeWidth="1.3" strokeLinejoin="round" />
      <path d="M8 6v3M8 11v.5" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" />
    </svg>
  ),
  info: (
    <svg className="w-4 h-4 shrink-0" viewBox="0 0 16 16" fill="none">
      <circle cx="8" cy="8" r="6.5" stroke="currentColor" strokeWidth="1.3" />
      <path d="M8 7v4M8 5.5V5" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" />
    </svg>
  ),
};

const TOAST_COLORS: Record<ToastType, string> = {
  error:   "text-[var(--status-danger-text)]",
  success: "text-[var(--status-success-text)]",
  warning: "text-[var(--status-warning-text)]",
  info:    "text-[var(--link-text)]",
};

export function ToastItem({
  id,
  message,
  type = "info",
  duration = 5000,
  action,
  onAction,
  onClose,
  role,
}: ToastProps) {
  const [visible, setVisible] = useState(false);
  // 鼠标悬停或键盘焦点移入时暂停自动消失，给用户足够时间读完长提示
  const [paused, setPaused] = useState(false);
  // 带动作或错误类提示不自动消失：它需要用户做决定或看清恢复方法，必须由用户显式关闭
  const sticky = Boolean(action) || type === "error";
  // 管理器每次渲染会传入新的内联 onClose，用 ref 固定回调避免父组件重渲染重置计时器
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  useEffect(() => {
    const show = requestAnimationFrame(() => setVisible(true));
    if (sticky || paused) {
      return () => cancelAnimationFrame(show);
    }
    let fade: ReturnType<typeof setTimeout> | null = null;
    const hide = setTimeout(() => {
      setVisible(false);
      fade = setTimeout(() => onCloseRef.current(id), 250);
    }, duration);
    return () => {
      cancelAnimationFrame(show);
      clearTimeout(hide);
      if (fade) clearTimeout(fade);
    };
  }, [id, duration, sticky, paused]);

  // 带动作按钮的 toast 需要指针事件：容器是 pointer-events-none 的，
  // 按钮自身必须显式恢复 auto，否则点击会穿透到底层窗口。
  const handleAction = () => {
    if (!action) return;
    onAction?.(action.id);
    // 点击动作后立即收起这一条：它的语义是「对刚才那次拦截作出决定」，
    // 决定已作出，提示继续停留只会挡住结果浮窗。
    onClose(id);
  };

  return (
    <div
      role={role}
      onMouseEnter={() => setPaused(true)}
      onMouseLeave={() => setPaused(false)}
      onFocus={() => setPaused(true)}
      onBlur={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setPaused(false);
      }}
      className={[
        "flex items-start gap-2.5 px-3.5 py-2.5 rounded-xl w-fit max-w-[min(24rem,calc(100vw-2rem))] pointer-events-auto",
        "bg-[var(--surface-primary)] dark:bg-[var(--surface-secondary)]",
        "border border-[var(--border-secondary)]",
        "shadow-macos",
        "transition-[opacity,transform] duration-200 ease-out",
        visible ? "opacity-100 translate-y-0 scale-100" : "opacity-0 translate-y-2 scale-95",
        TOAST_COLORS[type],
      ].join(" ")}
    >
      <span className="mt-0.5 shrink-0 inline-flex" aria-hidden="true">
        {TOAST_ICONS[type]}
      </span>
      <span className="flex-1 min-w-0 text-[var(--text-primary)] text-[12.5px] leading-relaxed break-words [overflow-wrap:anywhere]">
        {message}
      </span>
      {action && (
        <button
          type="button"
          onClick={handleAction}
          className="ml-1 self-center shrink-0 min-h-[28px] px-2.5 rounded-md text-[12px] font-medium bg-[var(--accent-fill)] hover:bg-[var(--accent-fill-hover)] text-white transition-[background-color,transform] active:scale-95"
        >
          {action.label}
        </button>
      )}
      <button
        type="button"
        onClick={() => onClose(id)}
        aria-label="关闭通知"
        className="shrink-0 w-6 h-6 -mr-1 flex items-center justify-center rounded-md text-[var(--text-tertiary)] hover:text-[var(--text-primary)] hover:bg-[var(--hover-bg)] transition-colors"
      >
        <svg className="w-3 h-3" viewBox="0 0 12 12" fill="none" aria-hidden="true">
          <path d="M3 3l6 6M9 3l-6 6" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" />
        </svg>
      </button>
    </div>
  );
}
