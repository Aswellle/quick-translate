# qt-pdfium-validate

PDFium 验证组件：仅用于本地/可选的 PDF 输出校验，**不进入应用生产依赖、应用二进制与安装包**。

它用 `pdfium-render 0.9.8` 动态加载本机 `pdfium` 动态库，对导出的 PDF 逐页检查：

- 能否加载、页数是否为 0；
- 页面尺寸（pt）与旋转；
- 文本提取字符数、U+FFFD 替换字符数、Unicode 映射错误数；
- 可选文本搜索（如回归标记 `QTP`）；
- 逐页 96 dpi 渲染是否成功、渲染结果是否非空。

输出单行 JSON 报告，便于脚本或人工核对。

## 与主项目的关系

- 独立 crate，拥有自己的 `Cargo.toml` / `Cargo.lock`，**不修改** `src-tauri/Cargo.toml` 与 `src-tauri/Cargo.lock`。
- 依赖树仅 16 个包（关闭默认特性，不引入 `image` / `windows` 重依赖）。
- 仓库不包含 PDFium 动态库二进制，也不在构建/测试/发布流程中自动编译本工具。

## 环境要求

- Rust 工具链：与仓库 `rust-toolchain.toml` 一致（当前 `1.99.0`）。
- PDFium 动态库（本机已验证 Windows x64）：
  - 版本：`161.0.8218.0`（`VERSION` 文件 `MAJOR=161 MINOR=0 BUILD=8218 PATCH=0`）
  - `pdfium.dll` 大小：`7,904,768` 字节
  - SHA-256：`11d98455fb929224ae006ee7ff4166acd8e251a76bd258938e8baf8a4458d710`
  - 来源：本机 spike 目录 `../qt-pdfium-spike/pdfium-win/bin/pdfium.dll`（仓库外），或 bblanchon/pdfium-binaries 的对应版本包。
- 说明：`pdfium-render 0.9.8` 最新绑定为 `pdfium_8179`，本机 DLL 为 8218；验证器用到的 LoadPage、页面尺寸、文本提取、搜索、渲染 API 已验证可用，但未覆盖全部导出函数。若更换 DLL 版本，请重新跑一遍验证并更新本节版本/SHA-256。

## 构建

```bash
cargo build --manifest-path tools/pdfium-validate/Cargo.toml --release
```

本机 clean release 构建约 27.5s，产物 `tools/pdfium-validate/target/release/qt-pdfium-validate.exe` 约 1.29 MB（`target/` 已被 `.gitignore` 忽略）。

## 用法

```bash
# 直接指定动态库
cargo run --manifest-path tools/pdfium-validate/Cargo.toml --release -- \
  --lib <path-to-pdfium.dll> --expect-text QTP <file1.pdf> <file2.pdf>

# 或用环境变量 PDFIUM_DLL
PDFIUM_DLL=<path-to-pdfium.dll> cargo run --manifest-path tools/pdfium-validate/Cargo.toml --release -- \
  --expect-text QTP <file1.pdf>

# 跳过渲染检查
cargo run --manifest-path tools/pdfium-validate/Cargo.toml --release -- \
  --lib <path-to-pdfium.dll> --no-render <file.pdf>
```

### 选项

| 选项 | 说明 |
|---|---|
| `--lib <path>` | PDFium 动态库路径；未提供时读取环境变量 `PDFIUM_DLL` |
| `--expect-text <text>` | 要求整份文档至少能搜索到一次 `<text>`（例如回归脚本的 `QTP` 标记）；报告中给出每页 `search_hits` |
| `--no-render` | 跳过逐页渲染检查 |
| `-h`, `--help` | 显示帮助 |

### 退出码

| 退出码 | 含义 |
|---|---|
| `0` | 全部文件通过 |
| `1` | 存在校验失败（加载失败、U+FFFD、渲染失败/空页、缺少期望文本等） |
| `2` | 参数错误 |
| `3` | PDFium 动态库加载失败 |

### 判定规则

文件标记为 `failed` 的情形：

- 文档加载失败（`status: "load_error"`）或页数为 0；
- 任意页文本提取包含 U+FFFD 替换字符；
- 任意页旋转信息读取失败；
- 启用渲染时，任意页渲染失败，或页面含文本但渲染非白像素为 0；
- 指定 `--expect-text` 但整份文档搜索命中总数为 0。

`unicode_map_errors` 仅作为报告指标，不单独判失败（真实语料中可能有个别字符缺少 ToUnicode 映射）。

## JSON 报告字段

顶层：

- `tool`、`version`
- `library_load_ms`：加载 PDFium 动态库耗时
- `expect_text`：字符串或 `null`
- `render`：是否执行渲染检查
- `files[]`：每个文件一项
- `summary`：`files`、`ok`、`failed`、`pages`

文件项：

- `file`、`status`（`ok` / `failed` / `load_error`）、`error`（字符串或 `null`）
- `page_count`、`elapsed_ms`
- `pages[]`：`page`、`width`、`height`、`rotation`、`text_chars`、`replacement_chars`、`unicode_map_errors`、`search_hits`（未指定 `--expect-text` 时为 `null`）、`render_checked`、`render_ok`、`non_white_pixels`、`pixels`、`error`

## 与语料回归脚本配合

`src-tauri/examples/document_regression.rs` 可把合成译文输出到指定目录（默认带 `regression-` 前缀）。生成后可直接把输出目录中的 PDF 交给本验证器：

```bash
cargo run --manifest-path src-tauri/Cargo.toml --example document_regression -- \
  --input <语料目录> --out-dir <输出目录> --mode expand

cargo run --manifest-path tools/pdfium-validate/Cargo.toml --release -- \
  --lib <path-to-pdfium.dll> --expect-text QTP <输出目录>/*.pdf
```

注意：`document_regression` 的 `--mode` 合成前缀包含 `QTP` 仅在使用本工具自带测试样本时成立；真实语料通常不含 `QTP`，请省略 `--expect-text` 或传入语料中真实存在的文本。

## 已知限制

- 仅在 Windows x64 上验证；macOS/Linux 需要对应平台的 PDFium 动态库与额外验证。
- 不使用 `PdfPageText::all()`：该方法按 `page_size()` 的裁剪矩形取文本，旋转页可能返回空字符串；本工具改为逐字符迭代并配合 `text.search`。
- 本工具只做验证，不做翻译、改写或修复；校验失败的 PDF 仍需回到适配器定位原因。
- 本工具不是应用功能的一部分，不随应用发布。

## 许可证与第三方声明

- 本工具代码属于本仓库。
- `pdfium-render 0.9.8`：MIT OR Apache-2.0。
- PDFium：BSD-3-Clause 风格许可证，分发包内含 `LICENSE` 与 `licenses/` 下 20 个第三方许可证文本（abseil、brotli、freetype、harfbuzz、icu、libjpeg_turbo、libopenjpeg、libyuv、zlib 等）。
- 本工具仅用于本地/验证用途，不随应用安装包分发；PDFium 动态库不提交到仓库。若未来改变用途（例如随产品分发），需重新做许可证与 NOTICE 合规评审。
