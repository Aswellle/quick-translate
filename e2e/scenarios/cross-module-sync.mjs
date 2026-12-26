// e2e/scenarios/cross-module-sync.mjs
// 跨模块联调：设置窗口真实 UI 改动 → 后端持久化 + config-changed 广播 →
// 手动工作区实时响应；敏感过滤开关同时控制文稿与文本两条入口；
// 历史窗口来源筛选验证「文稿任务绝不进历史」与「manual/clipboard 分桶正确」。
//
// 全程使用合成文本，不触碰真实剪贴板（先关闭剪贴板监控开关）。

import {
  launchApp,
  connectMainWindow,
  connectToWindow,
  shutdown,
  assert,
  sleep,
} from "../harness.mjs";

export async function run() {
  const app = await launchApp();
  try {
    const main = await connectMainWindow(app.port);
    await main.invoke("set_config_batch", {
      updates: [
        ["clipboard_monitor_enabled", "false"],
        ["target_lang", "zh"],
        ["sensitive_filter_enabled", "true"],
        ["provider", "google"],
      ],
    });

    await main.invoke("open_manual_window");
    const ws = await connectToWindow(app.port, "#manual", { timeoutMs: 20000 });
    await ws.waitFor(`!!document.querySelector("#workspace-target-lang")`, { timeoutMs: 15000 });

    await main.invoke("open_settings_window", { tab: "general" });
    const settings = await connectToWindow(app.port, "#settings", { timeoutMs: 20000 });
    try {
      await settings.waitFor(`!!document.querySelector("#setting-target-lang")`, {
        timeoutMs: 15000,
      });

      // 在设置页通过真实 <select id="setting-target-lang"> 改目标语言为 ja
      const changed = await settings.evaluate(`(() => {
        const sel = document.querySelector("#setting-target-lang");
        if (!sel) return false;
        sel.value = "ja";
        sel.dispatchEvent(new Event("change", { bubbles: true }));
        return true;
      })()`);
      assert(changed, "设置页目标语言下拉可修改");
      await settings.waitFor(
        `window.__TAURI_INTERNALS__.invoke("get_config").then((c) => c.target_lang === "ja")`,
        { timeoutMs: 8000 }
      );

      // 工作区（用户未手动改过目标语言）通过 config-changed 合并把目标语言变成 ja
      await ws.waitFor(
        `document.querySelector("#workspace-target-lang")?.value === "ja"`,
        { timeoutMs: 8000 }
      );

      // 关闭「敏感内容过滤」→ 后端与文稿任务立即放行
      const toggledFilter = await settings.evaluate(`(() => {
        const sw = [...document.querySelectorAll('[role="switch"]')].find(
          (s) => s.getAttribute("aria-label") === "敏感内容过滤"
        );
        if (!sw) return false;
        sw.click();
        return true;
      })()`);
      assert(toggledFilter, "设置页敏感内容过滤开关可通过 aria-label 定位并点击");
      await settings.waitFor(
        `window.__TAURI_INTERNALS__.invoke("get_config").then((c) => c.sensitive_filter_enabled === false)`,
        { timeoutMs: 8000 }
      );

      const secret = "Authorization: Bearer sk-test-1234567890abcdef";
      const directRes = await ws.evaluate(
        `window.__TAURI_INTERNALS__.invoke("translate_text", {
          text: ${JSON.stringify(secret)}, targetLang: "zh", sourceLang: "en", noHistory: true
        }).then((r) => ({ ok: true, hasText: typeof (r && r.translated_text) === "string" }))
          .catch((e) => ({ ok: false, code: (e && e.code) || String(e) }))`,
        { awaitPromise: true }
      );
      if (directRes.ok) {
        assert(directRes.hasText, "关闭敏感过滤后返回有效译文");
      } else {
        // 离线时允许网络错误，但绝不能是敏感门拦截（否则说明 sensitive_filter_enabled=false 没生效）
        assert(
          directRes.code !== "SENSITIVE_CONTENT_BLOCKED",
          "关闭敏感过滤后不得再返回 SENSITIVE_CONTENT_BLOCKED"
        );
        console.log(`    [环境说明] Google 不可达：关闭敏感过滤后文本请求未被本地门拦截（返回上游错误 ${directRes.code} 而非 SENSITIVE_CONTENT_BLOCKED）`);
      }

      const docJob = await ws.invoke("create_text_document_job", {
        text: `Config sync paragraph one. Config sync paragraph two.\n\n${secret}\n\nEnd of document.`,
        targetLang: "zh",
      });
      await ws.invoke("start_document_job", { jobId: docJob.job_id });
      let snap = null;
      for (let i = 0; i < 60; i++) {
        await sleep(500);
        snap = await ws.invoke("get_document_job", { jobId: docJob.job_id });
        if (["completed", "partial", "failed"].includes(snap.state)) break;
      }
      assert(
        snap && snap.done + snap.failed > 0,
        `敏感过滤关闭时文稿任务应真实发起请求（state=${snap && snap.state}）`
      );
      await ws.invoke("discard_document_job", { jobId: docJob.job_id });

      // 重新开启敏感过滤 → 文稿立即重新受保护
      await settings.evaluate(`(() => {
        const sw = [...document.querySelectorAll('[role="switch"]')].find(
          (s) => s.getAttribute("aria-label") === "敏感内容过滤"
        );
        sw.click();
      })()`);
      await settings.waitFor(
        `window.__TAURI_INTERNALS__.invoke("get_config").then((c) => c.sensitive_filter_enabled === true)`,
        { timeoutMs: 8000 }
      );
      const protectedJob = await ws.invoke("create_text_document_job", {
        text: `Another paragraph before.\n\n${secret}`,
        targetLang: "zh",
      });
      const blockedRes = await ws.evaluate(
        `window.__TAURI_INTERNALS__.invoke("start_document_job", { jobId: ${JSON.stringify(protectedJob.job_id)} })
          .then(() => ({ code: null }))
          .catch((err) => ({ code: (err && err.code) || null, raw: String(err && (err.message || err)) }))`,
        { awaitPromise: true }
      );
      const blockedCode = blockedRes && blockedRes.code;
      assert(
        blockedCode === "SENSITIVE_CONTENT_BLOCKED",
        `重新开启过滤后文稿必须被 SENSITIVE_CONTENT_BLOCKED 拦截，实际 ${blockedCode}`
      );

      // allow_document_sensitive 自身负责启动任务并返回 true
      const allowed = await ws.invoke("allow_document_sensitive", {
        jobId: protectedJob.job_id,
      });
      assert(allowed === true, `allow_document_sensitive 应返回 true，实际 ${allowed}`);
      let started = false;
      for (let i = 0; i < 20; i++) {
        await sleep(400);
        const s = await ws.invoke("get_document_job", { jobId: protectedJob.job_id });
        if (s.state !== "pending" || s.done + s.failed > 0) {
          started = true;
          break;
        }
      }
      assert(started, "放行后文稿任务应离开 pending 开始执行");
      await ws.invoke("discard_document_job", { jobId: protectedJob.job_id });

      // 历史窗口来源筛选隔离：manual 记录可见，文稿内容绝不出现。
      // 离线时 Google 手动翻译不落历史，此时用「导入导出」不可伪造 manual 源，
      // 因此离线时验证空 manual 桶（同样严格证明文稿内容绝不进入历史 manual 桶）。
      let hasManualRow = false;
      try {
        await ws.invoke("translate_text", {
          text: "Cross module history manual record",
          targetLang: "zh",
          sourceLang: "en",
        });
        hasManualRow = true;
      } catch {
        console.log("    [环境说明] Google 不可达：手动文本未落历史，历史筛选验证降级为「空 manual 桶/空 clipboard 桶均不含文稿内容」");
      }
      await sleep(1200);

      await settings.evaluate(`window.location.hash = "#history"`);
      await settings.waitFor(`!!(document.body && document.body.textContent.includes("翻译历史"))`, {
        timeoutMs: 8000,
      });

      const filterSelected = await settings.evaluate(`(() => {
        const sel = [...document.querySelectorAll("select")].find(
          (s) => (s.getAttribute("aria-label") ?? "").includes("来源")
        ) ?? document.querySelectorAll("select")[0];
        if (!sel) return false;
        sel.value = "manual";
        sel.dispatchEvent(new Event("change", { bubbles: true }));
        return true;
      })()`);
      assert(filterSelected, "历史窗口来源筛选 select 可操作");
      await sleep(800);
      const filteredText = await settings.evaluate(`document.body.textContent`);
      if (hasManualRow) {
        assert(
          filteredText.includes("Cross module history manual record"),
          "manual 来源筛选下仍应看到手动翻译记录"
        );
      }
      assert(
        !filteredText.includes("Config sync paragraph"),
        "文稿任务内容绝不能出现在历史窗口中"
      );

      await settings.evaluate(`(() => {
        const sel = [...document.querySelectorAll("select")].find(
          (s) => (s.getAttribute("aria-label") ?? "").includes("来源")
        ) ?? document.querySelectorAll("select")[0];
        sel.value = "clipboard";
        sel.dispatchEvent(new Event("change", { bubbles: true }));
      })()`);
      await sleep(800);
      const clipboardBucket = await settings.evaluate(`document.body.textContent`);
      if (hasManualRow) {
        assert(
          !clipboardBucket.includes("Cross module history manual record"),
          "clipboard 来源筛选下不得混入 manual 记录"
        );
      }
    } finally {
      settings.close();
      ws.close();
    }
  } finally {
    await shutdown(app);
  }
}
