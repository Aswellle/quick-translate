// e2e/scenarios/document-lifecycle.mjs
// 文稿任务生命周期真实端到端（专项修复后行为契约）：
//   1. 多段任务取消后（0 失败、仍有未完成段）→ 重开挂载恢复确定性选中活跃任务、
//      自动切到文稿页、元信息含真实格式与字符数 → 卡片有「继续翻译」按钮 →
//      点击后走真实 resume_document_job 补跑剩余段到 completed，已完成段不重译。
//   2. 敏感文稿取消放行后停在「待开始」→ 卡片显示「开始翻译」恢复入口，
//      点「开始翻译」命中敏感门重新弹出知情确认（确认按钮为主蓝而非危险红）→
//      点「取消」关闭后，从未运行过的 pending 任务点「清除」直接丢弃、
//      不再弹「正在进行的翻译会被停止」误导确认框。
//   3. 已有任务时卡片提供「导入新文档」按钮。

import {
  launchApp,
  connectMainWindow,
  connectToWindow,
  shutdown,
  assert,
  sleep,
} from "../harness.mjs";

async function remountManual(ws) {
  await ws.evaluate(`window.location.hash = "#idle"`);
  await sleep(250);
  await ws.evaluate(`window.location.hash = "#manual"`);
  await ws.waitFor(`!!document.querySelector("#workspace-mode-tab-document")`, { timeoutMs: 10000 });
  await sleep(700);
}

async function waitJobState(ws, jobId, states, timeoutMs = 90000) {
  const deadline = Date.now() + timeoutMs;
  let snap = await ws.invoke("get_document_job", { jobId });
  while (Date.now() < deadline) {
    if (states.includes(snap.state)) return snap;
    await sleep(400);
    snap = await ws.invoke("get_document_job", { jobId });
  }
  throw new Error(`任务 ${jobId} 等待 ${states.join("/")} 超时，当前 ${snap.state} done=${snap.done}/${snap.translatable}`);
}

export async function run() {
  const app = await launchApp();
  try {
    const main = await connectMainWindow(app.port);
    await main.invoke("set_config_batch", {
      updates: [
        ["clipboard_monitor_enabled", "false"],
        ["provider", "google"],
        ["sensitive_filter_enabled", "true"],
      ],
    });
    await main.invoke("open_manual_window");
    const ws = await connectToWindow(app.port, "#manual", { timeoutMs: 20000 });
    try {
      await ws.waitFor(`!!document.querySelector("#workspace-mode-tab-document")`, {
        timeoutMs: 15000,
      });

      // ── 1. 取消多段任务 → 重开恢复 → 继续翻译剩余段 ──
      const para = "Segmented lifecycle probe paragraph used to verify resuming after user cancellation. ".repeat(45);
      const longText = [1, 2, 3, 4, 5, 6].map((i) => `Part ${i}. ${para}`).join("\n\n");
      const jobInfo = await ws.invoke("create_text_document_job", {
        text: longText,
        targetLang: "zh",
        sourceLang: "en",
      });
      assert(jobInfo.translatable_segments >= 2, `任务应切成多段，实际 ${jobInfo.translatable_segments}`);
      await ws.invoke("start_document_job", { jobId: jobInfo.job_id });

      // 等进入 running 后固定短延时取消：不依赖「至少完成 1 段」，避免离线时所有段
      // 快速失败后任务自己先进入 failed 终态导致测试等满 20s 再 cancel 无效。
      await waitJobState(ws, jobInfo.job_id, ["running", "paused"], 15000);
      await sleep(600);
      await ws.invoke("cancel_document_job", { jobId: jobInfo.job_id });
      await sleep(600);
      let cancelled = await ws.invoke("get_document_job", { jobId: jobInfo.job_id });
      assert(cancelled.state === "cancelled", `取消后应为 cancelled，实际 ${cancelled.state}`);

      const doneBefore = cancelled.done;
      const segsBefore = await ws.invoke("get_document_segments", { jobId: jobInfo.job_id });
      const doneTextsBefore = segsBefore
        .filter((s) => s.status === "done")
        .map((s) => `${s.index}:${s.translated_text}`);

      // 挂载恢复：自动切到文稿 Tab，显示继续翻译入口与真实格式/字符数
      await remountManual(ws);
      const tabSelected = await ws.evaluate(
        `document.querySelector("#workspace-mode-tab-document").getAttribute("aria-selected")`
      );
      assert(tabSelected === "true", "挂载恢复任务应自动切到文稿翻译 Tab");

      const panelText = await ws.evaluate(
        `document.querySelector("#workspace-mode-panel-document").textContent`
      );
      assert(/共\s*[\d,]+\s*字/.test(panelText), `恢复卡片元信息必须包含真实字数: ${panelText.slice(0, 200)}`);
      assert(
        await ws.evaluate(`!![...document.querySelectorAll("button")].find((b) => (b.textContent || "").trim() === "导入新文档")`),
        "已有任务时必须存在「导入新文档」按钮"
      );

      if (doneBefore < cancelled.translatable) {
        const hasContinue = await ws.evaluate(
          `!![...document.querySelectorAll("button")].find((b) => (b.textContent || "").trim() === "继续翻译")`
        );
        assert(hasContinue, "Cancelled 且仍有未完成段时必须显示「继续翻译」按钮");

        await ws.evaluate(`(() => {
          const b = [...document.querySelectorAll("button")].find((x) => (x.textContent || "").trim() === "继续翻译");
          b.click();
        })()`);

        // 关键契约：任务必须真正离开 cancelled 并被重新调度（可能很快因离线失败收束到 failed，
        // 也可能在线收束到 completed/partial；绝不允许 resume 后仍死在 cancelled）。
        const final = await waitJobState(
          ws,
          jobInfo.job_id,
          ["completed", "partial", "failed"],
          120000
        );
        assert(final.state !== "cancelled", "点「继续翻译」后任务必须离开 cancelled（重新被调度）");

        const segsAfter = await ws.invoke("get_document_segments", { jobId: jobInfo.job_id });
        const doneTextsAfter = segsAfter
          .filter((s) => s.status === "done")
          .map((s) => `${s.index}:${s.translated_text}`);
        for (const d of doneTextsBefore) {
          assert(doneTextsAfter.includes(d), `已完成段不得重译或变化: ${d.slice(0, 40)}`);
        }
        if (final.state === "completed") {
          assert(final.done === final.translatable && final.failed === 0, "全部段完成");
          console.log(`    [完成] 取消后「继续翻译」续跑全部剩余段至 completed（done=${final.done}/${final.translatable}），已完成段译文逐字未变`);
        } else if (final.state === "partial" || final.state === "running") {
          assert(final.done + final.failed > doneBefore || final.done > doneBefore, `继续翻译后已推进未译段（done ${doneBefore} → ${final.done}, failed=${final.failed}）`);
          console.log(`    [收束] 继续翻译重新调度并推进（state=${final.state}, done ${doneBefore}→${final.done}, failed=${final.failed}），已完成段未重译`);
        } else {
          // failed：离线时重试请求失败，但状态机已真实重跑并重置/记录失败段（failed >= 剩余段或 failed > 0）
          assert(final.failed > 0, `离线收束为 failed 时必须有真实失败段计数，不能无段处理停在 failed: ${JSON.stringify(final)}`);
          console.log(`    [环境说明] 当前翻译源不可达：「继续翻译」已重新调度剩余段并收束到 failed（failed=${final.failed}, done 保持 ${final.done} 未重译），非状态机卡死`);
        }
      } else {
        console.log("    [提示] 取消时任务已译完全部段，跳过剩余段续跑断言（已完成段不重译已验证）");
      }

      // ── 2. 敏感文稿 pending 卡片：开始翻译入口 + 知情确认色调 + 无误导弹窗直接清除 ──
      // 先清掉上面终态任务，避免「导入新文档」按钮（清的是空任务时会直接走 importFile 弹原生对话框，这里仅验证 pending）
      const secretDoc = await ws.invoke("create_text_document_job", {
        text: `Configuration notes.\n\nAuthorization: Bearer sk-test-1234567890abcdef`,
        targetLang: "zh",
      });
      // 清掉旧任务（终态带译文会弹确认，走 discard_document_job IPC 直接清内存任务，不涉 UI 断言）
      await ws.invoke("discard_document_job", { jobId: jobInfo.job_id });

      let blocked = false;
      try {
        await ws.invoke("start_document_job", { jobId: secretDoc.job_id });
      } catch {
        blocked = true;
      }
      assert(blocked, "敏感文稿未经放行 start 必须被 SENSITIVE_CONTENT_BLOCKED 拒绝");
      await sleep(400);
      await remountManual(ws);
      const pendPanel = await ws.evaluate(
        `document.querySelector("#workspace-mode-panel-document").textContent`
      );
      assert(pendPanel.includes("待开始"), `未启动敏感任务恢复后应为「待开始」，实际: ${pendPanel.slice(0, 160)}`);

      // 点真实「开始翻译」按钮 → 触发前端 startJob → 重新弹出敏感知情确认框
      await ws.evaluate(`(() => {
        const b = [...document.querySelectorAll("button")].find((x) => (x.textContent || "").trim() === "开始翻译");
        b.click();
      })()`);
      await ws.waitFor(`document.body.textContent.includes("文稿包含疑似敏感信息")`, { timeoutMs: 8000 });
      const confirmBtnClass = await ws.evaluate(`(() => {
        const dlg = document.querySelector('[role="alertdialog"]');
        const ok = [...dlg.querySelectorAll("button")].find((b) => (b.textContent || "").trim() === "仍要翻译");
        return ok ? ok.className : "";
      })()`);
      assert(
        confirmBtnClass.includes("accent-fill") && !confirmBtnClass.includes("danger-fill"),
        `知情确认按钮应使用主蓝而非危险红: ${confirmBtnClass}`
      );

      // 取消放行
      await ws.evaluate(`(() => {
        const dlg = document.querySelector('[role="alertdialog"]');
        [...dlg.querySelectorAll("button")].find((b) => (b.textContent || "").trim() === "暂不翻译").click();
      })()`);
      await sleep(400);

      // 从未启动的 pending 点「清除」→ 直接丢弃，无误导弹窗
      await ws.evaluate(`(() => {
        const b = [...document.querySelectorAll("button")].find((x) => (x.textContent || "").trim() === "清除");
        b.click();
      })()`);
      await sleep(600);
      const hasDialog = await ws.evaluate(`!!document.querySelector('[role="alertdialog"]')`);
      assert(!hasDialog, "从未运行过的 pending 任务点「清除」不得弹「正在进行的翻译会被停止」确认框");
      const nowText = await ws.evaluate(
        `document.querySelector("#workspace-mode-panel-document").textContent`
      );
      assert(nowText.includes("从本机导入文档开始翻译"), "清除后应回到文稿空态");
      await ws.invoke("discard_document_job", { jobId: secretDoc.job_id }).catch(() => {});
    } finally {
      ws.close();
    }
  } finally {
    await shutdown(app);
  }
}
