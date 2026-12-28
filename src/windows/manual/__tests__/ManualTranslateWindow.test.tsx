// src/windows/manual/__tests__/ManualTranslateWindow.test.tsx
// 翻译工作区（`#manual`）的行为契约：
// - 文本模式与剪贴板路径共用同一翻译核心（经 translate_text 命令）
// - 超长文本不再禁用按钮，而是改走文稿分段任务（不静默截断）
// - 空文本不发起请求
// - 文稿进度事件按 job_id + revision 过滤过时事件

// @vitest-environment jsdom
import { describe, expect, it, vi, beforeEach } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { ManualTranslateWindow, MANUAL_MAX_CHARS } from "../ManualTranslateWindow";
import { useConfigStore } from "@/stores/configStore";
import type { AppConfig } from "@/lib/commands";

vi.mock("@/lib/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/lib/commands")>();
  return {
    ...actual,
    translateText: vi.fn(),
    pickDocumentFile: vi.fn(),
    importDocumentFromPath: vi.fn(),
    createTextDocumentJob: vi.fn(),
    startDocumentJob: vi.fn(),
    pauseDocumentJob: vi.fn(),
    resumeDocumentJob: vi.fn(),
    cancelDocumentJob: vi.fn(),
    retryDocumentJob: vi.fn(),
    getDocumentJob: vi.fn(),
    getDocumentSegments: vi.fn(async () => []),
    listDocumentJobs: vi.fn(async () => []),
    discardDocumentJob: vi.fn(),
    exportDocumentToFile: vi.fn(),
  };
});

// 事件层 mock：捕获监听器，测试直接驱动它。
// 用 vi.hoisted：vi.mock 的工厂会被提升到文件顶部执行，直接引用顶层 const
// 会落进暂时性死区（TDZ）导致工厂抛错，Vitest 随即退回真实 listen —— 在
// jsdom 里真实 listen 没有 __TAURI_INTERNALS__ 会抛错，监听器永不注册。
const { listeners } = vi.hoisted(() => ({
  listeners: new Map<string, (e: unknown) => void>(),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (event: string, cb: (e: unknown) => void) => {
    listeners.set(event, cb);
    return () => {};
  },
}));

import {
  translateText,
  createTextDocumentJob,
  discardDocumentJob,
} from "@/lib/commands";

const mockedTranslate = vi.mocked(translateText);
const mockedCreateJob = vi.mocked(createTextDocumentJob);
const mockedDiscard = vi.mocked(discardDocumentJob);

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function setInput(container: HTMLElement, value: string) {
  const textarea = container.querySelector("textarea")!;
  const setter = Object.getOwnPropertyDescriptor(
    window.HTMLTextAreaElement.prototype,
    "value"
  )!.set!;
  act(() => {
    setter.call(textarea, value);
    textarea.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

/** 按出现顺序选下拉框（0 = 源语言，1 = 目标语言）。 */
function setSelect(container: HTMLElement, index: number, value: string) {
  const selects = container.querySelectorAll("select");
  const select = selects[index] as HTMLSelectElement | undefined;
  expect(select, `第 ${index} 个 select 必须存在`).toBeTruthy();
  act(() => {
    select!.value = value;
    select!.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

/** 底部主操作按钮：精确匹配「翻译」/「翻译中…」/「分段翻译」/「正在准备…」。
 *  不能只用 /翻译$/ —— 顶部两个模式标签「文本翻译」「文稿翻译」也以此结尾。 */
function submitButton(container: HTMLElement): HTMLButtonElement {
  const btn = Array.from(container.querySelectorAll("footer button")).find((b) =>
    /^(翻译|翻译中…|分段翻译|正在准备…)$/.test((b.textContent ?? "").trim())
  );
  expect(btn, "底部翻译按钮必须存在").toBeTruthy();
  return btn as HTMLButtonElement;
}

describe("ManualTranslateWindow", () => {
  let container: HTMLElement;
  let root: Root;

  beforeEach(() => {
    vi.clearAllMocks();
    listeners.clear();
    useConfigStore.setState({ config: null, isLoaded: false });
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  function render() {
    act(() => {
      root.render(<ManualTranslateWindow />);
    });
  }

  /** 目标语言下拉（按出现顺序第 1 个 select 的 value） */
  function targetSelectValue(container: HTMLElement): string {
    const selects = container.querySelectorAll("select");
    return (selects[1] as HTMLSelectElement).value;
  }

  it("配置晚于挂载到达时，目标语言跟随配置更新", () => {
    render();
    expect(targetSelectValue(container)).toBe("zh");

    const cfg = { target_lang: "ja" } as AppConfig;
    act(() => {
      useConfigStore.getState().setConfig(cfg);
    });
    expect(targetSelectValue(container)).toBe("ja");
  });

  it("用户选择目标语言后，配置刷新不覆盖该选择", () => {
    render();
    setSelect(container, 1, "ja");
    act(() => {
      useConfigStore.getState().setConfig({ target_lang: "en" } as AppConfig);
    });
    expect(targetSelectValue(container)).toBe("ja");
  });

  it("输入文本点击翻译：调用 translate_text 并展示结果与来源标识", async () => {
    mockedTranslate.mockResolvedValue({
      source_text: "hello",
      translated_text: "你好",
      detected_source_lang: "en",
      target_lang: "zh",
      provider: "deepl",
      duration_ms: 120,
      truncated: false,
    });
    render();
    setInput(container, "hello");
    await act(async () => {
      submitButton(container).click();
    });

    expect(mockedTranslate).toHaveBeenCalledTimes(1);
    expect(mockedTranslate).toHaveBeenCalledWith("hello", "zh", undefined, undefined, undefined);
    expect(container.textContent).toContain("你好");
    expect(container.textContent).toContain("DeepL");
    expect(container.textContent).not.toContain("未保存到历史");
  });

  it("开启「不存历史」后翻译请求携带 noHistory=true 并显示徽标，关闭后恢复默认", async () => {
    mockedTranslate.mockResolvedValue({
      source_text: "secret",
      translated_text: "秘密",
      detected_source_lang: "en",
      target_lang: "zh",
      provider: "deepl",
      duration_ms: 80,
      truncated: false,
    });
    render();
    const checkbox = container.querySelector<HTMLInputElement>(
      'footer input[type="checkbox"]'
    )!;
    expect(checkbox, "底部必须有「不存历史」勾选框").toBeTruthy();
    expect(checkbox.checked).toBe(false);

    act(() => {
      checkbox.click();
    });
    expect(checkbox.checked).toBe(true);
    expect(checkbox.getAttribute("aria-describedby")).toBe("workspace-no-history-hint");

    setInput(container, "secret");
    await act(async () => {
      submitButton(container).click();
    });
    expect(mockedTranslate).toHaveBeenLastCalledWith("secret", "zh", undefined, undefined, true);
    expect(container.textContent).toContain("未保存到历史");

    // 关闭开关后再次翻译：不再传 noHistory，也不贴「未写入」徽标
    act(() => {
      checkbox.click();
    });
    setInput(container, "normal");
    await act(async () => {
      submitButton(container).click();
    });
    expect(mockedTranslate).toHaveBeenLastCalledWith("normal", "zh", undefined, undefined, undefined);
    expect(container.textContent).not.toContain("未保存到历史");
  });

  it("修改原文或切换目标语言后清掉旧译文，不再展示与当前输入不符的结果", async () => {
    mockedTranslate.mockResolvedValue({
      source_text: "Knowledge is power.",
      translated_text: "知识就是力量。",
      detected_source_lang: "en",
      target_lang: "zh",
      provider: "deepl",
      duration_ms: 120,
      truncated: false,
    });
    render();
    setInput(container, "Knowledge is power.");
    await act(async () => {
      submitButton(container).click();
    });
    expect(container.textContent).toContain("知识就是力量。");

    // 修改原文后旧译文立即清空
    setInput(container, "Climbing mountains.");
    expect(container.textContent).not.toContain("知识就是力量。");

    // 重新翻译出结果后切换目标语言，旧语言译文同样清空
    await act(async () => {
      submitButton(container).click();
    });
    expect(container.textContent).toContain("知识就是力量。");
    setSelect(container, 1, "en");
    expect(container.textContent).not.toContain("知识就是力量。");
  });

  it("选择显式源语言后随翻译请求下发", async () => {
    mockedTranslate.mockResolvedValue({
      source_text: "hello",
      translated_text: "你好",
      detected_source_lang: "en",
      target_lang: "zh",
      provider: "deepl",
      duration_ms: 10,
      truncated: false,
    });
    render();
    setSelect(container, 0, "en");
    setInput(container, "hello");
    await act(async () => {
      submitButton(container).click();
    });
    expect(mockedTranslate).toHaveBeenCalledWith("hello", "zh", "en", undefined, undefined);
  });

  it("空文本不发起请求", async () => {
    render();
    setInput(container, "   ");
    await act(async () => {
      submitButton(container).click();
    });
    expect(mockedTranslate).not.toHaveBeenCalled();
  });

  it("空输入禁用态主按钮使用中性底色而非整按钮低透明度", () => {
    render();
    const btn = submitButton(container);
    expect(btn.disabled).toBe(true);
    expect(btn.className).not.toContain("disabled:opacity-40");
    expect(btn.className).toContain("disabled:bg-[var(--surface-tertiary)]");
    expect(btn.className).toContain("disabled:text-[var(--text-secondary)]");
  });

  /** config-changed 契约回归：窗口 hide 而非销毁、store 只在挂载时加载
   *  一次 —— 带外写入若不被合并，翻译会静默译向旧目标。 */
  it("config-changed 带外写入合并进 store，翻译目标随新值", async () => {
    mockedTranslate.mockResolvedValue({
      source_text: "hello",
      translated_text: "こんにちは",
      detected_source_lang: "en",
      target_lang: "ja",
      provider: "deepl",
      duration_ms: 10,
      truncated: false,
    });
    render();
    await act(async () => {});
    act(() => {
      useConfigStore.setState({
        config: { target_lang: "zh" } as AppConfig,
        isLoaded: true,
      });
    });

    const cfg = { target_lang: "ja" } as AppConfig;
    const handler = listeners.get("config-changed");
    expect(handler, "config-changed 监听器必须已注册").toBeTruthy();
    act(() => {
      handler!({ payload: cfg, event: "config-changed", id: 0, channel: null });
    });
    expect(targetSelectValue(container)).toBe("ja");

    setInput(container, "hello");
    await act(async () => {
      submitButton(container).click();
    });
    expect(mockedTranslate).toHaveBeenCalledWith("hello", "ja", undefined, undefined, undefined);
  });

  /** 长文本不再被截断或禁用：改走文稿分段任务。 */
  it("超长文本改走文稿分段任务，不静默截断", async () => {
    mockedCreateJob.mockResolvedValue({
      job_id: "job-1",
      file_name: "文本",
      format: "text",
      page_count: null,
      total_segments: 3,
      translatable_segments: 3,
      total_chars: MANUAL_MAX_CHARS + 10,
      lossy: false,
      export_extension: "txt",
      structure_preservation: "text_only",
      supports_same_format_export: false,
      warnings: [],
      notes: [],
    });
    render();
    setInput(container, "a".repeat(MANUAL_MAX_CHARS + 10));

    const btn = submitButton(container);
    expect(btn.textContent).toContain("分段翻译");
    await act(async () => {
      btn.click();
    });

    expect(mockedTranslate).not.toHaveBeenCalled();
    expect(mockedCreateJob).toHaveBeenCalledTimes(1);
  });

  it("后端 truncated 标记转为可见提示", async () => {
    mockedTranslate.mockResolvedValue({
      source_text: "x",
      translated_text: "y",
      detected_source_lang: "en",
      target_lang: "zh",
      provider: "google",
      duration_ms: 10,
      truncated: true,
    });
    render();
    setInput(container, "x");
    await act(async () => {
      submitButton(container).click();
    });
    expect(container.textContent).toContain("内容较长，仅翻译了前半部分");
  });

  it("错误按契约文案展示，不透传上游原始消息", async () => {
    mockedTranslate.mockRejectedValue({ code: "AUTH_ERROR", message: "raw 401" });
    render();
    setInput(container, "hello");
    await act(async () => {
      submitButton(container).click();
    });
    expect(container.textContent).not.toContain("raw 401");
    expect(container.textContent!.length).toBeGreaterThan(0);
  });

  it("缓存命中结果显示「本地缓存」而不是裸 provider 串", async () => {
    mockedTranslate.mockResolvedValue({
      source_text: "hello",
      translated_text: "你好",
      detected_source_lang: "en",
      target_lang: "zh",
      provider: "cache",
      duration_ms: 1,
      truncated: false,
    });
    render();
    setInput(container, "hello");
    await act(async () => {
      submitButton(container).click();
    });
    expect(container.textContent).toContain("本地缓存");
  });

  it("敏感内容拦截弹确认框，确认后带 force 重试", async () => {
    mockedTranslate
      .mockRejectedValueOnce({ code: "SENSITIVE_CONTENT_BLOCKED", message: "blocked" })
      .mockResolvedValueOnce({
        source_text: "token",
        translated_text: "令牌",
        detected_source_lang: "en",
        target_lang: "zh",
        provider: "deepl",
        duration_ms: 5,
        truncated: false,
      });
    render();
    setInput(container, "token");
    await act(async () => {
      submitButton(container).click();
    });
    expect(container.textContent).toContain("疑似敏感信息");

    const confirm = Array.from(container.querySelectorAll("button")).find((b) =>
      /仍要翻译/.test(b.textContent ?? "")
    );
    expect(confirm, "确认按钮必须存在").toBeTruthy();
    await act(async () => {
      confirm!.click();
    });
    expect(mockedTranslate).toHaveBeenLastCalledWith("token", "zh", undefined, true, undefined);
  });

  it("过时的文稿进度事件被丢弃", async () => {
    render();
    await act(async () => {});

    // 切到文稿模式看空状态
    const docTab = Array.from(container.querySelectorAll('[role="tab"]')).find((b) =>
      /文稿翻译/.test(b.textContent ?? "")
    );
    expect(docTab, "文稿模式标签必须存在").toBeTruthy();
    act(() => {
      (docTab as HTMLButtonElement).click();
    });

    const docHandler = listeners.get("document-progress");
    expect(docHandler, "document-progress 监听器必须已注册").toBeTruthy();
    // 没有当前任务时，任何事件都不应改变界面
    act(() => {
      docHandler!({
        payload: {
          job_id: "ghost",
          revision: 5,
          state: "running",
          total: 2,
          translatable: 2,
          done: 1,
          failed: 0,
          progress: 50,
          file_name: "x.txt",
          target_lang: "zh",
        },
        event: "document-progress",
        id: 0,
        channel: null,
      });
    });
    // 未建立任务 → 仍显示文稿空状态
    expect(container.textContent).toContain("从本机导入文档开始翻译");
  });

  it("清空按钮同时清掉输入、结果与错误状态", async () => {
    mockedTranslate.mockResolvedValue({
      source_text: "hello",
      translated_text: "你好",
      detected_source_lang: "en",
      target_lang: "zh",
      provider: "deepl",
      duration_ms: 10,
      truncated: false,
    });
    render();
    setInput(container, "hello");
    await act(async () => {
      submitButton(container).click();
    });
    expect(container.textContent).toContain("你好");

    const clear = Array.from(container.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "清空"
    );
    expect(clear, "有输入时清空按钮必须出现").toBeTruthy();
    act(() => {
      clear!.click();
    });
    expect((container.querySelector("textarea") as HTMLTextAreaElement).value).toBe("");
    expect(container.textContent).not.toContain("你好");
  });

  it("交换源语言与目标语言，自动检测时 aria-disabled 并说明原因", async () => {
    render();
    const swap = () =>
      container.querySelector(
        'button[aria-label="交换源语言与目标语言"]'
      ) as HTMLButtonElement | null;
    expect(swap(), "交换按钮必须存在").toBeTruthy();
    expect(swap()!.getAttribute("aria-disabled"), "源为自动检测时不可交换").toBe(
      "true"
    );
    expect(swap()!.getAttribute("aria-describedby")).toBe("workspace-swap-hint");
    expect(container.querySelector('[id="workspace-swap-hint"]')!.textContent).toContain(
      "不能交换"
    );
    // 可聚焦但点击无效：语言保持不变
    act(() => {
      swap()!.click();
    });
    expect((container.querySelectorAll("select")[0] as HTMLSelectElement).value).toBe(
      "auto"
    );

    setSelect(container, 0, "en");
    setSelect(container, 1, "ja");
    expect(swap()!.getAttribute("aria-disabled")).toBeNull();
    expect(swap()!.getAttribute("aria-describedby")).toBeNull();
    act(() => {
      swap()!.click();
    });
    expect((container.querySelectorAll("select")[0] as HTMLSelectElement).value).toBe("ja");
    expect((container.querySelectorAll("select")[1] as HTMLSelectElement).value).toBe("en");
  });

  it("字符计数显示 N / 5000", () => {
    render();
    setInput(container, "abc");
    expect(container.textContent).toContain("3 / 5000 字符");
  });

  it("状态与错误经稳定的 live region 播报，正文不再动态插入 role", async () => {
    mockedTranslate
      .mockRejectedValueOnce({ code: "AUTH_ERROR", message: "raw 401" })
      .mockResolvedValueOnce({
        source_text: "hello",
        translated_text: "你好",
        detected_source_lang: "en",
        target_lang: "zh",
        provider: "deepl",
        duration_ms: 10,
        truncated: false,
      });
    render();
    const status = () => container.querySelector('[role="status"]')!;
    const alert = () => container.querySelector('[role="alert"]')!;
    expect(status().textContent).toBe("");
    expect(alert().textContent).toBe("");

    setInput(container, "hello");
    await act(async () => {
      submitButton(container).click();
    });
    expect(alert().textContent).toContain("翻译服务密钥");
    expect(container.querySelectorAll('[role="status"]').length).toBe(1);
    expect(container.querySelectorAll('[role="alert"]').length).toBe(1);

    await act(async () => {
      submitButton(container).click();
    });
    expect(alert().textContent).toBe("");
    expect(status().textContent).toBe("翻译完成");
    expect(container.querySelectorAll('[role="status"]').length).toBe(1);
  });

  it("翻译在途时修改文本：旧请求的迟到结果被丢弃，且可立即再次翻译", async () => {
    const first = deferred<{
      source_text: string;
      translated_text: string;
      detected_source_lang: string;
      target_lang: string;
      provider: string;
      duration_ms: number;
      truncated: boolean;
    }>();
    mockedTranslate
      .mockReturnValueOnce(first.promise)
      .mockResolvedValueOnce({
        source_text: "new",
        translated_text: "新结果",
        detected_source_lang: "en",
        target_lang: "zh",
        provider: "deepl",
        duration_ms: 5,
        truncated: false,
      });
    render();
    setInput(container, "old");
    act(() => {
      submitButton(container).click();
    });
    expect(submitButton(container).getAttribute("aria-disabled")).toBe("true");

    // 修改文本作废在途请求：忙碌状态解除
    setInput(container, "new");
    expect(submitButton(container).getAttribute("aria-disabled")).toBeNull();

    // 旧请求此刻才返回，不得覆盖当前界面
    await act(async () => {
      first.resolve({
        source_text: "old",
        translated_text: "旧结果",
        detected_source_lang: "en",
        target_lang: "zh",
        provider: "deepl",
        duration_ms: 5,
        truncated: false,
      });
    });
    expect(container.textContent).not.toContain("旧结果");

    await act(async () => {
      submitButton(container).click();
    });
    expect(mockedTranslate).toHaveBeenLastCalledWith("new", "zh", undefined, undefined, undefined);
    expect(container.textContent).toContain("新结果");
  });

  it("翻译在途时清空：迟到结果不写回", async () => {
    const pending = deferred<{
      source_text: string;
      translated_text: string;
      detected_source_lang: string;
      target_lang: string;
      provider: string;
      duration_ms: number;
      truncated: boolean;
    }>();
    mockedTranslate.mockReturnValueOnce(pending.promise);
    render();
    setInput(container, "hello");
    act(() => {
      submitButton(container).click();
    });
    const clear = Array.from(container.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "清空"
    );
    expect(clear).toBeTruthy();
    act(() => {
      clear!.click();
    });
    await act(async () => {
      pending.resolve({
        source_text: "hello",
        translated_text: "迟到译文",
        detected_source_lang: "en",
        target_lang: "zh",
        provider: "deepl",
        duration_ms: 5,
        truncated: false,
      });
    });
    expect(container.textContent).not.toContain("迟到译文");
    expect((container.querySelector("textarea") as HTMLTextAreaElement).value).toBe("");
  });

  it("长文本建任务在途时修改文本：丢弃已创建的任务，不切到文稿模式", async () => {
    const pending = deferred<{
      job_id: string;
      file_name: string;
      format: string;
      page_count: null;
      total_segments: number;
      translatable_segments: number;
      total_chars: number;
      lossy: boolean;
      export_extension: string;
      structure_preservation: "text_only";
      supports_same_format_export: boolean;
      warnings: [];
      notes: [];
    }>();
    mockedCreateJob.mockReturnValueOnce(pending.promise);
    mockedDiscard.mockResolvedValue(true);
    render();
    setInput(container, "a".repeat(MANUAL_MAX_CHARS + 10));
    act(() => {
      submitButton(container).click();
    });
    setInput(container, "short");

    await act(async () => {
      pending.resolve({
        job_id: "job-stale",
        file_name: "文本",
        format: "text",
        page_count: null,
        total_segments: 3,
        translatable_segments: 3,
        total_chars: MANUAL_MAX_CHARS + 10,
        lossy: false,
        export_extension: "txt",
        structure_preservation: "text_only",
        supports_same_format_export: false,
        warnings: [],
        notes: [],
      });
    });

    expect(mockedDiscard).toHaveBeenCalledWith("job-stale");
    expect(container.querySelector("textarea"), "仍停留在文本模式").toBeTruthy();
  });

  it("超长文本创建分段任务失败时在文本页内联显示错误，不静默留在无反馈状态", async () => {
    mockedCreateJob.mockRejectedValueOnce({ code: "CONFIG_ERROR", message: "bad" });
    render();
    setInput(container, "a".repeat(MANUAL_MAX_CHARS + 10));
    const btn = submitButton(container);
    expect(btn.textContent).toContain("分段翻译");
    await act(async () => {
      btn.click();
    });
    expect(mockedCreateJob).toHaveBeenCalledTimes(1);
    expect(container.querySelector("textarea"), "失败后仍停留在文本页").toBeTruthy();
    expect(container.textContent).toContain("操作未能完成，请重试");
  });
});
