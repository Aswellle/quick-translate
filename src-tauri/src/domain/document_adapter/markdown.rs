// Markdown 适配器：基于 pulldown-cmark 的 source offset 只替换可见文本节点。
// 标题、列表、引用、表格、链接文字、强调等结构标记保持原字节不动；
// 代码块、行内代码、图片、HTML 块、Frontmatter 与 URL 不翻译。

use pulldown_cmark::{Event, Options, Parser, Tag};

use crate::domain::document_import::DocFormat;

use super::patch::{apply_spans, single_line, split_ws, unit_id};
use super::text_encoding::{decode_text_preserve, encode_text_preserve};
use super::{
    base_capabilities, dedup_warnings, AdapterAnalysis, AdapterError, DocumentAdapter,
    DocumentManifest, DocumentWarning, ExportArtifact, RawSpan, StructurePreservation, TextAnchor,
    TextRole, TextUnit,
};

pub(crate) static MARKDOWN_ADAPTER: MarkdownAdapter = MarkdownAdapter;

pub(crate) struct MarkdownAdapter;

fn options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
}

#[derive(Default)]
struct Frame {
    skip: bool,
    role: Option<TextRole>,
}

struct Extracted {
    units: Vec<TextUnit>,
    warnings: Vec<DocumentWarning>,
}

struct PendingText {
    start: usize,
    end: usize,
    text: String,
    role: TextRole,
}

fn flush_pending(
    pending: &mut Option<PendingText>,
    source: &str,
    units: &mut Vec<TextUnit>,
) -> Result<(), AdapterError> {
    let Some(pending) = pending.take() else {
        return Ok(());
    };
    let trimmed = split_ws(&pending.text);
    if trimmed.text.is_empty() {
        return Ok(());
    }
    if pending.start > pending.end
        || pending.end > source.len()
        || !source.is_char_boundary(pending.start)
        || !source.is_char_boundary(pending.end)
    {
        return Err(AdapterError::ParseFailed(
            "Markdown 文本范围越界".to_string(),
        ));
    }
    let raw = source[pending.start..pending.end].to_string();
    if raw.trim().is_empty() {
        return Ok(());
    }
    let id = unit_id("md", "", units.len());
    let anchor = TextAnchor::TextSpans {
        part: String::new(),
        spans: vec![RawSpan {
            start: pending.start,
            end: pending.end,
            raw,
        }],
    };
    units.push(TextUnit::new(
        id,
        units.len(),
        pending.role,
        "",
        trimmed.text,
        trimmed.leading,
        trimmed.trailing,
        anchor,
    ));
    Ok(())
}

fn extract(source: &str) -> Result<Extracted, AdapterError> {
    let mut units = Vec::new();
    let mut warnings = Vec::new();
    let mut frames: Vec<Frame> = Vec::new();
    let mut skipped_code = 0usize;
    let mut skipped_html = 0usize;
    let mut skipped_frontmatter = 0usize;
    let mut skipped_image = 0usize;
    let mut pending: Option<PendingText> = None;

    let parser = Parser::new_ext(source, options()).into_offset_iter();
    for (event, range) in parser {
        if !matches!(&event, Event::Text(_)) {
            flush_pending(&mut pending, source, &mut units)?;
        }
        match event {
            Event::Start(tag) => {
                let frame = match &tag {
                    Tag::CodeBlock(_) => {
                        skipped_code += 1;
                        Frame {
                            skip: true,
                            ..Default::default()
                        }
                    }
                    Tag::HtmlBlock => {
                        skipped_html += 1;
                        Frame {
                            skip: true,
                            ..Default::default()
                        }
                    }
                    Tag::MetadataBlock(_) => {
                        skipped_frontmatter += 1;
                        Frame {
                            skip: true,
                            ..Default::default()
                        }
                    }
                    Tag::Image { .. } => {
                        skipped_image += 1;
                        Frame {
                            skip: true,
                            ..Default::default()
                        }
                    }
                    Tag::Heading { .. } => Frame {
                        skip: false,
                        role: Some(TextRole::Heading),
                    },
                    Tag::Item => Frame {
                        skip: false,
                        role: Some(TextRole::ListItem),
                    },
                    Tag::BlockQuote(_) => Frame {
                        skip: false,
                        role: Some(TextRole::Quote),
                    },
                    Tag::TableHead | Tag::TableCell => Frame {
                        skip: false,
                        role: Some(TextRole::TableCell),
                    },
                    Tag::Link { .. } => Frame {
                        skip: false,
                        role: Some(TextRole::Link),
                    },
                    _ => Frame::default(),
                };
                frames.push(frame);
            }
            Event::End(_) => {
                frames.pop();
            }
            Event::Text(text) => {
                if frames.iter().any(|f| f.skip) {
                    continue;
                }
                if range.start > range.end || range.end > source.len() {
                    return Err(AdapterError::ParseFailed(
                        "Markdown 文本范围越界".to_string(),
                    ));
                }
                if !source.is_char_boundary(range.start) || !source.is_char_boundary(range.end) {
                    return Err(AdapterError::ParseFailed(
                        "Markdown 文本范围不在字符边界".to_string(),
                    ));
                }
                let role = frames
                    .iter()
                    .rev()
                    .find_map(|f| f.role.clone())
                    .unwrap_or(TextRole::MarkdownText);
                let decoded = text.as_ref();
                // 转义标点/实体等内容会被解析器拆成相邻的 Text 事件；
                // 事件 range 不含转义反斜杠，且仅在同一角色、中间只隔转义
                // 反斜杠时合并，保持段落语义单元完整并避免写回后残留反斜杠。
                if let Some(current) = pending.as_mut() {
                    let gap_is_escape = current.end < range.start
                        && source.as_bytes()[current.end..range.start]
                            .iter()
                            .all(|byte| *byte == b'\\');
                    if (current.end == range.start || gap_is_escape) && current.role == role {
                        current.text.push_str(decoded);
                        current.end = range.end;
                        continue;
                    }
                }
                flush_pending(&mut pending, source, &mut units)?;
                let mut start = range.start;
                while start > 0 && source.as_bytes()[start - 1] == b'\\' {
                    start -= 1;
                }
                pending = Some(PendingText {
                    start,
                    end: range.end,
                    text: decoded.to_string(),
                    role,
                });
            }
            _ => {}
        }
    }
    flush_pending(&mut pending, source, &mut units)?;

    if skipped_code > 0 {
        warnings.push(DocumentWarning::new(
            "markdown_code_preserved",
            "代码块与行内代码保持原样，不参与翻译",
        ));
    }
    if skipped_html > 0 {
        warnings.push(DocumentWarning::new(
            "markdown_html_preserved",
            "内嵌 HTML 块保持原样，不参与翻译",
        ));
    }
    if skipped_frontmatter > 0 {
        warnings.push(DocumentWarning::new(
            "markdown_frontmatter_preserved",
            "文档开头的元数据（标题、标签等配置块）保持原样，不参与翻译",
        ));
    }
    if skipped_image > 0 {
        warnings.push(DocumentWarning::new(
            "markdown_image_alt_preserved",
            "图片链接与替代文本保持原样，不参与翻译",
        ));
    }

    Ok(Extracted { units, warnings })
}

/// 转义译文中的 Markdown 结构字符，避免译文改变文档结构或渲染。
pub(crate) fn escape_markdown_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for (i, c) in text.chars().enumerate() {
        match c {
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '&' | '#' | '|' | '~' => {
                out.push('\\');
                out.push(c);
            }
            '-' | '+' | '=' if i == 0 => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

impl DocumentAdapter for MarkdownAdapter {
    fn format(&self) -> DocFormat {
        DocFormat::Markdown
    }

    fn analyze(&self, source: &[u8], _file_name: &str) -> Result<AdapterAnalysis, AdapterError> {
        let (decoded, encoding) = decode_text_preserve(source)?;
        let extracted = extract(&decoded)?;
        let mut capabilities = base_capabilities(
            "markdown",
            DocFormat::Markdown,
            StructurePreservation::Full,
            true,
            true,
            "md",
            "text/markdown",
        );
        capabilities
            .notes
            .push(format!("源编码：{}", encoding.label()));
        let parts = vec![super::PackagePartSummary {
            path: String::new(),
            size: source.len() as u64,
            role: "markdown".to_string(),
        }];
        Ok(AdapterAnalysis {
            capabilities,
            parts,
            warnings: dedup_warnings(extracted.warnings),
            units: extracted.units,
        })
    }

    fn rebuild(
        &self,
        source: &[u8],
        manifest: &DocumentManifest,
        units: &[TextUnit],
        translations: &[Option<String>],
    ) -> Result<ExportArtifact, AdapterError> {
        let (decoded, encoding) = decode_text_preserve(source)?;
        let mut spans = Vec::new();
        let mut replacements = Vec::new();
        let mut warnings = manifest.warnings.clone();
        for (unit, translation) in units.iter().zip(translations.iter()) {
            let Some(translated) = translation else {
                continue;
            };
            let TextAnchor::TextSpans {
                part,
                spans: unit_spans,
            } = &unit.anchor
            else {
                return Err(AdapterError::InvalidAnchor(
                    "Markdown 单元锚点类型不正确".to_string(),
                ));
            };
            if !part.is_empty() || unit_spans.len() != 1 {
                return Err(AdapterError::InvalidAnchor(
                    "Markdown 单元锚点格式不正确".to_string(),
                ));
            }
            let cleaned = single_line(translated);
            let escaped = escape_markdown_text(&cleaned);
            let replacement = format!("{}{}{}", unit.leading_ws, escaped, unit.trailing_ws);
            spans.push(unit_spans[0].clone());
            replacements.push(replacement);
        }
        let rebuilt_text = if spans.is_empty() {
            decoded
        } else {
            apply_spans(&decoded, &spans, &replacements, "markdown")?
        };
        let bytes = encode_text_preserve(&rebuilt_text, encoding)?;
        // 重建后仍必须能被解析（不会产生非法结构）；解析器无报错接口，
        // 这里至少确认重新提取不会失败。
        let _ = extract(&rebuilt_text)?;
        warnings.push(DocumentWarning::new(
            "markdown_reflow",
            "译文长度变化可能引起段落换行变化；请检查表格列宽与标题层级",
        ));
        Ok(ExportArtifact {
            extension: manifest.export_extension.clone(),
            mime_type: manifest.mime_type.clone(),
            bytes,
            structure_preservation: StructurePreservation::Full,
            warnings,
            stats: super::ExportStats {
                total_units: units.len(),
                translated_units: 0,
                retained_units: 0,
                failed_units: 0,
                bytes: 0,
            },
        })
    }

    fn validate_rebuild(
        &self,
        source: &[u8],
        _manifest: &DocumentManifest,
        rebuilt: &[u8],
    ) -> Result<(), AdapterError> {
        let (orig_text, orig_enc) = decode_text_preserve(source)?;
        let (new_text, new_enc) = decode_text_preserve(rebuilt)?;
        if orig_enc.label() != new_enc.label() {
            return Err(AdapterError::ExportFailed(
                "Markdown 导出编码与源文件不一致".to_string(),
            ));
        }
        let _ = orig_text;
        let _ = extract(&new_text)?;
        Ok(())
    }

    fn export_extension(&self, source_name: &str) -> Option<String> {
        let ext = super::extension_of(source_name);
        if ext.is_empty() {
            Some("md".to_string())
        } else {
            Some(ext)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::domain::document_adapter::StructuredDocument;

    #[test]
    fn markdown_structure_is_preserved_on_round_trip() {
        let src = "---\ntitle: Demo\n---\n\n# Hello *world*\n\n- item one\n- item two\n\n```rust\nlet x = 1;\n```\n\n| A | B |\n|---|---|\n| cell | [link](https://example.com) |\n";
        let bytes = src.as_bytes();
        let doc = StructuredDocument::analyze(bytes, "sample.md").unwrap();
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| super::super::UnitResult::done(u, format!("译:{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let out = String::from_utf8(artifact.bytes).unwrap();
        assert!(out.contains("# 译:Hello *译:world*"));
        assert!(out.contains("- 译:item one"));
        assert!(out.contains("```rust\nlet x = 1;\n```"));
        assert!(out.contains("(https://example.com)"));
        assert!(out.contains("title: Demo"));
        assert!(out.starts_with("---\ntitle: Demo\n---"));
    }

    #[test]
    fn markdown_translation_cannot_inject_structure() {
        let src = "plain text\n";
        let doc = StructuredDocument::analyze(src.as_bytes(), "a.md").unwrap();
        let results = vec![super::super::UnitResult::done(
            &doc.units[0],
            "# [evil](http://x) *bold*",
        )];
        let out = String::from_utf8(doc.rebuild(&results).unwrap().bytes).unwrap();
        assert!(out.starts_with("\\# \\[evil\\](http://x) \\*bold\\*"));
        assert_eq!(out.matches('\n').count(), 1);
    }

    #[test]
    fn markdown_preserves_bom_and_crlf() {
        let mut src = vec![0xEF, 0xBB, 0xBF];
        src.extend_from_slice(b"Hello\r\n");
        let doc = StructuredDocument::analyze(&src, "bom.md").unwrap();
        let results = vec![super::super::UnitResult::done(&doc.units[0], "你好")];
        let out = doc.rebuild(&results).unwrap().bytes;
        assert!(out.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert!(out.ends_with(b"\r\n"));
        assert!(String::from_utf8_lossy(&out).contains("你好"));
    }

    #[test]
    fn markdown_escaped_punctuation_reanalyzes_as_single_unit() {
        let src = "Hello world\n";
        let doc = StructuredDocument::analyze(src.as_bytes(), "plain.md").unwrap();
        assert_eq!(doc.units.len(), 1);
        let translated = "[T] Hello & world *bold* `code`";
        let results = vec![super::super::UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        let out = String::from_utf8(artifact.bytes.clone()).unwrap();
        assert!(out.contains("\\[T\\] Hello \\& world \\*bold\\* \\`code\\`"));
        let reanalyzed = StructuredDocument::analyze(&artifact.bytes, "out.md").unwrap();
        assert_eq!(reanalyzed.units.len(), 1);
        assert_eq!(reanalyzed.units[0].source_text, translated);
    }
}
