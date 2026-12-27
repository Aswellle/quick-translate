// src/windows/settings/SettingsWindow.tsx
// 设置面板 — macOS 简约明亮灵动风格
//
// 配置模型（2026-10-30 重构）：**即时生效**。
// 每一项配置在状态变化时独立持久化并触发后端副作用 —— 开关在切换瞬间
// 生效，下拉在选中新值时生效，输入框在编辑光标离开时生效；就近的
// 「已生效」提示与底部状态栏/toast 双通道反馈。底部不再有统一的
// 「保存」按钮：一个面板两种心智模型（一半即时、一半等保存）会让用户
// 无法预判改动何时生效，关窗即丢的困惑正是由此而来。

import { useEffect, useState, useCallback, useMemo, useRef } from "react";
import {
  getConfig,
  getCredentialRecoveryNeeded,
  setConfigBatch,
  clearProviderCredentials,
  validateProvider,
  getAutostart,
  getStats,
  getStatsRange,
  chooseExportDir,
  clearTranslationCache,
  openUrl,
  getProviderStatus,
  getRuntimeStatus,
  getRuntimeDiagnostics,
  onRuntimeStatusChanged,
  getHotkeyStatus,
  type AppConfig,
  type AppError,
  type StatsResult,
  type ProviderStatus,
  type HotkeyStatus,
  type RuntimeStatusSnapshot,
  type RuntimeDiagnostics,
} from "@/lib/commands";
import { ConfirmDialog } from "@/components/ConfirmDialog";
import { useTauriEvent } from "@/hooks/useTauriEvent";
import { useVisibleRefresh } from "@/hooks/useVisibleRefresh";
import { toast } from "@/components/ToastManager";
import { SUPPORTED_LANGUAGES, PROVIDERS, ERROR_MESSAGES, EVENTS } from "@/lib/constants";
import { CREDENTIAL_KEYS, mergeExternalConfig, mayRollBackToPrevious } from "@/lib/configSync";
import {
  HOTKEY_CONFIG_KEYS,
  acceleratorFromKeyEvent,
  formatAccelerator,
  isMacPlatform,
} from "@/lib/hotkeys";
import {
  providerStateLabel,
  STATE_TONE_CLASS,
  testConnectionResultFromError,
  testResultBadge,
  type TestConnectionResult,
} from "@/lib/providerState";
import { useConfigStore } from "@/stores/configStore";
import { TrendChart, ProviderChart } from "./StatsDashboard";
import { applyTheme } from "@/hooks/useTheme";
import { AboutTab } from "./AboutTab";
import { GlossaryTab } from "./GlossaryTab";
import { SettingsRow, ToggleRow } from "./SettingsControls";
// 既有测试从 SettingsWindow 导入 ToggleRow，保持出口不变
export { ToggleRow } from "./SettingsControls";

type TabId = "general" | "provider" | "glossary" | "about";

const SETTINGS_TABS: TabId[] = ["general", "provider", "glossary", "about"];

/** 复合控件（tablist / radiogroup）的方向键移动：返回下一个应聚焦的项，
 *  非导航键返回 null。Tab 键仍然离开整个复合控件。 */
function nextInGroup<T>(items: readonly T[], current: T, key: string): T | null {
  const idx = items.indexOf(current);
  if (idx < 0) return null;
  switch (key) {
    case "ArrowRight":
    case "ArrowDown":
      return items[(idx + 1) % items.length];
    case "ArrowLeft":
    case "ArrowUp":
      return items[(idx - 1 + items.length) % items.length];
    case "Home":
      return items[0];
    case "End":
      return items[items.length - 1];
    default:
      return null;
  }
}

export function SettingsWindow({
  initialTab,
}: {
  initialTab?: "general" | "provider" | "glossary" | "about";
}) {
  const { setConfig } = useConfigStore();
  // activeTab 的同步镜像：事件 handler 经 ref 转发后读的是最新值，
  // 不必为它重订监听
  const activeTabRef = useRef<TabId | null>(null);
  // 初始 Tab 可由 URL hash 指定（托盘「配置翻译源…」直达路径）
  const [activeTab, setActiveTab] = useState<TabId>(initialTab ?? "general");
  activeTabRef.current = activeTab;
  const [draft, setDraft] = useState<AppConfig | null>(null);
  // 配置加载失败时置位：只弹 toast 的话，3.5 秒后用户面对的是永久的
  // 「加载中…」—— draft 恒为 null，窗口只能关掉重开
  const [loadError, setLoadError] = useState<string | null>(null);
  // 底部状态栏：最近一次配置生效动作的结果（"idle" 无话可说）
  const [saveStatus, setSaveStatus] = useState<"idle" | "ok" | "err">("idle");
  const [saveStatusText, setSaveStatusText] = useState<string>("");
  // 底部状态栏结果提示驻留 3.5s 后恢复默认「配置更改即时生效」，避免几小时后仍挂着旧提示；
  // 连续操作时新结果覆盖并重置计时，卸载时清理。
  const saveStatusTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const scheduleSaveStatusReset = useCallback(() => {
    if (saveStatusTimerRef.current) clearTimeout(saveStatusTimerRef.current);
    saveStatusTimerRef.current = setTimeout(() => {
      saveStatusTimerRef.current = null;
      setSaveStatus("idle");
      setSaveStatusText("");
    }, 3500);
  }, []);
  useEffect(() => {
    return () => {
      if (saveStatusTimerRef.current) clearTimeout(saveStatusTimerRef.current);
    };
  }, []);
  const [testingId, setTestingId] = useState<string | null>(null);
  const [testResults, setTestResults] = useState<Record<string, TestConnectionResult>>({});
  const [stats, setStats] = useState<StatsResult | null>(null);
  const [statsLoading, setStatsLoading] = useState(false);
  // 标记哪些凭证字段在后端已配置（getConfig 返回 masked 非空值）
  // 用于显示"已配置"状态及决定 Save 时是否包含该字段
  const [maskedCredentials, setMaskedCredentials] = useState<Record<string, boolean>>({});
  // 机器密钥变化/损坏导致部分凭证无法解密：需要用户重新输入。
  const [credentialRecoveryNeeded, setCredentialRecoveryNeeded] = useState(false);
  // 翻译源运行时状态（计划第 28 节）：由后端 Runtime 层给出，前端不自行推测。
  // 挂载时拉一次；运行时状态变化（后端有指纹去重，低频）时刷新。
  const [providerStatus, setProviderStatus] = useState<Record<string, ProviderStatus>>({});
  // 运行时状态快照 + 诊断计数（计划第 33/50 节）：由 Runtime 层给出，面板只做转译。
  // 诊断计数不主动广播，随状态变化时一并刷新。
  const [runtimeSnapshot, setRuntimeSnapshot] = useState<RuntimeStatusSnapshot | null>(null);
  const [runtimeDiag, setRuntimeDiag] = useState<RuntimeDiagnostics | null>(null);
  // 全局快捷键注册状态（计划 Task 11）：配置值、实际生效值、失败原因。
  // 只在打开面板/改动快捷键后刷新 —— 注册状态不主动广播。
  const [hotkeyStatus, setHotkeyStatus] = useState<HotkeyStatus[]>([]);

  const refreshHotkeyStatus = useCallback(() => {
    getHotkeyStatus()
      .then(setHotkeyStatus)
      .catch(() => {
        /* 状态拉取失败不影响其余设置 */
      });
  }, []);

  useEffect(() => {
    refreshHotkeyStatus();
  }, [refreshHotkeyStatus]);

  useEffect(() => {
    let cancelled = false;
    const refresh = () => {
      getProviderStatus()
        .then((list) => {
          if (cancelled) return;
          const map: Record<string, ProviderStatus> = {};
          for (const p of list) map[p.id] = p;
          setProviderStatus(map);
        })
        .catch(() => {
          /* 状态拉取失败不影响设置面板其它功能 */
        });
      getRuntimeStatus()
        .then((snap) => {
          if (!cancelled) setRuntimeSnapshot(snap);
        })
        .catch(() => {});
      getRuntimeDiagnostics()
        .then((d) => {
          if (!cancelled) setRuntimeDiag(d);
        })
        .catch(() => {});
    };
    refresh();
    let unlisten: (() => void) | undefined;
    onRuntimeStatusChanged(() => refresh())
      .then((fn) => {
        if (cancelled) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, []);

  // 加载使用统计。一次拉 30 天逐日序列：趋势卡的「近7天/近30天」两个
  // 档位共用同一份 IPC 数据（7 天档前端切片），自定义档位才再发请求。
  // 定义在 settings-navigate 监听之前：托盘重新打开设置时也要走它。
  const refreshStats = useCallback(() => {
    setStatsLoading(true);
    getStats(30)
      .then(setStats)
      .catch(() => setStats(null))
      .finally(() => setStatsLoading(false));
  }, []);

  // 托盘「配置翻译源…」对已打开的设置窗口发事件切换 Tab
  // （新建窗口走 URL hash，见 App.tsx 的 initialTab）
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    import("@tauri-apps/api/event")
      .then(({ listen }) =>
        listen<{ tab: string }>("settings-navigate", (e) => {
          if (
            e.payload.tab === "provider" ||
            e.payload.tab === "general" ||
            e.payload.tab === "glossary" ||
            e.payload.tab === "about"
          ) {
            setActiveTab(e.payload.tab);
            // 同值 Tab 的 setActiveTab 是 React bail-out，effect 不会重跑；
            // 显式刷一次统计，托盘重新打开设置时仪表盘才是当下数据
            if (e.payload.tab === "general") refreshStats();
          }
        })
      )
      .then((fn) => {
        if (cancelled) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [refreshStats]);

  // 加载配置（可重试：loadError 置位后由错误视图的重试按钮重新触发）
  const retryLoad = useCallback(() => {
    setLoadError(null);
    setDraft(null);
  }, []);

  useEffect(() => {
    Promise.all([getConfig(), getAutostart()])
      .then(([cfg, autoStart]) => {
        // 记录哪些凭证字段已在后端配置（非空 masked 值 = 已配置）
        const masked: Record<string, boolean> = {};
        for (const key of CREDENTIAL_KEYS) {
          masked[key] = !!((cfg as unknown as Record<string, string>)[key]);
        }
        setMaskedCredentials(masked);

        // 将凭证字段清空：输入框始终从空白开始，避免 masked 占位符被误写回
        const cleaned = { ...cfg, auto_start: autoStart } as unknown as Record<string, string>;
        for (const key of CREDENTIAL_KEYS) {
          cleaned[key] = "";
        }
        const mergedCfg = cleaned as unknown as AppConfig;
        setConfig(mergedCfg);
        setDraft(mergedCfg);
      })
      .catch((e) => {
        toast("加载配置失败：" + String(e), "error");
        setLoadError(String(e));
      });
  }, [setConfig, loadError]);

  useEffect(() => {
    if (activeTab !== "general") return;
    refreshStats();
  }, [activeTab, refreshStats]);

  // 凭证解密失败提示：挂载时查一次；用户重新输入并验证成功后再次查询。
  useEffect(() => {
    getCredentialRecoveryNeeded()
      .then(setCredentialRecoveryNeeded)
      .catch(() => {});
  }, []);

  // 落盘 worker 每写成功一条历史就广播 history-changed —— 本窗口 hide 而
  // 非销毁，组件树永不重挂载；没有这条监听，仪表盘会一直停留在打开时的
  // 旧快照（「统计更新不及时」的根因）
  // 隐藏期间挂起、转可见补刷；且只在常规 Tab 消费统计数据
  const onHistoryChanged = useVisibleRefresh(
    useCallback(() => {
      if (activeTabRef.current === "general") refreshStats();
    }, [refreshStats])
  );
  useTauriEvent(EVENTS.HISTORY_CHANGED, onHistoryChanged);

  /** 各配置项生效后的用户可读名称（状态栏/toast 文案用） */
  const CONFIG_LABELS: Record<string, string> = {
    target_lang: "目标语言",
    provider: "默认翻译源",
    theme: "界面主题",
    auto_start: "开机自启动",
    history_limit: "历史记录上限",
    fallback_enabled: "自动 Fallback",
    clipboard_monitor_enabled: "剪贴板监控",
    sensitive_filter_enabled: "敏感内容过滤",
    reduce_transparency: "减少透明效果",
    export_dir: "导出保存位置",
    cache_enabled: "本地缓存",
    hotkey_translate_clipboard: "翻译剪贴板快捷键",
    hotkey_open_manual: "打开手动翻译快捷键",
    hotkey_toggle_monitor: "暂停/恢复监控快捷键",
    hotkey_toggle_popup: "显示/隐藏浮窗快捷键",
    hotkey_retranslate_last: "重新翻译快捷键",
    translation_style: "翻译风格",
    glossary_enabled: "术语表",
    baidu_use_term_base: "百度控制台术语库",
    youdao_vocab_id: "有道词汇表ID",
    tencent_term_repo_ids: "腾讯云术语库ID",
  };

  /** 凭证字段在加载时已被清空；这里还原哪些键属于凭证（即时生效模型下
      同样走单键持久化，只是不做 toast——测试连接按钮的反馈已足够） */
  const isCredentialKey = (key: string) =>
    (CREDENTIAL_KEYS as string[]).includes(key);

  // 在途持久化的键：乐观写入的 IPC 未决期间，外部真值（config-changed
  // 广播 / 失败后的对账）不得覆盖它 —— 否则迟到的旧值会把乐观更新打回去，
  // 后端却以乐观值为准，界面就此与后端漂移
  const inFlightKeysRef = useRef<Map<string, number>>(new Map());

  // 后端真值落到本地：草稿与全局 store 各合并一次（凭证字段与
  // auto_start 由 mergeExternalConfig 统一跳过 —— 前者是掩码占位符，
  // 后者的权威在注册表，载荷里的配置库副本可能落后）
  const applyBackendTruth = useCallback((truth: Partial<AppConfig>) => {
    const skip = (k: string) => (inFlightKeysRef.current.get(k) ?? 0) > 0;
    setDraft((prev) => {
      if (!prev) return prev;
      const { merged, changed } = mergeExternalConfig(prev, truth, skip);
      return changed ? merged : prev;
    });
    const { config, setConfig: setStore } = useConfigStore.getState();
    if (!config) return;
    const { merged, changed } = mergeExternalConfig(config, truth, skip);
    if (changed) setStore(merged);
  }, []);

  /**
   * 即时生效的统一入口：本地草稿更新 + 单键持久化 + 后端副作用。
   *
   * 失败回滚草稿（界面显示必须与后端持久值一致）；成功按 `feedback`
   * 决定反馈形态——`"inline"` 在状态栏记一笔（开关行已在按钮就近显示
   * 「已生效」，不重复 toast），`"toast"` 底部弹 toast（下拉/失焦类），
   * `null` 静默（凭证字段）。
   */
  const applyConfig = useCallback(
    async <K extends keyof AppConfig>(
      key: K,
      value: AppConfig[K],
      feedback: "inline" | "toast" | null
    ): Promise<boolean> => {
      const previous = draftRef.current
        ? ((draftRef.current as unknown as Record<string, unknown>)[key as string])
        : undefined;
      setDraft((prev) => (prev ? { ...prev, [key]: value } : prev));
      // 凭证字段的测试结果随输入失效：否则「凭证无效 / 未能连通」徽章在用户改完
      // 密钥后仍然挂着，指向一个已不存在的凭证状态
      setTestResults((prev) => {
        const providerId = PROVIDERS.find((p) =>
          p.credentialFields.some((f) => f.key === key)
        )?.id;
        if (!providerId || !(providerId in prev)) return prev;
        const next = { ...prev };
        delete next[providerId];
        return next;
      });
      // 同键并发写入按引用计数：第一次 settle 的删除不能把仍在途的
      // 第二次写入摘出守卫 —— 否则第一次写入触发的 config-changed 广播
      // 会把第二次的乐观值打回
      const n = (inFlightKeysRef.current.get(key as string) ?? 0) + 1;
      inFlightKeysRef.current.set(key as string, n);
      try {
        await setConfigBatch([[key as string, String(value)]]);
        // 保存成功后同步「已配置」标记：清除按钮与占位符文案据此判断后端是否有已存密钥
        if (isCredentialKey(key as string)) {
          setMaskedCredentials((prev) => ({
            ...prev,
            [key as string]: String(value).trim().length > 0,
          }));
        }
        // 主题即时广播（其余键的后端副作用在 set_config 管线内已处理）
        if (key === "theme") applyTheme(value as AppConfig["theme"]);
        if (feedback === "toast") {
          toast(`${CONFIG_LABELS[key as string] ?? String(key)}已生效`, "success");
        } else if (feedback === "inline") {
          setSaveStatus("ok");
          setSaveStatusText(
            `${CONFIG_LABELS[key as string] ?? String(key)}${String(value) === "true" ? "已开启" : String(value) === "false" ? "已关闭" : "已生效"}`
          );
          scheduleSaveStatusReset();
        }
        return true;
      } catch (err) {
        // 持久化失败：草稿退回原值，界面与后端保持一致。
        // 快速连续写入同键时，迟到的失败不能把后一次乐观写入的新值打回去
        // （后端以后一次为准）—— 只有草稿仍持有本次写入的值才允许就地回滚。
        // 回滚后仍对账一次后端真值：连续两次都失败时，previous 本身可能
        // 是从未持久化过的乐观值；「已保存但副作用失败」时后端还可能是新值。
        const errCode =
          typeof err === "object" && err && "code" in err
            ? String((err as AppError).code)
            : "";
        // 后端「已落库、副作用失败」不是保存失败：此时草稿必须保留新值，
        // 不能回滚到旧值（数据库里已经是新值，回滚会让界面与后端漂移）。
        const savedButInactive = errCode === "CONFIG_SIDE_EFFECT_FAILED";
        if (
          !savedButInactive &&
          draftRef.current &&
          mayRollBackToPrevious(
            (draftRef.current as unknown as Record<string, unknown>)[key as string],
            value
          )
        ) {
          setDraft((prev) =>
            prev ? { ...prev, [key]: previous as AppConfig[K] } : prev
          );
        }
        setSaveStatus("err");
        setSaveStatusText(
          savedButInactive
            ? `${CONFIG_LABELS[key as string] ?? String(key)}已保存，但未生效`
            : `${CONFIG_LABELS[key as string] ?? String(key)}生效失败：已还原`
        );
        scheduleSaveStatusReset();
        toast(
          savedButInactive
            ? `${CONFIG_LABELS[key as string] ?? String(key)}已保存，但未生效，请重试`
            : `${CONFIG_LABELS[key as string] ?? String(key)}生效失败，已还原原值`,
          "error"
        );
        console.error("[SettingsWindow] 配置生效失败:", key, err);
        getConfig()
          .then((truth) => applyBackendTruth(truth))
          .catch(() => {
            /* 对账失败：留给下一次 config-changed 或重开窗口兜底 */
          });
        return false;
      } finally {
        const n = (inFlightKeysRef.current.get(key as string) ?? 1) - 1;
        if (n <= 0) {
          inFlightKeysRef.current.delete(key as string);
        } else {
          inFlightKeysRef.current.set(key as string, n);
        }
      }
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    []
  );

  /** 快捷键改动：走同一条即时生效管线；无论成败都刷新注册状态
   *  （失败时状态里带着真实冲突原因，旧快捷键仍然可用）。 */
  const applyHotkey = useCallback(
    async (key: keyof AppConfig, accelerator: string) => {
      await applyConfig(key, accelerator, "toast");
      refreshHotkeyStatus();
    },
    [applyConfig, refreshHotkeyStatus]
  );

  // config-changed：托盘切翻译源/切语言、开关剪贴板监控是绕过本窗口的
  // 带外写入；设置窗口 hide 而非销毁、草稿不会重载，不合并的话重开窗口
  // 看到的还是打开时的旧值
  useTauriEvent<AppConfig>("config-changed", (event) => {
    applyBackendTruth(event.payload);
  });

  // draft 的同步镜像：applyConfig 的回滚分支要读「改动前」的值
  const draftRef = useRef<AppConfig | null>(null);
  draftRef.current = draft;

  // 兼容旧 prop 名：子组件仍以 onChange 命名回调
  const updateDraft = useCallback(
    <K extends keyof AppConfig>(key: K, value: AppConfig[K]) => {
      void applyConfig(key, value, isCredentialKey(key as string) ? null : "toast");
    },
    [applyConfig]
  );

  // 开关行的即时生效回调：反馈形态为 inline（按钮就近显示「已生效」，
  // 状态栏同步记一笔），不重复弹 toast
  const handleClipboardToggle = useCallback(
    (enabled: boolean) => applyConfig("clipboard_monitor_enabled", enabled, "inline"),
    [applyConfig]
  );

  // 测试翻译源
  const handleTest = useCallback(async (providerId: string) => {
    setTestingId(providerId);
    setTestResults((prev) => {
      if (!(providerId in prev)) return prev;
      const next = { ...prev };
      delete next[providerId];
      return next;
    });
    const name = PROVIDERS.find((p) => p.id === providerId)?.name ?? providerId;
    try {
      // 凭证已在输入框 blur 时逐字段持久化（见 CredentialField），
      // 这里直接发起验证；Ok(false) 表示服务商明确拒绝凭证
      const ok = await validateProvider(providerId);
      setTestResults((prev) => ({
        ...prev,
        [providerId]: ok ? "ok" : "invalid_key",
      }));
      if (!ok) toast(`${name} 凭证无效`, "warning");
      else toast("连接测试通过 ✓", "success");
    } catch (err) {
      // 抛错多为网络不可达 / 超时 / 限流：不能标成「凭证无效」误导用户去改密钥
      const result = testConnectionResultFromError(err);
      setTestResults((prev) => ({ ...prev, [providerId]: result }));
      if (result === "invalid_key") {
        toast(`${name} 凭证无效`, "warning");
      } else {
        toast("未能连上翻译服务（网络不可达、超时或限流），请检查网络后重试", "error");
      }
    } finally {
      setTestingId(null);
      // 重新输入凭证并验证通过后，启动时的解密失败提示应消失。
      getCredentialRecoveryNeeded()
        .then(setCredentialRecoveryNeeded)
        .catch(() => {});
    }
  }, []);

  // 清除已存密钥：确认对话框放在窗口根层级（覆盖全窗、冻结整窗背景）
  const [pendingClearProviderId, setPendingClearProviderId] = useState<string | null>(null);
  const [clearingCredentials, setClearingCredentials] = useState(false);
  const [credentialResetNonces, setCredentialResetNonces] = useState<Record<string, number>>({});

  const handleClearCredentialsConfirm = useCallback(async () => {
    const providerId = pendingClearProviderId;
    if (!providerId || clearingCredentials) return;
    const meta = PROVIDERS.find((p) => p.id === providerId);
    const name = meta?.name ?? providerId;
    setClearingCredentials(true);
    try {
      await clearProviderCredentials(providerId);
      setPendingClearProviderId(null);
      setMaskedCredentials((prev) => {
        const next = { ...prev };
        for (const f of meta?.credentialFields ?? []) next[f.key] = false;
        return next;
      });
      setTestResults((prev) => {
        if (!(providerId in prev)) return prev;
        const next = { ...prev };
        delete next[providerId];
        return next;
      });
      setCredentialResetNonces((prev) => ({
        ...prev,
        [providerId]: (prev[providerId] ?? 0) + 1,
      }));
      setSaveStatus("ok");
      setSaveStatusText(`已清除 ${name} 的已存密钥`);
      scheduleSaveStatusReset();
      toast(`已清除 ${name} 的已存密钥`, "success");
      getCredentialRecoveryNeeded()
        .then(setCredentialRecoveryNeeded)
        .catch(() => {});
      getProviderStatus()
        .then((list) => {
          const map: Record<string, ProviderStatus> = {};
          for (const p of list) map[p.id] = p;
          setProviderStatus(map);
        })
        .catch(() => {});
    } catch (err) {
      const errCode =
        typeof err === "object" && err && "code" in err
          ? String((err as AppError).code)
          : "";
      setSaveStatus("err");
      setSaveStatusText(`清除 ${name} 密钥失败`);
      scheduleSaveStatusReset();
      toast(
        errCode === "CONFIG_SIDE_EFFECT_FAILED"
          ? `已清除 ${name} 的密钥，但翻译源实例重建失败，请重试`
          : `清除 ${name} 密钥失败，请重试`,
        "error"
      );
      console.error("[SettingsWindow] 清除凭证失败:", providerId, err);
      getConfig()
        .then((truth) => {
          const masked: Record<string, boolean> = {};
          for (const key of CREDENTIAL_KEYS) {
            masked[key] = !!((truth as unknown as Record<string, string>)[key]);
          }
          setMaskedCredentials(masked);
          applyBackendTruth(truth);
        })
        .catch(() => {});
      setPendingClearProviderId(null);
    } finally {
      setClearingCredentials(false);
    }
  }, [pendingClearProviderId, clearingCredentials, scheduleSaveStatusReset, applyBackendTruth]);

  const handleTabKeyDown = (e: React.KeyboardEvent<HTMLButtonElement>, tab: TabId) => {
    const next = nextInGroup(SETTINGS_TABS, tab, e.key);
    if (next === null) return;
    e.preventDefault();
    setActiveTab(next);
    document.getElementById(`settings-tab-${next}`)?.focus();
  };

  if (loadError) {
    return (
      <div className="flex flex-col items-center justify-center h-full gap-3 text-[var(--text-secondary)]">
        <p className="text-[13px]">配置加载失败</p>
        <p className="text-[12px] text-[var(--text-tertiary)] max-w-[280px] text-center break-all">
          {loadError}
        </p>
        <button
          type="button"
          onClick={retryLoad}
          className="px-4 py-1.5 rounded-lg text-[12.5px] font-medium bg-[var(--accent-fill)] text-white hover:bg-[var(--accent-fill-hover)] transition-all active:scale-95"
        >
          重试
        </button>
      </div>
    );
  }

  if (!draft) {
    return (
      <div className="flex items-center justify-center h-full gap-2 text-sm text-[var(--text-secondary)]">
        <div className="w-4 h-4 border-2 border-current border-t-transparent rounded-full animate-spin" />
        加载中…
      </div>
    );
  }

  const pendingClearProviderName =
    PROVIDERS.find((p) => p.id === pendingClearProviderId)?.name ?? pendingClearProviderId ?? "";

  return (
    <div className="relative flex flex-col h-screen bg-[var(--bg-secondary)] dark:bg-[var(--bg-primary)] text-[var(--text-primary)] select-none">
      {/* ── 标题栏（单行紧凑：标题 + 副题同行，Tab 就地跟随）──
          此前「设置」+「QuickTranslate」分两行各占一段纵向空间，600×480
          默认窗口下首屏只能看到健康横幅的上半截 —— 信息密度太低。
          压缩成一行后垂直空间让给仪表盘。 */}
      <div className="px-6 pt-3 pb-2.5 bg-[var(--surface-primary)] dark:bg-[var(--surface-secondary)] border-b border-[var(--border-secondary)] flex items-baseline gap-2.5">
        <h1 className="text-[15px] font-semibold tracking-tight" style={{ fontFamily: "var(--font-display)" }}>
          设置
        </h1>
        <p className="text-[12px] text-[var(--text-tertiary)]">
          QuickTranslate
        </p>
      </div>

      {/* ── macOS 分段 Tab ── */}
      <div className="px-6 pt-2.5 bg-[var(--bg-secondary)]">
        <div
          className="inline-flex rounded-lg bg-[var(--surface-tertiary)] dark:bg-[var(--surface-secondary)] p-0.5 gap-0.5"
          role="tablist"
          aria-label="设置分组"
        >
          {SETTINGS_TABS.map((tab) => (
            <button
              key={tab}
              id={`settings-tab-${tab}`}
              type="button"
              role="tab"
              aria-selected={activeTab === tab}
              aria-controls={`settings-tabpanel-${tab}`}
              tabIndex={activeTab === tab ? 0 : -1}
              onClick={() => setActiveTab(tab)}
              onKeyDown={(e) => handleTabKeyDown(e, tab)}
              className={[
                "px-4 py-1.5 text-[12.5px] font-medium rounded-[7px] transition-colors duration-150",
                activeTab === tab
                  ? "bg-[var(--surface-primary)] dark:bg-[var(--surface-tertiary)] text-[var(--text-primary)] shadow-sm"
                  : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]",
              ].join(" ")}
            >
              {tab === "general"
                ? "常规"
                : tab === "provider"
                  ? "翻译源"
                  : tab === "glossary"
                    ? "术语表"
                    : "关于"}
            </button>
          ))}
        </div>
      </div>

      {/* ── 内容区（Tab 切换 150ms 淡入，消除硬切感）── */}
      <div
        key={activeTab}
        id={`settings-tabpanel-${activeTab}`}
        role="tabpanel"
        aria-labelledby={`settings-tab-${activeTab}`}
        className="flex-1 scroll-stable px-6 py-5 animate-fade-in"
      >
        {activeTab === "general" && (
          <GeneralTab
            draft={draft}
            onChange={updateDraft}
            applyConfig={(key, value, feedback) => void applyConfig(key, value, feedback)}
            onClipboardToggle={handleClipboardToggle}
            stats={stats}
            statsLoading={statsLoading}
            runtimeSnapshot={runtimeSnapshot}
            runtimeDiag={runtimeDiag}
            providerStatus={providerStatus}
            hotkeyStatus={hotkeyStatus}
            onApplyHotkey={applyHotkey}
            onNavigate={setActiveTab}
          />
        )}
        {activeTab === "provider" && (
          <>
            {credentialRecoveryNeeded && (
              <div
                role="alert"
                className="mb-3 px-3.5 py-2.5 rounded-lg border border-amber-300/70 bg-amber-50 dark:bg-amber-950/30 dark:border-amber-700/50 text-[12px] leading-relaxed text-amber-800 dark:text-amber-200"
              >
                <span className="font-semibold">部分 API 凭证无法解密。</span>{" "}
                机器密钥可能已更换或损坏；请重新输入对应凭证并点击「验证」。
              </div>
            )}
            <ProviderTab
              draft={draft}
              onChange={updateDraft}
              onTest={handleTest}
              onClearCredentials={setPendingClearProviderId}
              testingId={testingId}
              testResults={testResults}
              providerStatus={providerStatus}
              maskedCredentials={maskedCredentials}
              credentialResetNonces={credentialResetNonces}
            />
          </>
        )}
        {activeTab === "glossary" && (
          <GlossaryTab
            draft={draft}
            applyConfig={applyConfig}
          />
        )}
        {activeTab === "about" && <AboutTab />}
      </div>

      {/* ── 底部状态栏（原「保存栏」重构而来）──
          配置模型已改为逐项即时生效，统一的保存按钮没有存在意义；
          这条底栏保留为内容容器：常态展示最近一次生效动作的结果
          （哪一项、开了还是关了），失败时展示失败项与已还原的事实。
          空闲时显示应用身份，让底栏不显得像一块无意义的水泥。 */}
      <div className="px-6 py-2 bg-[var(--surface-primary)] dark:bg-[var(--surface-secondary)] border-t border-[var(--border-secondary)] flex items-center justify-between gap-3 min-h-[36px]">
        {/* 常驻 live region：节点先存在、文案后更新，读屏才会播报每次
            生效结果；条件挂载整段 <p> 会让连续操作里的第二次变化丢失。 */}
        <p
          role="status"
          aria-live="polite"
          className={[
            "text-[12px] truncate flex items-center gap-1",
            saveStatus === "idle"
              ? "text-[var(--text-tertiary)]"
              : saveStatus === "ok"
                ? "font-medium text-[var(--status-success-text)]"
                : "font-medium text-[var(--status-danger-text)]",
          ].join(" ")}
        >
          {saveStatus === "ok" && (
            <svg className="w-3 h-3 shrink-0" viewBox="0 0 16 16" fill="none" aria-hidden="true">
              <path d="M3 8.5l3.5 3.5 6.5-7" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
            </svg>
          )}
          {saveStatus === "err" && (
            <svg className="w-3 h-3 shrink-0" viewBox="0 0 16 16" fill="none" aria-hidden="true">
              <circle cx="8" cy="8" r="6" stroke="currentColor" strokeWidth="1.5" />
              <path d="M8 5v3.5M8 10.5v.01" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
            </svg>
          )}
          {saveStatus === "idle" ? "配置更改即时生效" : saveStatusText}
        </p>
        <p className="text-[12px] text-[var(--text-tertiary)] shrink-0">
          QuickTranslate
        </p>
      </div>

      {pendingClearProviderId !== null && (
        <ConfirmDialog
          title={`清除 ${pendingClearProviderName} 的已存密钥？`}
          description="将删除本机保存的该翻译源全部密钥，清除后该翻译源不再参与翻译。其它翻译源密钥、配置与历史记录均不受影响。"
          confirmLabel={clearingCredentials ? "正在清除…" : "确认清除密钥"}
          onConfirm={() => {
            if (!clearingCredentials) void handleClearCredentialsConfirm();
          }}
          onCancel={() => {
            if (!clearingCredentials) setPendingClearProviderId(null);
          }}
        />
      )}
    </div>
  );
}

// ──────────── 常规 Tab ────────────

function GeneralTab({
  draft,
  onChange,
  applyConfig,
  onClipboardToggle,
  stats,
  statsLoading,
  runtimeSnapshot,
  runtimeDiag,
  providerStatus,
  hotkeyStatus,
  onApplyHotkey,
  onNavigate,
}: {
  draft: AppConfig;
  onChange: <K extends keyof AppConfig>(key: K, value: AppConfig[K]) => void;
  /** 即时生效入口： GeneralTab 内的控件（历史上限等）直接走它 */
  applyConfig: <K extends keyof AppConfig>(
    key: K,
    value: AppConfig[K],
    feedback: "inline" | "toast" | null
  ) => void;
  onClipboardToggle: (enabled: boolean) => void;
  stats: StatsResult | null;
  statsLoading: boolean;
  runtimeSnapshot: RuntimeStatusSnapshot | null;
  runtimeDiag: RuntimeDiagnostics | null;
  providerStatus: Record<string, ProviderStatus>;
  hotkeyStatus: HotkeyStatus[];
  onApplyHotkey: (key: keyof AppConfig, accelerator: string) => Promise<void>;
  onNavigate: (tab: TabId) => void;
}) {
  // ── 清空翻译缓存（历史与缓存独立管理，计划 3.3）──────────────────────
  const [confirmClearCache, setConfirmClearCache] = useState(false);
  const [clearingCache, setClearingCache] = useState(false);
  const handleClearCacheConfirm = useCallback(async () => {
    setConfirmClearCache(false);
    setClearingCache(true);
    try {
      const deleted = await clearTranslationCache();
      toast(deleted > 0 ? `已清除 ${deleted} 条缓存` : "缓存本来就是空的", "success");
    } catch {
      toast("清空缓存失败，请重试", "error");
    } finally {
      setClearingCache(false);
    }
  }, []);

  return (
    <div className="space-y-4">
      {/* ── 顶部仪表盘：先回答「现在怎么样」，再让用户去调参数 ──
          指标前置的理由：打开设置的人多半想确认「用得好不好/在不在跑」，
          而不是立刻改配置。此前统计沉在页面最底部，等于把最常看的
          信息放在最难到达的位置。 */}
      <Dashboard
        stats={stats}
        statsLoading={statsLoading}
        runtimeSnapshot={runtimeSnapshot}
        runtimeDiag={runtimeDiag}
        providerStatus={providerStatus}
        configuredProvider={draft.provider}
        onNavigate={onNavigate}
      />

      {/* 跳过向导的兜底提示：没有任何密钥时给出显眼的配置入口 */}
      <UnconfiguredBanner providerStatus={providerStatus} onNavigate={() => onNavigate("provider")} />

      {/* 外观 */}
      <SettingsSection label="外观">
        <SettingsRow label="目标语言" htmlFor="setting-target-lang">
          <select
            id="setting-target-lang"
            value={draft.target_lang}
            onChange={(e) => onChange("target_lang", e.target.value as AppConfig["target_lang"])}
            className="input-field w-40"
            // 即时生效：选中新值即持久化（updateDraft → applyConfig toast）
          >
            {SUPPORTED_LANGUAGES.map((l) => (
              <option key={l.code} value={l.code}>
                {l.flag} {l.name}
              </option>
            ))}
          </select>
        </SettingsRow>
        <SettingsRow
          label="翻译风格"
          htmlFor="setting-translation-style"
          hint="仅 DeepL 支持部分目标语言（英/中目标不生效），其他翻译源忽略此设置"
        >
          <select
            id="setting-translation-style"
            value={draft.translation_style}
            onChange={(e) =>
              onChange("translation_style", e.target.value as AppConfig["translation_style"])
            }
            className="input-field w-32"
          >
            <option value="natural">自然</option>
            <option value="formal">正式</option>
            <option value="informal">非正式</option>
          </select>
        </SettingsRow>
        <SettingsRow label="界面主题" htmlFor="setting-theme">
          <select
            id="setting-theme"
            value={draft.theme}
            // 主题即时持久化 + 广播：历史/浮窗等其它窗口依赖
            // theme-changed 广播刷新（applyConfig 内对 theme 键补发 applyTheme）。
            onChange={(e) => onChange("theme", e.target.value as AppConfig["theme"])}
            className="input-field w-32"
          >
            <option value="system">跟随系统</option>
            <option value="light">浅色</option>
            <option value="dark">深色</option>
          </select>
        </SettingsRow>
      </SettingsSection>

      {/* 行为 —— 全部即时生效：开关切换即持久化+触发后端副作用，
          「已生效」提示就近显示在按钮旁；下拉选值即生效并弹 toast；
          数值输入在编辑光标离开输入框时生效 */}
      <SettingsSection label="行为">
        <ToggleRow
          label="开机自启动"
          value={draft.auto_start}
          onApply={(v) => applyConfig("auto_start", v, "inline")}
        />
        <ToggleRow
          label="剪贴板监控"
          hint="复制后自动弹出翻译。开启即表示应用持续读取本机剪贴板：内容仅在本机判定与展示，发起翻译时发送给所选服务商，疑似凭证先经本地拦截（见下一项）"
          value={draft.clipboard_monitor_enabled}
          onApply={onClipboardToggle}
        />
        <ToggleRow
          label="敏感内容过滤"
          hint="复制的内容疑似私钥、访问令牌或云服务凭证时，不自动发送给翻译服务（仅在本机判定，不消耗额度）。关闭后这些内容将照常发送"
          value={draft.sensitive_filter_enabled}
          onApply={(v) => applyConfig("sensitive_filter_enabled", v, "inline")}
        />
        <ToggleRow
          label="自动 Fallback"
          hint="主翻译源失败时自动切换备用"
          value={draft.fallback_enabled}
          onApply={(v) => applyConfig("fallback_enabled", v, "inline")}
        />
        <ToggleRow
          label="减少透明效果"
          hint="浮窗改用接近不透明的底色，并撤掉系统原生玻璃材质。系统级「降低透明度」偏好始终优先，此项用于系统偏好无法被读取的平台（如 macOS）"
          value={draft.reduce_transparency}
          onApply={(v) => applyConfig("reduce_transparency", v, "inline")}
        />
        <HistoryLimitRow value={draft.history_limit} onApply={(v) => void applyConfig("history_limit", v, "toast")} />
        <ExportDirRow
          value={draft.export_dir}
          onChange={(v) => void applyConfig("export_dir", v, "toast")}
        />
        <ToggleRow
          label="本地缓存"
          hint="翻译成功的结果会存到本机，断网时可回退显示。关闭后不再读写缓存；已有条目仍保留，可在下方单独清空"
          value={draft.cache_enabled}
          onApply={(v) => applyConfig("cache_enabled", v, "inline")}
        />
        <ClearCacheRow onClear={() => setConfirmClearCache(true)} busy={clearingCache} />
      </SettingsSection>

      {/* 全局快捷键（计划 Task 11）：注册失败只影响该动作，应用照常运行；
          状态如实显示配置值、实际生效值与冲突原因 */}
      <SettingsSection label="快捷键">
        <p className="text-[12px] leading-relaxed text-[var(--text-tertiary)] px-1 -mt-1 pb-1">
          在任意应用中都可触发。点击「修改」后按下组合键；Esc 取消，Backspace 清除并禁用该动作。
        </p>
        {hotkeyStatus.length === 0 ? (
          <p className="text-[12px] text-[var(--text-tertiary)] px-1 py-2">正在读取注册状态…</p>
        ) : (
          hotkeyStatus.map((status) => (
            <HotkeyRow key={status.action} status={status} onApply={onApplyHotkey} />
          ))
        )}
      </SettingsSection>

      {/* 清空缓存确认（计划 3.3：用户数据清理必须二次确认并说明影响范围） */}
      {confirmClearCache && (
        <ConfirmDialog
          title="清空翻译缓存？"
          description="将删除全部离线翻译缓存（含原文与译文），历史记录不受影响。断网时已译内容将无法再从缓存回退显示。"
          confirmLabel="确认清空"
          onConfirm={handleClearCacheConfirm}
          onCancel={() => setConfirmClearCache(false)}
        />
      )}

      {/* 运行状态（计划第 33/50 节）：消费 Runtime 层快照与诊断计数 */}
      <RuntimeStatusSection snapshot={runtimeSnapshot} diag={runtimeDiag} />
    </div>
  );
}

// ──────────── 导出保存位置 ────────────

/**
 * 历史导出默认保存位置。选择/清除都**即时持久化**（与主题同一即时键模式，
 * 不进「保存」草稿）——导出动作发生在历史窗口，等用户想起来去设置页点
 * 「保存」没有意义。
 */
function ExportDirRow({ value, onChange }: { value: string; onChange: (v: string) => void }) {
  const [busy, setBusy] = useState(false);

  const choose = useCallback(async () => {
    setBusy(true);
    try {
      const dir = await chooseExportDir();
      if (dir) {
        const previous = value;
        onChange(dir);
        try {
          await setConfigBatch([["export_dir", dir]]);
          toast("导出保存位置已更新", "success");
        } catch (err) {
          // 持久化失败时草稿退回原值：界面显示必须与后端持久值一致，
          // 否则用户以为已生效，下次导出仍弹对话框
          onChange(previous);
          toast("设置保存位置失败：" + String(err), "error");
        }
      }
    } catch (err) {
      toast("设置保存位置失败：" + String(err), "error");
    } finally {
      setBusy(false);
    }
  }, [value, onChange]);

  const clear = useCallback(async () => {
    const previous = value;
    onChange("");
    try {
      await setConfigBatch([["export_dir", ""]]);
      toast("已恢复为每次导出时询问", "success");
    } catch (err) {
      onChange(previous);
      toast("清除保存位置失败：" + String(err), "error");
    }
  }, [value, onChange]);

  return (
    <SettingsRow
      label="导出保存位置"
      hint="翻译历史导出文件的默认目录；清空后每次导出都会弹保存对话框"
    >
      <div className="flex items-center gap-2 min-w-0">
        <span
          className="text-[12px] text-[var(--text-secondary)] truncate max-w-[230px]"
          title={value || undefined}
        >
          {value || "每次询问（保存对话框）"}
        </span>
        <button
          type="button"
          onClick={() => void choose()}
          disabled={busy}
          className="shrink-0 text-[12px] font-medium px-2.5 py-1 rounded-md border border-[var(--border-primary)] text-[var(--text-secondary)] hover:bg-[var(--hover-bg)] transition-colors disabled:opacity-50"
        >
          选择目录…
        </button>
        {value && (
          <button
            type="button"
            onClick={() => void clear()}
            disabled={busy}
            className="shrink-0 text-[12px] font-medium px-2.5 py-1 rounded-md text-[var(--text-tertiary)] hover:text-[var(--text-primary)] transition-colors disabled:opacity-50"
          >
            清除
          </button>
        )}
      </div>
    </SettingsRow>
  );
}

// ──────────── 顶部仪表盘 ────────────

/**
 * 设置页首屏仪表盘：把「现在怎么样」放在最前面。
 *
 * 布局意图（自上而下的信息优先级）：
 *   1. 健康态 —— 一句话回答「应用是否正常工作」，异常时带原因；
 *   2. 关键指标 —— 累计翻译/字符 + 近期活跃度，2×2 紧凑网格；
 *   3. 翻译源分布 —— 横向条形，一眼看出主力源。
 *
 * 数据全部来自 Runtime 层与本地统计（不上传），缺失时降级为占位骨架，
 * 不阻塞其余设置的编辑。
 */
function Dashboard({
  stats,
  statsLoading,
  runtimeSnapshot,
  runtimeDiag,
  providerStatus,
  configuredProvider,
  onNavigate,
}: {
  stats: StatsResult | null;
  statsLoading: boolean;
  runtimeSnapshot: RuntimeStatusSnapshot | null;
  runtimeDiag: RuntimeDiagnostics | null;
  providerStatus: Record<string, ProviderStatus>;
  configuredProvider: AppConfig["provider"];
  onNavigate: (tab: TabId) => void;
}) {
  const overall = runtimeSnapshot?.overall;
  const health =
    overall === "healthy"
      ? { text: "运行正常", tone: "ok" as const }
      : overall === "recovering"
        ? { text: "正在恢复", tone: "warn" as const }
        : overall
          ? { text: "部分功能异常", tone: "warn" as const }
          : { text: "状态读取中…", tone: "muted" as const };

  const degradedProviders = Object.values(providerStatus).filter(
    (p) => p.requires_api_key && p.is_available && p.health_state !== "healthy"
  );
  // 主力翻译源以配置的默认源为准，不能按 providerStatus 的返回顺序猜：
  // 配置了多个可用源时，数组第一个不一定是用户选的默认源。
  const activeProviderName =
    PROVIDERS.find((p) => p.id === configuredProvider)?.name ??
    providerStatus[configuredProvider]?.name ??
    configuredProvider;

  return (
    <div className="space-y-3">
      {/* ── 健康态横幅 ── */}
      <div className="macos-card px-4 py-3 flex items-center justify-between gap-3">
        <div className="flex items-center gap-2.5 min-w-0">
          <span
            className={[
              "w-2 h-2 rounded-full shrink-0",
              health.tone === "ok"
                ? "bg-green-500"
                : health.tone === "warn"
                  ? "bg-amber-500"
                  : "bg-[var(--text-tertiary)]",
            ].join(" ")}
          />
          <div className="min-w-0">
            <p className="text-[13px] font-medium text-[var(--text-primary)]">
              {health.text}
            </p>
            <p className="text-[12px] text-[var(--text-secondary)] mt-0.5 truncate">
              {runtimeDiag
                ? `已运行 ${formatUptime(runtimeDiag.uptime_ms)}` +
                  ` · 主力翻译源 ${activeProviderName}`
                : "正在读取运行状态…"}
            </p>
          </div>
        </div>
        {degradedProviders.length > 0 ? (
          <button
            type="button"
            onClick={() => onNavigate("provider")}
            className="shrink-0 text-[12px] font-medium px-2.5 py-1 rounded-md bg-amber-50 dark:bg-amber-950/25 text-[var(--status-warning-text)] hover:brightness-95 transition-colors"
          >
            {degradedProviders.length} 个翻译源异常
          </button>
        ) : (
          <button
            type="button"
            onClick={() => onNavigate("provider")}
            className="shrink-0 text-[12px] font-medium px-2.5 py-1 rounded-md border border-[var(--border-primary)] text-[var(--text-secondary)] hover:bg-[var(--hover-bg)] transition-colors"
          >
            翻译源
          </button>
        )}
      </div>

      {/* ── 关键指标（累计 2 + 近期 3）：五卡一行自适应，窄窗折两行 ── */}
      {statsLoading ? (
        <div className="grid grid-cols-5 max-[560px]:grid-cols-2 gap-2.5">
          {[1, 2, 3, 4, 5].map((i) => (
            <div key={i} className="skeleton h-[64px] rounded-xl" />
          ))}
        </div>
      ) : stats ? (
        <div className="grid grid-cols-5 max-[560px]:grid-cols-2 gap-2.5">
          <StatCard label="累计翻译" value={formatBigNum(stats.total_records)} unit="次" />
          <StatCard label="累计字符" value={formatBigNum(stats.total_chars)} unit="字符" />
          <StatCard label="最近 24h" value={String(stats.last_24h)} unit="次" />
          <StatCard label="近 7 天" value={String(stats.last_7_days)} unit="次" />
          <StatCard label="近 30 天" value={String(stats.last_30_days)} unit="次" />
        </div>
      ) : (
        <div className="macos-card px-4 py-3">
          <p className="text-[12.5px] text-[var(--text-secondary)]">统计数据暂不可用</p>
        </div>
      )}

      {/* ── 趋势（7 天 / 30 天 / 自定义区间档位）── */}
      {stats && <TrendCard daily30={stats.daily} />}

      {/* ── 翻译源使用分布（recharts 横向条形图）── */}
      {stats && Object.keys(stats.by_provider).length > 0 && (
        <div className="macos-card p-3.5 space-y-1">
          <div className="flex items-center justify-between">
            <p className="text-[12px] font-semibold text-[var(--text-secondary)] tracking-wide">
              翻译源分布
            </p>
            <p className="text-[12px] text-[var(--text-tertiary)] tabular-nums">
              {Object.keys(stats.by_provider).length} 个来源
            </p>
          </div>
          <ProviderChart byProvider={stats.by_provider} />
        </div>
      )}
    </div>
  );
}

// ──────────── 趋势卡（时间范围档位）────────────

type TrendMode = "d7" | "d30" | "custom";

/**
 * 趋势卡：近 7 天 / 近 30 天 / 自定义区间三个档位。
 *
 * 7 天与 30 天共用一次 IPC 拉回的 30 天逐日序列（7 天档前端切片）；
 * 自定义档位按所选日期区间向后端单独请求。此前图表写死「近 7 天」，
 * 更长时间尺度的使用趋势无处可看。
 */
const TREND_MODES: Array<[TrendMode, string]> = [
  ["d7", "近 7 天"],
  ["d30", "近 30 天"],
  ["custom", "自定义"],
];

function TrendCard({ daily30 }: { daily30: StatsResult["daily"] }) {
  const [mode, setMode] = useState<TrendMode>("d7");
  const [from, setFrom] = useState("");
  const [to, setTo] = useState("");
  const [customDaily, setCustomDaily] = useState<StatsResult["daily"] | null>(null);
  const [customError, setCustomError] = useState<string | null>(null);

  useEffect(() => {
    if (mode !== "custom") return;
    // 首次进入自定义档位：默认最近 14 天，给用户一个可直接改动的起点
    if (!from && !to) {
      const fmt = (d: Date) =>
        `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
      const today = new Date();
      const start = new Date(today);
      start.setDate(today.getDate() - 13);
      setFrom(fmt(start));
      setTo(fmt(today));
      return;
    }
    if (!from || !to) return;
    const start = new Date(`${from}T00:00:00`).getTime();
    const end = new Date(`${to}T00:00:00`).getTime();
    if (Number.isNaN(start) || Number.isNaN(end)) return;
    if (end < start) {
      setCustomError("结束日期不能早于开始日期");
      setCustomDaily(null);
      return;
    }
    let cancelled = false;
    setCustomError(null);
    // 先清掉上一份区间数据：否则新请求在途时标题已是新区间、图表仍是
    // 旧区间的数据，短暂「文不对图」（清空后走下方加载占位）
    setCustomDaily(null);
    getStatsRange(start, end)
      .then((r) => {
        if (!cancelled) setCustomDaily(r.daily);
      })
      .catch((err: unknown) => {
        if (cancelled) return;
        // 后端对超长区间给出的是可直接行动的提示（"最多 90 天"），
        // 透出真实原因而不是一句通用失败
        const detail =
          typeof err === "object" && err !== null && "message" in err
            ? String((err as { message?: string }).message)
            : String(err);
        setCustomError(detail);
      });
    return () => {
      cancelled = true;
    };
  }, [mode, from, to]);

  const handleModeKeyDown = (e: React.KeyboardEvent<HTMLButtonElement>, m: TrendMode) => {
    const next = nextInGroup(TREND_MODES.map(([id]) => id), m, e.key);
    if (next === null) return;
    e.preventDefault();
    setMode(next);
    document.getElementById(`trend-tab-${next}`)?.focus();
  };

  const daily =
    mode === "d7" ? daily30.slice(-7) : mode === "d30" ? daily30 : customDaily ?? [];
  const title =
    mode === "d7" ? "近 7 天趋势" : mode === "d30" ? "近 30 天趋势" : from && to ? `${from} ~ ${to}` : "自定义区间";

  return (
    <div className="macos-card p-3.5 space-y-2">
      <div className="flex items-center justify-between gap-2">
        <p className="text-[12px] font-semibold text-[var(--text-secondary)] tracking-wide truncate">
          {title}
        </p>
        <div
          className="inline-flex rounded-lg bg-[var(--surface-tertiary)] dark:bg-[var(--surface-secondary)] p-0.5 gap-0.5 shrink-0"
          role="tablist"
          aria-label="统计时间范围"
        >
          {TREND_MODES.map(([m, label]) => (
            <button
              key={m}
              id={`trend-tab-${m}`}
              type="button"
              role="tab"
              aria-selected={mode === m}
              aria-controls="trend-panel"
              tabIndex={mode === m ? 0 : -1}
              onClick={() => setMode(m)}
              onKeyDown={(e) => handleModeKeyDown(e, m)}
              className={[
                "px-2.5 py-1 text-[12px] font-medium rounded-md transition-colors duration-150",
                mode === m
                  ? "bg-[var(--surface-primary)] dark:bg-[var(--surface-tertiary)] text-[var(--text-primary)] shadow-sm"
                  : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]",
              ].join(" ")}
            >
              {label}
            </button>
          ))}
        </div>
      </div>

      <div id="trend-panel" role="tabpanel" aria-labelledby={`trend-tab-${mode}`}>
      {mode === "custom" && (
        <div className="flex items-center gap-2">
          <input
            type="date"
            value={from}
            onChange={(e) => setFrom(e.target.value)}
            aria-label="开始日期"
            className="input-field text-[12px] py-1"
          />
          <span className="text-[12px] text-[var(--text-tertiary)]">至</span>
          <input
            type="date"
            value={to}
            onChange={(e) => setTo(e.target.value)}
            aria-label="结束日期"
            className="input-field text-[12px] py-1"
          />
        </div>
      )}

      {/* customError 只属于自定义档：一次区间选错（倒挂/超上限）不该
          把切回 7/30 天档的图表也顶掉——那两个档位的数据源与其无关 */}
      {mode === "custom" && customError ? (
        <p className="text-[12px] text-[var(--text-secondary)] py-6 text-center">{customError}</p>
      ) : daily.length === 0 ? (
        <p className="text-[12px] text-[var(--text-secondary)] py-6 text-center">统计数据加载中…</p>
      ) : (
        <TrendChart daily={daily} />
      )}
      </div>
    </div>
  );
}

// ──────────── 未配置提示横幅 ────────────

/**
 * 历史记录上限行：越界输入会被钳制，但静默改值会让用户疑惑「我填的
 * 5000 怎么变成了 1000」—— 钳制发生时给出一行说明。
 * 即时生效：编辑光标离开输入框（blur）且值确实变化时才提交，
 * 输入过程中不触发任何持久化。
 */
function HistoryLimitRow({
  value,
  onApply,
}: {
  value: number;
  onApply: (v: number) => void;
}) {
  const [clamped, setClamped] = useState(false);
  // blur 提交的对照基准：只在本轮输入与持久值不同时才发请求
  const [editValue, setEditValue] = useState<string | null>(null);

  const display = editValue ?? String(value);

  return (
    <SettingsRow
      label="历史记录上限"
      htmlFor="setting-history-limit"
      hint={clamped ? "超出 50–1000 范围，已自动调整" : "50–1000 条"}
    >
      <input
        id="setting-history-limit"
        type="number"
        min={50}
        max={1000}
        value={display}
        onChange={(e) => {
          // 清空或非法输入回退默认 200；越界值钳制到有效区间
          const raw = e.target.value;
          const n = parseInt(raw) || 200;
          const clampedValue = Math.min(1000, Math.max(50, n));
          setClamped(n !== clampedValue);
          setEditValue(String(clampedValue));
        }}
        onBlur={() => {
          if (editValue !== null && editValue !== String(value)) {
            onApply(parseInt(editValue) || 200);
          }
          setEditValue(null);
        }}
        onKeyDown={(e) => {
          // Enter 等价于离开输入框
          if (e.key === "Enter") (e.target as HTMLInputElement).blur();
        }}
        className="input-field w-24 text-center"
      />
    </SettingsRow>
  );
}

/**
 * 跳过首次向导的兜底提示（计划第 5 节的后续路径）：
 * 所有需要密钥的翻译源都未配置时，明确告诉用户当前在用 Google 兜底，
 * 并给出直达「翻译源」Tab 的入口 —— 不催促、不阻塞，但入口必须显眼。
 */
function UnconfiguredBanner({
  providerStatus,
  onNavigate,
}: {
  providerStatus: Record<string, ProviderStatus>;
  onNavigate: () => void;
}) {
  const statuses = Object.values(providerStatus);
  if (statuses.length === 0) return null; // 状态未就绪时不显示

  const anyConfigured = statuses.some((p) => p.requires_api_key && p.is_available);
  if (anyConfigured) return null;

  return (
    <div className="macos-card p-3.5 flex items-center justify-between gap-3 border-[var(--system-blue)]/30">
      <div className="flex items-start gap-2.5 min-w-0">
        <svg className="w-4 h-4 text-[var(--system-blue)] shrink-0 mt-0.5" viewBox="0 0 16 16" fill="none">
          <circle cx="8" cy="8" r="6" stroke="currentColor" strokeWidth="1.4" />
          <path d="M8 5v3.5M8 10.5v.01" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" />
        </svg>
        <div className="min-w-0">
          <p className="text-[12.5px] font-medium text-[var(--text-primary)]">
            还没有配置翻译源密钥
          </p>
          <p className="text-[12px] text-[var(--text-secondary)] mt-0.5 leading-snug">
            当前使用免配置的 Google 兜底源。配置一个密钥可获得更佳的翻译质量与更高的免费额度。
          </p>
        </div>
      </div>
      <button
        onClick={onNavigate}
        className="shrink-0 text-[12px] font-medium px-3 py-1.5 rounded-lg bg-[var(--accent-fill)] text-white hover:bg-[var(--accent-fill-hover)] active:scale-95 transition-all"
      >
        前往配置
      </button>
    </div>
  );
}

// ──────────── 运行状态面板 ────────────

const COMPONENT_LABELS: Record<"clipboard" | "network" | "popup" | "storage", string> = {
  clipboard: "剪贴板监控",
  network: "翻译服务",
  popup: "翻译浮窗",
  storage: "本地存储",
};

/** 组件状态 → 展示文案与色调（UI 不推测状态，只转译 Runtime 层给出的结论） */
function componentStateLabel(state: string): { text: string; tone: "ok" | "warn" | "muted" } {
  switch (state) {
    case "healthy":
      return { text: "正常", tone: "ok" };
    case "recovering":
      return { text: "正在恢复", tone: "warn" };
    case "degraded":
      return { text: "异常，自动处理中", tone: "warn" };
    case "disabled":
      return { text: "已停用", tone: "muted" };
    default:
      return { text: state, tone: "muted" };
  }
}

const RUNTIME_TONE_CLASS: Record<string, string> = {
  ok: "text-[var(--status-success-text)]",
  warn: "text-[var(--status-warning-text)]",
  muted: "text-[var(--text-secondary)]",
};

function formatUptime(ms: number): string {
  const minutes = Math.floor(ms / 60_000);
  if (minutes < 1) return "刚刚";
  if (minutes < 60) return `${minutes} 分钟`;
  return `${(minutes / 60).toFixed(1)} 小时`;
}

function RuntimeStatusSection({
  snapshot,
  diag,
}: {
  snapshot: RuntimeStatusSnapshot | null;
  diag: RuntimeDiagnostics | null;
}) {
  const overall = snapshot
    ? snapshot.overall === "healthy"
      ? { text: "正常运行", tone: "ok" as const }
      : snapshot.overall === "recovering"
        ? { text: "正在恢复", tone: "warn" as const }
        : { text: "部分功能异常", tone: "warn" as const }
    : null;

  return (
    <SettingsSection label="运行状态">
      {/* 总体状态 + 诊断摘要 */}
      <div className="px-4 py-3 flex items-center justify-between gap-4">
        <div className="flex-1 min-w-0">
          <p className="text-[13px] font-medium text-[var(--text-primary)]">QuickTranslate</p>
          {diag && (
            <p className="text-[12px] text-[var(--text-secondary)] mt-0.5 tabular-nums leading-snug">
              已运行 {formatUptime(diag.uptime_ms)} · 翻译成功 {diag.translation_success_count} 次
              {diag.translation_failure_count > 0 && `（失败 ${diag.translation_failure_count}）`}
              {diag.fallback_count > 0 && ` · 兜底切换 ${diag.fallback_count} 次`}
              {diag.echo_count > 0 && ` · 回声拦截 ${diag.echo_count} 次`}
              {diag.clipboard_filtered_count > 0 && ` · 敏感拦截 ${diag.clipboard_filtered_count} 次`}
              {diag.persistence_dropped_count > 0 && ` · 落盘丢弃 ${diag.persistence_dropped_count} 条`}
              {diag.clipboard_restart_count > 0 && ` · 剪贴板自愈 ${diag.clipboard_restart_count} 次`}
            </p>
          )}
        </div>
        {overall && (
          <span
            className={["text-[12px] font-medium shrink-0", RUNTIME_TONE_CLASS[overall.tone]].join(" ")}
          >
            ● {overall.text}
          </span>
        )}
      </div>
      {/* 各组件状态 */}
      {snapshot &&
        (["clipboard", "network", "popup", "storage"] as const).map((key) => {
          const comp = snapshot[key];
          const label = componentStateLabel(comp.state);
          const isDisabled = comp.state === "disabled";
          return (
            <div
              key={key}
              className="px-4 py-2.5 flex items-center justify-between gap-4 border-t border-[var(--border-secondary)]"
            >
              <p
                className={[
                  "text-[12.5px]",
                  isDisabled ? "text-[var(--text-secondary)]" : "text-[var(--text-primary)]",
                ].join(" ")}
              >
                {COMPONENT_LABELS[key]}
              </p>
              <span
                className={["text-[12px] font-medium shrink-0", RUNTIME_TONE_CLASS[label.tone]].join(" ")}
              >
                {label.text}
                {comp.state !== "healthy" && comp.state !== "disabled" && comp.last_error_code
                  ? `（${comp.last_error_code}）`
                  : ""}
              </span>
            </div>
          );
        })}
    </SettingsSection>
  );
}

function StatCard({ label, value, unit }: { label: string; value: string; unit: string }) {
  return (
    <div className="macos-card p-3.5">
      <p className="text-[12px] font-medium text-[var(--text-secondary)] tracking-wide">{label}</p>
      <p className="text-[22px] font-semibold text-[var(--text-primary)] mt-0.5 tabular-nums leading-none" style={{ fontFamily: "var(--font-display)", letterSpacing: "-0.02em" }}>
        {value}
        <span className="text-[12px] font-normal text-[var(--text-secondary)] ml-1">{unit}</span>
      </p>
    </div>
  );
}

function formatBigNum(n: number): string {
  if (n >= 1_000_000) return (n / 1_000_000).toFixed(1) + "M";
  if (n >= 1_000) return (n / 1_000).toFixed(1) + "K";
  return String(n);
}

// ──────────── 翻译源 Tab ────────────

function ProviderTab({
  draft,
  onChange,
  onTest,
  onClearCredentials,
  testingId,
  testResults,
  maskedCredentials,
  providerStatus,
  credentialResetNonces,
}: {
  draft: AppConfig;
  onChange: <K extends keyof AppConfig>(key: K, value: AppConfig[K]) => void;
  onTest: (id: string) => void;
  onClearCredentials: (providerId: string) => void;
  testingId: string | null;
  testResults: Record<string, TestConnectionResult>;
  maskedCredentials: Record<string, boolean>;
  providerStatus: Record<string, ProviderStatus>;
  credentialResetNonces: Record<string, number>;
}) {
  return (
    <div className="space-y-3">
      {/* 默认翻译源 */}
      <SettingsRow label="默认翻译源" hint="托盘菜单可快速切换" htmlFor="setting-default-provider">
        <select
          id="setting-default-provider"
          value={draft.provider}
          onChange={(e) => onChange("provider", e.target.value as AppConfig["provider"])}
          className="input-field w-40"
        >
          {PROVIDERS.map((p) => (
            <option key={p.id} value={p.id}>
              {p.name}
            </option>
          ))}
        </select>
      </SettingsRow>

      <div className="h-px bg-[var(--border-secondary)]" />

      <p className="text-[12px] text-[var(--text-secondary)] -mb-1">
        凭证配置（AES-256 本地加密存储）
      </p>

      {PROVIDERS.filter((p) => p.requiresApiKey).map((provider) => (
        <ProviderCard
          key={provider.id}
          provider={provider}
          draft={draft}
          onChange={onChange}
          onTest={() => onTest(provider.id)}
          onClearCredentials={() => onClearCredentials(provider.id)}
          isTesting={testingId === provider.id}
          testResult={testResults[provider.id]}
          maskedCredentials={maskedCredentials}
          runtimeStatus={providerStatus[provider.id]}
          resetNonce={credentialResetNonces[provider.id] ?? 0}
        />
      ))}

      {/* Google 无需配置 */}
      <div className="macos-card p-3.5">
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-2">
            <span className="text-sm font-medium">Google Translate</span>
            <span className="text-[12px] bg-[var(--surface-tertiary)] text-[var(--text-secondary)] px-1.5 py-0.5 rounded-full font-medium">
              无需配置
            </span>
          </div>
          <span className="text-[12px] text-[var(--status-success-text)] flex items-center gap-1">
            <svg className="w-3.5 h-3.5" viewBox="0 0 16 16" fill="none">
              <path d="M3 8.5l3.5 3.5 6.5-7" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
            </svg>
            始终可用
          </span>
        </div>
        <p className="text-[12px] text-[var(--text-secondary)] mt-1">用于 Fallback 兜底，无需任何配置</p>
      </div>
    </div>
  );
}

// ── 运行时状态展示：词表与色调映射见 lib/providerState.ts ──

/**
 * 单个凭证字段：输入纯本地，显式保存（Enter / 「保存」）才提交。
 *
 * 不逐键持久化：凭证是长随机串，每键一次 IPC + 一次 AES 加密写库纯属
 * 浪费，且中途的半截密钥会触发后端用不完整凭证重建 provider 实例。
 * 留空或取消不提交 —— 「留空 = 保持已配置值不变」的语义由后端掩码过滤
 * 与本组件共同保证。
 */
export function CredentialField({
  field,
  value,
  configured,
  onCommit,
  resetNonce = 0,
}: {
  field: (typeof PROVIDERS)[number]["credentialFields"][number];
  value: string;
  configured: boolean;
  onCommit: (v: string) => void;
  /** 外部显式清空该凭证（如清除已存密钥）时递增，用于丢弃未提交草稿 */
  resetNonce?: number;
}) {
  const [editValue, setEditValue] = useState<string | null>(null);
  useEffect(() => {
    if (resetNonce > 0) {
      setEditValue(null);
      setReveal(false);
    }
  }, [resetNonce]);
  // 密钥核对：password 框看不到已粘贴内容，「显示/隐藏」切换解决只能靠
  // 测试按钮盲验的问题。
  //
  // 提交必须显式：Enter 或「保存」才落库，Esc 或「取消」丢弃草稿，失焦
  // 只保留草稿不提交。旧实现靠 blur 提交 + mousedown preventDefault 保住
  // 焦点，键盘用户 Tab 到切换按钮按空格时焦点已经离开输入框，半截密钥
  // 会被当作完整凭证提交；失焦即提交也让用户没有反悔的机会。
  const [reveal, setReveal] = useState(false);
  const isSecret = field.type === "password";
  const trimmedDraft = editValue?.trim() ?? "";
  const canSave = trimmedDraft.length > 0;

  const commit = () => {
    if (!canSave) return;
    onCommit(trimmedDraft);
    setEditValue(null);
  };
  const cancel = () => setEditValue(null);

  return (
    <div>
      <label
        htmlFor={`setting-${field.key}`}
        className="text-[12px] font-medium text-[var(--text-secondary)] mb-1 block cursor-pointer">
        {field.label}
      </label>
      <div className="relative">
        <input
          id={`setting-${field.key}`}
          type={isSecret && !reveal ? "password" : "text"}
          value={editValue ?? ""}
          onChange={(e) => setEditValue(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              commit();
            } else if (e.key === "Escape") {
              e.preventDefault();
              cancel();
            }
          }}
          placeholder={
            configured
              ? "已配置（留空保持不变，输入新值覆盖）"
              : field.placeholder
          }
          className={[
            "input-field w-full font-mono text-xs",
            isSecret ? "pr-9" : "",
          ].join(" ")}
          autoComplete="off"
          spellCheck={false}
        />
        {isSecret && (
          <button
            type="button"
            aria-label={reveal ? "隐藏密钥" : "显示密钥"}
            aria-pressed={reveal}
            aria-controls={`setting-${field.key}`}
            onClick={() => setReveal((v) => !v)}
            className="absolute right-2 top-1/2 -translate-y-1/2 text-[var(--text-tertiary)] hover:text-[var(--text-secondary)] transition-colors"
          >
            {reveal ? (
              <svg className="w-3.5 h-3.5" viewBox="0 0 16 16" fill="none" aria-hidden="true">
                <path
                  d="M2.5 2.5l11 11M6.6 6.7a2 2 0 002.8 2.8M4.4 4.5C2.9 5.7 1.5 8 1.5 8s2.5 4.5 6.5 4.5c1 0 1.9-.3 2.7-.7m1.6-1.2C13.7 9.6 14.5 8 14.5 8S12 3.5 8 3.5c-.7 0-1.4.1-2 .3"
                  stroke="currentColor"
                  strokeWidth="1.3"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                />
              </svg>
            ) : (
              <svg className="w-3.5 h-3.5" viewBox="0 0 16 16" fill="none" aria-hidden="true">
                <path
                  d="M1.5 8s2.5-4.5 6.5-4.5S14.5 8 14.5 8 12 12.5 8 12.5 1.5 8 1.5 8z"
                  stroke="currentColor"
                  strokeWidth="1.3"
                  strokeLinejoin="round"
                />
                <circle cx="8" cy="8" r="2" stroke="currentColor" strokeWidth="1.3" />
              </svg>
            )}
          </button>
        )}
      </div>
      {editValue !== null && (
        <div className="mt-1.5 flex items-center justify-end gap-2">
          <button
            type="button"
            onClick={cancel}
            className="text-[12px] px-2.5 py-1 rounded-md border border-[var(--border-primary)] text-[var(--text-secondary)] hover:bg-[var(--hover-bg)] transition-colors"
          >
            取消
          </button>
          <button
            type="button"
            onClick={commit}
            disabled={!canSave}
            className="text-[12px] px-2.5 py-1 rounded-md bg-[var(--accent-fill)] text-white font-medium hover:bg-[var(--accent-fill-hover)] disabled:opacity-50 disabled:cursor-not-allowed transition-colors"
          >
            保存
          </button>
        </div>
      )}
    </div>
  );
}

function ProviderCard({
  provider,
  draft,
  onChange,
  onTest,
  onClearCredentials,
  isTesting,
  testResult,
  maskedCredentials,
  runtimeStatus,
  resetNonce,
}: {
  provider: (typeof PROVIDERS)[number];
  draft: AppConfig;
  onChange: <K extends keyof AppConfig>(key: K, value: AppConfig[K]) => void;
  onTest: () => void;
  onClearCredentials: () => void;
  isTesting: boolean;
  testResult?: TestConnectionResult;
  maskedCredentials: Record<string, boolean>;
  runtimeStatus?: ProviderStatus;
  resetNonce: number;
}) {
  const [expanded, setExpanded] = useState(false);
  // 后端存有任一凭证（含只存了半套的残留）就允许一键清除整套
  const hasSavedCredentials = provider.credentialFields.some(
    (f) => !!maskedCredentials[f.key]
  );
  // 已配置 = 后端有记录（masked 非空）或本次输入框有值
  const hasCredentials = provider.credentialFields.every(
    (f) =>
      !!maskedCredentials[f.key] ||
      !!((draft as unknown as Record<string, string>)[f.key]?.trim())
  );

  return (
    <div className="macos-card overflow-hidden">
      {/* 折叠头 */}
      <button
        type="button"
        id={`provider-header-${provider.id}`}
        aria-expanded={expanded}
        aria-controls={`provider-panel-${provider.id}`}
        onClick={() => setExpanded((e) => !e)}
        className="w-full px-4 py-3 flex items-center justify-between hover:bg-[var(--hover-bg)] transition-colors text-left"
      >
        <div className="flex items-center gap-2.5">
          <span className="text-[13px] font-medium text-[var(--text-primary)]">{provider.name}</span>
          <span
            className="text-[12px] text-white px-1.5 py-px rounded-full font-semibold"
            style={{ backgroundColor: provider.badgeFill }}
          >
            {provider.badge}
          </span>
          {testResult === undefined &&
            (() => {
              const label = providerStateLabel(runtimeStatus, hasCredentials);
              if (!label) return null;
              return (
                <span className={["text-[12px] font-medium", STATE_TONE_CLASS[label.tone]].join(" ")}>
                  {label.text}
                </span>
              );
            })()}
          {testResult !== undefined &&
            (() => {
              const badge = testResultBadge(testResult);
              return (
                <span
                  title={badge.title}
                  className={["text-[12px] font-medium flex items-center gap-0.5", STATE_TONE_CLASS[badge.tone]].join(" ")}
                >
                  {testResult === "ok" && (
                    <svg className="w-3 h-3" viewBox="0 0 16 16" fill="none">
                      <path d="M3 8.5l3.5 3.5 6.5-7" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
                    </svg>
                  )}
                  {badge.text}
                </span>
              );
            })()}
        </div>
        <div className="flex items-center gap-2.5">
          <span className="text-[12px] text-[var(--text-secondary)]">{provider.freeQuota}</span>
          <svg
            className={["w-3.5 h-3.5 text-[var(--text-tertiary)] transition-transform duration-200", expanded ? "rotate-180" : ""].join(" ")}
            viewBox="0 0 16 16"
            fill="none"
          >
            <path d="M4 6l4 4 4-4" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" />
          </svg>
        </div>
      </button>

      {/* 展开内容 */}
      {expanded && (
        <div
          id={`provider-panel-${provider.id}`}
          role="region"
          aria-labelledby={`provider-header-${provider.id}`}
          className="border-t border-[var(--border-secondary)] px-4 py-3.5 space-y-3 bg-[var(--surface-secondary)]/50"
        >
          {/* 配置步骤 */}
          {provider.setupSteps.length > 0 && (
            <div className="bg-[var(--surface-tertiary)] rounded-lg p-3 space-y-1.5 border border-[var(--border-secondary)]">
              <p className="text-[12px] font-semibold text-[var(--text-secondary)] flex items-center gap-1">
                <svg className="w-3 h-3" viewBox="0 0 16 16" fill="none">
                  <rect x="2" y="2" width="12" height="12" rx="2" stroke="currentColor" strokeWidth="1.3" />
                  <path d="M5 8h6M5 5.5h4" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" />
                </svg>
                获取步骤
              </p>
              {provider.setupSteps.map((s, i) => (
                <p key={i} className="text-[12px] text-[var(--text-secondary)] flex gap-1.5 leading-relaxed">
                  <span className="text-[var(--link-text)] font-bold shrink-0 mt-0.5">{i + 1}.</span>
                  {s}
                </p>
              ))}
              {provider.setupUrl && (
                <button
                  type="button"
                  onClick={() => openUrl(provider.setupUrl).catch(console.error)}
                  className="text-[12px] text-[var(--link-text)] hover:underline inline-flex items-center gap-0.5 mt-0.5 font-medium"
                >
                  前往控制台
                  <svg className="w-3 h-3" viewBox="0 0 12 12" fill="none">
                    <path d="M4 2H2v8h8V8M6 2h4v4M8 2L4 6" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" />
                  </svg>
                </button>
              )}
            </div>
          )}

          {/* 凭证输入 —— 输入纯本地，Enter 或「保存」才提交；
              留空不提交（留空 = 保持不变），清除已存密钥走下方专用入口 */}
          {provider.credentialFields.map((field) => (
            <CredentialField
              key={field.key}
              field={field}
              value={((draft as unknown) as Record<string, string>)[field.key] ?? ""}
              configured={!!maskedCredentials[field.key]}
              resetNonce={resetNonce}
              onCommit={(v) => onChange(field.key as keyof AppConfig, v as AppConfig[keyof AppConfig])}
            />
          ))}

          {/* 测试按钮 */}
          <div className="flex items-center gap-2.5 flex-wrap">
            <button
              onClick={onTest}
              disabled={isTesting || !hasCredentials}
              className="text-[12.5px] font-medium px-3.5 py-1.5 rounded-lg border border-[var(--border-primary)] hover:bg-[var(--hover-bg)] disabled:opacity-40 disabled:cursor-not-allowed transition-colors text-[var(--text-primary)] flex items-center gap-1.5"
            >
              {isTesting ? (
                <>
                  <div className="w-3.5 h-3.5 border border-current border-t-transparent rounded-full animate-spin" />
                  测试中…
                </>
              ) : (
                <>
                  <svg className="w-3.5 h-3.5" viewBox="0 0 16 16" fill="none">
                    <path d="M13 3L3 8l10 5M13 3l-3 5H3" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" strokeLinejoin="round" />
                  </svg>
                  测试连接
                </>
              )}
            </button>
            {/* 配额影响如实告知（QT-005）：DeepL 走用量接口零配额，
                其余翻译源是真实测试翻译，必须让用户知道再点 */}
            {hasCredentials && provider.validationNote && (
              <span className="text-[12px] text-[var(--text-tertiary)]">
                {provider.validationNote}
              </span>
            )}
            {hasSavedCredentials && (
              <button
                type="button"
                data-testid={`clear-credentials-${provider.id}`}
                onClick={onClearCredentials}
                className="ml-auto min-h-6 text-[12px] font-medium px-2.5 py-1 rounded-md border border-[var(--border-primary)] text-[var(--status-danger-text)] hover:bg-[var(--hover-bg)] transition-colors"
              >
                清除已存密钥
              </button>
            )}
          </div>
        </div>
      )}
    </div>
  );
}

// ──────────── 通用子组件 ────────────

/**
 * 一行全局快捷键：展示配置值、实际生效值与注册错误；点「修改」进入录制。
 *
 * 录制用 window 的捕获阶段监听而不是按钮 onKeyDown：macOS 的 WKWebView
 * 点击按钮不保证给焦点，依赖焦点会时灵时不灵。录制期间拦下所有按键
 * （preventDefault + stopPropagation），不触发页面内其它快捷键。
 */
function HotkeyRow({
  status,
  onApply,
}: {
  status: HotkeyStatus;
  onApply: (key: keyof AppConfig, accelerator: string) => Promise<void>;
}) {
  const [recording, setRecording] = useState(false);
  const [hint, setHint] = useState<string | null>(null);
  const isMac = useMemo(() => isMacPlatform(), []);
  const configKey = HOTKEY_CONFIG_KEYS[status.action];

  useEffect(() => {
    if (!recording || !configKey) return;
    const onKeyDown = (event: KeyboardEvent) => {
      event.preventDefault();
      event.stopPropagation();
      if (event.key === "Escape") {
        setRecording(false);
        setHint(null);
        return;
      }
      const noModifier =
        !event.ctrlKey && !event.metaKey && !event.altKey && !event.shiftKey;
      if ((event.key === "Backspace" || event.key === "Delete") && noModifier) {
        setRecording(false);
        setHint(null);
        void onApply(configKey, "");
        return;
      }
      const accelerator = acceleratorFromKeyEvent(event);
      if (!accelerator) {
        setHint("需要 Ctrl/⌘、Alt 等修饰键与一个普通键组合");
        return;
      }
      setRecording(false);
      setHint(null);
      void onApply(configKey, accelerator);
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [recording, configKey, onApply]);

  if (!configKey) return null;

  const display = status.configured
    ? formatAccelerator(status.configured, isMac)
    : "未设置";
  const stateText = status.error
    ? `注册失败：${status.error}`
    : status.configured === ""
      ? "已禁用"
      : status.active === status.configured
        ? "已注册"
        : status.active
          ? `当前仍生效：${formatAccelerator(status.active, isMac)}（新值未生效）`
          : "未注册（可能已被其他应用占用）";

  return (
    <div className="flex items-start justify-between gap-3 px-3 py-2.5">
      <div className="min-w-0">
        <div className="text-[13px] text-[var(--text-primary)]">{status.label}</div>
        <div
          role="status"
          aria-live="polite"
          className={[
            "text-[12px] mt-0.5 leading-relaxed",
            status.error ? "text-[var(--status-danger-text)]" : "text-[var(--text-tertiary)]",
          ].join(" ")}
        >
          {recording ? "请按下组合键…（Esc 取消，Backspace 清除）" : stateText}
        </div>
        {hint && (
          <div role="alert" className="text-[12px] mt-0.5 text-[var(--status-warning-text)]">
            {hint}
          </div>
        )}
      </div>
      <div className="flex items-center gap-2 shrink-0">
        <kbd className="px-2 py-1 rounded-md bg-[var(--surface-secondary)] border border-[var(--border-primary)] text-[12px] font-mono text-[var(--text-secondary)]">
          {display}
        </kbd>
        <button
          type="button"
          onClick={() => {
            setHint(null);
            setRecording((v) => !v);
          }}
          className="text-[12px] font-medium px-3 py-1 rounded-lg border border-[var(--border-primary)] hover:bg-[var(--hover-bg)] transition-colors text-[var(--text-primary)]"
        >
          {recording ? "取消" : "修改"}
        </button>
      </div>
    </div>
  );
}

function SettingsSection({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="space-y-2">
      <p className="text-[12px] font-semibold text-[var(--text-secondary)] tracking-wide px-1">
        {label}
      </p>
      <div className="macos-card divide-y divide-[var(--border-secondary)] overflow-hidden">
        {children}
      </div>
    </div>
  );
}

/**
 * 清空翻译缓存操作行：确认对话框的触发入口。
 * 执行与反馈在父组件（handleClearCacheConfirm），本行只负责发起。
 */
function ClearCacheRow({ onClear, busy }: { onClear: () => void; busy: boolean }) {
  return (
    <SettingsRow
      label="清空翻译缓存"
      hint="删除全部离线缓存（含原文与译文）；历史记录不受影响"
    >
      <button
        type="button"
        onClick={onClear}
        disabled={busy}
        className="px-3 py-1.5 rounded-lg text-[12px] font-medium border border-[var(--border-secondary)] text-[var(--text-primary)] hover:bg-[var(--surface-secondary)] transition-colors active:scale-95 disabled:opacity-50 disabled:pointer-events-none"
      >
        清空
      </button>
    </SettingsRow>
  );
}

