// src/lib/__tests__/commands.test.ts
// commands.ts 是前端唯一的 invoke() 出口（CLAUDE.md 约束）。
// 这些测试锁住「包装函数名 → Rust 命令名」与「位置参数 → camelCase 键名」的映射：
// Rust 侧参数名一旦改名而这里没同步，TypeScript 类型检查不会报错，只有运行时失败。

import { beforeEach, describe, expect, it, vi } from "vitest";

const { invokeMock, listenMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(async () => null),
  listenMock: vi.fn(async () => () => {}),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock }));

import * as cmd from "../commands";

describe("commands.ts invoke 封装参数映射", () => {
  beforeEach(() => {
    invokeMock.mockClear();
    listenMock.mockClear();
    invokeMock.mockResolvedValue(null);
  });

  function lastCall() {
    expect(invokeMock).toHaveBeenCalledTimes(1);
    return invokeMock.mock.calls[0] as unknown as [string, Record<string, unknown> | undefined];
  }

  it("文本翻译透传 camelCase 参数与 noHistory / force", async () => {
    await cmd.translateText("hello", "zh", "en", true, true);
    expect(lastCall()).toEqual([
      "translate_text",
      { text: "hello", targetLang: "zh", sourceLang: "en", force: true, noHistory: true },
    ]);
  });

  it("历史查询与计数区分 params 对象与顶层 camelCase 字段", async () => {
    await cmd.queryHistory({ limit: 20, offset: 0, source_type: "manual", starred_only: true });
    expect(lastCall()).toEqual([
      "query_history",
      { params: { limit: 20, offset: 0, source_type: "manual", starred_only: true } },
    ]);

    invokeMock.mockClear();
    await cmd.countHistory("foo", true, "manual", "en→zh", "google");
    expect(lastCall()).toEqual([
      "count_history",
      { search: "foo", starredOnly: true, sourceType: "manual", languagePair: "en→zh", provider: "google" },
    ]);
  });

  it("历史导出、统计区间与收藏开关", async () => {
    await cmd.exportHistory();
    expect(invokeMock.mock.calls[0]).toEqual(["export_history"]);

    invokeMock.mockClear();
    await cmd.exportHistory({ search: "knowledge", source_type: "clipboard", starred_only: true });
    expect(lastCall()).toEqual([
      "export_history",
      {
        params: {
          search: "knowledge",
          source_type: "clipboard",
          starred_only: true,
          limit: 0,
          offset: 0,
        },
      },
    ]);

    invokeMock.mockClear();
    await cmd.exportHistoryToFile("h.md", "# hi");
    expect(lastCall()).toEqual(["export_history_to_file", { fileName: "h.md", contents: "# hi" }]);

    invokeMock.mockClear();
    await cmd.getStatsRange(100, 200);
    expect(lastCall()).toEqual(["get_stats_range", { startMs: 100, endMs: 200 }]);

    invokeMock.mockClear();
    await cmd.toggleStarRecord("rec-1");
    expect(lastCall()).toEqual(["toggle_star_record", { id: "rec-1" }]);
  });

  it("文稿命令族：路径/语言/jobId/分页/导出文件名全部 camelCase", async () => {
    await cmd.importDocumentFromPath("C:/a.html", "zh", "en");
    expect(lastCall()).toEqual([
      "import_document_from_path",
      { path: "C:/a.html", targetLang: "zh", sourceLang: "en" },
    ]);

    invokeMock.mockClear();
    await cmd.createTextDocumentJob("长文本", "ja", "en");
    expect(lastCall()).toEqual([
      "create_text_document_job",
      { text: "长文本", targetLang: "ja", sourceLang: "en" },
    ]);

    const singleArgCommands: Array<[(id: string) => Promise<unknown>, string]> = [
      [cmd.startDocumentJob, "start_document_job"],
      [cmd.allowDocumentSensitive, "allow_document_sensitive"],
      [cmd.pauseDocumentJob, "pause_document_job"],
      [cmd.resumeDocumentJob, "resume_document_job"],
      [cmd.cancelDocumentJob, "cancel_document_job"],
      [cmd.retryDocumentJob, "retry_document_job"],
      [cmd.getDocumentJob, "get_document_job"],
      [cmd.discardDocumentJob, "discard_document_job"],
      [cmd.renderDocumentExport, "render_document_export"],
    ];
    for (const [fn, rustName] of singleArgCommands) {
      invokeMock.mockClear();
      await fn("job-42");
      expect(lastCall()).toEqual([rustName, { jobId: "job-42" }]);
    }

    invokeMock.mockClear();
    await cmd.getDocumentSegments("job-1", 10, 20);
    expect(lastCall()).toEqual(["get_document_segments", { jobId: "job-1", offset: 10, limit: 20 }]);

    invokeMock.mockClear();
    await cmd.getDocumentSegments("job-1");
    expect(lastCall()).toEqual(["get_document_segments", { jobId: "job-1" }]);

    invokeMock.mockClear();
    await cmd.exportDocumentToFile("job-1", "报告-译文.html");
    expect(lastCall()).toEqual([
      "export_document_to_file",
      { jobId: "job-1", fileName: "报告-译文.html" },
    ]);
  });

  it("术语表增删改查与导入导出的参数键与 Rust 形参一致", async () => {
    await cmd.listGlossaryEntries("en", "zh");
    expect(lastCall()).toEqual(["list_glossary_entries", { sourceLang: "en", targetLang: "zh" }]);

    invokeMock.mockClear();
    await cmd.clearGlossary("ja", "zh");
    expect(lastCall()).toEqual(["clear_glossary", { sourceLang: "ja", targetLang: "zh" }]);

    invokeMock.mockClear();
    await cmd.importGlossaryCsv("en", "zh", "a,b");
    expect(lastCall()).toEqual([
      "import_glossary_csv",
      { sourceLang: "en", targetLang: "zh", content: "a,b" },
    ]);

    invokeMock.mockClear();
    const input = { source_lang: "en", target_lang: "zh", source_term: "s", target_term: "t" };
    await cmd.updateGlossaryEntry(7, input);
    expect(lastCall()).toEqual(["update_glossary_entry", { id: 7, input }]);
  });

  it("候选凭证临时验证命令透传 camelCase providerId 与 credentials", async () => {
    invokeMock.mockResolvedValueOnce(true as unknown as null);
    await expect(
      cmd.validateProviderWithCredentials("deepl", { deepl_api_key: "candidate-key" })
    ).resolves.toBe(true);
    expect(lastCall()).toEqual([
      "validate_provider_with_credentials",
      { providerId: "deepl", credentials: { deepl_api_key: "candidate-key" } },
    ]);
  });

  it("跨窗口同步关闭通知透传 key 参数", async () => {
    await cmd.dismissToast("sensitive-filter");
    expect(lastCall()).toEqual(["dismiss_toast", { key: "sensitive-filter" }]);
  });

  it("浮窗几何与主题材质、配置批写与设置窗口直达参数", async () => {
    await cmd.setPopupTheme(true, false);
    expect(lastCall()).toEqual(["set_popup_theme", { dark: true, followSystem: false }]);

    invokeMock.mockClear();
    await cmd.resizePopup(520, 300);
    expect(lastCall()).toEqual(["resize_popup", { width: 520, height: 300 }]);

    invokeMock.mockClear();
    await cmd.setConfigBatch([["target_lang", '"zh"']]);
    expect(lastCall()).toEqual(["set_config_batch", { updates: [["target_lang", '"zh"']] }]);

    invokeMock.mockClear();
    await cmd.setPopupTransparency(true);
    expect(lastCall()).toEqual(["set_popup_transparency", { enhanced: true }]);

    invokeMock.mockClear();
    await cmd.getPopupMaterialStatus();
    expect(invokeMock.mock.calls[0]).toEqual(["get_popup_material_status"]);

    invokeMock.mockClear();
    await cmd.clearProviderCredentials("deepl");
    expect(lastCall()).toEqual(["clear_provider_credentials", { providerId: "deepl" }]);

    invokeMock.mockClear();
    await cmd.openSettingsWindow("provider");
    expect(lastCall()).toEqual(["open_settings_window", { tab: "provider" }]);

    invokeMock.mockClear();
    await cmd.openSettingsWindow();
    expect(lastCall()).toEqual(["open_settings_window", { tab: null }]);
  });

  it("onRuntimeStatusChanged 订阅 runtime-status-changed 并解包 payload", async () => {
    let received: unknown = null;
    const off = await cmd.onRuntimeStatusChanged((s) => {
      received = s;
    });
    expect(listenMock).toHaveBeenCalledWith(
      "runtime-status-changed",
      expect.any(Function)
    );
    const handler = (listenMock.mock.calls[0] as unknown[])[1] as (e: {
      payload: unknown;
    }) => void;
    handler({ payload: { overall: "healthy" } });
    expect(received).toEqual({ overall: "healthy" });
    expect(typeof off).toBe("function");
  });
});
