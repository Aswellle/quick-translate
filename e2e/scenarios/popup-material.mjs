// e2e/scenarios/popup-material.mjs
// 浮窗跨平台材质适配层与红绿灯契约的真实进程 E2E（离线、不触碰系统剪贴板）。
//
// 验证边界：
//   - 这里断言的是「原生 API 报告（含 DWM 读回 HRESULT）+ CSS 档位/DOM 契约 + 窗口交互状态」，
//     不冒充「视觉截图已验收」—— 四角像素与对比度由实机视觉验收脚本另行采集。
//   - 全程使用 QUICKTRANSLATE_APP_DATA_DIR 隔离目录；启动即关闭剪贴板监控，
//     绝不读取或写入系统剪贴板。

import {
  launchApp,
  connectTarget,
  connectMainWindow,
  refreshTargets,
  findTarget,
  shutdown,
  assert,
  sleep,
} from "../harness.mjs";

const STATUS_NATIVE_ACTIVE = new Set(["api_accepted", "requested"]);

function expectedCssMode(report) {
  if (!report) return "fallback";
  if (report.reduced_transparency || report.status === "disabled_by_user") return "reduced";
  if (STATUS_NATIVE_ACTIVE.has(report.status)) return "native";
  return "fallback";
}

async function showPopup(popupPage) {
  await popupPage.invoke("plugin:window|show", {});
  await sleep(250);
}

async function hidePopup(app, popupPage) {
  await popupPage.invoke("hide_popup");
  await sleep(150);
  void app;
}

export async function run() {
  const app = await launchApp();
  const pages = [];
  try {
    // 1. 完成首启向导，让应用进入正常待命状态（与 connectMainWindow 相同路径）
    const main = await connectMainWindow(app.port);
    pages.push(main);

    // 2. 立即关闭剪贴板监控，确保本场景任何操作都不会触发剪贴板读取/网络翻译
    await main.invoke("set_config_batch", {
      updates: [["clipboard_monitor_enabled", "false"]],
    });
    await sleep(300);
    const cfgAfterGuard = await main.invoke("get_config");
    assert(
      cfgAfterGuard.clipboard_monitor_enabled === false,
      "前置守卫：剪贴板监控必须处于关闭状态"
    );

    // 3. 等 onboarding 关闭后 `ensure_popup_window` 预创建隐藏 popup
    //    （get_popup_material_status 在 popup 窗口存在时返回非 null 报告对象）
    let report = await main.invoke("get_popup_material_status");
    const deadline = Date.now() + 10000;
    while (!report && Date.now() < deadline) {
      await sleep(300);
      report = await main.invoke("get_popup_material_status");
    }
    assert(report && typeof report === "object", "popup 窗口应已预创建并返回材质报告");

    // 4. 连接 popup 的 CDP target（若当前 hash 为空，fragment 用 index.html 且非 settings/onboarding/manual）
    let popupTarget = findTarget(await refreshTargets(app.port), "#popup");
    if (!popupTarget) {
      popupTarget = (await refreshTargets(app.port)).find(
        (t) =>
          t.url.includes("index.html") &&
          !t.url.includes("#settings") &&
          !t.url.includes("#onboarding") &&
          !t.url.includes("#manual") &&
          !t.url.includes("#history")
      );
    }
    assert(popupTarget, "必须找到 popup 窗口的 webview target");
    const popup = await connectTarget(popupTarget.webSocketDebuggerUrl);
    pages.push(popup);

    // 打开设置窗口仅作为「非 popup 的外部窗口」在 popup 未显示时做 IPC 调用用，避免与 popup 交互冲突
    await main.close();
    pages.splice(pages.indexOf(main), 1);

    await popup.invoke("set_config_batch", {
      updates: [
        ["theme", "light"],
        ["reduce_transparency", "false"],
      ],
    });
    await popup.waitFor(
      `document.documentElement.classList.contains("dark") === false`
    );

    // 5. 首帧初始材质（建窗时由后端从配置应用，不依赖前端第二次纠正）
    report = await popup.invoke("get_popup_material_status");
    assert(report && report.platform, `材质报告缺少 platform: ${JSON.stringify(report)}`);
    assert(
      typeof report.native_supported === "boolean" && typeof report.status === "string",
      "材质报告必须包含 native_supported 与 status"
    );

    if (report.platform === "windows" && report.native_supported) {
      assert(
        report.material === "windows_desktop_acrylic" &&
          report.status === "api_accepted" &&
          report.native_api_code === "0x00000000",
        `Win11 22621+ 默认应启用 DWMSBT_TRANSIENTWINDOW 且 DWM 读回 S_OK，实际: ${JSON.stringify(report)}`
      );
    } else if (!report.native_supported) {
      assert(
        !STATUS_NATIVE_ACTIVE.has(report.status),
        `不支持原生材质的平台上不得谎报 native active，实际: ${JSON.stringify(report)}`
      );
      assert(
        report.material === "css_tint_fallback",
        `不支持原生材质时 material 应为 css_tint_fallback，实际: ${report.material}`
      );
    }

    // 6. 显示浮窗并校验 CSS 玻璃壳契约
    await showPopup(popup);
    await popup.waitFor(
      `document.documentElement.getAttribute("data-popup-material") === ${JSON.stringify(expectedCssMode(report))}`
    );
    const shell = await popup.evaluate(`(() => {
      const el = document.querySelector(".popup-container");
      if (!el) return null;
      const cs = getComputedStyle(el);
      const radiusToken = getComputedStyle(document.documentElement).getPropertyValue("--qt-popup-radius").trim();
      return {
        radius: cs.borderRadius,
        radiusToken,
        boxShadow: cs.boxShadow,
        backdropFilter: cs.backdropFilter || cs.webkitBackdropFilter || "none",
        borderTopWidth: cs.borderTopWidth,
        materialAttr: document.documentElement.getAttribute("data-popup-material"),
        rootBg: getComputedStyle(document.documentElement).backgroundColor,
        bodyBg: getComputedStyle(document.body).backgroundColor,
      };
    })()`);
    assert(shell, "浮窗 .popup-container 必须存在于 DOM");
    assert(
      shell.radius === shell.radiusToken || shell.radius === "8px",
      `圆角应与 --qt-popup-radius 一致（8px），实际 radius=${shell.radius} token=${shell.radiusToken}`
    );
    assert(shell.boxShadow === "none", `原生材质壳不得叠加 box-shadow，实际 ${shell.boxShadow}`);
    assert(
      shell.backdropFilter === "none" || shell.backdropFilter === "",
      `原生材质开启时 .popup-container 不得叠 backdrop-filter，实际 ${shell.backdropFilter}`
    );

    // 7. 主题与减少透明矩阵（全部经真实 IPC 持久化 → config-changed → 前端 effect → 后端 window_effects）
    for (const [theme, darkExpected, reduce, expectedReduced] of [
      ["dark", true, false, false],
      ["light", false, false, false],
      ["dark", true, true, true],
      ["light", false, true, true],
      ["dark", true, false, false],
    ]) {
      await popup.invoke("set_config_batch", {
        updates: [
          ["theme", theme],
          ["reduce_transparency", reduce ? "true" : "false"],
        ],
      });
      await popup.waitFor(
        `document.documentElement.classList.contains("dark") === ${darkExpected}`,
        { timeoutMs: 5000 }
      );
      const deadlineMode = Date.now() + 6000;
      let latest = null;
      while (Date.now() < deadlineMode) {
        latest = await popup.invoke("get_popup_material_status");
        const attr = await popup.evaluate(
          `document.documentElement.getAttribute("data-popup-material")`
        );
        if (
          latest &&
          latest.dark === darkExpected &&
          latest.reduced_transparency === expectedReduced &&
          attr === expectedCssMode(latest)
        ) {
          break;
        }
        await sleep(200);
      }
      assert(latest, "主题/透明切换后必须返回材质报告");
      assert(
        latest.dark === darkExpected &&
          latest.follow_system === false &&
          latest.reduced_transparency === expectedReduced,
        `后端报告主题/减少透明状态未同步: 期望 dark=${darkExpected} reduced=${expectedReduced}，实际 ${JSON.stringify(latest)}`
      );
      if (reduce) {
        assert(
          latest.status === "disabled_by_user",
          `减少透明开启时原生材质应撤除（disabled_by_user），实际 ${latest.status}`
        );
      } else if (report.platform === "windows" && report.native_supported) {
        assert(
          latest.status === "api_accepted" && latest.native_api_code === "0x00000000",
          `退出减少透明后 Win11 原生背板应恢复 api_accepted，实际 ${JSON.stringify(latest)}`
        );
      }
      const attr = await popup.evaluate(
        `document.documentElement.getAttribute("data-popup-material")`
      );
      assert(
        attr === expectedCssMode(latest),
        `CSS 档位应与后端报告一致：期望 ${expectedCssMode(latest)}，实际 ${attr}`
      );
      if (reduce) {
        // 三条 reduced 样式底色 alpha 一致（0.94 / 0.92）
        const bg = await popup.evaluate(
          `getComputedStyle(document.querySelector(".popup-container")).backgroundColor`
        );
        const expectedAlpha = darkExpected ? "0.92" : "0.94";
        assert(
          bg.endsWith(`, ${expectedAlpha})`) || bg.includes(` / ${expectedAlpha}`),
          `reduced 底色 alpha 应为 ${expectedAlpha}，实际 ${bg}`
        );
      }
    }

    // 8. 恢复浅色非 reduced，验证红绿灯语义、ARIA 名称、折叠/切宽与窗口尺寸联动
    await popup.invoke("set_config_batch", {
      updates: [
        ["theme", "light"],
        ["reduce_transparency", "false"],
      ],
    });
    await popup.waitFor(
      `document.documentElement.getAttribute("data-popup-material") !== "reduced"`,
      { timeoutMs: 5000 }
    );

    const initialLights = await popup.evaluate(`(() => {
      const btns = [...document.querySelectorAll(".traffic-lights button")];
      return btns.map((b) => ({
        label: b.getAttribute("aria-label"),
        title: b.getAttribute("title"),
        expanded: b.getAttribute("aria-expanded"),
        pressed: b.getAttribute("aria-pressed"),
        disabled: b.disabled,
      }));
    })()`);
    assert(initialLights.length === 3, `红绿灯必须恰好 3 个按钮，实际 ${initialLights.length}`);
    assert(initialLights[0].label === "关闭", `红灯 aria-label 应为「关闭」，实际 ${initialLights[0].label}`);
    assert(
      initialLights[0].expanded === null && initialLights[0].pressed === null,
      "红灯是普通按钮，不得带 aria-expanded/aria-pressed"
    );
    assert(
      initialLights[1].label === "折叠/展开" && initialLights[1].expanded === "true",
      `黄灯 label 应固定且 aria-expanded=true，实际 ${JSON.stringify(initialLights[1])}`
    );
    assert(
      initialLights[2].label === "切换阅读宽度" && initialLights[2].pressed === "false",
      `绿灯 label 应固定且 aria-pressed=false，实际 ${JSON.stringify(initialLights[2])}`
    );

    const measureWidth = async () =>
      popup.evaluate(
        `document.querySelector(".popup-container").getBoundingClientRect().width`
      );

    const baseWidth = await measureWidth();
    // 点击黄灯（先 click，再校验内部 click-outside 不误关浮窗）
    await popup.evaluate(`(() => {
      const yellow = document.querySelectorAll(".traffic-lights button")[1];
      yellow.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }));
    })()`);
    await sleep(300);
    const afterCollapse = await popup.evaluate(`(() => {
      const btns = [...document.querySelectorAll(".traffic-lights button")];
      return {
        expanded: btns[1].getAttribute("aria-expanded"),
        label: btns[1].getAttribute("aria-label"),
        greenDisabled: btns[2].disabled,
        width: document.querySelector(".popup-container").getBoundingClientRect().width,
      };
    })()`);
    assert(
      afterCollapse.expanded === "false" &&
        afterCollapse.label === "折叠/展开" &&
        afterCollapse.greenDisabled === true,
      `折叠后黄灯 aria-expanded 应为 false 且绿灯禁用，实际 ${JSON.stringify(afterCollapse)}`
    );

    // 折叠态再次点击黄灯展开
    await popup.evaluate(
      `document.querySelectorAll(".traffic-lights button")[1].click()`
    );
    await sleep(300);
    // 点击绿灯切到阅读宽度
    await popup.evaluate(
      `document.querySelectorAll(".traffic-lights button")[2].click()`
    );
    await sleep(450);
    const afterWide = await popup.evaluate(`(() => {
      const btns = [...document.querySelectorAll(".traffic-lights button")];
      return {
        pressed: btns[2].getAttribute("aria-pressed"),
        label: btns[2].getAttribute("aria-label"),
        width: document.querySelector(".popup-container").getBoundingClientRect().width,
      };
    })()`);
    assert(
      afterWide.pressed === "true" && afterWide.label === "切换阅读宽度",
      `切宽后绿灯 aria-pressed 应为 true 且 label 不变，实际 ${JSON.stringify(afterWide)}`
    );
    assert(
      afterWide.width > baseWidth + 50,
      `切宽后容器宽度应显著增加（标准→阅读），实际 ${baseWidth} → ${afterWide.width}`
    );
    // 还原标准宽度
    await popup.evaluate(
      `document.querySelectorAll(".traffic-lights button")[2].click()`
    );
    await sleep(450);

    // 9. show/hide 20 次循环：材质状态与 CSS 档位不丢失
    const stableReport = await popup.invoke("get_popup_material_status");
    for (let i = 0; i < 20; i++) {
      await hidePopup(app, popup);
      await showPopup(popup);
    }
    await sleep(400);
    const afterCycles = await popup.invoke("get_popup_material_status");
    assert(
      afterCycles &&
        afterCycles.status === stableReport.status &&
        afterCycles.material === stableReport.material &&
        afterCycles.native_api_code === stableReport.native_api_code,
      `20 次 show/hide 后材质报告不应漂移：${JSON.stringify(stableReport)} → ${JSON.stringify(afterCycles)}`
    );
    const cssAfterCycles = await popup.evaluate(
      `document.documentElement.getAttribute("data-popup-material")`
    );
    assert(
      cssAfterCycles === expectedCssMode(afterCycles),
      `20 次 show/hide 后 CSS 档位应保持一致，实际 ${cssAfterCycles}`
    );

    // 清理：恢复默认配置并隐藏 popup，保证测试不留可见窗口
    await popup.invoke("set_config_batch", {
      updates: [
        ["theme", "system"],
        ["reduce_transparency", "false"],
      ],
    });
    await hidePopup(app, popup);
  } finally {
    for (const p of pages) {
      try {
        p.close();
      } catch {
        // 忽略已关闭连接
      }
    }
    await shutdown(app);
  }
}
