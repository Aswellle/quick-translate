# 大文档与边界性能样本生成器（tools/perf-corpus）

仅本地/CI 性能与资源边界测试使用，**不进入生产构建、不把生成的大文件提交进仓库**。

## 背景：两个独立上限

文档导入有两条互相独立的硬上限：

1. `MAX_IMPORT_BYTES = 32 MiB`（文件字节上限）。
2. `MAX_DOCUMENT_CHARS = 8,000,000` 与 `MAX_SEGMENTS = 100,000`（文本字符数与单元数上限）。

因此纯文本压缩包（DOCX/EPUB）即使按 8M 字符上限压缩后也很难单靠文本达到 32 MB。“接近 32 MB”的真实形态通常是**内嵌高清媒体/大图 + 正常文本量**。单元数上限支撑 NIST SP 800-53 级别（约 3 万单元）整本直接翻译，任务调度按每组 2,000 个可翻译段自动分组推进、一次性写回原格式；超过 10 万单元仍明确拒绝。

## 用法

```bash
# 生成到仓库外的目标目录（默认 ../qt-corpus/perf-corpus，与正向语料隔离）
python tools/perf-corpus/generate_perf_corpus.py [输出目录]
```

生成的样本（全部使用 `random.Random` 固定种子生成，可复现）：

| 文件 | 规模 | 预期行为 |
| --- | --- | --- |
| `near_20k_units_19900.docx` | ~19,800 单元，~1.6M 字符 | analyze + rebuild + 重分析通过，单元数一致 |
| `near_20k_units_19800.pdf` | 990 页 × 20 行 ≈ 19,800 单元（~2.2 MB） | analyze + rebuild 通过，单元数一致 |
| `near_32mb_media_31mb.docx` | 31 MB STORED 媒体 + ~14,000 段文本（~31.3 MB） | analyze + rebuild + 重分析通过 |
| `reject_over_32mb.docx` | 33 MB STORED 媒体（> 32 MiB） | 读取前按文件大小立即拒绝（< 1 ms） |
| `nist_scale_30000_units.docx` | 30,000 段（NIST SP 800-53 规模） | analyze 通过，自动分组推进 |
| `reject_over_100k_units.docx` | 100,050 段（> 100,000 单元上限） | analyze 阶段明确报错并提示拆分 |
| `reject_over_8m_chars.txt` | ~8.2M 字符 | analyze 阶段按字符上限明确拒绝 |
| `text_30mb_over_char_limit.txt` | 30 MB 纯文本（段数 < 100,000） | analyze 阶段按 8M 字符上限明确拒绝 |
| `near_32mb_scan_mixed.pdf` | ~31 MB：2 页文本（160 行）+ 5 页 1650×1300 RGB 扫描式图像（每页 ~6.4 MB 图像流） | analyze 提取文本页、保留图像流；rebuild 与重分析通过（接近 32 MiB 上限的混合扫描件） |

## 配套测量工具

`src-tauri/examples/document_perf_probe.rs`（不进入生产依赖）：

```bash
# release 批量测量（每文件独立子进程，隔离峰值 RSS；支持超时强杀）
cargo run --release --manifest-path src-tauri/Cargo.toml --example document_perf_probe -- \
  --input <样本目录> --out-dir <输出目录> --report <报告.json> --timeout-secs 180

# release 调度器/取消/暂停/并发导出场景（含 20,000 段完整任务与并发 4x 导出）
cargo run --release --manifest-path src-tauri/Cargo.toml --example document_perf_probe -- \
  --scenarios --report <场景报告.json>
```

> Windows 注意：`cargo` 依赖 mtime 判断增量编译。若用脚本恢复文件备份，请确保使用覆盖写入（刷新 mtime）或执行 `cargo clean -p quicktranslate --release` 后再编译，避免链接到旧 `.rlib` 产生与源码不符的测量结果。
