// src/components/useModalDialog.ts
// 模态对话框共用的焦点与键盘契约：打开时记录触发元素并把首焦点放到
// 初始焦点位、把背景祖先链上的兄弟节点设为 inert，Tab 在对话框内循环，
// Escape 取消，关闭时移除 inert 并把焦点还给触发元素。
//
// ConfirmDialog 与 ExportDialog 共用这一份实现，避免两个对话框的
// 焦点陷阱、背景冻结与焦点归还行为各改各的。

import { useEffect, useRef } from "react";

const FOCUSABLE_SELECTOR =
  'button:not([disabled]):not([tabindex="-1"]), [href], input:not([disabled]):not([tabindex="-1"]), select:not([disabled]):not([tabindex="-1"]), textarea:not([disabled]):not([tabindex="-1"])';

function containsDialog(el: Element): boolean {
  if (el.getAttribute("role") === "alertdialog" || el.getAttribute("role") === "dialog") {
    return true;
  }
  return el.querySelector('[role="alertdialog"], [role="dialog"]') !== null;
}

export function useModalDialog(onCancel: () => void) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const initialFocusRef = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    const previousFocus =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;

    initialFocusRef.current?.focus();

    // 背景（对话框祖先链上每一层的兄弟节点）设为 inert：焦点、点击与
    // 辅助技术都进不去。已打开的另一个对话框不能被一起冻结。
    const marked: Element[] = [];
    let node: Element | null = dialogRef.current;
    while (node && node !== document.body) {
      const parent: Element | null = node.parentElement;
      if (!parent) break;
      for (const sibling of Array.from(parent.children)) {
        if (sibling === node) continue;
        if (sibling.getAttribute("inert") !== null) continue;
        if (containsDialog(sibling)) continue;
        sibling.setAttribute("inert", "");
        marked.push(sibling);
      }
      node = parent;
    }

    return () => {
      for (const el of marked) el.removeAttribute("inert");
      if (previousFocus && previousFocus.isConnected) {
        previousFocus.focus();
      }
    };
  }, []);

  useEffect(() => {
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onCancel();
        return;
      }
      if (e.key === "Tab" && dialogRef.current) {
        const focusables = Array.from(
          dialogRef.current.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)
        );
        if (focusables.length < 2) return;
        const first = focusables[0];
        const last = focusables[focusables.length - 1];
        const active = document.activeElement;
        if (!e.shiftKey && active === last) {
          e.preventDefault();
          first.focus();
        } else if (e.shiftKey && active === first) {
          e.preventDefault();
          last.focus();
        } else if (!dialogRef.current.contains(active)) {
          // 焦点意外落到对话框外（例如 background 的 inert 生效前）
          e.preventDefault();
          (e.shiftKey ? last : first).focus();
        }
      }
    };
    window.addEventListener("keydown", handleKeyDown, true);
    return () => window.removeEventListener("keydown", handleKeyDown, true);
  }, [onCancel]);

  return { dialogRef, initialFocusRef };
}
