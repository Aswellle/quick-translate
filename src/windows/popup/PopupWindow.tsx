// src/windows/popup/PopupWindow.tsx
// 翻译浮窗主组件（macOS 风格 — 灵动有活力）

import { useEffect, useCallback, useRef, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { EVENTS, ERROR_MESSAGES, getLangName } from "@/lib/constants";
import {
  hidePopup,
  resizePopup,
  getPopupGeometry,
  activatePopup,
  rememberPopupPosition,
  setPopupTheme,
  setPopupTransparency,
  getPopupMaterialStatus,
  type PopupGeometry,
} from "@/lib/commands";
import { useTauriEvent } from "@/hooks/useTauriEvent";
import { useTranslationStore } from "@/stores/translationStore";
import { useConfigStore } from "@/stores/configStore";
import { LoadingView } from "./LoadingView";
import { ResultView } from "./ResultView";
import { ErrorView } from "./ErrorView";
import { ErrorBoundary } from "./ErrorBoundary";
import { acceptsPayloadForRequest } from "./popupRequestGate";
import { TrafficLights } from "./TrafficLights";
import { resolvePopupCssMode } from "./popupMaterialMode";
import { isKeyConsumingTarget, isDragBlockingTarget } from "@/lib/domUtils";
import type {
  TranslationResultPayload,
  TranslationErrorPayload,
  TranslationLoadingPayload,
} from "@/lib/types";

// 浮窗尺寸契约由后端 popup_geometry 下发（唯一来源，C3）。
// 此处仅保留首帧兜底值 —— get_popup_geometry 是异步 IPC，到达前需要
// 一组可渲染的尺寸；到达后即被后端权威值覆盖。
const FALLBACK_GEOMETRY: PopupGeometry = {
  width_normal: 400,
  width_wide: 520,
  height_collapsed: 44,
  height_loading: 160,
  min_width: 280,
  max_width: 520,
  min_height: 40,
  max_height: 480,
};

export function PopupWindow() {
  const { status, result, errorCode, errorMessage, setLoading, setResult, setError } =
    useTranslationStore();

  // popup 容器的 ref，用于判断点击是否在窗体内部
  const popupRef = useRef<HTMLDivElement>(null);

  // 当前请求 id 的同步镜像：后端 coordinator 是 latest-wins 的第一道闸门
  // （迟到的结果根本不会被 emit），这里是前端的第二道防线（计划第 6 节）——
  // 事件投递顺序被打乱时，旧结果/旧错误照样会被这道校验拦下。
  const requestIdRef = useRef<string | null>(null);

  // 拖拽/点击共用的按下起点（≤ CLICK_SLOP_PX 视为点击，超出为拖拽）
  const pressOrigin = useRef<{ x: number; y: number } | null>(null);
  const CLICK_SLOP_PX = 4;
  // 尚未发出的延迟激活定时器（mouseup 排期、click 之后才调用 activate_popup）
  const pendingActivateRef = useRef<number | null>(null);

  // ── 红绿灯窗体状态 ──
  // collapsed：折叠成仅标题栏的紧凑条（替代无任务栏可去的 minimize）
  // wide：阅读宽度（520）/ 标准宽度（400）切换（替代无意义的全屏）
  const [collapsed, setCollapsed] = useState(false);
  const [wide, setWide] = useState(false);

  // 浮窗是否已转为可交互态。被动态下键盘事件根本到不了 webview
  // （focusable(false)），"空格关闭"提示此时只是误导 —— 用户照做会把
  // 空格打进正在编辑的文档。激活成功后才允许渲染快捷键提示。
  const [activated, setActivated] = useState(false);

  // 正在播放退场动效：渲染层据此挂上淡出类
  const [closing, setClosing] = useState(false);

  // 后端权威尺寸契约（C3）：挂载时拉取一次，失败则沿用兜底值
  const [geometry, setGeometry] = useState<PopupGeometry>(FALLBACK_GEOMETRY);
  useEffect(() => {
    let cancelled = false;
    getPopupGeometry()
      .then((g) => {
        if (!cancelled) setGeometry(g);
      })
      .catch((err) => console.error("[PopupWindow] 获取尺寸契约失败，沿用兜底值:", err));
    return () => {
      cancelled = true;
    };
  }, []);

  const width = wide ? geometry.width_wide : geometry.width_normal;

  const handleClose = useCallback(() => {
    // 取消尚未发出的延迟激活：点击红灯时 mouseup 会排期 activate()（延后到 click 之后），
    // 随后 click 触发关闭；若不清掉定时器，它会在淡出期间把正在退场/已隐藏的浮窗再次激活。
    if (pendingActivateRef.current !== null) {
      window.clearTimeout(pendingActivateRef.current);
      pendingActivateRef.current = null;
    }
    // 90ms 淡出后再真正隐藏：窗口级 hide() 是瞬时消失，直接调用会让
    // 浮窗「啪」地断掉。淡出只动 opacity/transform（compositor 层），
    // 90ms 远低于「察觉为等待」的阈值，且不阻塞任何输入 —— 用户在淡出
    // 期间继续操作其他窗口完全不受影响。
    setClosing(true);
    window.setTimeout(() => {
      hidePopup().catch(console.error);
      setClosing(false);
    }, 90);
  }, []);

  // 折叠/宽度切换后主动 blur：点击按钮会让 DOM 焦点停留在按钮上，
  // 之后按空格会被 isKeyConsumingTarget 判定为"按钮消费按键"而放行，
  // 空格变成再次切换折叠/宽度而非关闭浮窗（只有点红色叉号能退出）。
  // 切换完成后释放焦点，空格即恢复为关闭键。
  const blurActive = useCallback(() => {
    const el = document.activeElement;
    if (el instanceof HTMLElement) el.blur();
  }, []);

  // 折叠切换：纯状态更新，窗口尺寸统一交由下方量高效应处理（F9）。
  // 此前在 setCollapsed 的函数式 updater 内调 resizePopup —— StrictMode
  // 会双调用 updater 导致重复 IPC，且与本仓库刚修过的同类问题矛盾。
  const handleToggleCollapse = useCallback(() => {
    setCollapsed((prev) => !prev);
    blurActive();
  }, [blurActive]);

  const handleToggleWide = useCallback(() => {
    setWide((prev) => !prev);
    blurActive();
  }, [blurActive]);

  // ── 监听翻译 Loading 事件 ──
  // 新一轮翻译开始：复位折叠态（否则新结果会被压在紧凑条里看不见），
  // 并复位 activated —— 新浮窗以被动态弹出，键盘事件根本到不了 webview，
  // 残留的 true 会让它渲染「空格关闭」提示而空格实际收不到（提示误导）
  const handleLoading = useCallback(
    (event: { payload: TranslationLoadingPayload }) => {
      requestIdRef.current = event.payload.request_id;
      setLoading();
      setCollapsed(false);
      setActivated(false);
      resizePopup(width, geometry.height_loading).catch(console.error);
    },
    [setLoading, width, geometry.height_loading]
  );
  useTauriEvent<TranslationLoadingPayload>(EVENTS.TRANSLATION_LOADING, handleLoading);

  // ── 监听翻译结果事件（latest-wins 前端防线）──
  const handleResult = useCallback(
    (event: { payload: TranslationResultPayload }) => {
      if (!acceptsPayloadForRequest(requestIdRef.current, event.payload.request_id)) {
        // 迟到的旧结果：新请求早已接管 UI，直接丢弃
        console.info("[PopupWindow] 丢弃迟到的翻译结果（request_id 不匹配）");
        return;
      }
      // 浮窗为本次翻译新建时 loading 事件早于监听器注册丢失，补上加载态宽度对齐
      if (requestIdRef.current === null) {
        requestIdRef.current = event.payload.request_id;
        setCollapsed(false);
        setActivated(false);
      }
      setResult(event.payload.result);
    },
    [setResult]
  );
  useTauriEvent<TranslationResultPayload>(EVENTS.TRANSLATION_RESULT, handleResult);

  // ── 监听翻译错误事件（同样过 latest-wins 校验）──
  const handleError = useCallback(
    (event: { payload: TranslationErrorPayload }) => {
      if (!acceptsPayloadForRequest(requestIdRef.current, event.payload.request_id)) {
        console.info("[PopupWindow] 丢弃迟到的翻译错误（request_id 不匹配）");
        return;
      }
      if (requestIdRef.current === null) {
        requestIdRef.current = event.payload.request_id;
        setCollapsed(false);
        setActivated(false);
      }
      setError(event.payload.code, event.payload.message);
    },
    [setError]
  );
  useTauriEvent<TranslationErrorPayload>(EVENTS.TRANSLATION_ERROR, handleError);

  // ── 错误态自动转入交互态 ─────────────────────────────────────────
  // 错误浮窗需要用户处置，而被动浮窗收不到键盘事件（focusable(false)）
  // —— 用户按 Esc/空格想关掉它，按键全部落进底层应用（空格在源应用里
  // 表现为滚动或其绑定热键）。错误出现即激活窗口，下方已有的 Esc/空格
  // 关闭 handler 随之生效。成功结果仍保持被动态不抢焦点：翻译弹窗出现
  // 时用户往往正在原应用里继续输入，抢焦点会打断打字（Phase 8b 承诺）。
  //
  // inFlightRef 防重入：StrictMode 双调用或连续错误各自跑一遍 effect，
  // activatePopup 幂等但每次都是一次 IPC；在途期间不重复发起。失败只
  // 记日志不重试——激活失败时用户仍有点击路径可转交互态。
  const activationInFlight = useRef(false);
  useEffect(() => {
    if (status !== "error") return;
    if (activationInFlight.current) return;
    activationInFlight.current = true;
    activatePopup()
      .then(() => setActivated(true))
      .catch((err) => console.error("[PopupWindow] 错误浮窗激活失败:", err))
      .finally(() => {
        activationInFlight.current = false;
      });
  }, [status]);

  // ── 窗口尺寸的唯一归属：内容/几何变化后统一在此调整 ──
  // 折叠 → 固定压到标题栏高度；展开/内容变化 → 测量当前视图自然高度。
  // 不限定 result 存在：error/idle/loading 视图同样需要在展开时恢复高度。
  // 此前 `!result` 提前返回导致「折叠 → 展开」在非 success 状态下窗口
  // 永远卡在折叠高度（44px），内容被 overflow-hidden 裁切（F1）。
  useEffect(() => {
    if (collapsed) {
      resizePopup(width, geometry.height_collapsed).catch(console.error);
      return;
    }
    // 两段式量高（F6）：首次测量发生在 OS 窗口仍是旧宽度时，文本换行数
    // 与新宽度不符 —— 单次 resizePopup(新宽, 旧宽下的高) 会留白或裁切。
    // 首次 resize 落地后再补测一次，仅高度变化超过 1px 时追加第二次调用。
    let cancelled = false;
    const id = requestAnimationFrame(() => {
      const container = popupRef.current;
      if (!container) return;
      const firstH = container.offsetHeight;
      resizePopup(width, firstH)
        .then(() => {
          requestAnimationFrame(() => {
            requestAnimationFrame(() => {
              if (cancelled) return;
              const c2 = popupRef.current;
              if (!c2) return;
              const secondH = c2.offsetHeight;
              if (Math.abs(secondH - firstH) > 1) {
                resizePopup(width, secondH).catch(console.error);
              }
            });
          });
        })
        .catch(console.error);
    });
    return () => {
      cancelled = true;
      cancelAnimationFrame(id);
    };
  }, [status, result, collapsed, width, geometry.height_collapsed]);

  // ── 键盘快捷键：Escape / 空格 关闭，Enter 折叠切换 ────────────────
  //
  // 空格作为关闭键需要三重防护，否则会吃掉正常输入：
  //   1. 焦点在输入框/文本域/contenteditable/按钮上时放行（元素自行消费按键）
  //   2. 存在文本选区时放行（用户正在选译文，空格不该关窗）
  //   3. e.repeat 时忽略（长按不重复触发）
  useEffect(() => {
    const handler = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        handleClose();
        return;
      }

      // " " 是空格键的标准 KeyboardEvent.key 值
      if (e.key === " ") {
        if (e.repeat || isKeyConsumingTarget(e.target)) return;
        if (!window.getSelection()?.isCollapsed) return;
        e.preventDefault();
        handleClose();
        return;
      }

      if (e.key === "Enter" && !isKeyConsumingTarget(e.target)) {
        e.preventDefault();
        handleToggleCollapse();
      }
    };

    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [handleClose, handleToggleCollapse]);

  // ── 点击窗体外部区域时关闭 ──────────────────────────────────────────
  useEffect(() => {
    const handleWindowClick = (e: MouseEvent) => {
      const popup = popupRef.current;
      if (!popup) return;
      // e.target 在冒泡到 window 前已脱离文档（如按钮内部图标随状态切换被替换）
      // 时，不能用 popup.contains 把它当成「点击窗体外部」。
      if (!(e.target instanceof Node) || !e.target.isConnected) return;
      // Toast 层挂在 App 根节点，位于 popupRef 卡片容器之外、同一个浮窗窗口之内。
      // 用户点 Toast 的「仍然翻译」或关闭 × 是在处置通知，不是点击窗外关闭浮窗；
      // 否则刚放行的新结果浮窗会在 90ms 淡出后被立即隐藏。
      if (e.target instanceof Element && e.target.closest("[data-qt-toast-root]")) return;

      if (!popup.contains(e.target)) {
        handleClose();
      }
    };
    window.addEventListener("click", handleWindowClick);
    return () => window.removeEventListener("click", handleWindowClick);
  }, [handleClose]);

  // ── 拖拽移动窗体 ────────────────────────────────────────────────────
  // 按下只记起点；mousemove 超过 SLOP_PX 才启动 OS 拖拽（此刻左键仍按住，
  // startDragging 需要活动按压才能进入模态移动循环）；抬起时位移 ≤ SLOP
  // 视为点击，转入交互态。
  //
  // 此前 mousedown 就无条件 startDragging，每次点击都在 OS 模态移动循环
  // 里空转一圈，与激活链路（set_focusable + set_focus）交错时正是
  // 「点击后 ~96ms 自关」的帮凶；统一到一个判定后点击/拖拽互不干扰。
  //
  // 拖拽禁区（.selectable / 交互元素，C5）不拖窗、也不 preventDefault
  // （后者会取消文本选区的建立），但**按下起点照记**：单击「复制」按钮
  // 同样要转交互态，否则最高频路径之后 Esc/空格全死、快捷键提示永不出现
  // —— 激活判定看的是「按下到抬起几乎没动」，与按压落在谁身上无关。
  useEffect(() => {
    const container = popupRef.current;
    if (!container) return;

    // 本次按压是否已转入 OS 拖拽：进入后 OS 接管鼠标，webview 的
    // mousemove 不再可信，用标志防止重复调用 startDragging
    let dragStarted = false;
    // 本次按压是否落在拖拽禁区上（控件/可选文本）：不拖窗，但点击
    // 激活照常生效
    let suppressDrag = false;

    const activate = () => {
      // 延后到 click 事件派发之后：mouseup 里同步发起 activate_popup，
      // 其 set_focusable 的窗口样式改写（SWP_FRAMECHANGED）与
      // SetForegroundWindow 会恰好落在 mousedown→mouseup→click 的派发
      // 序列中间 —— OS 层的这一下干扰会把 click 吞掉（与 C5 记录的
      // 「拖拽模态循环吞 click」同一族竞态），红绿灯按钮于是表现为
      // 「点了没反应、浮窗闪一下」。click 先行、激活随后，两不相扰。
      if (pendingActivateRef.current !== null) {
        window.clearTimeout(pendingActivateRef.current);
      }
      pendingActivateRef.current = window.setTimeout(() => {
        pendingActivateRef.current = null;
        activatePopup()
          .then(() => setActivated(true))
          .catch((err) => console.error("[PopupWindow] 转入交互态失败:", err));
      }, 0);
    };

    const handleMouseDown = (e: MouseEvent) => {
      if (e.button !== 0) return;
      suppressDrag = isDragBlockingTarget(e.target);
      if (!suppressDrag) e.preventDefault();
      pressOrigin.current = { x: e.clientX, y: e.clientY };
      dragStarted = false;
    };

    const handleMouseMove = (e: MouseEvent) => {
      const origin = pressOrigin.current;
      if (!origin || dragStarted || suppressDrag) return;
      if (Math.hypot(e.clientX - origin.x, e.clientY - origin.y) <= CLICK_SLOP_PX) return;
      dragStarted = true;
      getCurrentWindow()
        .startDragging()
        .catch((err) => console.error("[PopupWindow] 拖拽移动失败:", err));
    };

    // mouseup：判定点击或拖拽，并固化位置
    const handleMouseUp = (e: MouseEvent) => {
      const origin = pressOrigin.current;
      pressOrigin.current = null;
      if (!origin) return;

      const moved = Math.hypot(e.clientX - origin.x, e.clientY - origin.y);

      // 禁区上的按压永远不涉及窗口拖拽：划选译文（位移 >4px）不上报
      // 位置 —— 浮窗根本没动，上报会把「没动过」错误固化成拖拽位置、
      // 冲掉光标锚点；单击（≤4px）转交互态
      if (suppressDrag) {
        if (moved <= CLICK_SLOP_PX) activate();
        return;
      }

      if (moved > CLICK_SLOP_PX || dragStarted) {
        // 是拖拽：位置已定，上报后端记住（下次翻译沿用）
        rememberPopupPosition().catch((err) =>
          console.error("[PopupWindow] 上报位置失败:", err)
        );
        return;
      }

      // 是点击：转入交互态，恢复键盘快捷键（Esc / 空格 / Enter）
      activate();
    };

    container.addEventListener("mousedown", handleMouseDown);
    document.addEventListener("mousemove", handleMouseMove);
    document.addEventListener("mouseup", handleMouseUp, { capture: true });
    return () => {
      container.removeEventListener("mousedown", handleMouseDown);
      document.removeEventListener("mousemove", handleMouseMove);
      document.removeEventListener("mouseup", handleMouseUp, { capture: true });
      if (pendingActivateRef.current !== null) {
        window.clearTimeout(pendingActivateRef.current);
        pendingActivateRef.current = null;
      }
    };
  }, []);

  // ── 原生材质与主题 / 减少透明同步（统一后端 window_effects 入口）────────────
  // 单一 effect 内用串行队列管理两个原生输入（主题明暗 dark/followSystem 与减少透明 reduced），
  // 但**按两条独立签名去重**，避免「纯明暗切换也重设 DWM 背板 / 重建玻璃子视图」：
  //   - themeKey（dark|followSystem）变化 → 只调 `setPopupTheme`（只改 dark hint / appearance）。
  //   - reduced 变化（或首次挂载）→ 才调 `setPopupTransparency`（改背板/材质开关）。
  // 两条轨道共用同一个 inFlight 串行泵，不会并发覆盖彼此状态。
  //
  // CSS 档位 `<html data-popup-material="native|fallback|reduced">` 由后端真实报告决定：
  //   - native   ：原生材质请求已接受（api_accepted / requested）→ CSS 薄 tint 让桌面模糊当主角
  //   - fallback ：系统不支持（Win10 / Win11 22000）或原生 API 失败 → CSS 更实的半透明底色
  //   - reduced  ：减少透明效果 → CSS 近实色面板
  //
  // 切换顺序（不闪透明空窗）：
  //   进入 reduced：先把 data-popup-material 置为 "reduced"（CSS 先变近实色），再撤除 native 材质；
  //   退出 reduced：先恢复 native 材质并读报告，API 确认接受后才把 CSS 切回 native。
  //
  // MutationObserver 只监听 class 属性（后端 data-* 写在 documentElement 上不会触发它）；
  // 去掉重复的 2s 定时 IPC：useTheme 已有 system 主题 matchMedia 轮询改 `.dark`，class 变化自然触发这里。
  useEffect(() => {
    const root = document.documentElement;
    const mq = window.matchMedia("(prefers-reduced-transparency: reduce)");
    const mediaSupported =
      window.CSS?.supports?.("(prefers-reduced-transparency: reduce)") ?? false;
    if (!mediaSupported) {
      console.info(
        "[PopupWindow] 当前 WebView 不支持 prefers-reduced-transparency 媒体查询；应用内「减少透明效果」开关仍有效"
      );
    }

    let cancelled = false;
    let inFlight = false;
    let dirtyAgain = false;
    // 去重键只在后端确认成功后提交（失败时保留旧值，后续事件到达仍可重试，不乐观缓存）。
    let committedThemeKey: string | null = null;
    let committedReduced: boolean | null = null;

    const applyCssMode = (mode: "native" | "fallback" | "reduced") => {
      if (!cancelled && root.getAttribute("data-popup-material") !== mode) {
        root.setAttribute("data-popup-material", mode);
      }
    };

    const sync = () => {
      const config = useConfigStore.getState().config;
      // config 未加载前不猜（与 useTheme 一致：未知按 system 语义不钉死，但 config 为空直接等下一轮）
      if (!config) return;
      const dark = root.classList.contains("dark");
      const followSystem = config.theme === "system";
      const reduced =
        mq.matches || (config.reduce_transparency ?? false);
      const themeKey = `${dark}|${followSystem}`;
      if (themeKey === committedThemeKey && reduced === committedReduced) return;
      if (inFlight) {
        dirtyAgain = true;
        return;
      }
      inFlight = true;

      const run = async () => {
        try {
          const initial = committedReduced === null;
          const reducedChanged = committedReduced !== reduced;
          const themeChanged = committedThemeKey !== themeKey;

          if (reduced) {
            if (initial || reducedChanged) {
              // 先让 CSS 进入安全实色态，再撤除 OS 原生材质
              applyCssMode("reduced");
              await setPopupTransparency(true);
              if (cancelled) return;
              committedReduced = true;
            }
            if (themeChanged) {
              await setPopupTheme(dark, followSystem);
              if (cancelled) return;
              committedThemeKey = themeKey;
            }
            applyCssMode("reduced");
          } else {
            // 先保持当前可读底色（若从 reduced 退出，此时 CSS 仍是实色），恢复 native 后再切薄 tint
            if (themeChanged) {
              await setPopupTheme(dark, followSystem);
              if (cancelled) return;
              committedThemeKey = themeKey;
            }
            if (initial || reducedChanged) {
              await setPopupTransparency(false);
              if (cancelled) return;
              committedReduced = false;
              const report = await getPopupMaterialStatus();
              if (cancelled) return;
              applyCssMode(resolvePopupCssMode(report, false));
            }
          }
        } catch (err) {
          console.error("[PopupWindow] 同步原生材质失败，保持可读回退底色:", err);
          // 任何同步失败都退回更实的 CSS 底色，绝不留不可读透明底
          applyCssMode(reduced ? "reduced" : "fallback");
        } finally {
          inFlight = false;
          if (dirtyAgain && !cancelled) {
            dirtyAgain = false;
            sync();
          }
        }
      };
      void run();
    };

    // 首帧安全默认：配置加载完成前不闪白/透明；用 CSS 默认（非 reduced 实色 tint）渲染，
    // 待 getConfig 完成后 store subscribe 会触发 sync。
    sync();
    const observer = new MutationObserver(sync);
    observer.observe(root, { attributes: true, attributeFilter: ["class"] });
    const unsubscribe = useConfigStore.subscribe(sync);
    mq.addEventListener("change", sync);

    return () => {
      cancelled = true;
      observer.disconnect();
      unsubscribe();
      mq.removeEventListener("change", sync);
    };
  }, []);

  // ── 渲染 ──
  return (
    <ErrorBoundary>
      <div
        ref={popupRef}
        className={[
          "popup-container w-full overflow-hidden cursor-grab active:cursor-grabbing select-none",
          closing ? "animate-popup-out" : "",
        ].join(" ")}
      >
        {/* ── 标题栏：红绿灯 + 折叠态一体化信息条 ──
            折叠态承载的必要信息按优先级：状态（点）→ 译文摘要 → 语言方向。
            翻译源标识刻意不放 —— 折叠时它属于噪音，展开即见。 */}
        <div
          className={[
            "popup-titlebar",
            collapsed ? "popup-titlebar--collapsed" : "",
          ].join(" ")}
        >
          <TrafficLights
            onClose={handleClose}
            onToggleCollapse={handleToggleCollapse}
            onToggleWide={handleToggleWide}
            collapsed={collapsed}
            wide={wide}
            activated={activated}
          />
          {/* 状态播报：必须常驻，不能只在折叠态挂载。
              live region 的规则是「节点先存在，内容后变化」才会播报 ——
              若随 {collapsed && ...} 一起挂载，展开态（也就是用户真正
              盯着结果看的时候）状态变化完全不被读出。此前它写在折叠分支
              里，恰好把最需要播报的场景漏掉了。 */}
          <span className="sr-only" role="status" aria-live="polite">
            {status === "success"
              ? result?.translated_text
                ? `翻译完成：${result.translated_text}`
                : "翻译完成"
              : status === "loading"
                ? "正在翻译"
                : status === "error"
                  ? `翻译失败：${ERROR_MESSAGES[errorCode ?? "UNKNOWN"] ?? errorMessage ?? ERROR_MESSAGES["UNKNOWN"]}`
                  : "等待翻译"}
          </span>
          {collapsed && (
            <>
              {/* 状态点：颜色即状态，但颜色对屏幕阅读器不可见，
                  上面的 sr-only live region 负责播报。视觉用户看到的
                  仍是那个会呼吸的小圆点。 */}
              <span
                className={`popup-status-dot popup-status-dot--${status}`}
                aria-hidden="true"
              />
              <span className="popup-titlebar__summary">
                {status === "success" && result
                  ? result.translated_text
                  : status === "loading"
                    ? "翻译中…"
                    : status === "error"
                      ? (errorMessage ?? "翻译失败")
                      : "等待翻译…"}
              </span>
              {status === "success" && result && (
                <span className="popup-titlebar__lang">
                  {getLangName(result.detected_source_lang)}
                  <span className="popup-titlebar__lang-arrow">→</span>
                  {getLangName(result.target_lang)}
                </span>
              )}
            </>
          )}
        </div>

        {/* ── 内容区（折叠时隐藏）──
            key 绑定宽度档位：绿黄灯切换时重挂载以重放 180ms 淡入，
            掩住 OS 窗口瞬时改宽带来的文本重排跳变（纯视觉过渡，无状态损失
            —— 内容视图本身是无状态的） */}
        {!collapsed && (
          <div key={wide ? "wide" : "normal"} className="popup-content-enter">
            {status === "idle" && (
              <div className="px-4 pb-4 text-xs text-[var(--text-tertiary)] text-center">
                等待翻译…
              </div>
            )}
            {status === "loading" && <LoadingView />}
            {status === "success" && result && (
              <ResultView result={result} showKeyboardHint={activated} />
            )}
            {status === "error" && (
              <ErrorView
                code={errorCode ?? "UNKNOWN"}
                message={errorMessage ?? undefined}
              />
            )}
          </div>
        )}
      </div>
    </ErrorBoundary>
  );
}
