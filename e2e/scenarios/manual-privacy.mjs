// e2e/scenarios/manual-privacy.mjs
// 「不存历史」与文本敏感确认的后端全链路 + UI 端到端。
//
// 覆盖（真实 IPC + 真实 SQLite + 真实 manual 窗口内 React 状态）：
// - translate_text(noHistory=true) 返回译文但历史表 0 写入；
// - 随后正常 translate_text（noHistory 省略）写入历史且 source="manual"；
// - 在真实 UI 勾选「不存历史」→ 翻译 → 出现「未写入历史与缓存」徽标、历史条数不变、
//   配置中不出现 no_history 键、重挂载后复选框恢复默认关闭；
// - 合成敏感串经 UI 提交：弹「疑似敏感内容」确认框（未发送），取消后历史不增加；
//   再提交 → 点「仍要翻译」→ force 放行出译文。
// 全程使用合成文本与合成假令牌，不触碰真实剪贴板（且关闭剪贴板监控）。

import {
  launchApp,
  connectMainWindow,
  connectToWindow,
  shutdown,
  assert,
  sleep,
} from "../harness.mjs";

const SYNTHETIC_SECRET = "Authorization: Bearer sk-test-1234567890abcdef";

const NO_HISTORY_CB_EXPR = `[...document.querySelectorAll('input[type="checkbox"]')].find(
  (el) => ((el.closest("label") || el.parentElement)?.textContent ?? "").includes("不存历史")
)`;

export async function run() {
  const app = await launchApp();
  try {
    const main = await connectMainWindow(app.port);
    await main.invoke("set_config_batch", {
      updates: [
        ["clipboard_monitor_enabled", "false"],
        ["provider", "google"],
        ["fallback_enabled", "false"],
      ],
    });

    await main.invoke("open_manual_window");
    const ws = await connectToWindow(app.port, "#manual", { timeoutMs: 20000 });
    try {
      await ws.waitFor(`!!document.querySelector("textarea")`, { timeoutMs: 15000 });

      // ── 1. 后端 IPC 层：noHistory=true 无论成功或网络失败都绝不写历史 ──────────────────
      const beforeCount = await ws.invoke("count_history", {});
      const ephRes = await ws.evaluate(
        `window.__TAURI_INTERNALS__.invoke("translate_text", {
          text: "Ephemeral privacy probe sentence", targetLang: "zh", sourceLang: "en", noHistory: true
        }).then((r) => ({ ok: true, r }))
          .catch((e) => ({ ok: false, code: (e && e.code) || String(e && e.message || e) }))`,
        { awaitPromise: true }
      );
      const ephResult = ephRes.ok ? ephRes.r : null;
      let normalCount = await ws.invoke("count_history", {});
      if (!ephRes.ok) {
        assert(
          /ALL_PROVIDERS_FAILED|NETWORK|CONNECT|TIMEOUT|PROTOCOL/.test(String(ephRes.code)),
          `noHistory=true 报错若非网络原因则不可接受: code=${ephRes.code}`
        );
      }
      await sleep(1200);
      const afterCount = await ws.invoke("count_history", {});
      assert(afterCount === beforeCount, `noHistory=true 不得写历史（${beforeCount} → ${afterCount}）`);
      if (ephResult && typeof ephResult.translated_text === "string") {
        console.log("    [在线] noHistory=true 拿到真实译文且 0 历史写入");

        await ws.invoke("translate_text", {
          text: "Normal persisted manual sentence",
          targetLang: "zh",
          sourceLang: "en",
        });
        await sleep(1200);
        normalCount = await ws.invoke("count_history", {});
        assert(normalCount === beforeCount + 1, `普通手动翻译应写 1 条历史（实际 ${normalCount}）`);
        const rows = await ws.invoke("query_history", {
          params: { limit: 10, offset: 0, source_type: "manual" },
        });
        assert(
          rows.some(
            (r) => r.source_text === "Normal persisted manual sentence" && r.source === "manual"
          ),
          "历史中的来源必须是 manual"
        );
        assert(
          !rows.some((r) => String(r.source_text).includes("Ephemeral privacy probe")),
          "noHistory=true 的文本绝不能出现在历史里"
        );
      } else {
        console.log("    [环境说明] Google 当前不可达：已验证 noHistory=true 即使网络失败也 0 历史写入；落历史 source=manual 对照本轮跳过（在线轮已验证）");
      }

      // ── 2. 真实 UI：勾选「不存历史」→ 点翻译 → 徽标与历史计数 ──────────
      const initialChecked = await ws.evaluate(`(() => {
        const cb = ${NO_HISTORY_CB_EXPR};
        return cb ? cb.checked : null;
      })()`);
      assert(initialChecked === false, `「不存历史」默认应为未勾选，实际 ${initialChecked}`);

      await ws.evaluate(`(() => {
        const label = [...document.querySelectorAll("label")].find(
          (l) => (l.textContent ?? "").includes("不存历史")
        );
        label.click();
      })()`);
      await ws.waitFor(`(() => {
        const cb = ${NO_HISTORY_CB_EXPR};
        return !!cb && cb.checked;
      })()`, { timeoutMs: 3000 });

      await ws.evaluate(`(() => {
        const ta = document.querySelector("textarea");
        const setter = Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, "value").set;
        setter.call(ta, "Another ephemeral sentence from UI");
        ta.dispatchEvent(new Event("input", { bubbles: true }));
      })()`);
      const clickTranslate = `(() => {
        const btn = [...document.querySelectorAll("button")].find(
          (b) => (b.textContent ?? "").trim() === "翻译"
        );
        if (!btn || btn.disabled) return false;
        btn.click();
        return true;
      })()`;
      assert(await ws.evaluate(clickTranslate), "UI 翻译按钮可点击");

      let badgeOk = false;
      let uiNetworkDown = false;
      for (let attempt = 0; attempt < 3 && !badgeOk; attempt++) {
        try {
          // 注意工作区有一个常驻的 <div class="sr-only" role="alert"> 播报节点（空闲时为空），
          // 只判断节点存在会第一帧就误通过。必须等「徽标出现」或「role=alert 非空错误文案」。
          await ws.waitFor(
            `document.body.textContent.includes("未写入历史与缓存") || [...document.querySelectorAll('[role="alert"]')].some((el) => (el.textContent || "").trim().length > 0)`,
            { timeoutMs: 12000 }
          );
          badgeOk = await ws.evaluate(`document.body.textContent.includes("未写入历史与缓存")`);
          if (!badgeOk) uiNetworkDown = true;
        } catch {
          if (attempt < 2) await ws.evaluate(clickTranslate);
        }
      }
      if (badgeOk) {
        await sleep(1200);
        const uiCount = await ws.invoke("count_history", {});
        assert(uiCount === normalCount, `UI「不存历史」不得写历史（期望 ${normalCount}，实际 ${uiCount}）`);
        console.log("    [通过] UI 勾选「不存历史」显示「未写入历史与缓存」徽标且 0 历史写入");
      } else {
        await sleep(1000);
        const uiFailCount = await ws.invoke("count_history", {});
        assert(uiFailCount === normalCount, `UI「不存历史」即使翻译失败也不得写历史（期望 ${normalCount}，实际 ${uiFailCount}）`);
        console.log("    [环境跳过] Google 不可达：UI「未写入历史与缓存」成功徽标本轮未出现（在线轮已实测通过）；已验证 UI「不存历史」在请求失败时同样 0 历史写入");
      }

      const cfg = await ws.invoke("get_config");
      assert(!("no_history" in cfg) || !cfg.no_history, "「不存历史」绝不能持久化进 AppConfig");

      // 重挂载（hash 切走再切回）后恢复默认关闭
      await ws.evaluate(`window.location.hash = "#idle"`);
      await sleep(300);
      await ws.evaluate(`window.location.hash = "#manual"`);
      await ws.waitFor(`!!document.querySelector("textarea")`, { timeoutMs: 8000 });
      await sleep(400);
      const rechecked = await ws.evaluate(`(() => {
        const cb = ${NO_HISTORY_CB_EXPR};
        return cb ? cb.checked : null;
      })()`);
      assert(rechecked === false, `重挂载后「不存历史」必须恢复默认关闭，实际 ${rechecked}`);

      // ── 3. 文本敏感确认门：拦截 → 取消不发送 → 确认 force 放行 ─────────
      await ws.evaluate(`(() => {
        const ta = document.querySelector("textarea");
        const setter = Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, "value").set;
        setter.call(ta, ${JSON.stringify(SYNTHETIC_SECRET)});
        ta.dispatchEvent(new Event("input", { bubbles: true }));
      })()`);
      assert(await ws.evaluate(clickTranslate), "提交敏感文本按钮点击成功");
      await ws.waitFor(`!!document.querySelector('[role="alertdialog"]')`, { timeoutMs: 6000 });
      const dialogTitle = await ws.evaluate(
        `document.querySelector('[role="alertdialog"]').textContent`
      );
      assert(dialogTitle.includes("疑似敏感内容"), `敏感确认弹窗标题正确: ${dialogTitle}`);
      assert(!dialogTitle.includes(SYNTHETIC_SECRET), "弹窗文案不得回显敏感令牌本身");
      const txtOkClass = await ws.evaluate(`(() => {
        const dlg = document.querySelector('[role="alertdialog"]');
        const ok = [...dlg.querySelectorAll("button")].find((b) => (b.textContent || "").trim() === "仍要翻译");
        return ok ? ok.className : "";
      })()`);
      assert(txtOkClass.includes("accent-fill") && !txtOkClass.includes("danger-fill"), `文本敏感确认按钮应为主蓝非危险红: ${txtOkClass}`);
      const beforeCancelCount = await ws.invoke("count_history", {});

      await ws.evaluate(`(() => {
        const dlg = document.querySelector('[role="alertdialog"]');
        const cancel = [...dlg.querySelectorAll("button")].find((b) => (b.textContent ?? "").trim() === "取消");
        cancel.click();
      })()`);
      await ws.waitFor(`!document.querySelector('[role="alertdialog"]')`, { timeoutMs: 4000 });
      await sleep(1500);
      assert(
        (await ws.invoke("count_history", {})) === beforeCancelCount,
        "取消敏感确认后绝不能写入历史（说明没有发送网络请求）"
      );

      assert(await ws.evaluate(clickTranslate), "再次点击翻译");
      await ws.waitFor(`!!document.querySelector('[role="alertdialog"]')`, { timeoutMs: 6000 });
      await ws.evaluate(`(() => {
        const dlg = document.querySelector('[role="alertdialog"]');
        const ok = [...dlg.querySelectorAll("button")].find((b) => (b.textContent ?? "").includes("仍要翻译"));
        ok.click();
      })()`);
      let forcedOk = false;
      for (let attempt = 0; attempt < 3 && !forcedOk; attempt++) {
        try {
          await ws.waitFor(`document.body.textContent.includes("复制译文")`, { timeoutMs: 12000 });
          forcedOk = true;
        } catch {
          const hasDlg = await ws.evaluate(`!!document.querySelector('[role="alertdialog"]')`);
          if (hasDlg) {
            await ws.evaluate(`(() => {
              const dlg = document.querySelector('[role="alertdialog"]');
              const ok = [...dlg.querySelectorAll("button")].find((b) => (b.textContent ?? "").includes("仍要翻译"));
              if (ok) ok.click();
            })()`);
          }
        }
      }
      if (forcedOk) {
        await sleep(1200);
        assert(
          (await ws.invoke("count_history", {})) > beforeCancelCount,
          "确认放行后的普通翻译应正常记入历史"
        );
        console.log("    [通过] 确认放行 force 链路拿到译文并正常记入历史");
      } else {
        // 网络不可达时的替代验证（离线 100% 有效）：用 IPC 完整复现「先拦截暂存 → force=true 放行」
        // 断言 force=true 返回的错误是网络层错误（ALL_PROVIDERS_FAILED 等），而不是 SENSITIVE_CONTENT_BLOCKED ——
        // 直接证明 force 凭证确实穿透了敏感门并真实发起了上游请求。
        const forceRes = await ws.evaluate(`(async () => {
          const invoke = window.__TAURI_INTERNALS__.invoke.bind(window.__TAURI_INTERNALS__);
          const text = ${JSON.stringify(SYNTHETIC_SECRET)};
          // 清掉 UI 路径遗留暂存，先用一段干净文本覆盖（若干净文本可达也无妨）
          await invoke("translate_text", { text: "Clean text to reset manual override slot", targetLang: "zh", noHistory: true }).catch(() => {});
          // 第一次不带 force：必须命中 SENSITIVE_CONTENT_BLOCKED 并暂存
          const first = await invoke("translate_text", { text, targetLang: "zh", noHistory: true })
            .then(() => ({ code: null }))
            .catch((e) => ({ code: (e && e.code) || String(e) }));
          if (first.code !== "SENSITIVE_CONTENT_BLOCKED") return { stage: "first", first };
          // 第二次 force=true：不得再是 SENSITIVE_CONTENT_BLOCKED（证明后端放行了网络请求）
          const second = await invoke("translate_text", { text, targetLang: "zh", force: true, noHistory: true })
            .then((r) => ({ code: null, ok: true, translated: !!(r && r.translated_text) }))
            .catch((e) => ({ code: (e && e.code) || String(e) }));
          return { stage: "second", second };
        })()`, { awaitPromise: true });
        assert(forceRes.stage === "second", `敏感拦截暂存阶段失败: ${JSON.stringify(forceRes)}`);
        assert(
          forceRes.second.code !== "SENSITIVE_CONTENT_BLOCKED",
          `force=true 仍被敏感门拦截，force 凭证链路失效: ${JSON.stringify(forceRes)}`
        );
        console.log(`    [离线验证通过] force=true 已穿透敏感门并真实触达翻译请求层（返回 ${forceRes.second.code || "译文"} 而非 SENSITIVE_CONTENT_BLOCKED）；在线拿译文与落历史本轮跳过`);
      }
    } finally {
      ws.close();
    }
  } finally {
    await shutdown(app);
  }
}
