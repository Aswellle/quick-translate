// e2e/scenarios/document-structured.mjs
// 结构化文稿（HTML 提示属性 / RTF 页眉页脚）真实端到端联调。
//
// 覆盖（真实二进制 + 真实 IPC + 真实文件系统 + 真实 SQLite + 真实 manual 窗口 UI）：
// - 通过 import_document_from_path 导入合成 HTML 与 RTF 文件
// - structure_preservation 线值 = "structure_preserved"，UI 徽标显示「保留格式与排版」
// - RTF 页眉页脚告警透传；HTML script/隐藏文本不进入翻译分段
// - 真实翻译（Google 免费端点可达时收束到 completed/partial；若纯网络错误失败按环境边界显式标注）
// - 真实导出落盘：扩展名由后端强制（HTML → .html，RTF → .rtf）、源文件字节不变、
//   同名再导出生成新文件、不残留 .qt-export-*.tmp 临时文件
// - 真实 manual 窗口内切换「译文 / 原文 / 对照」视图与点击「导出 HTML」按钮
// - 文稿全文（含提示属性文字）绝不写入历史记录

import { writeFileSync, readFileSync, readdirSync, mkdirSync, existsSync } from "node:fs";
import { join } from "node:path";
import {
  launchApp,
  connectMainWindow,
  connectToWindow,
  shutdown,
  assert,
  sleep,
} from "../harness.mjs";

async function waitForJobTerminal(page, jobId, timeoutMs = 120000) {
  const deadline = Date.now() + timeoutMs;
  let snap = await page.invoke("get_document_job", { jobId });
  while (Date.now() < deadline) {
    snap = await page.invoke("get_document_job", { jobId });
    if (["completed", "partial", "failed", "cancelled"].includes(snap.state)) {
      return snap;
    }
    await sleep(500);
  }
  throw new Error(`文稿任务 ${jobId} 未在超时内收束到终态，当前 state=${snap.state}`);
}

function isNetworkEnvironmentOnly(snap) {
  if (snap.state !== "failed" && snap.state !== "partial") return false;
  const codes = (snap.error_reasons ?? []).map((r) => r.code ?? "");
  return (
    codes.length > 0 &&
    codes.every((c) => /^(NETWORK|CONNECT|PROTOCOL|TIMEOUT|ALL_PROVIDERS_FAILED)/.test(c))
  );
}

async function remountManualOnDocumentTab(ws, expectedFileName) {
  await ws.evaluate(`window.location.hash = "#idle"`);
  await sleep(300);
  await ws.evaluate(`window.location.hash = "#manual"`);
  await ws.waitFor(`!!document.querySelector("#workspace-mode-tab-document")`, {
    timeoutMs: 10000,
  });
  await sleep(800);
  await ws.evaluate(`document.querySelector("#workspace-mode-tab-document").click()`);
  await ws.waitFor(`document.body.textContent.includes(${JSON.stringify(expectedFileName)})`, {
    timeoutMs: 10000,
  });
}

export async function run() {
  const app = await launchApp();
  try {
    const main = await connectMainWindow(app.port);
    await main.invoke("set_config_batch", {
      updates: [["clipboard_monitor_enabled", "false"]],
    });

    const workDir = join(app.dataDir, "e2e-docs");
    const exportDir = join(workDir, "exports");
    mkdirSync(exportDir, { recursive: true });
    await main.invoke("set_config_batch", { updates: [["export_dir", exportDir]] });

    const htmlRaw =
      `<!doctype html><html><head><meta charset="utf-8"><title>Quarterly Report</title>` +
      `<script>var scriptOnlyMarker = "SCRIPT_MUST_NOT_TRANSLATE";</script></head>` +
      `<body><h1>Quarterly summary overview</h1>` +
      `<p title="Read the full quarterly report">Revenue grew steadily this quarter.</p>` +
      `<img src="chart.png" alt="Quarterly revenue chart">` +
      `<div hidden>SECRET_HIDDEN_DOM_NODE</div></body></html>`;
    const htmlPath = join(workDir, "sample.html");
    writeFileSync(htmlPath, htmlRaw, "utf8");
    const htmlBytesBefore = readFileSync(htmlPath);

    const rtfRaw =
      `{\\rtf1\\ansi{\\header \\pard\\plain Confidential Header\\par}` +
      `{\\footer Page Footer Line\\par}\\pard\\plain Main body paragraph text\\par}`;
    const rtfPath = join(workDir, "sample.rtf");
    writeFileSync(rtfPath, rtfRaw, "utf8");
    const rtfBytesBefore = readFileSync(rtfPath);

    await main.invoke("open_manual_window");
    const ws = await connectToWindow(app.port, "#manual", { timeoutMs: 20000 });
    try {
      await ws.waitFor(`!!document.querySelector("#workspace-mode-tab-document")`, {
        timeoutMs: 15000,
      });
      await ws.evaluate(`document.querySelector("#workspace-mode-tab-document").click()`);
      await ws.waitFor(
        `document.querySelector("#workspace-mode-tab-document").getAttribute("aria-selected") === "true"`,
        { timeoutMs: 5000 }
      );

      // ── HTML ──
      const htmlInfo = await ws.invoke("import_document_from_path", {
        path: htmlPath,
        targetLang: "zh",
        sourceLang: "en",
      });
      assert(htmlInfo.format === "html", `HTML format 应为 html，实际 ${htmlInfo.format}`);
      assert(
        htmlInfo.structure_preservation === "structure_preserved",
        `HTML structure_preservation 线值应为 structure_preserved，实际 ${htmlInfo.structure_preservation}`
      );
      assert(htmlInfo.export_extension === "html", "HTML export_extension 应为 html");

      await remountManualOnDocumentTab(ws, "sample.html");
      const panelText = await ws.evaluate(
        `document.querySelector("#workspace-mode-panel-document").textContent`
      );
      assert(
        panelText.includes("保留格式与排版"),
        `HTML 卡片应显示「保留格式与排版」徽标: ${panelText.slice(0, 300)}`
      );
      assert(panelText.includes("导出 HTML"), "HTML 卡片应显示「导出 HTML」格式说明");
      assert(!panelText.includes("仅纯文本"), "HTML 卡片不得落入「仅纯文本」兜底分支");

      await ws.invoke("start_document_job", { jobId: htmlInfo.job_id });
      const htmlFinal = await waitForJobTerminal(ws, htmlInfo.job_id);
      const htmlSegs = await ws.invoke("get_document_segments", { jobId: htmlInfo.job_id });
      const segTexts = htmlSegs.map((s) => s.source_text).join("|");
      assert(segTexts.includes("Quarterly summary overview"), "HTML 正文进入分段");
      assert(segTexts.includes("Read the full quarterly report"), "HTML title 提示属性进入分段");
      assert(segTexts.includes("Quarterly revenue chart"), "HTML alt 提示属性进入分段");
      assert(!segTexts.includes("SCRIPT_MUST_NOT_TRANSLATE"), "HTML script 内容不得进入分段");
      assert(!segTexts.includes("SECRET_HIDDEN_DOM_NODE"), "HTML hidden 元素不得进入分段");

      if (isNetworkEnvironmentOnly(htmlFinal)) {
        console.log(
          `    [环境跳过] HTML 翻译源不可达（${JSON.stringify(htmlFinal.error_reasons)}），仅验证到分段/状态机层`
        );
      } else {
        assert(
          htmlFinal.state === "completed" || htmlFinal.state === "partial",
          `HTML 任务应收束到 completed/partial（实际 ${htmlFinal.state}, failed=${htmlFinal.failed}, 错误=${JSON.stringify(htmlFinal.error_reasons)}）`
        );
        assert(
          Array.isArray(htmlFinal.providers) && htmlFinal.providers.length >= 1,
          "有完成段时必须有来源分布 providers"
        );
      }

      await ws.waitFor(`!!document.querySelector("#workspace-view-tab-source")`, { timeoutMs: 8000 });
      for (const id of [
        "workspace-view-tab-source",
        "workspace-view-tab-compare",
        "workspace-view-tab-translated",
      ]) {
        await ws.evaluate(`document.querySelector("#${id}").click()`);
        await ws.waitFor(
          `document.querySelector("#${id}").getAttribute("aria-selected") === "true"`,
          { timeoutMs: 4000 }
        );
        if (id === "workspace-view-tab-source") {
          // 「原文」视图必须展示 HTML 正文原文（提示属性也属于正文单元）
          await ws.waitFor(
            `document.querySelector("#workspace-view-panel").textContent.includes("Quarterly summary overview")`,
            { timeoutMs: 5000 }
          );
        }
      }
      const translatedPanelText = await ws.evaluate(
        `document.querySelector("#workspace-view-panel").textContent`
      );
      assert(
        translatedPanelText.trim().length > 0 &&
          (htmlFinal.failed > 0 || !translatedPanelText.includes("（待翻译）")),
        "译文视图在任务完成后不应残留「（待翻译）」占位"
      );
      if (htmlFinal.done > 0 && !isNetworkEnvironmentOnly(htmlFinal)) {
        assert(
          !translatedPanelText.includes("Quarterly summary overview"),
          "译文视图完成段应显示译文而非英文原文（对照/原文视图才显示原文）"
        );
      }

      const htmlExportable = htmlFinal.state === "completed" || htmlFinal.state === "partial";
      if (htmlExportable) {
        const htmlOut = await ws.invoke("export_document_to_file", {
          jobId: htmlInfo.job_id,
          fileName: "report-translated.exe",
        });
        assert(
          typeof htmlOut === "string" && htmlOut.endsWith(".html"),
          `导出路径应以 .html 结尾: ${htmlOut}`
        );
        assert(existsSync(htmlOut), "导出的 HTML 文件必须真实存在");
        const htmlOutContent = readFileSync(htmlOut, "utf8");
        assert(htmlOutContent.includes("<h1"), "导出 HTML 保留 <h1> 结构");
        assert(htmlOutContent.includes('src="chart.png"'), "导出 HTML 保留 img src 属性");
        assert(
          Buffer.compare(htmlBytesBefore, readFileSync(htmlPath)) === 0,
          "源 HTML 文件字节不得改变"
        );

        const htmlOut2 = await ws.invoke("export_document_to_file", {
          jobId: htmlInfo.job_id,
          fileName: "report-translated.html",
        });
        assert(htmlOut2 !== htmlOut, "同名导出应生成去重后的新文件路径");

        await ws.evaluate(
          `(() => {
            const btn = [...document.querySelectorAll("button")].find(
              (b) => (b.textContent ?? "").trim() === "导出 HTML"
            );
            if (btn && !btn.disabled) btn.click();
          })()`
        );
        await sleep(2000);
        const exportedCount = readdirSync(exportDir).filter((n) => n.endsWith(".html")).length;
        assert(exportedCount >= 3, `UI「导出 HTML」按钮应真实落盘（当前 ${exportedCount} 个 .html）`);
        console.log("    [通过] HTML 结构导出落盘、扩展名强制、源文件不变、同名去重、UI 导出按钮全部验证");
      } else {
        // 未收束到可导出态（如全段网络失败 failed）：导出防线必须拒绝且源文件不变
        const expErr = await ws.evaluate(
          `window.__TAURI_INTERNALS__.invoke("export_document_to_file", { jobId: ${JSON.stringify(htmlInfo.job_id)}, fileName: "should-fail.html" })
            .then(() => ({ code: null })).catch((e) => ({ code: e && e.code }))`,
          { awaitPromise: true }
        );
        assert(expErr.code === "CONFIG_ERROR", `failed 任务不允许导出，应返回 CONFIG_ERROR，实际 ${JSON.stringify(expErr)}`);
        assert(Buffer.compare(htmlBytesBefore, readFileSync(htmlPath)) === 0, "源 HTML 文件字节不得改变");
        console.log("    [环境跳过] Google 不可达致任务 failed：HTML 成功导出落盘/UI 导出按钮未在本轮重测（Google 可达轮已实测通过）；已验证未完成任务导出拒绝防线 CONFIG_ERROR");
      }

      // 清除 HTML 任务，为 RTF 卡片腾出面板位置
      await ws.evaluate(
        `(() => {
          const btn = [...document.querySelectorAll("button")].find(
            (b) => (b.textContent ?? "").trim() === "清除"
          );
          if (btn) btn.click();
        })()`
      );
      await sleep(400);
      await ws.evaluate(
        `(() => {
          const dlg = document.querySelector('[role="alertdialog"]');
          if (!dlg) return;
          const ok = [...dlg.querySelectorAll("button")].find(
            (b) => (b.textContent ?? "").trim() === "放弃翻译"
          );
          if (ok) ok.click();
        })()`
      );
      await ws.waitFor(`document.body.textContent.includes("从本机导入文档开始翻译")`, {
        timeoutMs: 8000,
      });

      // ── RTF ──
      const rtfInfo = await ws.invoke("import_document_from_path", {
        path: rtfPath,
        targetLang: "zh",
        sourceLang: "en",
      });
      assert(
        rtfInfo.format === "rtf" && rtfInfo.structure_preservation === "structure_preserved",
        "RTF 结构保留等级"
      );
      assert(
        rtfInfo.warnings.some((w) => w.code === "rtf_header_footer_translated"),
        `RTF 应有页眉页脚翻译告警: ${JSON.stringify(rtfInfo.warnings)}`
      );

      await remountManualOnDocumentTab(ws, "sample.rtf");
      const rtfPanelText = await ws.evaluate(
        `document.querySelector("#workspace-mode-panel-document").textContent`
      );
      assert(rtfPanelText.includes("保留格式与排版"), "RTF 卡片显示「保留格式与排版」");
      assert(rtfPanelText.includes("页眉"), "RTF 原文与导出说明区展示页眉页脚提示");

      await ws.invoke("start_document_job", { jobId: rtfInfo.job_id });
      const rtfFinal = await waitForJobTerminal(ws, rtfInfo.job_id);
      if (isNetworkEnvironmentOnly(rtfFinal)) {
        console.log(
          `    [环境跳过] RTF 翻译源不可达（${JSON.stringify(rtfFinal.error_reasons)}），跳过成功导出落盘（Google 可达轮已实测 \header/\footer 写回通过）`
        );
        if (rtfFinal.state !== "completed" && rtfFinal.state !== "partial") {
          const rtfExpErr = await ws.evaluate(
            `window.__TAURI_INTERNALS__.invoke("export_document_to_file", { jobId: ${JSON.stringify(rtfInfo.job_id)}, fileName: "x.rtf" })
              .then(() => ({ code: null })).catch((e) => ({ code: e && e.code }))`,
            { awaitPromise: true }
          );
          assert(rtfExpErr.code === "CONFIG_ERROR", "失败终态 RTF 同样禁止导出");
        }
        assert(Buffer.compare(rtfBytesBefore, readFileSync(rtfPath)) === 0, "源 RTF 文件字节不得改变");
      } else {
        assert(
          rtfFinal.state === "completed" || rtfFinal.state === "partial",
          `RTF 任务应收束到 completed/partial，实际 ${rtfFinal.state}`
        );
        const rtfOut = await ws.invoke("export_document_to_file", {
          jobId: rtfInfo.job_id,
          fileName: "sample-译文.html",
        });
        assert(rtfOut.endsWith(".rtf"), `RTF 导出扩展名强制为 .rtf，实际 ${rtfOut}`);
        const rtfOutRaw = readFileSync(rtfOut, "utf8");
        assert(rtfOutRaw.includes("\\rtf1"), "导出 RTF 含 RTF 头");
        assert(
          rtfOutRaw.includes("\\header") && rtfOutRaw.includes("\\footer"),
          "导出 RTF 保留页眉页脚控制组"
        );
        assert(
          Buffer.compare(rtfBytesBefore, readFileSync(rtfPath)) === 0,
          "源 RTF 文件字节不得改变"
        );
      }

      const leftovers = readdirSync(exportDir).filter((n) => n.includes(".qt-export-"));
      assert(leftovers.length === 0, `导出目录不得残留临时文件: ${leftovers.join(",")}`);

      await sleep(1500);
      const history = await ws.invoke("query_history", { params: { limit: 100, offset: 0 } });
      const leaked = (history ?? []).filter(
        (r) =>
          String(r.source_text).includes("Quarterly summary") ||
          String(r.source_text).includes("Read the full quarterly") ||
          String(r.source_text).includes("Main body paragraph text") ||
          String(r.source_text).includes("Confidential Header")
      );
      assert(
        leaked.length === 0,
        `文稿正文/提示属性绝不能写入历史: ${JSON.stringify(leaked.map((r) => r.source_text))}`
      );
    } finally {
      ws.close();
    }
  } finally {
    await shutdown(app);
  }
}
