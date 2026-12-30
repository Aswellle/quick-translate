// src/windows/popup/TrafficLights.tsx
// macOS 风格红绿灯控件（浮窗左上角）
//
// 语义针对无边框置顶浮窗做了适配：popup 是 decorations(false) + skip_taskbar(true)，
// 没有任务栏入口，真正 minimize() 会让窗口消失且无处可点回。因此：
//   🔴 关闭    🟡 折叠成紧凑条（再点展开）    🟢 标准宽 / 阅读宽 切换

interface TrafficLightsProps {
  onClose: () => void;
  onToggleCollapse: () => void;
  onToggleWide: () => void;
  collapsed: boolean;
  wide: boolean;
  /** 浮窗已转为可交互态：关闭 tooltip 才提 Esc/空格（被动态收不到键盘） */
  activated: boolean;
}

export function TrafficLights({
  onClose,
  onToggleCollapse,
  onToggleWide,
  collapsed,
  wide,
  activated,
}: TrafficLightsProps) {
  return (
    // group：hover 任意一个按钮时统一显出所有字形，与 macOS 行为一致
    // data-no-drag：阻止 PopupWindow 的 mousedown 拖拽逻辑吞掉点击
    <div className="traffic-lights group" data-no-drag>
      <TrafficLight
        variant="close"
        label="关闭"
        title={activated ? "关闭 (Esc / 空格)" : "关闭"}
        onClick={onClose}
        glyph={
          <path
            d="M3.4 3.4l5.2 5.2M8.6 3.4L3.4 8.6"
            stroke="currentColor"
            strokeWidth="1.5"
            strokeLinecap="round"
          />
        }
      />
      <TrafficLight
        variant="collapse"
        // 固定动作名称 + aria-expanded 完整表达「做什么 / 现在是否展开」。
        // 不让 aria-label 随状态翻转（"展开"↔"折叠"），否则读屏会播报
        // 「展开，已展开」这种自相矛盾的组合；title 仅作视觉 tooltip 提示当前点击动作。
        label="折叠/展开"
        title={collapsed ? "展开" : "折叠"}
        onClick={onToggleCollapse}
        ariaExpanded={!collapsed}
        glyph={
          collapsed ? (
            <path
              d="M3.2 6h5.6M6 3.2v5.6"
              stroke="currentColor"
              strokeWidth="1.5"
              strokeLinecap="round"
            />
          ) : (
            <path
              d="M3.2 6h5.6"
              stroke="currentColor"
              strokeWidth="1.5"
              strokeLinecap="round"
            />
          )
        }
      />
      <TrafficLight
        variant="wide"
        // 固定动作名称「切换阅读宽度」+ aria-pressed 表达当前是否处于阅读宽。
        // 不用档位名 `wide ? "标准宽度" : "阅读宽度"` 作 aria-label：按下态
        // （aria-pressed=true）若配「标准宽度」，读出来是「标准宽度，已按下」，
        // 用户无法分辨这是当前档位还是点下去的目标档位。视觉 tooltip 仍提示下一档位。
        label="切换阅读宽度"
        title={wide ? "标准宽度" : "阅读宽度"}
        onClick={onToggleWide}
        disabled={collapsed}
        ariaPressed={wide}
        glyph={
          wide ? (
            <path
              d="M7.6 4.4h-3v3M4.4 7.6l3.2-3.2"
              stroke="currentColor"
              strokeWidth="1.4"
              strokeLinecap="round"
              strokeLinejoin="round"
            />
          ) : (
            <path
              d="M4.4 7.6V4.4h3.2M4.4 4.4l3.2 3.2"
              stroke="currentColor"
              strokeWidth="1.4"
              strokeLinecap="round"
              strokeLinejoin="round"
            />
          )
        }
      />
    </div>
  );
}

function TrafficLight({
  variant,
  label,
  title,
  onClick,
  glyph,
  disabled = false,
  ariaExpanded,
  ariaPressed,
}: {
  variant: "close" | "collapse" | "wide";
  /** 固定动作描述（aria-label），不随当前状态翻转 */
  label: string;
  /** 视觉 tooltip（可提示当前点击后的具体动作或快捷键） */
  title: string;
  onClick: () => void;
  glyph: React.ReactNode;
  disabled?: boolean;
  /** 折叠按钮：展开/折叠是开合关系，用 aria-expanded */
  ariaExpanded?: boolean;
  /**
   * 宽度按钮：标准/阅读宽是二档切换，用 aria-pressed。
   *
   * 这里**不是** radiogroup + aria-checked：radiogroup 要求组内多个
   * radio 平铺，每个档位一个可聚焦控件；本控件是单个按钮在两组状态间
   * 来回切（WAI-ARIA 的 toggle button 模式），aria-pressed 表达的正是
   * 「这个按钮当前是否处于按下态」。
   *
   * 何时该改：档位增加到 3 个以上时，单按钮无法承载 N 选 1，必须拆成
   * radiogroup + 多个 radio + aria-checked，否则用户只能靠反复点击
   * 试出所有档位。`TrafficLights.test.tsx` 里有一条测试锁定了当前契约，
   * 改动语义时会先失败，提醒同步更新读屏预期。
   */
  ariaPressed?: boolean;
}) {
  // 字形直接换内部 <path>，<svg> 本身不设随状态变化的 key、绝不重挂载：
  // 否则点击落在 <svg>/<path> 上时，React 先卸载旧节点，原生 click 冒泡到
  // window 的「点击外部关闭」监听器时 popup.contains(e.target) 为 false，
  // 浮窗在执行完折叠/切宽 90ms 后被误判为「点击外部」自动关闭。
  //
  // aria-label 固定描述动作（关闭 / 折叠/展开 / 切换阅读宽度），aria-expanded / aria-pressed
  // 补的是**当前状态**：读屏输出「折叠/展开，已展开」或「切换阅读宽度，未按下」时，
  // 动作名与状态位各司其职，不会出现「展开，已展开」或「阅读宽度，已按下」的歧义。
  return (
    <button
      type="button"
      aria-label={label}
      title={title}
      aria-expanded={ariaExpanded}
      aria-pressed={ariaPressed}
      onClick={onClick}
      disabled={disabled}
      className={`traffic-light traffic-light--${variant}`}
    >
      <svg viewBox="0 0 12 12" fill="none" aria-hidden="true">
        {glyph}
      </svg>
    </button>
  );
}
