// src/windows/onboarding/OnboardingWindow.tsx
// 首次使用引导向导（macOS 简约明亮灵动风格）
//
// 流程：欢迎 → 选择翻译源 → 配置密钥 → 验证连接 → 完成（撒花庆祝）。
// 设计原则：
//   - 每一步只做一件事，主按钮永远在右下/底部同一位置；
//   - 任何一步都可「暂时跳过」（Google 兜底源免配置，不把用户卡死在向导里）；
//   - 验证成功后自动进入完成页并撒花 —— 用户配好 key 的那一刻值得庆祝。

import { useState, useCallback, useEffect, useRef } from "react";
import confetti from "canvas-confetti";
import {
  setConfigBatch, validateProviderWithCredentials, completeOnboarding, openUrl,
} from "@/lib/commands";
import { PROVIDERS, SUPPORTED_LANGUAGES, type ProviderId } from "@/lib/constants";
import { isMacPlatform } from "@/lib/hotkeys";
import { toast } from "@/components/ToastManager";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";

type Step = "welcome" | "choose" | "configure" | "test" | "done";

interface WizardState {
  selectedProvider: ProviderId;
  credentials: Record<string, string>;
  testStatus: "idle" | "testing" | "ok" | "fail";
}

/** 撒花用色：取自应用系统色板，与 UI 语言一致 */
const CONFETTI_COLORS = ["#007AFF", "#5856D6", "#34C759", "#FFCC00", "#FF2D55", "#5AC8FA"];

/** 撒花实例：**关闭 worker**。
 *
 *  canvas-confetti 的默认实例把 canvas transferControl 到 Web Worker 渲染。
 *  本应用 CSP 为 `script-src 'self'`（没有 `worker-src blob:`），Worker 创建
 *  被拦截，而 canvas 已经交给那个从未启动的 worker —— 主线程再也画不上
 *  一个像素。
 *
 *  实测证据（e2e 隔离实例）：完成页确实存在 480×600 的 canvas，但对它调用
 *  `getContext('2d')` 抛 `InvalidStateError`（已被转移），页面同时记录到
 *  CSP 违规 `worker-src | blob`。这就是「配好了却看不到撒花」的根因。 */
const fireConfetti = confetti.create(undefined, {
  useWorker: false,
  resize: true,
  disableForReducedMotion: true,
});

/** 系统是否开启「减少动态效果」：撒花是一次性庆祝，但对前庭敏感用户
 *  仍应尊重系统偏好，直接跳过整段动画而不是播半截。 */
function prefersReducedMotion(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches
  );
}

/** 一次庆祝的时长上限：清理定时器据此兜底，避免窗口隐藏后仍占着画布。 */
const CELEBRATION_MS = 4200;

/** 完成庆祝：四段式编排，总时长约 3.4s。
 *
 *  节奏设计（「有余韵」而不是「炸一下就没了」）：
 *    0ms    中央主爆发 —— 视线焦点在标题上，从那里炸开
 *    260ms  左右礼炮交叉 —— 拉开横向张力，制造「包围感」
 *    700ms  两侧缓落彩带 —— 从顶部持续飘下，把庆祝拉长
 *    1400ms 稀疏收尾 —— 最后几片，避免戛然而止
 *
 *  物理参数刻意偏「慢」：gravity 0.75–0.9、decay 0.92–0.94、ticks 拉长，
 *  让粒子多飘一会儿。默认参数会在 1 秒内全部落完，看起来像闪了一下。
 *
 *  两处刻意的确定性（此前偶发「配好了却没有任何撒花」）：
 *  - 静态导入：撒花此前走动态 import 分包，包加载一旦失败整段庆祝静默
 *    消失；它只有 4KB(gzip)，直接并入主包换取必定可用。
 *  - 尊重 prefers-reduced-motion：开启减少动态效果时整段跳过（页面本身
 *    仍有完成图标与文案作为状态反馈），不播半截动画。
 *
 *  返回清理函数：调用方在卸载时取消尚未触发的分段。 */
function celebrate(): () => void {
  if (prefersReducedMotion()) return () => {};

  const base: confetti.Options = {
    colors: CONFETTI_COLORS,
    zIndex: 100,
    // 关掉随机倾斜，彩带保持平面飘落（更接近真实纸屑）
    flat: false,
  };

  const timers: Array<ReturnType<typeof setTimeout>> = [];
  const later = (ms: number, fn: () => void) => {
    timers.push(setTimeout(fn, ms));
  };

  // 1. 中央主爆发：从标题下方炸开，初速中等、扩散较宽
  fireConfetti({
    ...base,
    particleCount: 110,
    spread: 78,
    startVelocity: 42,
    decay: 0.93,
    gravity: 0.9,
    ticks: 260,
    scalar: 1.0,
    origin: { y: 0.58 },
  });

  // 2. 左右礼炮：略微错开 80ms，避免两侧完全对称的机械感
  later(260, () =>
    fireConfetti({
      ...base,
      particleCount: 52,
      angle: 58,
      spread: 58,
      startVelocity: 52,
      decay: 0.92,
      gravity: 0.85,
      ticks: 280,
      origin: { x: 0, y: 0.78 },
    })
  );
  later(340, () =>
    fireConfetti({
      ...base,
      particleCount: 52,
      angle: 122,
      spread: 58,
      startVelocity: 52,
      decay: 0.92,
      gravity: 0.85,
      ticks: 280,
      origin: { x: 1, y: 0.78 },
    })
  );

  // 3. 两侧缓落彩带：低速、低重力、小尺寸，模拟纸屑慢慢飘
  later(700, () => {
    for (const x of [0.08, 0.3, 0.7, 0.92]) {
      fireConfetti({
        ...base,
        particleCount: 22,
        spread: 55,
        startVelocity: 14,
        decay: 0.95,
        gravity: 0.55,
        drift: x < 0.5 ? 0.35 : -0.35,
        ticks: 340,
        scalar: 0.75,
        origin: { x, y: 0.12 },
      });
    }
  });

  // 4. 稀疏收尾：少量高飘粒子，让画面淡出而不是突然清空
  later(1400, () =>
    fireConfetti({
      ...base,
      particleCount: 26,
      spread: 120,
      startVelocity: 22,
      decay: 0.955,
      gravity: 0.5,
      ticks: 360,
      scalar: 0.7,
      origin: { y: 0.4 },
    })
  );

  // 清理：取消未触发的分段，避免窗口关闭后仍在排队
  return () => {
    for (const t of timers) clearTimeout(t);
    fireConfetti.reset();
  };
}

export function OnboardingWindow() {
  const [step, setStep] = useState<Step>("welcome");
  const [state, setState] = useState<WizardState>({
    selectedProvider: "google",
    credentials: {},
    testStatus: "idle",
  });
  const autoAdvanceTimer = useRef<ReturnType<typeof setTimeout> | null>(null);

  const providerMeta = PROVIDERS.find(p => p.id === state.selectedProvider)!;

  // 离开验证步骤时清掉自动跳转定时器：验证成功后有 750ms 的自动进完成页，
  // 用户在此间隙点「← 修改密钥」回到配置页，定时器若不清就会把人从
  // 配置页硬拽到完成页
  const clearAutoAdvance = useCallback(() => {
    if (autoAdvanceTimer.current) {
      clearTimeout(autoAdvanceTimer.current);
      autoAdvanceTimer.current = null;
    }
  }, []);

  const gotoStep = useCallback((next: Step) => {
    clearAutoAdvance();
    setStep(next);
  }, [clearAutoAdvance]);

  useEffect(() => {
    const win = getCurrentWebviewWindow();
    let refocusing = false;
    // 使用单个监听器并检查 payload，避免在获焦事件上也触发重焦逻辑。
    // 只在配置步之前抢焦点：进入配置步后，向导自己会引导用户打开
    // 控制台拿密钥 —— 打开浏览器必然切走焦点，此时抢回来只会打断
    // 用户在控制台的登录/复制操作，制造向导与浏览器的焦点争夺。
    const shouldRefocus = () =>
      step === "welcome" || step === "choose";
    const subPromise = win.onFocusChanged(({ payload: focused }) => {
      if (!focused && !refocusing) {
        if (!shouldRefocus()) return;
        refocusing = true;
        win.setFocus().finally(() => {
          setTimeout(() => { refocusing = false; }, 150);
        });
      } else if (focused) {
        refocusing = false;
      }
    });
    return () => {
      subPromise.then(fn => fn());
      if (autoAdvanceTimer.current) clearTimeout(autoAdvanceTimer.current);
    };
  }, [step]);

  const handleChooseProvider = useCallback((id: ProviderId) => {
    setState(prev => ({ ...prev, selectedProvider: id, credentials: {}, testStatus: "idle" }));
  }, []);

  const handleCredentialChange = useCallback((key: string, value: string) => {
    // 凭证一旦改动，旧的验证结果立即作废 —— 防止「改了 key 却沿用上次的有效标记」
    setState(prev => ({ ...prev, credentials: { ...prev.credentials, [key]: value }, testStatus: "idle" }));
  }, []);

  const handleTest = useCallback(async () => {
    setState(prev => ({ ...prev, testStatus: "testing" }));
    try {
      // 先用候选凭证临时验证（不落盘、不改默认源），验证通过后才持久化配置
      const ok = await validateProviderWithCredentials(state.selectedProvider, state.credentials);
      if (!ok) {
        setState(prev => ({ ...prev, testStatus: "fail" }));
        toast("凭证验证失败，请检查后重试", "error");
        return;
      }
      const updates: [string, string][] = Object.entries(state.credentials).map(([k, v]) => [k, v]);
      updates.push(["provider", state.selectedProvider]);
      await setConfigBatch(updates);
      setState(prev => ({ ...prev, testStatus: "ok" }));
      // 验证成功：稍作停留让用户看到绿色对勾，随后自动进入完成页撒花
      autoAdvanceTimer.current = setTimeout(() => setStep("done"), 750);
    } catch {
      setState(prev => ({ ...prev, testStatus: "fail" }));
      toast("连接测试失败，请检查网络或凭证", "error");
    }
  }, [state.credentials, state.selectedProvider]);

  const handleSkipProvider = useCallback(async () => {
    try {
      await setConfigBatch([["provider", "google"]]);
      await completeOnboarding();
      // 必须先等待 onboarding 标记持久化，再关闭窗口
      // 否则 clipboard monitor 可能读到旧缓存导致划词翻译不触发
      await getCurrentWebviewWindow().close();
    } catch (e) {
      console.error("[onboarding] 跳过配置失败:", e);
      toast("保存配置失败，请重试", "error");
    }
  }, []);

  const handleFinish = useCallback(async () => {
    try {
      // 只有本次向导已验证通过（凭证在验证时已落盘）或免密钥源才允许进入完成页；
      // 这里不再把未验证的 state.credentials 二次写库。
      if (state.selectedProvider !== "google" && state.testStatus !== "ok") {
        toast("请先完成连接验证后再开始使用", "warning");
        return;
      }
      // 必须先等待 onboarding 标记持久化，再关闭窗口
      await completeOnboarding();
      await getCurrentWebviewWindow().close();
    } catch (e) {
      console.error("[onboarding] 完成配置失败:", e);
      toast("保存配置失败，请重试", "error");
    }
  }, [state.selectedProvider, state.testStatus]);

  return (
    <div className="flex flex-col h-screen bg-[var(--surface-primary)] text-[var(--text-primary)] select-none overflow-hidden relative">
      {/* 顶部装饰渐变（浅色玻璃感，不参与交互） */}
      <div
        className="absolute inset-x-0 top-0 h-40 pointer-events-none opacity-70 dark:opacity-40"
        style={{
          background:
            "radial-gradient(600px 160px at 50% -40px, rgba(0,122,255,0.10), transparent 70%)," +
            "radial-gradient(400px 120px at 85% -30px, rgba(88,86,214,0.08), transparent 70%)",
        }}
      />

      {/* 步骤指示器 */}
      {(step !== "welcome" && step !== "done") && <StepDots step={step} />}

      {/* 步骤内容：key 驱动的入场动画，每次切步重新播放 */}
      <div className="flex-1 scroll-stable relative" key={step}>
        <div className="animate-step-in h-full">
          {step === "welcome"   && <StepWelcome   onNext={() => gotoStep("choose")} />}
          {step === "choose"    && (
            <StepChoose
              selected={state.selectedProvider}
              onSelect={handleChooseProvider}
              onNext={() => gotoStep(providerMeta.requiresApiKey ? "configure" : "done")}
              onSkip={handleSkipProvider}
            />
          )}
          {step === "configure" && (
            <StepConfigure
              provider={providerMeta}
              credentials={state.credentials}
              onChange={handleCredentialChange}
              onBack={() => gotoStep("choose")}
              onNext={() => gotoStep("test")}
            />
          )}
          {step === "test" && (
            <StepTest
              provider={providerMeta}
              testStatus={state.testStatus}
              onTest={handleTest}
              onBack={() => gotoStep("configure")}
              onNext={() => gotoStep("done")}
            />
          )}
          {step === "done" && (
            <StepDone provider={providerMeta} onFinish={handleFinish} />
          )}
        </div>
      </div>
    </div>
  );
}

// ──────────── 步骤指示器 ────────────

const STEP_ORDER: Array<{ id: Step; label: string }> = [
  { id: "choose", label: "选择服务" },
  { id: "configure", label: "填写密钥" },
  { id: "test", label: "验证" },
];

function StepDots({ step }: { step: Step }) {
  const idx = STEP_ORDER.findIndex(s => s.id === step);
  return (
    <ol
      aria-label="配置进度"
      className="relative z-10 flex items-center justify-center gap-2 pt-4 pb-1 list-none"
    >
      {STEP_ORDER.map((s, i) => {
        const done = i < idx;
        const active = i === idx;
        return (
          <li
            key={s.id}
            aria-current={active ? "step" : undefined}
            className="flex items-center gap-2"
          >
            <div className="flex items-center gap-1.5">
              <div
                aria-hidden="true"
                className={[
                  "w-5 h-5 rounded-full flex items-center justify-center text-[12px] font-bold transition-all duration-300",
                  done
                    ? "bg-[var(--success-fill)] text-white"
                    : active
                      ? "bg-[var(--accent-fill)] text-white scale-110"
                      : "bg-[var(--surface-tertiary)] dark:bg-[var(--surface-secondary)] text-[var(--text-secondary)]",
                ].join(" ")}
              >
                {done ? (
                  <svg className="w-2.5 h-2.5" viewBox="0 0 12 12" fill="none">
                    <path d="M2.5 6l2.5 2.5L9.5 3.5" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
                  </svg>
                ) : (
                  i + 1
                )}
              </div>
              <span className={[
                "text-[12px] transition-colors duration-300",
                active ? "text-[var(--text-primary)] font-medium" : "text-[var(--text-secondary)]",
              ].join(" ")}>
                {s.label}
              </span>
            </div>
            {i < STEP_ORDER.length - 1 && (
              <div
                aria-hidden="true"
                className={[
                  "w-6 h-px transition-colors duration-300",
                  done ? "bg-[var(--system-green)]/60" : "bg-[var(--border-primary)]",
                ].join(" ")}
              />
            )}
          </li>
        );
      })}
    </ol>
  );
}

// ──────────── Step 1: 欢迎 ────────────

/** 功能标签的小图标：统一线性 SVG（与界面其它图标同一套笔触），
 *  不混用系统 emoji 字体。 */
function GlobeIcon() {
  return (
    <svg className="w-3.5 h-3.5" viewBox="0 0 16 16" fill="none" aria-hidden="true">
      <circle cx="8" cy="8" r="6" stroke="currentColor" strokeWidth="1.4" />
      <path d="M2 8h12M8 2c1.8 1.8 2.7 3.8 2.7 6s-.9 4.2-2.7 6c-1.8-1.8-2.7-3.8-2.7-6S6.2 3.8 8 2z" stroke="currentColor" strokeWidth="1.4" strokeLinejoin="round" />
    </svg>
  );
}

function BoltIcon() {
  return (
    <svg className="w-3.5 h-3.5" viewBox="0 0 16 16" fill="none" aria-hidden="true">
      <path d="M9 1.5L3.5 9H8l-1 5.5L12.5 7H8l1-5.5z" stroke="currentColor" strokeWidth="1.4" strokeLinejoin="round" />
    </svg>
  );
}

function LockIcon() {
  return (
    <svg className="w-3.5 h-3.5" viewBox="0 0 16 16" fill="none" aria-hidden="true">
      <rect x="3" y="7" width="10" height="7" rx="1.5" stroke="currentColor" strokeWidth="1.4" />
      <path d="M5.5 7V5a2.5 2.5 0 015 0v2" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" />
    </svg>
  );
}

function PlugIcon() {
  return (
    <svg className="w-9 h-9 text-[var(--text-secondary)]" viewBox="0 0 24 24" fill="none" aria-hidden="true">
      <path d="M9 3v5M15 3v5M6 8h12v3a6 6 0 01-12 0V8zM12 17v4" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

function StepWelcome({ onNext }: { onNext: () => void }) {
  return (
    <div className="flex flex-col items-center justify-center h-full px-10 py-14 text-center gap-8">
      {/* App Icon：渐变光晕中的品牌眼形 */}
      <div className="relative">
        <div className="absolute -inset-3 rounded-3xl bg-gradient-to-br from-blue-100 via-indigo-50 to-transparent dark:from-blue-950/50 dark:via-indigo-950/30 dark:to-transparent blur-md" />
        <div className="relative w-20 h-20 rounded-2xl bg-white dark:bg-[var(--surface-secondary)] flex items-center justify-center shadow-macos border border-[var(--border-secondary)]">
          <svg className="w-10 h-10" viewBox="0 0 40 40" fill="none">
            <path d="M8 20C8 20 14 10 20 10C26 10 32 20 32 20C32 20 26 30 20 30C14 30 8 20 8 20Z" stroke="#007AFF" strokeWidth="2" strokeLinejoin="round" />
            <circle cx="20" cy="20" r="3" fill="#007AFF" />
          </svg>
        </div>
      </div>

      <div className="space-y-2.5">
        <h1
          className="text-[26px] font-bold text-[var(--text-primary)] tracking-tight"
          style={{ fontFamily: "var(--font-display)" }}
        >
          欢迎使用 QuickTranslate
        </h1>
        <p className="text-[13.5px] text-[var(--text-secondary)] leading-relaxed max-w-[300px]">
          复制任意文本，译文即刻出现在光标旁。
          <br />
          只需一步配置，之后的一切自动完成。
        </p>
      </div>

      {/* Feature pills */}
      <div className="flex items-center gap-2 flex-wrap justify-center">
        {[
          { icon: <GlobeIcon />, label: `${SUPPORTED_LANGUAGES.length} 种语言` },
          { icon: <BoltIcon />, label: "秒级响应" },
          { icon: <LockIcon />, label: "密钥本地加密" },
        ].map(({ icon, label }) => (
          <div
            key={label}
            className="flex items-center gap-1.5 px-3 py-1.5 rounded-full bg-[var(--surface-tertiary)] dark:bg-[var(--surface-secondary)] text-[12px] font-medium text-[var(--text-secondary)]"
          >
            {icon}
            <span>{label}</span>
          </div>
        ))}
      </div>

      <div className="w-full max-w-xs space-y-2.5">
        <button onClick={onNext} className="btn-primary w-full text-[14px] py-2.5">
          开始配置
        </button>
        <p className="text-[12px] text-[var(--text-secondary)]">
          约 1 分钟 · 可随时跳过，稍后在设置中配置
        </p>
      </div>
    </div>
  );
}

// ──────────── Step 2: 选择翻译源 ────────────

function StepChoose({
  selected,
  onSelect,
  onNext,
  onSkip,
}: {
  selected: ProviderId;
  onSelect: (id: ProviderId) => void;
  onNext: () => void;
  onSkip: () => void;
}) {
  const selectedMeta = PROVIDERS.find(p => p.id === selected)!;
  const providerIds = PROVIDERS.map((p) => p.id as ProviderId);
  const handleRadioKeyDown = (e: React.KeyboardEvent<HTMLButtonElement>, current: ProviderId) => {
    const idx = providerIds.indexOf(current);
    let next: ProviderId | null = null;
    if (e.key === "ArrowRight" || e.key === "ArrowDown") next = providerIds[(idx + 1) % providerIds.length];
    else if (e.key === "ArrowLeft" || e.key === "ArrowUp") next = providerIds[(idx - 1 + providerIds.length) % providerIds.length];
    else if (e.key === "Home") next = providerIds[0];
    else if (e.key === "End") next = providerIds[providerIds.length - 1];
    if (next === null) return;
    e.preventDefault();
    onSelect(next);
    document.getElementById(`onboarding-provider-${next}`)?.focus();
  };
  return (
    <div className="px-6 py-5 space-y-4 min-h-full flex flex-col">
      <div>
        <h2 className="text-[18px] font-semibold tracking-tight" style={{ fontFamily: "var(--font-display)" }}>
          选择你的翻译服务
        </h2>
        <p className="text-[12px] text-[var(--text-secondary)] mt-1">
          先配一个常用的就够用，之后可在设置中添加更多
        </p>
      </div>

      <div className="space-y-2 flex-1" role="radiogroup" aria-label="翻译服务">
        {PROVIDERS.map((p) => {
          const isSelected = selected === p.id;
          return (
            <button
              key={p.id}
              id={`onboarding-provider-${p.id}`}
              type="button"
              role="radio"
              aria-checked={isSelected}
              tabIndex={isSelected ? 0 : -1}
              onClick={() => onSelect(p.id as ProviderId)}
              onKeyDown={(e) => handleRadioKeyDown(e, p.id as ProviderId)}
              className={[
                "w-full text-left p-3 rounded-xl border-2 transition-all duration-150",
                isSelected
                  ? "border-[var(--system-blue)] bg-blue-50/60 dark:bg-blue-950/25 shadow-sm"
                  : "border-[var(--border-secondary)] hover:border-blue-200/70 dark:hover:border-blue-700/40 bg-[var(--surface-primary)] hover:bg-[var(--hover-bg)]",
              ].join(" ")}
            >
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-2.5 min-w-0">
                  {/* 品牌色点：与设置页徽章同色 */}
                  <span
                    className="w-2.5 h-2.5 rounded-full shrink-0"
                    style={{ backgroundColor: p.dotColor }}
                  />
                  <span className="text-[13.5px] font-medium text-[var(--text-primary)] truncate">{p.name}</span>
                  {p.id === "google" && (
                    <span className="text-[12px] font-medium bg-[var(--system-green)]/10 text-[var(--status-success-text)] px-1.5 py-px rounded-full shrink-0">
                      免配置
                    </span>
                  )}
                </div>
                <div className="flex items-center gap-2 shrink-0">
                  <span className="text-[12px] text-[var(--text-secondary)]">{p.freeQuota}</span>
                  {/* 选中对勾 */}
                  <span
                    aria-hidden="true"
                    className={[
                      "w-[18px] h-[18px] rounded-full flex items-center justify-center transition-all duration-150",
                      isSelected ? "bg-[var(--accent-fill)] scale-100" : "bg-transparent scale-0",
                    ].join(" ")}
                  >
                    <svg className="w-2.5 h-2.5 text-white" viewBox="0 0 12 12" fill="none">
                      <path d="M2.5 6l2.5 2.5L9.5 3.5" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" />
                    </svg>
                  </span>
                </div>
              </div>
              <p className="text-[12px] text-[var(--text-secondary)] mt-1 ml-[18px]">{p.description}</p>
            </button>
          );
        })}
      </div>

      <div className="flex gap-2.5 pt-1">
        <button onClick={onSkip} className="btn-ghost flex-1 text-[13px]">
          暂时跳过
        </button>
        <button onClick={onNext} className="btn-primary flex-1 text-[13px]">
          {selectedMeta.requiresApiKey ? "下一步 →" : "直接使用 →"}
        </button>
      </div>
    </div>
  );
}

// ──────────── Step 3: 配置密钥 ────────────

function StepConfigure({
  provider,
  credentials,
  onChange,
  onBack,
  onNext,
}: {
  provider: (typeof PROVIDERS)[number];
  credentials: Record<string, string>;
  onChange: (key: string, value: string) => void;
  onBack: () => void;
  onNext: () => void;
}) {
  const allFilled = provider.credentialFields.every(f => !!credentials[f.key]?.trim());

  return (
    <div className="px-6 py-5 space-y-4 min-h-full flex flex-col">
      <div>
        <h2 className="text-[18px] font-semibold tracking-tight" style={{ fontFamily: "var(--font-display)" }}>
          配置 {provider.name}
        </h2>
        <p className="text-[12px] text-[var(--text-secondary)] mt-1 flex items-center gap-1">
          <svg className="w-3 h-3 text-[var(--status-success-text)]" viewBox="0 0 16 16" fill="none">
            <rect x="3" y="7" width="10" height="7" rx="1.5" stroke="currentColor" strokeWidth="1.4" />
            <path d="M5.5 7V5a2.5 2.5 0 015 0v2" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" />
          </svg>
          密钥仅保存在本机，AES-256 加密存储，不会上传
        </p>
      </div>

      {provider.setupSteps.length > 0 && (
        <div className="bg-[var(--surface-tertiary)] dark:bg-[var(--surface-secondary)] rounded-xl p-3.5 space-y-2">
          <p className="text-[12px] font-semibold text-[var(--text-secondary)] flex items-center gap-1.5">
            <svg className="w-3.5 h-3.5 text-[var(--system-blue)]" viewBox="0 0 16 16" fill="none">
              <rect x="2" y="2" width="12" height="12" rx="2" stroke="currentColor" strokeWidth="1.3" />
              <path d="M5 8h6M5 5.5h4" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" />
            </svg>
            获取密钥（约 2 分钟）
          </p>
          <ol className="space-y-1.5">
            {provider.setupSteps.map((step, i) => (
              <li key={i} className="text-[12px] text-[var(--text-secondary)] flex gap-2 leading-relaxed">
                <span className="shrink-0 w-5 h-5 rounded-full bg-[var(--system-blue)]/10 text-[var(--link-text)] text-[12px] font-bold flex items-center justify-center mt-0.5">
                  {i + 1}
                </span>
                {step}
              </li>
            ))}
          </ol>
          {provider.setupUrl && (
            <button
              onClick={() => openUrl(provider.setupUrl)}
              className="inline-flex items-center gap-1 text-[12px] font-medium text-[var(--link-text)] hover:underline mt-1"
            >
              前往控制台获取
              <svg className="w-3 h-3" viewBox="0 0 12 12" fill="none">
                <path d="M4 2H2v8h8V8M6 2h4v4M8 2L4 6" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" />
              </svg>
            </button>
          )}
        </div>
      )}

      <div className="space-y-3 flex-1">
        {provider.credentialFields.map((field) => (
          <div key={field.key}>
            <label
              htmlFor={`onb-${field.key}`}
              className="text-[12px] font-medium text-[var(--text-secondary)] mb-1 block"
            >
              {field.label}
            </label>
            <input
              id={`onb-${field.key}`}
              type={field.type}
              value={credentials[field.key] ?? ""}
              onChange={e => onChange(field.key, e.target.value)}
              placeholder={field.placeholder}
              className="input-field w-full font-mono text-[13px]"
              autoComplete="off"
              spellCheck={false}
            />
          </div>
        ))}
      </div>

      {/* 禁用原因用行内文字说明：native tooltip 在 disabled 按钮上多数
          平台根本不弹出，首跑用户会面对一个不响应的主按钮且无处获知原因 */}
      {!allFilled && (
        <p className="text-[12px] text-[var(--text-tertiary)] text-right -mt-2">
          请先填写全部密钥字段
        </p>
      )}

      <div className="flex gap-2.5 pt-1">
        <button onClick={onBack} className="btn-ghost flex-1 text-[13px]">← 返回</button>
        <button
          onClick={onNext}
          disabled={!allFilled}
          className="btn-primary flex-1 text-[13px] disabled:opacity-40"
        >
          测试连接 →
        </button>
      </div>
    </div>
  );
}

// ──────────── Step 4: 验证连接 ────────────

function StepTest({
  provider,
  testStatus,
  onTest,
  onBack,
  onNext,
}: {
  provider: (typeof PROVIDERS)[number];
  testStatus: WizardState["testStatus"];
  onTest: () => void;
  onBack: () => void;
  onNext: () => void;
}) {
  const showSpinner = testStatus === "testing";
  return (
    <div className="px-6 py-8 space-y-8 h-full flex flex-col">
      <div className="text-center">
        <h2 className="text-[18px] font-semibold tracking-tight" style={{ fontFamily: "var(--font-display)" }}>
          验证连接
        </h2>
        <p className="text-[12px] text-[var(--text-secondary)] mt-1">
          发送一次测试请求，确认密钥有效
        </p>
      </div>

      {/* 状态图标 */}
      <div className="flex flex-col items-center gap-5 py-2 flex-1 justify-center">
        <div className={[
          "w-20 h-20 rounded-full flex items-center justify-center transition-all duration-300",
          testStatus === "idle"    ? "bg-[var(--surface-tertiary)] dark:bg-[var(--surface-secondary)]" :
          showSpinner              ? "bg-blue-50 dark:bg-blue-950/30 animate-ring-pulse" :
          testStatus === "ok"      ? "bg-green-50 dark:bg-green-950/30 shadow-glow-green scale-110" :
                                     "bg-red-50 dark:bg-red-950/30",
        ].join(" ")}>
          {testStatus === "idle"    && <PlugIcon />}
          {showSpinner && (
            <svg className="w-8 h-8 text-[var(--link-text)] animate-spin" viewBox="0 0 24 24" fill="none">
              <circle cx="12" cy="12" r="10" stroke="currentColor" strokeWidth="2" strokeDasharray="60" strokeDashoffset="20" />
            </svg>
          )}
          {testStatus === "ok"      && (
            <svg className="w-9 h-9 text-[var(--status-success-text)] animate-checkmark" viewBox="0 0 24 24" fill="none">
              <path d="M5 12l5 5 9-9" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" strokeLinejoin="round" />
            </svg>
          )}
          {testStatus === "fail"    && (
            <svg className="w-8 h-8 text-[var(--status-danger-text)]" viewBox="0 0 24 24" fill="none">
              <path d="M6 6l12 12M18 6L6 18" stroke="currentColor" strokeWidth="2" strokeLinecap="round" />
            </svg>
          )}
        </div>
        <div className="text-center space-y-1">
          <p className={[
            "text-[14px] font-medium transition-colors duration-300",
            testStatus === "ok" ? "text-[var(--status-success-text)]" : "text-[var(--text-primary)]",
          ].join(" ")}>
            {testStatus === "idle"    && "一切就绪"}
            {showSpinner              && `正在连接 ${provider.name}…`}
            {testStatus === "ok"      && "连接成功！"}
            {testStatus === "fail"   && "验证未通过"}
          </p>
          <p className="text-[12px] text-[var(--text-secondary)] leading-snug max-w-[260px]">
            {testStatus === "idle"    && `将使用你的 ${provider.name} 密钥发送一次极短的测试翻译`}
            {showSpinner              && "通常 1~2 秒完成"}
            {testStatus === "ok"      && `${provider.name} 已准备就绪，马上就好`}
            {testStatus === "fail"   && "请检查密钥是否输入正确，或稍后重试"}
          </p>
          {/* 失败时把控制台入口放在眼前：验证失败是全流程摩擦最大的时刻，
              「回上一步找链接」意味着多一次后退、多一次滚动 */}
          {testStatus === "fail" && provider.setupUrl && (
            <button
              onClick={() => openUrl(provider.setupUrl)}
              className="inline-flex items-center gap-1 text-[12px] font-medium text-[var(--link-text)] hover:underline"
            >
              打开 {provider.name} 控制台核对密钥
              <svg className="w-3 h-3" viewBox="0 0 12 12" fill="none">
                <path d="M4 2H2v8h8V8M6 2h4v4M8 2L4 6" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" />
              </svg>
            </button>
          )}
        </div>
      </div>

      <div className="flex gap-2.5">
        <button onClick={onBack} className="btn-ghost flex-1 text-[13px]" disabled={showSpinner}>← 修改密钥</button>
        {testStatus !== "ok" ? (
          <button
            onClick={onTest}
            disabled={showSpinner}
            className="btn-primary flex-1 text-[13px] disabled:opacity-50"
          >
            {showSpinner ? "测试中…" : testStatus === "fail" ? "重试" : "开始测试"}
          </button>
        ) : (
          <button onClick={onNext} className="btn-primary flex-1 text-[13px]">
            完成 →
          </button>
        )}
      </div>
    </div>
  );
}

// ──────────── Step 5: 完成（撒花） ────────────

function StepDone({
  provider,
  onFinish,
}: {
  provider: (typeof PROVIDERS)[number];
  onFinish: () => void;
}) {
  // 进入完成页即撒花。
  //
  // **不要在 effect 里 return 清理函数**：本应用入口包了 <React.StrictMode>，
  // 开发模式下 React 会「挂载 → 立即卸载 → 再挂载」来暴露副作用泄漏。
  // 若清理函数里调用 reset()，那次假卸载会把刚开始的粒子全部清掉；而
  // celebrated ref 又让第二次挂载不再触发 —— 结果是撒花只闪一下就没。
  //
  // 生产构建不会双调用，所以 e2e（跑生产产物）看不出这个问题，而用户
  // 在开发模式或热更新窗口里看到的就是「没有撒花」。
  //
  // 正确做法：不返回清理函数，让动画自然播完（canvas-confetti 播完会
  // 自行移除画布）。窗口关闭时整个 webview 一起销毁，不存在泄漏。
  const celebrated = useRef(false);
  useEffect(() => {
    if (celebrated.current) return;
    celebrated.current = true;
    celebrate();
  }, []);

  return (
    <div className="flex flex-col items-center justify-center h-full px-10 py-12 text-center gap-6">
      {/* 成功图标 */}
      <div className="w-20 h-20 rounded-full bg-gradient-to-br from-green-50 to-emerald-100 dark:from-green-950/40 dark:to-emerald-950/40 flex items-center justify-center shadow-glow-green">
        <svg className="w-10 h-10 text-[var(--status-success-text)]" viewBox="0 0 40 40" fill="none">
          <path d="M8 20l8 8 16-16" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
      </div>

      <div className="space-y-2">
        <h2 className="text-[26px] font-bold tracking-tight" style={{ fontFamily: "var(--font-display)" }}>
          一切就绪！
        </h2>
        <p className="text-[13.5px] text-[var(--text-secondary)] leading-relaxed">
          <span className="font-semibold text-[var(--text-primary)]">{provider.name}</span> 已配置完成
          {provider.id === "google" ? "，开箱即用" : ""}
          ，从现在起复制即翻译。
        </p>
      </div>

      {/* 快速上手 */}
      <div className="w-full max-w-[280px] space-y-2 text-left">
        {[
          { n: 1, text: "在任意应用中选中文字" },
          { n: 2, text: isMacPlatform() ? "按下 ⌘C 复制" : "按下 Ctrl+C 复制" },
          { n: 3, text: "译文浮窗在光标旁弹出" },
        ].map(({ n, text }) => (
          <div key={n} className="flex items-center gap-3 text-[12.5px] text-[var(--text-secondary)]">
            <div className="w-6 h-6 rounded-full bg-[var(--system-blue)]/10 text-[var(--link-text)] text-[12px] font-bold flex items-center justify-center shrink-0">
              {n}
            </div>
            {text}
          </div>
        ))}
      </div>

      <button onClick={onFinish} className="btn-primary w-full max-w-xs text-[14px] py-2.5">
        开始使用 →
      </button>
    </div>
  );
}
