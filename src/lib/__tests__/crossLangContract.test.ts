// src/lib/__tests__/crossLangContract.test.ts
// 跨语言契约的真实源码扫描（与 events.test.ts / constants.test.ts 的
// 「手工清单」互补）：直接从 src-tauri 源码提取 Rust 实际注册的 command、
// 实际 emit 的事件、error_code() 返回码、SUPPORTED_LANGS、hotkeys::ACTIONS，
// 再对照前端 commands.ts 的 invoke() 与 src/ 下实际 listen 的事件名。
// 目的：手工清单容易在新增 IPC / 事件 / 错误码时漏同步，源码扫描在 CI 中
// 不依赖 Tauri 运行时即可双向拦截漂移。

import { describe, expect, it } from "vitest";
import { EVENTS, SUPPORTED_LANGUAGES } from "../constants";

// 用 Vite 原生 import.meta.glob 以 raw 文本内联读取源码（tsconfig 仅声明
// vite/client 类型、不引入 @types/node，也不需要改构建配置）。
// key 形如 "../../../src-tauri/src/commands/document.rs" 或 "../../hooks/useTauriEvent.ts"。
const RUST_RAW = import.meta.glob("/src-tauri/src/**/*.rs", {
  query: "?raw",
  import: "default",
  eager: true,
}) as Record<string, string>;
const FE_RAW = import.meta.glob(["/src/**/*.ts", "/src/**/*.tsx"], {
  query: "?raw",
  import: "default",
  eager: true,
}) as Record<string, string>;

function readRust(relFromSrcTauri: string): string {
  const key = `/src-tauri/src/${relFromSrcTauri}`;
  const content = RUST_RAW[key];
  if (content === undefined) throw new Error(`未找到 Rust 源文件: ${relFromSrcTauri}`);
  return content;
}

function readFe(relFromFeRoot: string): string {
  const key = `/src/${relFromFeRoot}`;
  const content = FE_RAW[key];
  if (content === undefined) throw new Error(`未找到前端源文件: ${relFromFeRoot}`);
  return content;
}

/** 去掉 Rust 行注释，避免注释里的示例字符串被当成真实代码。 */
function stripLineComments(src: string): string {
  return src
    .split("\n")
    .map((line) => line.replace(/\/\/.*$/, ""))
    .join("\n");
}

describe("跨语言契约源码扫描", () => {
  const libRs = stripLineComments(readRust("lib.rs"));
  const handlerMatch = libRs.match(/tauri::generate_handler!\[([\s\S]*?)\]\)/);
  if (!handlerMatch) throw new Error("未在 lib.rs 找到 generate_handler! 列表");
  const registeredCommands = new Set(
    handlerMatch[1]
      .split(",")
      .map((s) => s.trim().split("::").pop())
      .filter((c): c is string => typeof c === "string" && c.length > 0)
  );

  const commandSrc = readFe("lib/commands.ts");
  // 前端 invoke("snake_case", ...) 与 invoke<T>("snake_case", ...) 均覆盖
  const invokedCommands = new Set(
    Array.from(commandSrc.matchAll(/\binvoke(?:<[^>]*>)?\(\s*["']([a-z0-9_]+)["']/g)).map(
      (m: RegExpMatchArray) => m[1]
    )
  );

  it("commands.ts 调用的每个命令都在 Rust lib.rs 注册", () => {
    const missing = [...invokedCommands].filter((c) => !registeredCommands.has(c));
    expect(missing).toEqual([]);
  });

  it("Rust 注册的命令除明确保留给后端/兼容调用的 4 项外都有前端封装", () => {
    // 前端统一走 commands.ts；以下 4 个命令由后端内部/托盘/单键外部入口保留，
    // 前端有对应组合入口（get_provider_status / set_config_batch / ToastManager
    // 本地队列 / set_config_batch("auto_start")），不直接 invoke：
    const BACKEND_OR_COMPAT_ONLY = [
      "list_providers", // 前端改读 get_provider_status（含健康态）
      "set_config", // 前端统一走 set_config_batch 保证原子批次
      "notify_toast", // 前端本地 toast() + 后端 emit_toast 广播共用 toast 事件
      "set_autostart", // 前端走 set_config_batch("auto_start") 与 applyConfig 同一路径
    ];
    const unwrapped = [...registeredCommands]
      .filter((c) => !invokedCommands.has(c))
      .sort();
    expect(unwrapped).toEqual([...BACKEND_OR_COMPAT_ONLY].sort());
  });

  it("set_config / auto_start 等保留说明与实际调用面一致（set_config 确实被 set_config_batch 取代）", () => {
    expect(commandSrc).toContain('invoke("set_config_batch"');
    expect(commandSrc).not.toContain('invoke("set_config"');
    expect(commandSrc).not.toContain('invoke("set_autostart"');
  });

  it("Rust 实际 emit 的事件与前端实际 listen 的事件双向闭合", () => {
    const rustEmits = new Set<string>();
    for (const raw of Object.values(RUST_RAW)) {
      const code = stripLineComments(raw);
      for (const m of code.matchAll(/\.emit(?:_to)?\(\s*"([^"]+)"/g)) {
        rustEmits.add(m[1]);
      }
      // 常量引用的事件名（如 EVENT_DOCUMENT_PROGRESS = "document-progress"）
      for (const m of code.matchAll(/const\s+EVENT_[A-Z_]+\s*:\s*&str\s*=\s*"([^"]+)"/g)) {
        rustEmits.add(m[1]);
      }
    }

    const feListens = new Set<string>();
    const tsFiles = Object.keys(FE_RAW).sort();
    for (const file of tsFiles) {
      const code = FE_RAW[file];
      for (const m of code.matchAll(/\blisten(?:<[^>]*>)?\(\s*"([^"]+)"/g)) {
        feListens.add(m[1]);
      }
      for (const m of code.matchAll(/useTauriEvent(?:<[^>]*>)?\(\s*([A-Z_]+(?:\.[A-Z_]+)?|"[^"]+")/g)) {
        const token = m[1];
        if (token.startsWith('"')) {
          feListens.add(token.slice(1, -1));
        } else if (token.startsWith("EVENTS.")) {
          const key = token.slice("EVENTS.".length) as keyof typeof EVENTS;
          expect(EVENTS[key], `EVENTS.${key} 必须存在`).toBeTruthy();
          feListens.add(EVENTS[key]);
        }
      }
    }

    // 前端只监听了部分命名事件的特殊场景：三方来源（useTauriEvent 传 EVENTS.*）
    // 在正则覆盖之外，做一次显式兜底扫描避免漏抓。
    for (const file of tsFiles) {
      const code = FE_RAW[file];
      for (const m of code.matchAll(/\bEVENTS\.([A-Z_]+)/g)) {
        const key = m[1] as keyof typeof EVENTS;
        if (EVENTS[key]) feListens.add(EVENTS[key]);
      }
    }

    expect([...rustEmits].filter((e) => !feListens.has(e))).toEqual([]);
    expect([...feListens].filter((e) => !rustEmits.has(e))).toEqual([]);
  });

  it("Rust error_code() 的每个返回码都在前端 ERROR_MESSAGES 中", async () => {
    const { ERROR_MESSAGES } = await import("../constants");
    const errRs = stripLineComments(readRust("error.rs"));
    const codes = Array.from(errRs.matchAll(/Self::[A-Za-z]+(?:\s*\{[^}]*\}|\([^)]*\))?\s*=>\s*"([A-Z][A-Z0-9_]+)"/g)).map(
      (m: RegExpMatchArray) => m[1]
    );
    expect(codes.length).toBeGreaterThan(15);
    const missing = codes.filter((c) => !(c in ERROR_MESSAGES));
    expect(missing).toEqual([]);
  });

  it("语言白名单与快捷键动作 id / 配置键两侧一致", () => {
    const typesRs = stripLineComments(readRust("types.rs"));
    const langsMatch = typesRs.match(/SUPPORTED_LANGS:\s*&\[&str\]\s*=\s*&\[([\s\S]*?)\];/);
    expect(langsMatch).toBeTruthy();
    const rustLangs = Array.from(langsMatch![1].matchAll(/"([a-z-]+)"/g)).map((m: RegExpMatchArray) => m[1]);
    const feLangs = SUPPORTED_LANGUAGES.map((l) => l.code);
    expect([...feLangs].sort()).toEqual([...rustLangs].sort());

    const hotkeysRs = stripLineComments(
      readRust("system/hotkeys.rs")
    );
    const actionsMatch = hotkeysRs.match(/pub const ACTIONS:[\s\S]*?=\s*&\[([\s\S]*?)\];/);
    expect(actionsMatch).toBeTruthy();
    const rustActionKeys = Array.from(
      actionsMatch![1].matchAll(/config_key:\s*"([^"]+)"/g)
    ).map((m: RegExpMatchArray) => m[1]);

    const feHotkeys = readFe("lib/hotkeys.ts");
    const feKeyBlock = feHotkeys.match(/HOTKEY_CONFIG_KEYS[^=]*=\s*\{([\s\S]*?)\};/)![1];
    const feConfigKeys = Array.from(feKeyBlock.matchAll(/:\s*"([^"]+)"/g)).map((m: RegExpMatchArray) => m[1]);
    expect([...feConfigKeys].sort()).toEqual([...rustActionKeys].sort());
  });

  it("StructurePreservation 的 serde 线值与前端联合类型一致（Full 必须为 structure_preserved）", () => {
    const adapterRs = stripLineComments(
      readRust("domain/document_adapter.rs")
    );
    const enumBlock = adapterRs.match(
      /pub enum StructurePreservation\s*\{([\s\S]*?)\n\}/
    )![1];
    // 从 serde(rename = "...") + 变体名 对里提取线值
    const wireByVariant = new Map<string, string>();
    for (const m of enumBlock.matchAll(/#\[serde\(rename\s*=\s*"([^"]+)"\)\]\s*([A-Z][A-Za-z]+)/g)) {
      wireByVariant.set(m[2], m[1]);
    }
    expect(wireByVariant.get("Full")).toBe("structure_preserved");
    expect(wireByVariant.get("Partial")).toBe("partial");
    expect(wireByVariant.get("TextOnly")).toBe("text_only");

    const cmdTs = readFe("lib/commands.ts");
    const unionMatch = cmdTs.match(
      /export type StructurePreservation\s*=\s*([^;]+);/
    );
    expect(unionMatch).toBeTruthy();
    const feValues = Array.from(unionMatch![1].matchAll(/"([^"]+)"/g)).map((m: RegExpMatchArray) => m[1]);
    expect([...feValues].sort()).toEqual([...wireByVariant.values()].sort());
  });
});
