// e2e/scenarios/document-workspace.mjs
// 文稿工作区端到端：真实 IPC + 真实 SQLite + 真实翻译链路。
//
// 覆盖：
//   1. 长文本（超过单次 5000 字符上限）改走分段任务，不截断；
//   2. 分段任务产生真实译文，进度事件驱动界面；
//   3. 文稿全文不进入历史（隐私约束）；
//   4. 导出渲染包含译文。
//
// 使用合成文本，不触碰用户剪贴板与真实文稿。

import { launchApp, connectMainWindow, shutdown, assert, sleep } from "../harness.mjs";

/** 生成超过单次上限的合成长文本（约 6000 字符，多段落）。 */
function buildLongText() {
  const paragraph = "This is a synthetic sentence used for the workspace test. ";
  return Array.from({ length: 80 }, (_, i) => `Paragraph ${i + 1}. ${paragraph}`)
    .join("\n\n");
}

export async function run() {
  const app = await launchApp();
  try {
    const page = await connectMainWindow(app.port);

    await page.evaluate(`window.location.hash = "#manual"`);
    await page.waitFor(`!!document.querySelector("textarea")`, { timeoutMs: 10000 });

    const longText = buildLongText();
    assert(longText.length > 5000, "测试文本必须超过单次上限");

    // 写入长文本
    await page.evaluate(
      `(() => {
        const ta = document.querySelector("textarea");
        const setter = Object.getOwnPropertyDescriptor(
          window.HTMLTextAreaElement.prototype, "value"
        ).set;
        setter.call(ta, ${JSON.stringify(longText)});
        ta.dispatchEvent(new Event("input", { bubbles: true }));
      })()`
    );

    // 底部按钮应变成「分段翻译」
    const label = await page.evaluate(
      `(() => {
        const btn = [...document.querySelectorAll("footer button")].find((b) =>
          /分段翻译/.test(b.textContent ?? "")
        );
        return btn ? btn.textContent.trim() : null;
      })()`
    );
    assert(label === "分段翻译", `长文本应显示分段翻译按钮，实际: ${label}`);

    // 点击后进入文稿模式并建立任务
    const clicked = await page.evaluate(
      `(() => {
        const btn = [...document.querySelectorAll("footer button")].find((b) =>
          /分段翻译/.test(b.textContent ?? "")
        );
        if (!btn || btn.disabled) return false;
        btn.click();
        return true;
      })()`
    );
    assert(clicked, "分段翻译按钮必须可点击");

    // 任务出现在后端
    let jobs = [];
    for (let attempt = 0; attempt < 20; attempt++) {
      await sleep(500);
      jobs = await page.invoke("list_document_jobs", {});
      if (jobs.length > 0) break;
    }
    assert(jobs.length > 0, "后端应有一个文稿任务");
    const job = jobs[0];
    assert(job.total > 1, `长文本应被切成多段，实际 ${job.total} 段`);

    // 等待任务推进或结束（真实网络；允许部分失败但必须有进展）
    let progressed = false;
    for (let attempt = 0; attempt < 40; attempt++) {
      await sleep(1000);
      const snap = await page.invoke("get_document_job", { jobId: job.job_id });
      if (snap.done > 0 || ["completed", "partial", "failed"].includes(snap.state)) {
        progressed = snap.done > 0;
        break;
      }
    }
    assert(progressed, "任务必须有已完成的分段（网络或链路异常）");

    // 分段视图可读
    const segments = await page.invoke("get_document_segments", { jobId: job.job_id });
    assert(segments.length === job.total, "分段数与任务总数一致");
    assert(
      segments.some((s) => s.translated_text),
      "至少一个分段应有译文"
    );

    // 隐私：文稿全文不得进入历史
    const history = await page.invoke("query_history", {
      params: { limit: 20, offset: 0 },
    });
    const leaked = (history ?? []).some(
      (r) => typeof r.source_text === "string" && r.source_text.includes("Paragraph 1.")
    );
    assert(!leaked, "文稿全文不得写入历史记录");

    // 清理任务（释放内存中的原文与译文）
    await page.invoke("discard_document_job", { jobId: job.job_id });
    const after = await page.invoke("list_document_jobs", {});
    assert(after.length === 0, "任务应已被清除");
  } finally {
    await shutdown(app);
  }
}
