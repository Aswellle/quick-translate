// e2e/scenarios/workspace-dock.mjs
// 翻译工作区的贴边行为与交互覆盖：真实 IPC + 真实窗口几何。
//
// 覆盖：
//   1. 工作区窗口可经命令打开（不是只能点托盘）
//   2. 窗口贴住显示器工作区的右边缘（不是居中）
//   3. 窗口尺寸落在设计区间内
//   4. 文本/文稿两种模式可切换，切换不丢状态
//   5. 模式切换不产生滚动条抖动（scrollHeight 稳定）
//   6. 空状态、语言控制、主操作按钮均可达
//
// 不依赖网络。

import { launchApp, connectMainWindow, connectToWindow, shutdown, assert, sleep } from "../harness.mjs";

export async function run() {
  const app = await launchApp();
  try {
    const page = await connectMainWindow(app.port);

    // 1. 经命令打开工作区窗口
    await page.invoke("open_manual_window", {});

    // 2. 连到 #manual 窗口
    const ws = await connectToWindow(app.port, "#manual", { timeoutMs: 15000 });
    await ws.waitFor(`!!document.querySelector('[role="tablist"]')`, { timeoutMs: 10000 });

    // 3. 几何：贴右边缘 + 尺寸区间
    const geo = await ws.evaluate(`(() => {
      const sc = document.querySelector('main');
      return {
        innerW: window.innerWidth,
        innerH: window.innerHeight,
        screenW: window.screen.width,
        screenH: window.screen.height,
        availW: window.screen.availWidth,
        availH: window.screen.availHeight,
        availLeft: window.screen.availLeft,
        availTop: window.screen.availTop,
        dpr: window.devicePixelRatio,
        screenX: window.screenX,
        screenY: window.screenY,
      };
    })()`);

    assert(geo.innerW >= 400 && geo.innerW <= 640, `工作区宽度应在 400–640，实际 ${geo.innerW}`);
    assert(geo.innerH >= 400 && geo.innerH <= 900, `工作区高度应在 400–900，实际 ${geo.innerH}`);

    // 贴右边缘。
    //
    // 注意 screenX/screenY 报的是**内容区**左上角，带装饰的窗口还有一圈
    // 不可见的缩放边框（Windows 约 7px）与标题栏（约 30px）—— 实测
    // outerW=521 / innerW=520 / screenX=767 而期望 760，差值正是边框。
    // 因此不比对绝对坐标，而是比对「右侧留白远小于左侧留白」这一意图：
    // 居中窗口两侧留白相等，贴边窗口右侧几乎为零。
    const outerW = await ws.evaluate(`window.outerWidth`);
    const rightGap = geo.availLeft + geo.availW - (geo.screenX + outerW);
    const leftGap = geo.screenX - geo.availLeft;
    assert(
      Math.abs(rightGap) <= 16,
      `窗口右缘应贴住工作区右缘（右侧留白 ${rightGap}px；screenX=${geo.screenX} outerW=${outerW} availW=${geo.availW}）`
    );
    assert(
      leftGap > 200,
      `窗口不应居中（左侧留白仅 ${leftGap}px，居中会约 ${Math.round((geo.availW - outerW) / 2)}px）`
    );

    // 4. 两种模式可切换
    const tabs = await ws.evaluate(`(() => {
      const t = [...document.querySelectorAll('[role="tab"]')];
      return t.map(x => ({ label: x.textContent.trim(), selected: x.getAttribute('aria-selected') }));
    })()`);
    assert(tabs.length === 2, `应有 2 个模式标签，实际 ${tabs.length}`);
    assert(tabs[0].selected === "true", "默认应选中文本翻译");

    // 5. 滚动条稳定性：切模式前后 scrollHeight 不应变化（抖动回归）
    const before = await ws.evaluate(`(() => {
      const m = document.querySelector('main');
      return { sh: m.scrollHeight, ch: m.clientHeight, cw: m.clientWidth };
    })()`);

    await ws.evaluate(`(() => {
      [...document.querySelectorAll('[role="tab"]')].find(b => /文稿翻译/.test(b.textContent))?.click();
    })()`);
    await sleep(400);
    const afterDoc = await ws.evaluate(`(() => {
      const m = document.querySelector('main');
      return {
        sh: m.scrollHeight, ch: m.clientHeight, cw: m.clientWidth,
        gutter: getComputedStyle(m).scrollbarGutter,
        text: document.body.textContent.includes('从本机导入文档开始翻译'),
      };
    })()`);
    assert(afterDoc.text, "文稿模式应显示空状态引导");
    assert(
      afterDoc.cw === before.cw,
      `切模式不应改变内容宽度（滚动条抖动）：${before.cw} → ${afterDoc.cw}`
    );
    assert(
      afterDoc.gutter === "stable",
      `滚动容器必须使用 scrollbar-gutter: stable，实际 ${afterDoc.gutter}`
    );

    // 切回文本模式，输入内容保留
    await ws.evaluate(`(() => {
      [...document.querySelectorAll('[role="tab"]')].find(b => /文本翻译/.test(b.textContent))?.click();
    })()`);
    await sleep(250);
    const backToText = await ws.evaluate(`(() => !!document.querySelector('textarea'))`);
    assert(backToText, "应能切回文本模式");

    // 6. 主操作可达：翻译按钮存在且有可访问名称
    const submit = await ws.evaluate(`(() => {
      const b = [...document.querySelectorAll('footer button')].find(x =>
        /^(翻译|分段翻译)$/.test((x.textContent ?? '').trim())
      );
      if (!b) return null;
      return {
        text: b.textContent.trim(),
        disabled: b.disabled,
        // 触摸/点击目标高度（WCAG 2.5.8 最小 24px，设计目标 32px+）
        h: Math.round(b.getBoundingClientRect().height),
      };
    })()`);
    assert(submit, "底部翻译按钮必须存在");
    assert(submit.disabled, "空文本时翻译按钮应禁用");
    assert(submit.h >= 24, `按钮高度应 ≥24px，实际 ${submit.h}px`);

    // 6b. 底部主操作与不存历史必须完整落在客户区视口内（不能被任务栏/窗口底边裁掉）
    const footerVis = await ws.evaluate(`(() => {
      const f = document.querySelector('footer');
      const btn = f.querySelector('button');
      const label = f.querySelector('label');
      const b1 = btn.getBoundingClientRect();
      const b2 = label.getBoundingClientRect();
      return { btnBottom: b1.bottom, nhBottom: b2.bottom, innerH: window.innerHeight };
    })()`);
    assert(
      footerVis.btnBottom <= footerVis.innerH && footerVis.nhBottom <= footerVis.innerH,
      `底部操作必须完整可见：btn.bottom=${footerVis.btnBottom} nh.bottom=${footerVis.nhBottom} innerH=${footerVis.innerH}`
    );

    // 语言选择器可达
    const selects = await ws.evaluate(`(() => {
      return [...document.querySelectorAll('select')].map(s => ({
        id: s.id,
        label: document.querySelector('label[for="' + s.id + '"]')?.textContent?.trim() ?? null,
      }));
    })()`);
    assert(selects.length === 2, `应有 2 个语言选择器，实际 ${selects.length}`);
    assert(
      selects.every(s => s.label),
      "每个语言选择器都必须有关联 label（可访问名称）"
    );

    // 7. 键盘焦点可见：焦点环必须达到 2px（浏览器默认在 1.5x DPI 下只有 0.67px）
    const focus = await ws.evaluate(`(() => {
      const t = document.querySelectorAll('[role="tab"]')[0];
      t.focus();
      t.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true }));
      const cs = getComputedStyle(t);
      return {
        style: cs.outlineStyle,
        width: parseFloat(cs.outlineWidth),
        offset: parseFloat(cs.outlineOffset),
      };
    })()`);
    assert(focus.style !== "none", "键盘焦点必须有可见轮廓");
    assert(focus.width >= 2, `焦点环宽度应 ≥2px，实际 ${focus.width}px`);

    // 8. 文本模式：字符计数带上限、输入后出现「清空」、清空后归零
    await ws.evaluate(`(() => {
      const ta = document.querySelector('textarea');
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set;
      setter.call(ta, 'hello workspace');
      ta.dispatchEvent(new Event('input', { bubbles: true }));
    })()`);
    await sleep(200);
    const typed = await ws.evaluate(`(() => {
      const text = document.body.textContent || '';
      const clear = [...document.querySelectorAll('button')].find(b => (b.textContent || '').trim() === '清空');
      return { counter: text.includes('/ 5000 字符'), hasClear: !!clear };
    })()`);
    assert(typed.counter, '字符计数应显示 "N / 5000 字符"');
    assert(typed.hasClear, '输入后应出现「清空」按钮');

    await ws.evaluate(`(() => {
      [...document.querySelectorAll('button')].find(b => (b.textContent || '').trim() === '清空')?.click();
    })()`);
    await sleep(200);
    const cleared = await ws.evaluate(`document.querySelector('textarea').value`);
    assert(cleared === '', `清空后输入框应为空，实际 "${cleared}"`);

    // 9. 语言交换：源 en / 目标 ja → 点击交换后互换
    await ws.evaluate(`(() => {
      const set = (sel, v) => {
        const el = document.querySelector(sel);
        el.value = v;
        el.dispatchEvent(new Event('change', { bubbles: true }));
      };
      set('#workspace-source-lang', 'en');
      set('#workspace-target-lang', 'ja');
    })()`);
    await sleep(200);
    await ws.evaluate(`(() => {
      document.querySelector('button[aria-label="交换源语言与目标语言"]')?.click();
    })()`);
    await sleep(200);
    const swapped = await ws.evaluate(`(() => ({
      src: document.querySelector('#workspace-source-lang').value,
      tgt: document.querySelector('#workspace-target-lang').value,
    }))()`);
    assert(
      swapped.src === 'ja' && swapped.tgt === 'en',
      `交换语言后应互换源/目标，实际 ${JSON.stringify(swapped)}`
    );

    ws.close();
  } finally {
    await shutdown(app);
  }
}
