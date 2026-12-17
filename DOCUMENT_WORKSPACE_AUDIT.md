# 文稿工作区升级 — 基线审计与实施记录

## 0. 基线与环境

| 项 | 值 |
| --- | --- |
| 分支 | `feat/document-workspace`（从 `origin/main` 切出） |
| 基线 HEAD | `e2528a3`（Merge PR #91） |
| 审计日期 | 2026-12-17 |
| 平台 | Windows 11 (10.0.22631)，Node 22，Rust 1.99.0 |

工作区变更：仅有用户未跟踪的 `.zcodeignore` 与 `quick-translate-agent-dev-docs/`，
本次全程未触碰。

### 基线测试结果（改动前）

| 命令 | 结果 |
| --- | --- |
| `cargo test --lib` | 450 passed / 0 failed |
| `npx vitest run` | 115 passed / 19 files |
| `cargo fmt --check` | pass |
| `cargo clippy -D warnings` | pass |

### 提示词中的参考 HEAD 与本机不一致

任务说明给出的参考 HEAD 为 `8756d31e…`，本机实际为 `e2528a3`。差异原因是
本机已包含审计修复分支（PR #91）的合并。本实施以**本机实际代码**为准。

### 同目录技术文档缺失

提示词引用的 `06-文稿任务状态机与并发控制.md` 与
`10-性能预算与资源控制.md` **不在本仓库**（已全仓检索确认）。因此本次实施
以提示词正文内联的约束为准，并把这些约束写进了代码注释与测试。

## 1. 现有能力核实（逐项）

| 能力 | 位置 | 结论 |
| --- | --- | --- |
| 翻译引擎与 5 个 provider | `domain/translator/` | 可复用，`translate_with_options` 已支持上下文 |
| 剪贴板请求代际 | `system/translation/coordinator.rs` | latest-wins 语义，**不适合**文稿任务 |
| 手动翻译命令 | `commands/translate.rs` | 单次 5000 字符硬上限（`MAX_TEXT_CHARS`） |
| 手动窗口 | `windows/manual/ManualTranslateWindow.tsx` | 小型居中窗口 440×480 |
| 窗口创建 | `system/tray.rs::open_manual_translate_window` | `#manual` 路由，hide-not-destroy |
| 窗口权限 | `capabilities/default.json` | 已含 `manual` |
| 历史/缓存/落盘 | `domain/history.rs`、`system/persistence.rs` | 有界队列 + 单 worker |
| 术语表 | `domain/glossary.rs`、`system/glossary_sync.rs` | DeepL 才应用，需显式源语言 |
| 敏感过滤 | `domain/clipboard_filter.rs` | 12 条高置信度规则，纯本地 |

## 2. 审计发现（本次实施针对的问题）

| ID | 问题 | 影响 | 处置 |
| --- | --- | --- | --- |
| DW-01 | 手动路径单次上限 5000 字符，超出静默截断 | 长文无法翻译 | 新增分段任务，超限自动改走分段 |
| DW-02 | 手动窗口居中，遮挡屏幕中部内容 | 打断阅读 | 改为贴右边缘工作区（`workspace_geometry`） |
| DW-03 | 无文稿导入能力 | 只能逐段粘贴 | 新增 TXT/MD/DOCX/PDF 文本层导入 |
| DW-04 | 无长任务生命周期 | 无法暂停/续传/取消 | 新增任务状态机 + 运行时 |
| DW-05 | 文稿若走 force 布尔值可伪造放行 | 敏感内容可被静默发送 | 后端一次性凭证（绑定任务 + 5 分钟时效） |
| DW-06 | 退出可能被在途请求拖住 | 退出卡顿 | 退出先取消所有任务再排空落盘 |
| DW-07 | 导出写文件逻辑只在历史命令里 | 新增导出需复制防线 | 抽出 `write_export_file` 共用 |

### 实施中发现并修复的自有缺陷

| ID | 缺陷 | 证据 | 修复 |
| --- | --- | --- | --- |
| DW-B1 | `next_pending_index` 把 Failed 当待处理 → 运行循环无限重试 | 测试进程内存涨到 8 GB 后 abort | 只返回 Pending；失败段需显式 `retry_failed` |
| DW-B2 | `resume()` 先置 Running，`run_job` 的 `mark_running` 拒跑 | `resume_does_not_retranslate_done_segments` 失败 | `mark_running` 对 Running 幂等 |
| DW-B3 | 串行测试两个任务用了相同 id，注册表互相覆盖 | `jobs_are_serialized` 只看到 1 个任务 | 测试改用不同 id |
| DW-B4 | 退出路径用 `blocking_read`，任务持锁 await 时主线程永久卡死 | 代码审查 | 改 async `cancel_all` + `block_on` |
| DW-B5 | 非 UTF-8 文本会被 lossy 成满屏替换字符（伪造可读） | 代码审查 | 明确报错「请另存为 UTF-8」 |
| DW-B6 | 测试里 `vi.mock` 工厂引用顶层 const 落入 TDZ，mock 静默失效 | 监听器列表为空 | 改用 `vi.hoisted` |

## 3. 实施内容

### 3.1 领域层（纯逻辑，无 I/O）

`domain/document.rs`

- `parse_plain_text` / `parse_markdown`：块解析。Markdown 识别 frontmatter、
  代码围栏、标题、引用、列表；**代码围栏与 frontmatter 整块保留不翻译**。
- `build_segments`：连续可翻译块贪心合并到 `SEGMENT_TARGET_CHARS = 3500`；
  超长单块按字符切分且不丢字。
- 编译期断言 `SEGMENT_TARGET_CHARS <= MAX_TEXT_CHARS`，从根上防止越过引擎上限。
- `DocumentJob` 状态机：`revision` 单调、成功段不可回退、进度只计成功段、
  取消后 `settle` 不得复活、终态不可重启。

`domain/document_import.rs`

- TXT/Markdown：UTF-8（含 BOM）、UTF-16（含 BOM）；其它编码明确报错。
- DOCX：`zip` + `quick-xml` 事件流（不建 DOM），段落/制表/换行还原。
- PDF：只取文本层 `Tj`/`TJ`，保留页数；加密 PDF 明确拒绝；无文本层报
  「暂不支持 OCR」。
- 资源上限：原始 32 MB、解压 128 MB、条目 4096、XML 嵌套 512 层；
  拒绝压缩包路径穿越。

### 3.2 运行时

`system/document/manager.rs`

- 任务注册表 + 全局串行锁（任务之间串行，交互式单段翻译不受影响）。
- 每任务单段在飞；`tokio::select!` 让取消能中止在途请求。
- 暂停在分段边界生效，已完成段保留且不重译。
- 敏感门：建任务时扫描一次，未放行则拒绝启动；放行凭证存后端。
- `cancel_all`（async）供退出路径使用。

`system/document/engine.rs`

- `SegmentTranslator` 的生产实现：复用引擎、术语表同步、离线缓存回退。
- 不写历史（隐私）。

### 3.3 命令层

`commands/document.rs`：导入（路径 + 原生校验）、文本建任务、启动、放行敏感、
暂停/继续/取消/重试、快照、分段视图、导出渲染与写文件、清除任务。

`commands/history.rs`：抽出 `write_export_file`，历史与文稿共用同一路径防线。

### 3.4 窗口与前端

`system/workspace_geometry.rs`：纯函数计算贴右边缘位置与尺寸。

`system/tray.rs`：`manual` 窗口改为贴右边缘工作区，标题「翻译工作区」。

`windows/manual/ManualTranslateWindow.tsx`：文本/文稿双模；长文本自动分段；
文稿卡片（进度、暂停/继续/取消、重试、导出）；译文/原文/对照三种阅读方式。

## 4. 安全与隐私

| 约束 | 落点 |
| --- | --- |
| 敏感过滤在网络请求前 | `commands/document.rs::sensitive_rule_for` + 运行循环门禁 |
| 放行不可由前端伪造 | `JobRuntime::override_until`（后端、绑定任务、5 分钟、一次性） |
| 文稿全文不入历史/日志 | 引擎适配器不调用 persistence；日志只记规则码与长度 |
| 文件读取只在后端 | `import_document_from_path` 校验常规文件、扩展名、大小 |
| 导出不覆盖源文件 | 共用 `write_export_file`（纯文件名、目录内落点、同名加时间戳） |
| 压缩包攻击 | 条目数、解压体积、路径穿越、XML 深度、实体展开 |

## 5. 验证

| 项 | 命令 | 结果 |
| --- | --- | --- |
| Rust 单测 | `cargo test --lib` | 523 passed / 0 failed |
| Rust 格式 | `cargo fmt --check` | pass |
| Rust lint | `cargo clippy --lib -D warnings` | pass |
| 前端类型 | `npx tsc --noEmit` | pass |
| 前端测试 | `npx vitest run` | 117 passed / 19 files |
| 前端构建 | `npm run build` | pass |

### 未执行 / 已知限制

- **macOS 原生路径**：本机为 Windows，未实机验证窗口贴边、PDF/DOCX 在
  macOS 上的行为。
- **PDF 解析**：只处理未压缩内容流的字面量字符串。FlateDecode 压缩流
  会跳过，因此复杂 PDF 可能报「无文本层」。这是已知限制，不是 bug。
- **DOCX 导出**：只导出纯文本译文，不写回原 DOCX 包（提示词允许此降级）。
- **e2e `document-workspace`**：依赖 Google 免费源可达；网络不可用时会失败。
- **扫描件 OCR**：未实现，导入时明确提示。

## 6. 提交记录

见 `git log origin/main..feat/document-workspace`。
