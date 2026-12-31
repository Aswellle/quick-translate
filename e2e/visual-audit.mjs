// e2e/visual-audit.mjs
// 视觉审计脚本（非断言套件）：启动真实隔离实例，按关键 UI/UX 点位及时抓取
// 2x devicePixelRatio 高清截图，同时采集关键元素的实测对比度、溢出与布局探针。
//
// 运行：node e2e/visual-audit.mjs
// 输出目录：docs/reports/visual-audit-2026-12-26/（.gitignore 忽略，不入库）
//
// 约束：
// - 只用合成文本与合成假密钥，绝不写真实剪贴板（启动即关闭剪贴板监控）
// - 绝不触发原生文件对话框（__TAURI_INTERNALS__.invoke 不可写，且不调用 pick_document_file）；
//   导入走真实 import_document_from_path + start_document_job IPC + 真实前端挂载恢复渲染

import { writeFileSync, mkdirSync, existsSync, readFileSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import {
  launchApp,
  connectMainWindow,
  connectToWindow,
  connectTarget,
  refreshTargets,
  findTarget,
  shutdown,
  sleep,
} from "./harness.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const OUT_DIR = process.env.VISUAL_AUDIT_OUT_DIR || join(HERE, "..", "docs", "reports", "visual-audit-2026-12-26");
mkdirSync(OUT_DIR, { recursive: true });

const manifest = [];

async function shot(page, name, { width, height, settleMs = 600 } = {}) {
  const w = width || (await page.evaluate("window.innerWidth"));
  const h = height || (await page.evaluate("window.innerHeight"));
  await page.send("Emulation.setDeviceMetricsOverride", {
    width: w,
    height: h,
    deviceScaleFactor: 2,
    mobile: false,
  });
  await sleep(settleMs);
  const r = await page.send("Page.captureScreenshot", {
    format: "png",
    captureBeyondViewport: false,
  });
  await page.send("Emulation.clearDeviceMetricsOverride");
  const file = join(OUT_DIR, `${name}.png`);
  writeFileSync(file, Buffer.from(r.data, "base64"));
  manifest.push({ name, file });
  console.log(`  [shot] ${name}.png`);
}

async function probe(page, label) {
  const info = await page.evaluate(`(() => {
    function parseRgb(s) {
      const m = String(s || "").match(/rgba?\\(([^)]+)\\)/);
      if (!m) return null;
      const parts = m[1].split(/[,\\s/]+/).filter(Boolean).map(Number);
      if (parts.length < 3) return null;
      return { r: parts[0], g: parts[1], b: parts[2], a: parts[3] ?? 1 };
    }
    function lum(c) {
      const f = (v) => { v /= 255; return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4); };
      return 0.2126 * f(c.r) + 0.7152 * f(c.g) + 0.0722 * f(c.b);
    }
    function effectiveBg(el) {
      let cur = el;
      while (cur && cur !== document.documentElement) {
        const bg = parseRgb(getComputedStyle(cur).backgroundColor);
        if (bg && bg.a > 0.5) return bg;
        cur = cur.parentElement;
      }
      return parseRgb(getComputedStyle(document.body).backgroundColor) || { r: 255, g: 255, b: 255, a: 1 };
    }
    const lowContrast = [];
    const smallText = [];
    for (const el of document.querySelectorAll("p, span, button, label, li, h1, h2, h3, a")) {
      const txt = (el.textContent || "").trim();
      if (!txt) continue;
      const rect = el.getBoundingClientRect();
      if (rect.width === 0 || rect.height === 0) continue;
      const cs = getComputedStyle(el);
      if (cs.visibility === "hidden" || cs.opacity === "0") continue;
      const fg = parseRgb(cs.color);
      const bg = effectiveBg(el);
      const size = parseFloat(cs.fontSize);
      if (fg && bg) {
        const a = fg.a;
        const mixed = { r: fg.r * a + bg.r * (1 - a), g: fg.g * a + bg.g * (1 - a), b: fg.b * a + bg.b * (1 - a) };
        const l1 = Math.max(lum(mixed), lum(bg)) + 0.05;
        const l2 = Math.min(lum(mixed), lum(bg)) + 0.05;
        const ratio = Math.round((l1 / l2) * 100) / 100;
        if (ratio < 4.5 && size < 18 && lowContrast.length < 12) {
          lowContrast.push({ text: txt.slice(0, 28), ratio, size, color: cs.color, bg: "rgb(" + Math.round(bg.r) + "," + Math.round(bg.g) + "," + Math.round(bg.b) + ")" });
        }
      }
      if (size < 12 && smallText.length < 12) smallText.push({ text: txt.slice(0, 24), size });
    }
    const overflowX = document.documentElement.scrollWidth - window.innerWidth;
    return {
      hash: location.hash,
      dark: document.documentElement.classList.contains("dark"),
      popupMaterial: document.documentElement.getAttribute("data-popup-material"),
      innerW: window.innerWidth,
      innerH: window.innerHeight,
      horizOverflowPx: overflowX > 0 ? overflowX : 0,
      lowContrast,
      smallText,
    };
  })()`);
  const file = join(OUT_DIR, "probes.json");
  const prev = existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : {};
  prev[label] = info;
  writeFileSync(file, JSON.stringify(prev, null, 2), "utf8");
  console.log(
    `  [probe] ${label}: dark=${info.dark} popupMaterial=${info.popupMaterial} overflowPx=${info.horizOverflowPx} lowContrast=${info.lowContrast.length} smallText=${info.smallText.length}`
  );
}

async function setDarkTheme(page, dark) {
  await page.evaluate(
    `(async () => {
      await window.__TAURI_INTERNALS__.invoke("set_config_batch", { updates: [["theme", "${dark ? "dark" : "light"}"]] });
      document.documentElement.classList.toggle("dark", ${dark});
    })()`
  );
  await sleep(500);
}

// 通过真实 IPC 同时切换主题与减少透明，并等待后端材质报告、`.dark` 类与
// `<html data-popup-material>`（native | fallback | reduced）全部一致后返回状态。
async function waitPopupMaterial(page, { dark, reduced, timeoutMs = 6000 }) {
  await page.invoke("set_config_batch", {
    updates: [
      ["theme", dark ? "dark" : "light"],
      ["reduce_transparency", reduced ? "true" : "false"],
    ],
  });
  const deadline = Date.now() + timeoutMs;
  let state = null;
  while (Date.now() < deadline) {
    const report = await page.invoke("get_popup_material_status");
    const dom = await page.evaluate(`({
      dark: document.documentElement.classList.contains("dark"),
      cssMode: document.documentElement.getAttribute("data-popup-material"),
    })`);
    state = { ...dom, report };
    const expectedCssMode = !report
      ? "fallback"
      : report.reduced_transparency || report.status === "disabled_by_user"
        ? "reduced"
        : ["api_accepted", "requested"].includes(report.status)
          ? "native"
          : "fallback";
    if (
      dom.dark === dark &&
      report &&
      report.dark === dark &&
      report.reduced_transparency === reduced &&
      dom.cssMode === expectedCssMode
    ) {
      return state;
    }
    await sleep(150);
  }
  throw new Error(`浮窗材质未稳定到 dark=${dark} reduced=${reduced}: ${JSON.stringify(state)}`);
}

async function clickButton(page, pattern, scopeExpr = "document") {
  return page.evaluate(`(() => {
    const scope = ${scopeExpr};
    const btn = [...scope.querySelectorAll("button")].find(
      (b) => ${pattern}.test((b.textContent ?? "").trim()) && !b.disabled
    );
    if (!btn) return false;
    btn.click();
    return true;
  })()`);
}

async function remountDocTab(ws, expectSubstr) {
  await ws.evaluate(`window.location.hash = "#idle"`);
  await sleep(250);
  await ws.evaluate(`window.location.hash = "#manual"`);
  await ws.waitFor(`!!document.querySelector("#workspace-mode-tab-document")`, { timeoutMs: 10000 });
  await sleep(500);
  await ws.evaluate(`document.querySelector("#workspace-mode-tab-document").click()`);
  if (expectSubstr) {
    await ws.waitFor(`document.body.textContent.includes(${JSON.stringify(expectSubstr)})`, {
      timeoutMs: 8000,
    });
  }
}

async function waitJobTerminal(page, jobId, timeoutMs = 90000) {
  const deadline = Date.now() + timeoutMs;
  let snap = await page.invoke("get_document_job", { jobId });
  while (Date.now() < deadline) {
    if (["completed", "partial", "failed", "cancelled"].includes(snap.state)) return snap;
    await sleep(500);
    snap = await page.invoke("get_document_job", { jobId });
  }
  return snap;
}

async function runVisualSteps(app) {
  // ── A. Onboarding ──
  const targets = await refreshTargets(app.port);
  const obTarget = findTarget(targets, "#onboarding");
  if (obTarget) {
    const ob = await connectTarget(obTarget.webSocketDebuggerUrl);
    await ob.waitFor(`document.body.textContent.includes("欢迎使用 QuickTranslate")`, {
      timeoutMs: 15000,
    });
    await sleep(800);
    await shot(ob, "01-onboarding-step1-welcome", { width: 480, height: 600 });
    await probe(ob, "01-onboarding-step1");
    await clickButton(ob, /开始配置/);
    await sleep(500);
    await shot(ob, "02-onboarding-step2-provider", { width: 480, height: 600 });
    await probe(ob, "02-onboarding-step2");
    await ob.evaluate(`(() => {
      const card = [...document.querySelectorAll("button")].find((b) => /Google/i.test(b.textContent || ""));
      card?.click();
    })()`);
    await sleep(300);
    await clickButton(ob, /直接使用/);
    await sleep(700);
    await shot(ob, "03-onboarding-step5-done-confetti", { width: 480, height: 600 });
    await probe(ob, "03-onboarding-done");
    await clickButton(ob, /开始使用/);
    await sleep(1000);
    ob.close();
  }

  // ── B. 文本工作区 ──
  const main = await connectMainWindow(app.port);
  await main.invoke("set_config_batch", {
    updates: [
      ["clipboard_monitor_enabled", "false"],
      ["provider", "google"],
      ["theme", "light"],
    ],
  });
  await main.invoke("open_manual_window");
  const ws = await connectToWindow(app.port, "#manual", { timeoutMs: 20000 });
  try {
    await ws.waitFor(`!!document.querySelector("textarea")`, { timeoutMs: 15000 });
    await sleep(600);

    await setDarkTheme(ws, false);
    await shot(ws, "04-manual-text-empty-light", { width: 520, height: 800 });
    await probe(ws, "04-manual-text-empty-light");

    await ws.evaluate(`(() => {
      const ta = document.querySelector("textarea");
      const setter = Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, "value").set;
      setter.call(ta, "The quarterly report shows steady growth in revenue and customer retention across all regions.");
      ta.dispatchEvent(new Event("input", { bubbles: true }));
    })()`);
    await sleep(300);
    await shot(ws, "05-manual-text-typed-light", { width: 520, height: 800 });

    await ws.evaluate(`(() => {
      const label = [...document.querySelectorAll("label")].find((l) => (l.textContent ?? "").includes("不保存到历史"));
      label?.click();
    })()`);
    await sleep(200);
    await shot(ws, "06-manual-text-no-history-checked", { width: 520, height: 800 });

    await clickButton(ws, /^翻译$/);
    try {
      await ws.waitFor(`document.body.textContent.includes("复制译文")`, { timeoutMs: 15000 });
    } catch {
      console.log("  [warn] Google 文本翻译超时");
    }
    await sleep(400);
    await shot(ws, "07-manual-text-result-no-history", { width: 520, height: 800 });
    await probe(ws, "07-manual-text-result");

    await setDarkTheme(ws, true);
    await shot(ws, "08-manual-text-result-dark", { width: 520, height: 800 });
    await probe(ws, "08-manual-text-result-dark");
    await setDarkTheme(ws, false);

    await ws.evaluate(`(() => {
      const ta = document.querySelector("textarea");
      const setter = Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, "value").set;
      setter.call(ta, "Authorization: Bearer sk-test-1234567890abcdef");
      ta.dispatchEvent(new Event("input", { bubbles: true }));
    })()`);
    await sleep(200);
    await clickButton(ws, /^翻译$/);
    try {
      await ws.waitFor(`!!document.querySelector('[role="alertdialog"]')`, { timeoutMs: 6000 });
      await shot(ws, "09-manual-text-sensitive-dialog", { width: 520, height: 800 });
      await probe(ws, "09-text-sensitive-dialog");
    } catch (e) {
      console.log("  [warn] 文本敏感弹窗未出现:", String(e).slice(0, 120));
    }

    // ── C. 文稿模式 ──
    await clickButton(ws, /^取消$/, `document.querySelector('[role="alertdialog"]') || document`);
    await sleep(300);
    await ws.evaluate(`document.querySelector("#workspace-mode-tab-document").click()`);
    await ws.waitFor(
      `document.querySelector("#workspace-mode-tab-document").getAttribute("aria-selected") === "true"`,
      { timeoutMs: 5000 }
    );
    await sleep(400);
    await shot(ws, "10-manual-doc-empty-light", { width: 520, height: 800 });
    await probe(ws, "10-manual-doc-empty");

    const workDir = join(app.dataDir, "visual-docs");
    const exportDir = join(workDir, "exports");
    mkdirSync(exportDir, { recursive: true });
    await ws.invoke("set_config_batch", { updates: [["export_dir", exportDir]] });

    const htmlSample =
      `<!doctype html><html><head><meta charset="utf-8"><title>Product Launch Notes</title></head>` +
      `<body><h1>Product Launch Notes</h1><p title="Updated in December">We are pleased to announce the next generation workspace for translators.</p>` +
      `<img src="cover.png" alt="Product cover illustration"><ul><li>Fast contextual translation</li><li>Offline cache fallback</li></ul></body></html>`;
    const htmlPath = join(workDir, "launch-notes.html");
    writeFileSync(htmlPath, htmlSample, "utf8");

    const htmlInfo = await ws.invoke("import_document_from_path", {
      path: htmlPath,
      targetLang: "zh",
      sourceLang: "en",
    });
    await ws.invoke("start_document_job", { jobId: htmlInfo.job_id });
    await sleep(700);
    await remountDocTab(ws, "launch-notes.html");
    await shot(ws, "11-manual-doc-imported-state", { width: 520, height: 800 });

    const finalHtml = await waitJobTerminal(ws, htmlInfo.job_id, 90000);
    console.log(`  [html job] state=${finalHtml.state} done=${finalHtml.done} failed=${finalHtml.failed}`);
    await sleep(1200);
    await shot(ws, "12-manual-doc-panel-and-views-light", { width: 520, height: 800 });
    await probe(ws, "12-manual-doc-completed-light");

    for (const [id, slug] of [
      ["workspace-view-tab-translated", "translated"],
      ["workspace-view-tab-source", "source"],
      ["workspace-view-tab-compare", "compare"],
    ]) {
      await ws.evaluate(`document.querySelector("#${id}")?.click()`);
      await sleep(500);
      await shot(ws, `13-manual-doc-view-${slug}`, { width: 520, height: 800 });
    }

    await setDarkTheme(ws, true);
    await ws.evaluate(`document.querySelector("#workspace-view-tab-compare")?.click()`);
    await sleep(400);
    await shot(ws, "14-manual-doc-compare-dark", { width: 520, height: 800 });
    await probe(ws, "14-manual-doc-dark");
    await setDarkTheme(ws, false);

    await clickButton(ws, /^导出 HTML$/);
    await sleep(1800);
    await shot(ws, "15-manual-doc-export-toast", { width: 520, height: 800 });

    await clickButton(ws, /^清除$/);
    await sleep(400);
    await shot(ws, "16-manual-doc-discard-confirm", { width: 520, height: 800 });
    await clickButton(ws, /取消/, `document.querySelector('[role="alertdialog"]') || document`);
    await sleep(300);

    const rtfPath = join(workDir, "release-brief.rtf");
    writeFileSync(
      rtfPath,
      `{\\rtf1\\ansi{\\header \\pard\\plain Confidential Release Header\\par}{\\footer Draft Page Footer\\par}\\pard\\plain Release notes for the structured document workspace\\par}`,
      "utf8"
    );

    await clickButton(ws, /^清除$/);
    await sleep(300);
    await clickButton(ws, /^放弃翻译$/, `document.querySelector('[role="alertdialog"]') || document`);
    await sleep(600);
    const sensPath = join(workDir, "credential-notes.html");
    writeFileSync(
      sensPath,
      `<!doctype html><html><body><p>Deployment configuration notes for internal review.</p><p>Authorization: Bearer sk-test-1234567890abcdef</p></body></html>`,
      "utf8"
    );
    const sensInfo = await ws.invoke("import_document_from_path", {
      path: sensPath,
      targetLang: "zh",
      sourceLang: "en",
    });
    await ws.invoke("start_document_job", { jobId: sensInfo.job_id }).catch(() => {});
    await ws.evaluate(`window.location.hash = "#idle"`);
    await sleep(250);
    await ws.evaluate(`window.location.hash = "#manual"`);
    await ws.waitFor(`!!document.querySelector("#workspace-mode-tab-document")`, { timeoutMs: 10000 });
    await sleep(800);
    await ws.waitFor(`document.body.textContent.includes("credential-notes.html")`, { timeoutMs: 8000 });
    // 修复后：自动切在文稿 Tab，卡片有「开始翻译」「导入新文档」与真实字符数
    await shot(ws, "17a-manual-doc-pending-card-restored-fixed", { width: 520, height: 800 });
    await probe(ws, "17a-pending-restored-fixed");

    // 点真实「开始翻译」按钮 → 触发真实 startJob → 弹出 tone="warning" 知情确认
    await clickButton(ws, /^开始翻译$/);
    try {
      await ws.waitFor(`document.body.textContent.includes("文稿包含疑似敏感信息")`, { timeoutMs: 8000 });
      await sleep(300);
      await shot(ws, "17c-manual-doc-sensitive-warning-dialog", { width: 520, height: 800 });
      await clickButton(ws, /^暂不翻译$/, `document.querySelector('[role="alertdialog"]')`);
      await sleep(400);
    } catch (e) {
      console.log("  [warn] 点击开始翻译未弹敏感确认:", String(e).slice(0, 140));
    }

    // 从未运行过的 pending 点「清除」→ 直接丢弃（不再弹误导确认框）
    await clickButton(ws, /^清除$/);
    await sleep(500);
    await shot(ws, "18-manual-doc-after-pending-direct-clear", { width: 520, height: 800 });
    await ws.invoke("discard_document_job", { jobId: sensInfo.job_id }).catch(() => {});

    const rtfInfo = await ws.invoke("import_document_from_path", {
      path: rtfPath,
      targetLang: "zh",
      sourceLang: "en",
    });
    await ws.invoke("start_document_job", { jobId: rtfInfo.job_id });
    const rtfFinal = await waitJobTerminal(ws, rtfInfo.job_id, 90000);
    console.log(`  [rtf job] state=${rtfFinal.state}`);
    await remountDocTab(ws, "release-brief.rtf");
    await sleep(800);
    await shot(ws, "17b-manual-doc-rtf-card-light", { width: 520, height: 800 });
    await probe(ws, "17b-rtf-card");

    // 多段取消任务 → 重开恢复显示「继续翻译」按钮（修复 F3 视觉证据）
    const longPara = "Cancelled task continuation probe paragraph for visual audit. ".repeat(48);
    const longText = [1, 2, 3, 4, 5, 6].map((i) => `Block ${i}. ${longPara}`).join("\n\n");
    const cJob = await ws.invoke("create_text_document_job", { text: longText, targetLang: "zh" });
    await ws.invoke("start_document_job", { jobId: cJob.job_id });
    await sleep(2500);
    await ws.invoke("cancel_document_job", { jobId: cJob.job_id });
    await sleep(700);
    await remountDocTab(ws, "文本");
    await sleep(500);
    await shot(ws, "17d-manual-doc-cancelled-continue-button", { width: 520, height: 800 });
    await probe(ws, "17d-cancelled-continue");

    // ── D. 设置窗口 ──
    await main.invoke("open_settings_window", { tab: "general" });
    const settings = await connectToWindow(app.port, "#settings", { timeoutMs: 20000 });
    try {
      await settings.waitFor(`document.body.textContent.includes("常规")`, { timeoutMs: 15000 });
      await sleep(800);
      await setDarkTheme(settings, false);
      await shot(settings, "20-settings-general-light", { width: 680, height: 820 });
      await probe(settings, "20-settings-general");

      await settings.evaluate(`window.location.hash = "#settings/provider"`);
      await sleep(900);
      await shot(settings, "21-settings-provider-light", { width: 680, height: 820 });
      await probe(settings, "21-settings-provider");

      await settings.evaluate(`window.location.hash = "#settings/glossary"`);
      await sleep(800);
      await shot(settings, "22-settings-glossary-light", { width: 680, height: 820 });
      await probe(settings, "22-settings-glossary");

      await settings.evaluate(`window.location.hash = "#settings/about"`);
      await sleep(800);
      await shot(settings, "23-settings-about-light", { width: 680, height: 820 });
      await probe(settings, "23-settings-about");

      await settings.evaluate(`window.location.hash = "#settings"`);
      await sleep(600);
      await setDarkTheme(settings, true);
      await shot(settings, "24-settings-general-dark", { width: 680, height: 820 });
      await setDarkTheme(settings, false);

      // ── E. 历史窗口 ──
      // 视觉审计只关心 HistoryWindow 的真实查询与渲染：直接向**隔离临时目录**的 SQLite
      // 写入 4 条明确标注「[视觉夹具]」的合成记录（manual/clipboard 各两条，不同语言对与收藏态），
      // 随后重挂载 HistoryWindow 让它走真实 query_history / count_history IPC 读取渲染。
      // 绝不写用户真实数据库（数据库路径位于本次启动的临时 dataDir 内）。
      const dbPath = join(app.dataDir, "quicktranslate.db");
      const seedScript = `
import sqlite3, time
db = sqlite3.connect(${JSON.stringify(dbPath.replaceAll("\\", "/"))})
now = int(time.time() * 1000)
rows = [
    ("vis-fixture-1", "Visual fixture manual entry (合成视觉夹具)", "视觉夹具：手动翻译示例一", "en", "zh", "google", now - 60000, 320, 1, "manual"),
    ("vis-fixture-2", "Visual fixture clipboard entry (合成视觉夹具)", "视觉夹具：剪贴板翻译示例二", "ja", "zh", "deepl", now - 120000, 410, 0, "clipboard"),
    ("vis-fixture-3", "Second manual fixture record", "第二条手动视觉夹具记录", "en", "zh", "tencent", now - 180000, 290, 0, "manual"),
    ("vis-fixture-4", "Second clipboard fixture record", "第二条剪贴板视觉夹具记录", "en", "zh", "google", now - 240000, 250, 0, "clipboard"),
]
db.executemany("INSERT OR REPLACE INTO translation_records (id, source_text, translated_text, source_lang, target_lang, provider, created_at, duration_ms, is_starred, source) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", rows)
db.commit()
db.close()
`;
      execFileSync("python", ["-c", seedScript], { stdio: "pipe" });

      await settings.evaluate(`window.location.hash = "#idle"`);
      await sleep(250);
      await settings.evaluate(`window.location.hash = "#history"`);
      await settings.waitFor(`!!(document.body && document.body.textContent.includes("视觉夹具"))`, {
        timeoutMs: 8000,
      });
      await sleep(600);
      await shot(settings, "25-history-list-source-badges-light", { width: 820, height: 700 });
      await probe(settings, "25-history-list-fixed");

      await settings.evaluate(`window.location.hash = "#settings"`);
      await settings.waitFor(`!!document.querySelector("#setting-target-lang")`, { timeoutMs: 8000 });
      await settings.evaluate(`window.location.hash = "#history"`);
      await sleep(1000);
      await clickButton(settings, /^导出$/);
      await sleep(500);
      await shot(settings, "27-history-export-dialog-fixed", { width: 820, height: 700 });
      await probe(settings, "27-history-export-dialog-fixed");

      await setDarkTheme(settings, true);
      await sleep(300);
      await shot(settings, "28-history-export-dialog-dark-fixed", { width: 820, height: 700 });
      await probe(settings, "28-history-export-dialog-dark");
      await settings.evaluate(`(() => {
        const dlg = document.querySelector('[role="dialog"]');
        if (dlg) [...dlg.querySelectorAll("button")].find((b) => (b.textContent ?? "").includes("取消"))?.click();
      })()`);
      await sleep(300);
      await shot(settings, "28b-history-list-dark-fixed", { width: 820, height: 700 });
      await setDarkTheme(settings, false);
    } finally {
      settings.close();
    }

    // ── F. 浮窗默认态与材质矩阵 ──
    const targetsAfter = await refreshTargets(app.port);
    const popupTarget =
      findTarget(targetsAfter, "index.html") || targetsAfter.find((t) => t.webSocketDebuggerUrl);
    if (popupTarget) {
      const pp = await connectTarget(popupTarget.webSocketDebuggerUrl);
      await pp.evaluate(`window.location.hash = "#popup"`);
      await sleep(1000);
      await setDarkTheme(pp, false);
      await shot(pp, "29-popup-default-light", { width: 400, height: 300 });
      await probe(pp, "29-popup-default");
      await setDarkTheme(pp, true);
      await shot(pp, "30-popup-default-dark", { width: 400, height: 300 });
      await setDarkTheme(pp, false);

      // 31–34 材质矩阵：主题 × 减少透明经真实 IPC 切换，固定 400×300（2x）采集，
      // 截图前等待后端材质报告与 data-popup-material 档位一致（native/fallback/reduced）。
      for (const [name, dark, reduced] of [
        ["31-popup-material-light", false, false],
        ["32-popup-material-dark", true, false],
        ["33-popup-material-reduced-light", false, true],
        ["34-popup-material-reduced-dark", true, true],
      ]) {
        const state = await waitPopupMaterial(pp, { dark, reduced });
        console.log(
          `  [material] ${name}: css=${state.cssMode} material=${state.report.material} status=${state.report.status}`
        );
        await shot(pp, name, { width: 400, height: 300 });
        await probe(pp, name);
      }
      // 恢复浅色非 reduced，避免污染退出配置
      await waitPopupMaterial(pp, { dark: false, reduced: false });
      pp.close();
    }

    writeFileSync(join(OUT_DIR, "manifest.json"), JSON.stringify(manifest, null, 2), "utf8");
    console.log(`\n视觉审计截图完成：共 ${manifest.length} 张，保存在 ${OUT_DIR}`);
  } finally {
    ws.close();
  }
}

export async function runVisualAudit() {
  const app = await launchApp({ port: 9357 });
  let timer;
  try {
    await Promise.race([
      runVisualSteps(app),
      new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error("视觉审计全局超时 260s")), 260000);
      }),
    ]);
  } finally {
    clearTimeout(timer);
    await shutdown(app);
  }
}

if (process.argv[1] && process.argv[1].endsWith("visual-audit.mjs")) {
  runVisualAudit().catch((e) => {
    console.error(e);
    process.exit(1);
  });
}
