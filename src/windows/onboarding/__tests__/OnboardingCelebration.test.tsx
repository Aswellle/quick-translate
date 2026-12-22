// src/windows/onboarding/__tests__/OnboardingCelebration.test.tsx
// 完成页撒花的行为契约。
//
// 这条测试针对的是一个**只有开发模式才会暴露**的缺陷：入口包了
// <React.StrictMode>，开发模式下 React 会「挂载 → 立即卸载 → 再挂载」。
// 若完成页的 effect 返回了调用 reset() 的清理函数，那次假卸载会把刚开始
// 的粒子全部清掉，而「只放一次」的 ref 又让第二次挂载不再触发 —— 用户
// 看到的就是「配好了却没有撒花」。
//
// 生产构建不双调用，所以 e2e（跑生产产物）看不出这个问题。这里用
// StrictMode 包裹渲染，直接在单测层面锁住。

// @vitest-environment jsdom
import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import { StrictMode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";

// ── confetti mock ──────────────────────────────────────────────────────
// 记录每一次 fire 与 reset 调用。撒花是否「真的在播」= 有 fire 且没有被
// reset 掉。
const { fired, resets, createCalls } = vi.hoisted(() => ({
  fired: [] as Array<Record<string, unknown>>,
  resets: { count: 0 },
  createCalls: [] as Array<Record<string, unknown> | undefined>,
}));

vi.mock("canvas-confetti", () => {
  const create = (canvas: unknown, opts?: Record<string, unknown>) => {
    createCalls.push(opts);
    const instance = (o: Record<string, unknown>) => {
      fired.push(o);
      return Promise.resolve();
    };
    instance.reset = () => {
      resets.count += 1;
    };
    return instance;
  };
  const defaultFn = Object.assign(
    (o: Record<string, unknown>) => {
      fired.push(o);
      return Promise.resolve();
    },
    { create, reset: () => { resets.count += 1; } }
  );
  return { default: defaultFn, ...defaultFn };
});

vi.mock("@/lib/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/lib/commands")>();
  return {
    ...actual,
    setConfigBatch: vi.fn(async () => undefined),
    validateProvider: vi.fn(async () => true),
    completeOnboarding: vi.fn(async () => undefined),
    openUrl: vi.fn(async () => undefined),
  };
});

vi.mock("@tauri-apps/api/webviewWindow", () => ({
  getCurrentWebviewWindow: () => ({
    onFocusChanged: async () => () => {},
    setFocus: async () => undefined,
    close: async () => undefined,
  }),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: async () => () => {},
}));

import { OnboardingWindow } from "../OnboardingWindow";

/** 点包含指定文字的按钮。 */
function clickByText(container: HTMLElement, text: string | RegExp) {
  const btn = Array.from(container.querySelectorAll("button")).find((b) => {
    const label = (b.textContent ?? "").trim();
    return typeof text === "string" ? label.includes(text) : text.test(label);
  });
  expect(btn, `按钮「${text}」必须存在`).toBeTruthy();
  act(() => {
    (btn as HTMLButtonElement).click();
  });
}

describe("完成页撒花", () => {
  let container: HTMLElement;
  let root: Root;

  beforeEach(() => {
    // 撒花的后几段靠 setTimeout 错峰触发（260/340/700/1400ms），而
    // StepDone 刻意不返回清理函数（见组件内注释：StrictMode 假卸载会
    // reset 掉粒子）。若用真实定时器，上一用例遗留的分段定时器会在
    // 下一用例清空 fired 之后、主爆发之前触发，导致 fired[0] 偶尔是
    // 52 粒子的侧炮 —— 断言随机器负载抖动。这里只接管 setTimeout，
    // 用例结束后统一清掉未触发的分段。
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    fired.length = 0;
    resets.count = 0;
    // **不要清 createCalls**：撒花实例在模块顶层就创建好了（`fireConfetti`），
    // 早于 beforeEach 执行。清空会让「实例参数」类断言永远拿不到值。
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    vi.clearAllTimers();
    vi.useRealTimers();
    container.remove();
  });

  /** 走到完成页：欢迎 → 选择服务 → 选 Google → 直接使用。 */
  async function reachDonePage() {
    await act(async () => {
      root.render(
        <StrictMode>
          <OnboardingWindow />
        </StrictMode>
      );
    });
    await act(async () => {});

    clickByText(container, "开始配置");
    await act(async () => {});

    clickByText(container, /Google/i);
    await act(async () => {});

    clickByText(container, /直接使用/);
    await act(async () => {});
  }

  /** StrictMode 双挂载后，撒花仍然必须真的在播。 */
  it("StrictMode 双挂载后撒花不会被清理掉", async () => {
    await reachDonePage();

    expect(container.textContent).toContain("一切就绪");
    expect(fired.length).toBeGreaterThan(0);

    // 关键断言：StrictMode 的假卸载不得把粒子清空。
    // 修复前 resets.count === 1 且 fired 只有第一轮的分段 —— 视觉上就是
    // 「闪一下就没了」。
    expect(resets.count).toBe(0);
  });

  /** 撒花实例必须关闭 worker：CSP 没有 worker-src blob，worker 会被拦。 */
  it("撒花实例关闭 worker（CSP 不允许 blob worker）", async () => {
    await reachDonePage();
    expect(createCalls.length).toBeGreaterThan(0);
    expect(createCalls[0]?.useWorker).toBe(false);
  });

  /** 分段编排：应有多次 fire，而不是只炸一下。 */
  it("庆祝由多个分段组成，不是单次爆发", async () => {
    await reachDonePage();
    // 进入完成页当下只同步触发第一段（中央主爆发），错峰分段尚未开始
    expect(fired.length).toBe(1);
    // 主爆发参数：粒子数与扩散角度都在「有存在感」的区间
    const main = fired[0];
    expect(Number(main.particleCount)).toBeGreaterThanOrEqual(80);
    expect(Number(main.spread)).toBeGreaterThanOrEqual(60);

    // 走完 1.4s 的编排：左右礼炮 ×2、缓落彩带 ×4、稀疏收尾 ×1
    await act(async () => {
      vi.advanceTimersByTime(1500);
    });
    expect(fired.length).toBe(1 + 2 + 4 + 1);
    expect(resets.count).toBe(0);
  });

  /** 撒花实例必须开启 resize：窗口尺寸变化时画布跟着变，否则粒子会被裁掉。 */
  it("撒花实例开启 resize（窗口尺寸变化时不裁切粒子）", async () => {
    await reachDonePage();
    expect(createCalls[0]?.resize).toBe(true);
  });

  /** 系统开启「减少动态效果」时整段跳过，不触发任何一次 fire。 */
  it("prefers-reduced-motion 时不触发撒花", async () => {
    const original = window.matchMedia;
    window.matchMedia = vi.fn().mockReturnValue({ matches: true }) as unknown as typeof window.matchMedia;
    try {
      await reachDonePage();
      expect(container.textContent).toContain("一切就绪");
      expect(fired.length).toBe(0);
      await act(async () => {
        vi.advanceTimersByTime(2000);
      });
      expect(fired.length).toBe(0);
    } finally {
      window.matchMedia = original;
    }
  });
});
