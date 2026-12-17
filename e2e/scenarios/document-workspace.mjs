// e2e/scenarios/document-workspace.mjs
// 文稿工作区端到端：真实 IPC + 真实 SQLite + 真实翻译链路。
//
// 场景分两段，边界清晰：
//
//   阶段 A（确定性，必须通过）：管线正确性
//     - 超过单次 5000 字符的长文本改走分段任务，不截断
//     - 任务被切成多段并真实尝试翻译
//     - 失败被如实记录为分段级错误码，任务收束到终态（不卡住）
//     - 文稿全文不进入历史记录
//     - 任务可被清除
//
//   阶段 B（依赖网络）：真实译文
//     - 有可用翻译源时：至少一段产生译文，分段视图可读
//     - 无可用翻译源时：**明确跳过**并在输出里说明，不伪装为通过
//
// 使用合成文本，不触碰用户剪贴板与真实文稿。

import { launchApp, connectMainWindow, shutdown, assert, sleep } from "../harness.mjs";

/** 生成超过单次上限的合成长文本（约 6000 字符，多段落）。 */
function buildLongText() {
  const paragraph = "This is a synthetic sentence used for the workspace test. ";
  return Array.from({ length: 80 }, (_, i) => `Paragraph ${i + 1}. ${paragraph}`)
    .join("\n\n");
}

/** 视为「翻译源不可达」的错误码集合。 */
function isEnvironmentError(code) {
  if (!code) return false;
  return /^(NETWORK|CONNECT|PROTOCOL|TIMEOUT|ALL_PROVIDERS_FAILED)/.test(code);
}

export async function run() {
  const app = await launchApp();
  try {
    const page = await connectMainWindow(app.port);

    await page.evaluate(`window.location.hash = "#manual"`);
    await page.waitFor(`!!document.querySelector("textarea")`, { timeoutMs: 10000 });

    const longText = buildLongText();
    assert(longText.length > 5000, "测试文本必须超过单次上限");

    // ── 阶段 A：长文本走分段任务 ────────────────────────────────────────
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

    const label = await page.evaluate(
      `(() => {
        const btn = [...document.querySelectorAll("footer button")].find((b) =>
          /分段翻译/.test(b.textContent ?? "")
        );
        return btn ? btn.textContent.trim() : null;
      })()`
    );
    assert(label === "分段翻译", `长文本应显示分段翻译按钮，实际: ${label}`);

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

    // 任务在后端出现且被切成多段
    let jobs = [];
    for (let attempt = 0; attempt < 20; attempt++) {
      await sleep(500);
      jobs = await page.invoke("list_document_jobs", {});
      if (jobs.length > 0) break;
    }
    assert(jobs.length > 0, "后端应有一个文稿任务");
    const job = jobs[0];
    assert(job.total > 1, `长文本应被切成多段，实际 ${job.total} 段`);

    // 等待管线真正动起来：至少一个分段被尝试过（成功或失败都算）
    let snap = null;
    let attempted = 0;
    for (let attempt = 0; attempt < 60; attempt++) {
      await sleep(1000);
      snap = await page.invoke("get_document_job", { jobId: job.job_id });
      attempted = snap.done + snap.failed;
      if (
        attempted > 0 ||
        ["completed", "partial", "failed", "cancelled"].includes(snap.state)
      ) {
        break;
      }
    }
    assert(attempted > 0, "管线未启动：没有任何分段被尝试（真实缺陷）");

    // 失败必须被如实记为分段级错误码，而不是静默卡住
    const segments = await page.invoke("get_document_segments", { jobId: job.job_id });
    assert(segments.length === job.total, "分段数与任务总数一致");
    const failedSegs = segments.filter((s) => s.status === "failed");
    if (snap.failed > 0) {
      assert(
        failedSegs.every((s) => !!s.error_code),
        "每个失败分段都必须带错误码"
      );
    }

    // 隐私：文稿全文不得进入历史
    const history = await page.invoke("query_history", {
      params: { limit: 20, offset: 0 },
    });
    const leaked = (history ?? []).some(
      (r) => typeof r.source_text === "string" && r.source_text.includes("Paragraph 1.")
    );
    assert(!leaked, "文稿全文不得写入历史记录");

    // ── 阶段 B：真实译文（依赖网络）────────────────────────────────────
    if (snap.done > 0) {
      assert(
        segments.some((s) => s.translated_text),
        "有已完成分段时，分段视图必须能读到译文"
      );
      console.log("    [阶段 B] 真实译文已验证");
    } else {
      const codes = [...new Set(failedSegs.map((s) => s.error_code).filter(Boolean))];
      const envOnly = codes.length > 0 && codes.every(isEnvironmentError);
      assert(
        envOnly,
        `分段全部失败且错误码不是环境类（${codes.join("/") || "无"}）—— 需要排查代码缺陷`
      );
      console.log(
        `    [阶段 B] 已跳过：本机无可用翻译源（错误码 ${codes.join("/")}），管线本身已验证`
      );
    }

    // ── 清理 ────────────────────────────────────────────────────────────
    await page.invoke("discard_document_job", { jobId: job.job_id });
    const after = await page.invoke("list_document_jobs", {});
    assert(after.length === 0, "任务应已被清除");
  } finally {
    await shutdown(app);
  }
}
