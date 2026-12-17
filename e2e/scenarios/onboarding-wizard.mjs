// e2e/scenarios/onboarding-wizard.mjs
// 设置向导的行为与视觉稳定性：真实窗口 + 真实 CSP + 真实动画。
//
// 覆盖（全部为本轮实际修复过的缺陷的回归测试）：
//   1. 首屏不出现「内容溢出 → 滚动条出现 → 宽度缩水」的抖动
//   2. 每次切步都不产生滚动条抖动
//   3. 滚动容器使用 scrollbar-gutter: stable
//   4. 完成页的撒花 canvas 真实可绘制（不被 CSP 的 worker 拦截）
//   5. 完成页撒花持续一段时间后自行清理
//
// 使用全新隔离目录，因此必然从向导首屏开始。

import { launchApp, connectToWindow, shutdown, assert, sleep } from "../harness.mjs";

/** 采样滚动容器的尺寸，返回去重后的宽度序列。 */
async function sampleScrollContainer(ws, samples = 24, intervalMs = 40) {
  const seen = [];
  for (let i = 0; i < samples; i++) {
    const s = await ws.evaluate(`(() => {
      const el = [...document.querySelectorAll('*')].find(e => {
        const cs = getComputedStyle(e);
        return cs.overflowY === 'auto' || cs.overflowY === 'scroll';
      });
      if (!el) return null;
      return {
        cw: el.clientWidth,
        ow: el.offsetWidth,
        sh: el.scrollHeight,
        ch: el.clientHeight,
        gutter: getComputedStyle(el).scrollbarGutter,
      };
    })()`).catch(() => null);
    if (s) seen.push(s);
    await sleep(intervalMs);
  }
  return seen;
}

export async function run() {
  const app = await launchApp();
  try {
    const ws = await connectToWindow(app.port, "#onboarding", { timeoutMs: 20000 });
    await ws.waitFor(`document.body.textContent.includes("欢迎使用 QuickTranslate")`, {
      timeoutMs: 15000,
    });

    // ── 1. 首屏稳定性 ──────────────────────────────────────────────────
    const first = await sampleScrollContainer(ws, 24, 40);
    assert(first.length > 0, "首屏必须有滚动容器");
    const widths = [...new Set(first.map((s) => s.cw))];
    assert(
      widths.length === 1,
      `首屏内容宽度必须恒定（滚动条抖动回归）：观察到 ${widths.join(" → ")}`
    );
    assert(
      first.every((s) => s.gutter === "stable"),
      `滚动容器必须 scrollbar-gutter: stable，实际 ${first[0].gutter}`
    );

    // ── 2. 切步稳定性 ──────────────────────────────────────────────────
    await ws.evaluate(`(() => {
      [...document.querySelectorAll('button')].find(b => /开始配置/.test(b.textContent || ''))?.click();
    })()`);
    await sleep(120);

    const second = await sampleScrollContainer(ws, 20, 40);
    assert(second.length > 0, "选择服务页必须有滚动容器");
    const secondWidths = [...new Set(second.map((s) => s.cw))];
    assert(
      secondWidths.length === 1,
      `切步时内容宽度必须恒定：观察到 ${secondWidths.join(" → ")}`
    );
    assert(
      secondWidths[0] === widths[0],
      `切步不应改变内容宽度：首屏 ${widths[0]} → 选择页 ${secondWidths[0]}`
    );

    // ── 3. 完成页撒花真实可见 ──────────────────────────────────────────
    // 选 Google（免配置）→ 直接使用
    await ws.evaluate(`(() => {
      [...document.querySelectorAll('button')].find(b => /Google/i.test(b.textContent || ''))?.click();
    })()`);
    await sleep(250);
    await ws.evaluate(`(() => {
      [...document.querySelectorAll('button')].find(b => /直接使用|下一步/.test(b.textContent || ''))?.click();
    })()`);
    await ws.waitFor(`document.body.textContent.includes("一切就绪")`, { timeoutMs: 10000 });

    // 给撒花一帧时间创建 canvas
    let canvasInfo = null;
    for (let attempt = 0; attempt < 20; attempt++) {
      await sleep(100);
      canvasInfo = await ws.evaluate(`(() => {
        const c = document.querySelector('canvas');
        if (!c) return null;
        let drawable = false;
        try {
          // 若 canvas 已被 transferControl 给（被 CSP 拦掉的）worker，
          // 这里会抛 InvalidStateError —— 那正是撒花不可见的根因。
          const ctx = c.getContext('2d');
          drawable = !!ctx;
        } catch {
          drawable = false;
        }
        return {
          w: c.width, h: c.height, drawable,
          zIndex: getComputedStyle(c).zIndex,
          pointerEvents: getComputedStyle(c).pointerEvents,
        };
      })()`).catch(() => null);
      if (canvasInfo) break;
    }

    assert(canvasInfo, "完成页必须创建撒花 canvas");
    assert(
      canvasInfo.drawable,
      "撒花 canvas 必须可被主线程绘制（若为 false，说明被 CSP 拦掉的 worker 夺走了控制权）"
    );
    assert(canvasInfo.w > 0 && canvasInfo.h > 0, "撒花 canvas 必须有非零尺寸");
    assert(canvasInfo.pointerEvents === "none", "撒花层不得拦截点击");

    // ── 4. 动画结束后自行清理 ──────────────────────────────────────────
    // 三轮爆发总时长约 1.2s + 粒子生命周期；给足 6s
    let cleaned = false;
    for (let attempt = 0; attempt < 30; attempt++) {
      await sleep(200);
      const n = await ws.evaluate(`document.querySelectorAll('canvas').length`);
      if (n === 0) {
        cleaned = true;
        break;
      }
    }
    assert(cleaned, "撒花结束后 canvas 应自行移除（不残留透明层）");

    // ── 5. 完成页主操作可达 ────────────────────────────────────────────
    const finish = await ws.evaluate(`(() => {
      const b = [...document.querySelectorAll('button')].find(x => /开始使用/.test(x.textContent || ''));
      if (!b) return null;
      const r = b.getBoundingClientRect();
      return { text: b.textContent.trim(), h: Math.round(r.height), w: Math.round(r.width) };
    })()`);
    assert(finish, "完成页必须有「开始使用」按钮");
    assert(finish.h >= 32, `主按钮高度应 ≥32px，实际 ${finish.h}px`);

    ws.close();
  } finally {
    await shutdown(app);
  }
}
