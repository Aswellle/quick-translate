# QuickTranslate E2E 联调测试

对真实构建的二进制做端到端联调：真实 IPC（`__TAURI_INTERNALS__.invoke`）、
真实 SQLite（隔离目录）、真实翻译链路（Google 免费源 + 合成文本）、真实
剪贴板监控。不 mock 任何后端。

## 运行前提

```bash
# 1. 构建嵌入了前端产物（dist）的调试二进制
npx tauri build --debug --no-bundle

# 2. 退出正在运行的 QuickTranslate（托盘退出）——
#    单实例插件会让第二个实例直接退出，e2e 无法启动
```

## 运行

```bash
node e2e/run.mjs              # 全部场景
node e2e/run.mjs smoke        # 指定场景
```

## 隔离保证

- `QUICKTRANSLATE_APP_DATA_DIR=<临时目录>`：SQLite/日志/密钥/配置全部
  落在临时目录，跑完即删（`smoke` 可用 `keepDir` 排查现场）
- WebView2 用户数据（EBWebView）同样重定向，不会误删真实用户的缓存
- **更新检查跳过**：启动 5s 后的静默更新检查在隔离实例上自动跳过
  （日志事件 `updater_skipped_isolated`）—— 每次检查都是一次 latest.json
  资产下载，会污染 GitHub 发行资产的下载数；且隔离实例的二进制落后于
  latest 时会触发真实的自动安装，测试进程绝不该这么做
- **例外**：`clipboard-translate` 场景会写真实系统剪贴板（合成文本）——
  剪贴板监控的产品语义决定了它必须在真实通道上验证

## 场景清单

| 场景 | 覆盖 |
| --- | --- |
| `smoke` | 隔离启动、数据落点、基础 IPC、设置窗口打开、诊断可读 |
| `manual-translate` | hash 路由切窗、文本输入、真实翻译、manual 来源落历史 |
| `glossary-crud` | 术语表新增/列表/删除确认守卫/确认删除，真实 SQLite |
| `settings-apply` | 开关即时持久化、就近状态提示、开关可访问名称定位 |
| `clipboard-translate` | 剪贴板监控 → 浮窗 → 落历史（核心主链路） |
| `document-workspace` | 长文本分段任务、真实译文、文稿不入历史、任务清除 |
| `workspace-dock` | 工作区贴右边缘、尺寸区间、模式切换、滚动条稳定、控件可达、字符计数/清空/语言交换 |
| `onboarding-wizard` | 向导首屏与切步无滚动条抖动、撒花 canvas 可绘制且自行清理 |
| `document-structured` | HTML 提示属性 / RTF 页眉页脚导入、`structure_preserved` 线值、真实翻译与结构导出落盘（扩展名强制、源文件不变、去重）、文稿不入历史 |
| `manual-privacy` | 「不保存到历史」IPC 与 UI 双路径（0 历史写入、徽标、不持久化配置）、文本敏感确认取消/放行 force 链路 |
| `cross-module-sync` | 设置窗口改 `target_lang` / `sensitive_filter_enabled` 经 `config-changed` 实时同步到工作区与文稿门，历史窗口来源筛选隔离文稿记录 |
| `document-lifecycle` | 取消任务「继续翻译」补跑剩余段且成功段不重译、挂载恢复自动切文稿页与真实字符数、敏感门取消后「开始翻译」恢复入口、知情确认主蓝按钮、未启动任务「清除」不弹误导框、「导入新文档」按钮 |
| `popup-material` | 离线、不触碰剪贴板：材质报告与平台能力一致性、原生材质 CSS 壳契约（单圆角/无 box-shadow/无 backdrop-filter）、浅/深/减少透明矩阵与 API 状态联动、红绿灯固定 aria-label + `aria-expanded`/`aria-pressed` + 折叠/切宽尺寸联动、20 次 show/hide 材质不漂移 |

## 视觉审计（非断言套件）

`node e2e/visual-audit.mjs` 启动隔离实例并按关键 UI/UX 点位抓取 2x
（`deviceScaleFactor: 2`）高清截图与对比度/溢出探针，输出到本地
`docs/reports/visual-audit-2026-12-26/`（gitignored）。脚本绝不调用会弹原生
文件对话框的 `pick_document_file`，且全程关闭剪贴板监控。

## 已知边界

- `manual-translate`、`clipboard-translate` 与 `document-workspace` 依赖
  Google 免费源可达；`document-structured` / `manual-privacy` /
  `cross-module-sync` / `document-lifecycle` 的真实翻译段也需要 Google 可达
  （网络不可用时显式报错或在脚本内标注环境原因，不伪装通过）
- 快捷键的 OS 级注册冲突提示、托盘菜单点击、更新器不在 e2e 范围
  （需要真实的系统级交互或签名凭证）
