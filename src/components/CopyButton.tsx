// src/components/CopyButton.tsx
// 复制按钮（macOS 风格）

import { useState, useCallback, useRef, useEffect } from "react";
import { copyToClipboard } from "@/lib/commands";
import { toast } from "@/components/ToastManager";

interface CopyButtonProps {
  text: string;
  className?: string;
  label?: string;
  /** 只显示图标（用于段落级等紧凑场景）；可访问名称取自 label。 */
  compact?: boolean;
}

export function CopyButton({
  text,
  className = "",
  label = "复制",
  compact = false,
}: CopyButtonProps) {
  const [copied, setCopied] = useState(false);

  const copiedTimer = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    return () => {
      if (copiedTimer.current) clearTimeout(copiedTimer.current);
    };
  }, []);

  const handleCopy = useCallback(async () => {
    try {
      await copyToClipboard(text);
      setCopied(true);
      if (copiedTimer.current) clearTimeout(copiedTimer.current);
      copiedTimer.current = setTimeout(() => setCopied(false), 1200);
    } catch (err) {
      // 复制是浮窗的主操作，静默失败看起来像按钮坏了 —— 走全局 toast
      console.error("复制失败:", err);
      toast("复制失败，请重试", "error");
    }
  }, [text]);

  // label 可能是动词短语（「复制译文」）或名词（「译文」）—— 标题统一成「复制…」
  const actionLabel = label.startsWith("复制") ? label : `复制${label}`;
  const title = copied ? "已复制" : actionLabel;

  return (
    <button
      type="button"
      onClick={handleCopy}
      title={title}
      aria-label={compact ? title : undefined}
      className={[
        "inline-flex items-center gap-1 rounded-md text-[12.5px] font-medium",
        compact ? "p-1.5" : "px-2 py-1",
        "transition-all duration-150",
        "hover:bg-[var(--hover-bg)] active:bg-[var(--active-bg)]",
        "active:scale-95",
        copied
          ? "text-green-800 dark:text-green-400"
          : "text-[var(--text-secondary)] hover:text-[var(--copy-hover-text)]",
        className,
      ].join(" ")}
    >
      {copied ? (
        <>
          <svg
            className="w-3.5 h-3.5 animate-checkmark"
            viewBox="0 0 16 16"
            fill="none"
            aria-hidden="true"
          >
            <path
              d="M3 8.5l3.5 3.5 6.5-7"
              stroke="currentColor"
              strokeWidth="1.8"
              strokeLinecap="round"
              strokeLinejoin="round"
            />
          </svg>
          {!compact && <span>已复制</span>}
        </>
      ) : (
        <>
          <svg
            className="w-3.5 h-3.5"
            viewBox="0 0 16 16"
            fill="none"
            aria-hidden="true"
          >
            <rect
              x="5"
              y="5"
              width="8"
              height="8.5"
              rx="1.5"
              stroke="currentColor"
              strokeWidth="1.3"
            />
            <path
              d="M4 11V3.5A1.5 1.5 0 015.5 2H11a1.5 1.5 0 011.5 1.5V9"
              stroke="currentColor"
              strokeWidth="1.3"
              strokeLinecap="round"
            />
          </svg>
          {!compact && <span>{label}</span>}
        </>
      )}
    </button>
  );
}
