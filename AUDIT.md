# QuickTranslate 审计记录

## 2026-12-14 — 全仓安全/可靠性审计

### 审计基线

- 日期：2026-12-14
- 分支：`main`
- HEAD：`d61e44e2d387f5951f38152d58789ebc90781815`
- 版本：`0.10.0`
- 工作区：审计开始前仅有用户未跟踪文件 `.zcodeignore`、`quick-translate-agent-dev-docs/`；本轮修改见「修复记录」，未提交、未推送。
- 环境：Windows 11 23H2，Node 24.19.0，npm 11.17.0，Rust 1.99.0（`rust-toolchain.toml` 固定），cargo 1.99.0。
- 范围：`src-tauri/src`、`src`、`e2e`、`src-tauri/capabilities`、`tauri.conf.json`、`.github/workflows`、`package.json`/`Cargo.toml`/lockfile。

### Skills 与工具

| Skill / Tool | 安装 | 可用 | 实际执行 | 结果 |
| --- | --- | --- | --- | --- |
| `security-audit` Skill | 是 | 是 | 以完整审计流程加载；按信任边界/证据要求执行 | 作为安全审查方法；未生成该 Skill 的独立 `REPORT.md`，项目记录统一写入本文件 |
| `code-review` / `code-review-skill` / `review` | 是 | 是 | 未直接调用 | 以人工逐模块审查替代；未声称已执行 |
| `rust-router` / `coding-guidelines` / `unsafe-checker` | 是 | 是 | 阅读规范作参考，未单独调用 | Rust/unsafe 代码按规范人工审查 |
| `better-accessibility` / `better-ui` / `design-review` | 是 | 是 | 未直接调用 | 只做了代码级键盘/ARIA 检查，未做视觉实机验收 |
| `qa` / `qa-only` / `webapp-testing` | 是 | 是 | 未直接调用 | 使用项目自带 `e2e/run.mjs` |
| `cargo fmt` / `cargo test` / `cargo clippy` | 是 | 是 | 是 | 通过（见验证记录） |
| `cargo audit` | 是 | 是 | 是 | 32 → 17 条 advisory；详见依赖 |
| `npm audit` / `npm audit fix` | 是 | 是 | 是 | 7 → 0 条漏洞 |
| `npx tsc --noEmit` | 是 | 是 | 是 | 通过 |
| Vitest | 是 | 是 | 是 | 通过 |
| Tauri CLI debug build | 是 | 是 | 是 | 成功 |
| 项目 E2E harness | 是 | 是（Windows） | `smoke` / `glossary-crud` / `settings-apply` 通过；`manual-translate` 早前通过，最终两轮因 Google 免费端点不可达失败 | 非全绿，原因已记录 |
| `gitleaks` / `trivy` / `osv-scanner` | 否 | 否 | 未执行 | 未安装，未伪装为通过 |
| ESLint | 否（项目未配置） | — | 未执行 | 项目没有 ESLint 配置 |
| Context7 Tauri 文档 | 是 | 是 | 查询 capability 窗口/权限语义 | 用于确认手动窗口权限缺口 |

### 发现与修复汇总

| ID | 级别 | 模块 | 问题 | 状态 |
| --- | --- | --- | --- | --- |
| QT-020 | P1 | E2E 隔离 | 隔离目录创建失败时回退真实用户数据目录 | 已修复 |
| QT-021 | P1 | Tauri 权限 | `manual` 窗口不在 capability 的 `windows` 列表，收不到 `config-changed`/`toast` | 已修复 |
| QT-022 | P2 | Tauri 权限 | `core:default` 展开出 `core:event:allow-emit`，任意窗口可伪造全局事件 | 已修复 |
| QT-023 | P2 | 密钥存储 | `.machine_secret` 直接写、默认权限、读取失败会被新密钥覆盖 | 已修复 |
| QT-024 | P2 | 启动韧性 | 日志目录不可写时 `expect` panic，违反「除 Tauri 外均可降级」 | 已修复 |
| QT-025 | P2 | 术语表 | CSV 导出未防电子表格公式注入 | 已修复 |
| QT-026 | P2 | 历史导出 | 同名去重只尝试一次，仍可能覆盖已有文件 | 已修复 |
| QT-027 | P3 | 历史导出 | Windows 设备名（CON/NUL/COM1…）可作为导出文件名 | 已修复 |
| QT-028 | P1 | 剪贴板 | 启动时剪贴板已有内容会被当作新复制并翻译 | 已修复 |
| QT-029 | P2 | 剪贴板 | 吸收读取失败会把基线清空；resume/reset 失败后仍继续正常读取 | 已修复 |
| QT-030 | P2 | Provider | 百度 54004 余额不足被归类为限流；有道 101–104/207 归类错误；腾讯额度/鉴权错误落入网络错误 | 已修复 |
| QT-031 | P2 | Provider | DeepL HTTP 456（额度耗尽）被当作 4xx 永久拒绝，既不换源也不长冷却 | 已修复 |
| QT-032 | P2 | Provider | Google 超长请求分类为 Permanent，fallback 链被提前终止 | 已修复 |
| QT-033 | P2 | Provider | Google 忽略显式源语言，`sl` 恒为 `auto` | 已修复 |
| QT-034 | P2 | 隐私/UI | 手动窗口的「仍要翻译」可能把 force 应用到确认后又被修改的文本 | 已修复（前端绑定被拦截文本；后端仍信任 force，见剩余风险） |
| QT-035 | P2 | 隐私/剪贴板 | 术语表「复制 JSON/CSV」用 `navigator.clipboard`，绕过 app 写入吸收，可能被监控再次翻译 | 已修复 |
| QT-036 | P2 | 依赖 | Rust lockfile 中 rustls/serde_json/url/zip 等 advisory；npm 4 high | 部分修复 |
| QT-037 | P2 | 配置 | 「已保存但副作用失败」被前端当作保存失败回滚，UI 与 DB 漂移 | 已修复 |
| QT-038 | P2 | macOS 浮窗 | 本应用为前台时基线为 0，切换其他应用后浮窗可能不自动关闭 | 代码修复，待 macOS 实机验证 |
| QT-039 | P3 | 持久化 | 进程退出时队列不 drain；worker closed 丢弃无诊断计数 | 已修复 |
| QT-040 | P3 | 凭据恢复 | 密钥文件损坏/丢失时解密失败只在日志告警，UI 无明确提示 | 已修复 |
| QT-041 | P2 | 隐私/手动覆盖 | 后端 force 只信前端布尔值 | 已修复（文本绑定 + 一次性 token）；残余风险见下 |

### 详细证据与修复

#### QT-020 — E2E 隔离失败会回退真实用户目录

- 文件：`src-tauri/src/lib.rs` `resolve_isolated_root()`。
- 触发：设置 `QUICKTRANSLATE_APP_DATA_DIR` 但目录不可创建（路径是文件、权限不足）。
- 影响：E2E/开发进程改用真实 SQLite、日志、`.machine_secret`、WebView2 数据，可能污染用户数据。
- 修复：显式设置环境变量时创建失败直接 panic，日志记录 `isolated_data_dir_create_failed`；新增 `resolve_isolated_root_fails_closed_when_directory_cannot_be_created`。

#### QT-021 — 手动窗口缺少 capability

- 文件：`src-tauri/capabilities/default.json`；`src-tauri/src/lib.rs` 测试。
- 证据：`windows` 列表原为 popup/settings/history/onboarding；`ManualTranslateWindow` 使用 `listen("config-changed")` 和 `ToastManager` 的 `listen("toast")`。
- 影响：手动窗口没有 `core:event:allow-listen`，托盘切换目标语言/翻译源后手动窗口不跟随，toast 也收不到（测试因 mock listen 未暴露）。
- 修复：加入 `manual`；新增 capability 覆盖测试；E2E `manual-translate` 早前轮次通过（最终两轮受 Google 免费端点不可达影响）。

#### QT-022 — `core:default` 隐含 emit 权限

- 证据：`src-tauri/gen/schemas/acl-manifests.json` 中 `core:default` → `core:event:default` → `allow-listen/allow-unlisten/allow-emit/allow-emit-to`。
- 影响：任意窗口可伪造 `translation-result`/`toast` 等全局事件。
- 修复：不再使用 `core:default`，显式列出 path/window/webview/app/image/resources/menu/tray 默认权限，仅保留 `core:event:allow-listen` + `allow-unlisten`；测试断言不存在 `core:default`/`allow-emit`。

#### QT-023 — 机器密钥原子写与权限

- 文件：`src-tauri/src/infra/crypto.rs`。
- 证据：原 `std::fs::write(path, secret)`；读取失败分支会生成并覆盖原文件；Unix 权限未收紧。
- 影响：写入中断留下截断密钥 → 下次启动重新生成 → 旧密文永久不可解密；读取暂时失败也可能永久丢密钥；其他本机用户可能读取 0644 文件。
- 修复：临时文件 + `sync_all` + Windows `MoveFileExW(MOVEFILE_REPLACE_EXISTING|MOVEFILE_WRITE_THROUGH)`/Unix `rename` 原子替换；Unix 0600；读取失败时使用临时密钥且不覆盖原文件；损坏文件改名 `.machine_secret.corrupt.<ts>.<pid>` 保留现场。新增原子替换、权限、损坏备份、读取失败不覆盖测试。

#### QT-024 — 日志初始化 panic

- 文件：`src-tauri/src/lib.rs` `init_logging()`。
- 证据：`rolling::Builder::build(...).expect(...)`、`set_global_default(...).expect(...)`。
- 影响：只读用户目录/磁盘满时应用在 setup 阶段 panic，翻译主链路也无法启动。
- 修复：文件 appender 失败降级为 stdout-only，`set_global_default` 失败只 eprintln；保留 14 天滚动。

#### QT-025 — CSV 公式注入

- 文件：`src-tauri/src/domain/glossary.rs` `csv_field()`。
- 证据：仅处理逗号/引号/换行，未处理 `= + - @` 开头字段。
- 影响：导出的术语 CSV 被 Excel/Sheets 打开时执行公式。
- 修复：公式前缀加 `'`；新增 `csv_export_neutralizes_spreadsheet_formula_prefixes`。

#### QT-026 / QT-027 — 导出路径与设备名

- 文件：`src-tauri/src/commands/history.rs`。
- 证据：`dedupe_path()` 只生成一个时间戳候选，候选也存在时 `std::fs::write` 会覆盖；`ensure_plain_file_name()` 不拒绝 `CON`/`NUL`/`COM1`。
- 修复：循环到不存在候选，1000 次后 UUID 兜底；拒绝 Windows 设备名；新增重复去重与设备名测试。

#### QT-028 — 启动时已有剪贴板内容被翻译

- 文件：`src-tauri/src/system/clipboard/worker.rs`。
- 证据：`run_worker` 原 `last_text=None`，第一轮读取 `is_new_content(None, …) == true`。
- 影响：登录/重启时剪贴板里的旧内容会自动弹窗、发往翻译服务，违反「复制才触发」。
- 修复：启动先 `absorb_current()` 建立基线；首次读取失败时 `startup_absorb_pending`，第一次成功读取只吸收不触发；mock 默认脚本前置 `Step::Empty`，新增两个启动基线测试。

#### QT-029 — 吸收读取失败清空基线

- 文件：`src-tauri/src/system/clipboard/worker.rs`。
- 证据：`absorb_current()` 原把读取失败和空剪贴板都映射成 `None`；hide/reset 与 resume 路径直接把 `last_text` 设为 `None`。
- 修复：返回 `Option<Snapshot>` 区分读取失败；失败保留旧基线；reset/resume 失败时重试并 `continue`，不再继续同轮正常读取。

#### QT-030 / QT-031 — Provider 错误映射

- 百度：`54004`（余额不足）改为 `QuotaExhausted`；`58001`（语言方向不支持）/`54000` 改为 `ProviderRejected(400)`；`58000/90107` 鉴权；`54003/54005` 限流。
- 有道：`207`（应用密钥无效）改为 Auth；`401`（欠费）改为 Quota；`411/412` 限流；`101–108/113/114/201` 请求问题改为 Permanent；`301–303` 暂态。
- 腾讯：`AuthFailure*` → Auth；`FailedOperation.NoFreeAmount`/`ServiceIsolate` → Quota；`RequestLimitExceeded`/`LimitExceeded` → Rate；`InvalidParameter*`/`UnsupportedOperation` → Permanent；`InternalError*` → Transient；不再回显 `Message`。
- 通用 HTTP：`456` → `QuotaExhausted`（DeepL 额度）。
- 测试：各 provider 新增按业务含义分类测试；`http_status_maps_4xx…` 更新。

#### QT-032 — Google 414 终止 fallback

- 文件：`src-tauri/src/domain/translator/error_class.rs`。
- 证据：`ProviderRejected` 统一归 `Permanent`，`allows_fallback=false`；Google 超长请求主动返回 414。
- 修复：新增 `ErrorClass::InputTooLong`（413/414）：允许 fallback、不重试、不计熔断；更新 policy 测试与 `http_status` 测试。

#### QT-033 — Google 忽略显式源语言

- 文件：`src-tauri/src/domain/translator/google.rs`。
- 修复：实现 `translate_with_options`，`sl` 使用 `options.source_lang` 映射，缺省 `auto`；URL 长度计算包含 `sl`；保留 `translate()` 默认路径。

#### QT-034 — 手动敏感放行绑定被拦截文本

- 文件：`src/windows/manual/ManualTranslateWindow.tsx`。
- 证据：确认框内 `run(true)` 读取当前 `text`，若确认期间文本变化，会把 force 用于新文本。
- 修复：`pendingSensitiveText` 记录被拦截版本；确认时只有当前文本仍等于该版本才带 force，否则重新走过滤；新增测试。

#### QT-035 — 术语表导出绕过 app 写入吸收

- 文件：`src/windows/settings/GlossaryTab.tsx`。
- 证据：`navigator.clipboard.writeText(content)`。
- 影响：导出 JSON/CSV 后剪贴板监控可能把术语表当用户复制内容翻译并弹窗；部分 WebView 剪贴板 API 不可用。
- 修复：改用 `copyToClipboard()` Rust 命令（登记 `ExpectedWrite`）；新增 GlossaryTab 测试。

#### QT-036 — 依赖

- npm：`npm audit` 7 条（4 high：vite/browserslist/nanoid/source-map-js；2 moderate；1 low）→ `npm audit fix` 后 0；Vite 6.4.3 → 6.4.6；仅 lockfile 变化，`package.json` 未改；构建/测试通过。
- Rust：`cargo update` 更新 cookie 0.18.4、rustls 0.23.49、rustls-webpki 0.103.17、serde_json 1.0.157、url 2.5.9、webpki-root-certs/webpki-roots 1.0.12，audit 32 → 17 条。
- 剩余：`libsqlite3-sys 0.28.0`（CVE-2026-119375，需升级 rusqlite 主版本）、`quick-xml 0.38.4`（2 条，plist/构建期）、`quinn-proto/udp`（未在当前 tree 编译，锁文件残留）、`zip 4.6.1`（6 条，tauri-plugin-updater 解压签名包）。未做盲目大版本升级，记录为后续。
- 16 条 warning（unmaintained/yanked：zvariant_derive、anyhow、glib、rand 0.7/0.8/0.9、rustix、tokio、async-executor、clipboard-win、pin-project-lite）未在本轮处理。

#### QT-037 — 配置副作用失败回滚

- 文件：`src-tauri/src/error.rs`、`src-tauri/src/commands/config.rs`、`src/lib/constants.ts`、`src/windows/settings/SettingsWindow.tsx`。
- 证据：后端已落库、副作用失败时返回 `ConfigError`；前端 catch 无条件回滚草稿为旧值，随后 `getConfig` 对账又可能回到新值，toast 却称「已还原」。
- 修复：新增 `CONFIG_SIDE_EFFECT_FAILED` 错误码；前端识别该码时保留新值、提示「已保存但未生效」，其余错误仍回滚；更新错误码契约测试。

#### QT-038 — macOS 前台基线

- 文件：`src-tauri/src/system/popup_watch.rs`。
- 修复：macOS `foreground_window()` 返回真实 pid（不再把本进程折叠为 0）；`popup_identity()` 返回本进程 pid，`popup_holds_foreground()` 统一为「标识相等」。
- 测试：新增 `own_app_baseline_closes_after_switching_away`、`interactive_own_process_identity_stays_open_then_closes`、`holds_foreground_uses_identity_match`；删除旧的「折叠为 0」用例。
- 限制：macOS `NSWorkspace`/激活时序未实机验证。

#### QT-039 — 退出排空

- 文件：`src-tauri/src/system/persistence.rs`、`src-tauri/src/lib.rs`。
- 修复：worker 改为 `select!` 监听 `Notify`；`shutdown()` 通知后 drain 已入队任务并 join，2s 超时；`App::run` 的 `RunEvent::Exit` 调用 `block_on(persistence.shutdown())`。
- 测试：新增 `shutdown_drains_queued_jobs`（5 条任务全部落盘）。
- 限制：Tauri 真实退出路径未自动化；E2E kill 不触发 Exit。

#### QT-040 — 凭证解密失败提示

- 文件：`domain/config.rs`、`commands/config.rs`、`lib.rs`、`lib/commands.ts`、`SettingsWindow.tsx`。
- 修复：`ConfigService` 记录启动时无法解密的凭证键；新增 `get_credential_recovery_needed` 命令；设置页「翻译源」Tab 顶部显示警告，用户重新输入并验证后自动消失。
- 测试：`credential_recovery_flag_clears_after_rewrite`、`load_reports_undecryptable_credential_keys`。
- 限制：只有翻译源 Tab 显示；若用户从不打开该 Tab 不会看到。

#### QT-041 — force 信任：后端一次性文本绑定

- 文件：`system/translation/coordinator.rs`、`commands/translate.rs`。
- 修复：被拦截的手动文本暂存 5 分钟；`force=true` 必须消费「同一文本 + 一次」的 token，否则返回 `SENSITIVE_CONTENT_BLOCKED(MANUAL_OVERRIDE_UNCONFIRMED)`；新手动请求、`supersede()` 清除 token。
- 测试：`manual_override_is_text_bound_and_single_use`、`clear_manual_override_invalidates_pending_text`、`supersede_clears_manual_override`。
- 限制：无法证明「真实用户点击」，只能证明「后端刚拦截过同一文本且只放行一次」。

### 历史问题复查（`docs/implementation/AUDIT_FINDINGS.md`）

| ID | 原问题 | 当前状态 | 证据 |
| --- | --- | --- | --- |
| QT-001 | macOS 光标固定 `(0,0)` | 已修复 | `clipboard/mod.rs` 用 CoreGraphics + 每屏 scale 换算；`macos_scale_for_cursor` 有单测 |
| QT-002 | 无序列号吸收导致关闭后重弹 | 已修复 | macOS `NSPasteboard.changeCount`；`absorb_current` 始终记录文本；worker 测试覆盖 |
| QT-003 | 旧 loading 覆盖新请求 | 已修复 | `coordinator::commit_popup_show` 窗锁 + 代际闸门 + `run_if_current` |
| QT-004 | `open_url` 仅 Windows | 已修复 | `commands/system.rs` explorer/open/xdg-open + `url` parser 白名单 |
| QT-005 | 凭证验证消耗翻译配额 | 已修复 | `validation_uses_translation`；DeepL `/v2/usage` |
| QT-006 | zh-tw 丢失繁体 | 已修复 | DeepL `ZH-HANT`、腾讯 `zh-TW`、百度 `cht`、有道 `zh-CHT`、Google `zh-TW` |
| QT-007 | popup show 失败仍报成功 | 已修复 | `submit_show` 返回 bool；`commit_popup_show` 返回 Failed；测试 |
| QT-008 | 清理失败仍报 healthy | 已修复 | persistence 上报 `HISTORY_RETENTION_FAILED`/`CACHE_RETENTION_FAILED` |
| QT-009 | 文本归一化破坏代码/日志 | 已修复 | `build_request_text` 结构感知；`normalize_text` 仅作去重键 |
| QT-010 | 批量配置部分成功 | 已修复 | 整批静态校验 + 事务写入；副作用失败如实返回 |
| QT-011 | 响应 body 进日志 | 已修复 | `http_status_error`/`redact_body_digest` 只保留白名单短错误码；哨兵测试 |
| QT-012 | Google GET URI 过长 | 已修复 | `GOOGLE_MAX_URL_BYTES` + 414 快速失败；本轮补 `InputTooLong` 允许 fallback |
| QT-013 | ExpectedWrite 仅哈希 | 部分修复 | 增加 baseline 序列号 + 代数前进判定；同文本同刻竞态无法完全区分，接受 |
| QT-014 | release npm audit 不阻断 | 已修复 | release workflow 高危门禁 + GHSA allowlist；本轮 npm audit 0 |

### 剩余风险（未在本轮修改）

1. **QT-038 macOS 实机未验证**：代码已把 macOS 前台标识改为真实进程 pid，并让 `popup_identity` 返回本进程 pid；纯逻辑测试覆盖「本应用为前台时切走」和「交互态本应用在前台不关」。但 `NSWorkspace` 实际返回值、浮窗激活时序仍需 macOS 实机确认。
2. **force 残余风险**：后端现在要求「同一版文本 + 一次」的暂存确认，前端布尔值不再是唯一凭证；但 compromised renderer 仍可先触发一次拦截、再立即 force。彻底闭合需要操作系统级/native 用户确认，超出本轮范围。
3. **macOS 未实机验证**：本轮所有原生验证在 Windows 完成；macOS 光标、Liquid Glass、`NSPasteboard`、AppKit appearance、popup watch 只有源码/单测覆盖。
4. **E2E 平台**：harness 使用 Windows 进程检查与 `.exe` 路径；macOS 不能据此声明通过。`clipboard-translate` 场景会写真实剪贴板，本轮未执行。
5. **依赖**：见 QT-036；`libsqlite3-sys`、`zip`、`quick-xml` 的剩余 advisory 需要上游/主版本升级评估。
6. **退出 drain 的实机路径**：单测覆盖 `PersistenceWriter::shutdown`，但 Tauri `RunEvent::Exit` + `block_on` 在真实关窗/托盘退出路径尚未做自动化验证（E2E 以 kill 结束进程，不触发 Exit）。

### 验证记录

| 检查 | 命令 | 结果 |
| --- | --- | --- |
| Rust 格式 | `cargo fmt --manifest-path src-tauri/Cargo.toml -- --check` | 通过 |
| Rust 单测 | `cargo test --manifest-path src-tauri/Cargo.toml --lib` | 通过（450 passed） |
| Rust clippy | `cargo clippy --manifest-path src-tauri/Cargo.toml -- -D warnings` | 通过 |
| Rust audit | `cargo audit --file src-tauri/Cargo.lock` | 32 → 17 条；退出码 1（剩余已知） |
| 前端类型 | `npx tsc --noEmit` | 通过 |
| 前端单测 | `npm test` | 通过（115 用例 / 19 文件；本轮新增 2 个） |
| 前端构建 | `npm run build` | 通过；Vite 6.4.6；有 >500KB chunk 警告 |
| npm audit | `npm audit` | 0 vulnerabilities |
| Tauri debug 构建 | `npx tauri build --debug --no-bundle` | 成功 |
| E2E smoke | `node e2e/run.mjs smoke` | 通过（复跑） |
| E2E manual | `node e2e/run.mjs manual-translate` | 最终两轮失败：`重试后译文仍未出现（网络不可达或链路异常）`；同一场景在早前轮次通过，本轮 Google 免费端点不可达，未判定为代码回归 |
| E2E glossary | `node e2e/run.mjs glossary-crud` | 通过 |
| E2E settings | `node e2e/run.mjs settings-apply` | 通过 |
| E2E clipboard | `node e2e/run.mjs clipboard-translate` | 未执行（避免写真实系统剪贴板） |
| macOS 交叉检查 | `cargo check --target aarch64-apple-darwin --lib` | 阻塞：Windows 环境缺少 macOS `cc` 交叉编译器；未得到编译结论，不能声明通过 |

> 说明：以上结果来自当前工作区；未执行 macOS 原生测试、未做 24 小时稳定性测试、未做多显示器/多 DPI 实机矩阵。未将静态扫描告警直接当作已确认漏洞。

### 修复记录

| 文件 | 修复 |
| --- | --- |
| `src-tauri/src/lib.rs` | 隔离 fail-closed；日志降级；capability 覆盖测试 |
| `src-tauri/capabilities/default.json` | 加入 `manual`；移除 `core:default` 与 emit 权限 |
| `src-tauri/src/infra/crypto.rs` | 密钥原子写、0600、损坏备份、读取失败不覆盖 |
| `src-tauri/src/domain/glossary.rs` | CSV 公式注入防护 |
| `src-tauri/src/commands/history.rs` | 去重循环、UUID 兜底、设备名拒绝 |
| `src-tauri/src/system/clipboard/worker.rs` | 启动基线、吸收失败重试、区分读取失败 |
| `src-tauri/src/system/clipboard/backend.rs` | mock 启动空快照 / 已有内容构造器 |
| `src-tauri/src/domain/translator/error_class.rs` | `InputTooLong`；Provider 错误分类 |
| `src-tauri/src/domain/translator/{baidu,youdao,tencent,google}.rs` | 错误码映射、Google 显式源语言 |
| `src-tauri/src/domain/translator/mod.rs` | HTTP 456 → Quota；测试 |
| `src-tauri/src/error.rs` / `commands/config.rs` | `CONFIG_SIDE_EFFECT_FAILED`；凭证恢复状态命令 |
| `src-tauri/src/system/popup_watch.rs` | macOS 真实 pid 基线 / `popup_identity` |
| `src-tauri/src/system/persistence.rs` / `lib.rs` | 退出排空 + `RunEvent::Exit` |
| `src-tauri/src/domain/config.rs` | 记录不可解密凭证键 |
| `src-tauri/src/system/translation/coordinator.rs` / `commands/translate.rs` | 手动 force 一次性文本绑定 |
| `src/windows/settings/SettingsWindow.tsx` / `lib/commands.ts` | 凭证恢复提示与横幅 |
| `src/windows/manual/ManualTranslateWindow.tsx` | force 绑定被拦截文本 |
| `src/windows/settings/GlossaryTab.tsx` | 导出走 Rust 剪贴板命令 |
| `src/windows/settings/SettingsWindow.tsx` | 副作用失败不回滚草稿 |
| `src/lib/constants.ts` / `__tests__/constants.test.ts` | 新错误码文案契约 |
| `src-tauri/Cargo.lock` | 安全补丁版本 |
| `package-lock.json` | npm audit 修复（Vite 6.4.6 等） |

### 第二轮审查记录

- 重新阅读所有修改文件及相邻调用链；重点反查：请求代际、剪贴板启动/关闭/恢复、密钥持久化、能力权限、导出路径、Provider 错误分类、手动 force 语义。
- 第二轮发现并修复：worker reset/resume 吸收失败后仍继续正常读取（已改为重试 + `continue`）；`core:default` 隐含 emit（已改为显式权限）；手动 force 可被改文本复用（已绑定版本）；配置副作用失败被误回滚（结构化错误码）。
- 未发现新增无界队列、后台任务泄漏、AES 格式变更或缓存作用域破坏。
- 仍需独立验证：macOS 原生行为、真实 Provider 端点、长时间运行。

### 方法论与限制

- 先做源码/调用链审查，再用现有测试、审计工具和 E2E 验证；静态扫描警告逐条人工判断，未把全部 advisory 当作可利用漏洞。
- 未使用真实剪贴板内容或用户 API Key 做测试；E2E 使用隔离数据目录与合成文本。
- 未修改 AES 格式、未删除用户凭据、未提升 Tauri 权限（只收窄）、未发布/推送。
