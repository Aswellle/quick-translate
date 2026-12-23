// 纯文本与 RTF 适配器。
// TXT 直接按字节锚点写回段落；RTF 本轮仅提供文本提取导出（.txt），
// 不伪装成 RTF 结构保留。

use crate::domain::document_import::{import_document, DocFormat};

use super::patch::{apply_spans, single_line, unit_id};
use super::text_encoding::{decode_text_preserve, encode_text_preserve};
use super::{
    base_capabilities, AdapterAnalysis, AdapterError, DocumentAdapter, DocumentManifest,
    ExportArtifact, ExportStats, PackagePartSummary, RawSpan, StructurePreservation, TextAnchor,
    TextRole, TextUnit,
};

pub(crate) static PLAIN_ADAPTER: PlainAdapter = PlainAdapter;

pub(crate) struct PlainAdapter;

/// 把文本切成段落（以空行为界），返回核心文本在原文中的精确字节范围。
fn split_paragraphs(text: &str) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    let mut cur_start: Option<usize> = None;
    let mut cur_end = 0usize;
    let mut pos = 0usize;
    for line_with_nl in text.split_inclusive('\n') {
        let line_start = pos;
        pos += line_with_nl.len();
        let line = line_with_nl.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            if let Some(start) = cur_start.take() {
                if cur_end > start {
                    out.push((text[start..cur_end].to_string(), start, cur_end));
                }
            }
            continue;
        }
        let leading = line.len() - line.trim_start().len();
        let trail = line.trim_end().len();
        if trail > leading {
            let core_start = line_start + leading;
            let core_end = line_start + trail;
            if cur_start.is_none() {
                cur_start = Some(core_start);
            }
            cur_end = core_end;
        }
    }
    if let Some(start) = cur_start {
        if cur_end > start {
            out.push((text[start..cur_end].to_string(), start, cur_end));
        }
    }
    out
}

fn build_units(text: &str, part: &str, prefix: &str) -> Vec<TextUnit> {
    let mut units = Vec::new();
    for (source_text, start, end) in split_paragraphs(text) {
        let raw = text[start..end].to_string();
        let id = unit_id(prefix, part, units.len());
        let anchor = TextAnchor::TextSpans {
            part: part.to_string(),
            spans: vec![RawSpan { start, end, raw }],
        };
        units.push(TextUnit::new(
            id,
            units.len(),
            TextRole::Body,
            part,
            source_text,
            String::new(),
            String::new(),
            anchor,
        ));
    }
    units
}

impl PlainAdapter {
    fn is_rtf(file_name: &str) -> bool {
        super::extension_of(file_name) == "rtf"
    }
}

impl DocumentAdapter for PlainAdapter {
    fn format(&self) -> DocFormat {
        DocFormat::PlainText
    }

    fn analyze(&self, source: &[u8], file_name: &str) -> Result<AdapterAnalysis, AdapterError> {
        let is_rtf = Self::is_rtf(file_name);
        if is_rtf {
            let imported = import_document(source, file_name)?;
            // 让 RTF 走独立分支：用 PlainAdapter 处理时以 format PlainText 注册会
            // 与 TXT 混淆，因此这里通过特殊的导出扩展名和锚点 part 区分。
            let units = build_units(&imported.text, "extracted", "rtf");
            let mut caps = base_capabilities(
                "rtf-text",
                DocFormat::PlainText,
                StructurePreservation::TextOnly,
                false,
                true,
                "txt",
                "text/plain",
            );
            caps.notes
                .push("RTF 当前仅提取纯文本导出为 .txt，不保留原版式".to_string());
            return Ok(AdapterAnalysis {
                capabilities: caps,
                parts: vec![PackagePartSummary {
                    path: String::new(),
                    size: source.len() as u64,
                    role: "rtf_text_extract".to_string(),
                }],
                warnings: vec![super::DocumentWarning::new(
                    "rtf_text_only",
                    "RTF 仅支持提取文本导出为 .txt，不保留原版式",
                )],
                units,
            });
        }
        let (decoded, encoding) = decode_text_preserve(source)?;
        let units = build_units(&decoded, "", "txt");
        let mut caps = base_capabilities(
            "plain-text",
            DocFormat::PlainText,
            StructurePreservation::Full,
            true,
            true,
            "txt",
            "text/plain",
        );
        caps.notes.push(format!("源编码：{}", encoding.label()));
        Ok(AdapterAnalysis {
            capabilities: caps,
            parts: vec![PackagePartSummary {
                path: String::new(),
                size: source.len() as u64,
                role: "plain_text".to_string(),
            }],
            warnings: Vec::new(),
            units,
        })
    }

    fn rebuild(
        &self,
        source: &[u8],
        manifest: &DocumentManifest,
        units: &[TextUnit],
        translations: &[Option<String>],
    ) -> Result<ExportArtifact, AdapterError> {
        let is_rtf = manifest.adapter_id == "rtf-text";
        if is_rtf {
            let imported = import_document(source, "dummy.rtf")?;
            let mut spans = Vec::new();
            let mut replacements = Vec::new();
            for (unit, translation) in units.iter().zip(translations.iter()) {
                let Some(translated) = translation else {
                    continue;
                };
                let TextAnchor::TextSpans {
                    spans: unit_spans, ..
                } = &unit.anchor
                else {
                    return Err(AdapterError::InvalidAnchor("RTF 锚点类型错误".to_string()));
                };
                let span = unit_spans
                    .first()
                    .ok_or_else(|| AdapterError::InvalidAnchor("RTF 锚点为空".to_string()))?;
                spans.push(span.clone());
                replacements.push(single_line(translated));
            }
            let merged = apply_spans(&imported.text, &spans, &replacements, "rtf")?;
            let mut bytes = merged.into_bytes();
            if bytes.is_empty() {
                bytes.push(b'\n');
            }
            return Ok(ExportArtifact {
                extension: "txt".to_string(),
                mime_type: "text/plain".to_string(),
                bytes,
                structure_preservation: StructurePreservation::TextOnly,
                warnings: manifest.warnings.clone(),
                stats: ExportStats {
                    total_units: units.len(),
                    translated_units: 0,
                    retained_units: 0,
                    failed_units: 0,
                    bytes: 0,
                },
            });
        }
        let (decoded, encoding) = decode_text_preserve(source)?;
        let mut spans = Vec::new();
        let mut replacements = Vec::new();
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
                    "纯文本锚点类型错误".to_string(),
                ));
            };
            if !part.is_empty() || unit_spans.len() != 1 {
                return Err(AdapterError::InvalidAnchor(
                    "纯文本锚点格式错误".to_string(),
                ));
            }
            spans.push(unit_spans[0].clone());
            replacements.push(single_line(translated));
        }
        let patched = if spans.is_empty() {
            decoded
        } else {
            apply_spans(&decoded, &spans, &replacements, "plain-text")?
        };
        let bytes = encode_text_preserve(&patched, encoding)?;
        Ok(ExportArtifact {
            extension: manifest.export_extension.clone(),
            mime_type: manifest.mime_type.clone(),
            bytes,
            structure_preservation: StructurePreservation::Full,
            warnings: manifest.warnings.clone(),
            stats: ExportStats {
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
        manifest: &DocumentManifest,
        rebuilt: &[u8],
    ) -> Result<(), AdapterError> {
        if manifest.adapter_id == "rtf-text" {
            let _ = import_document(source, "dummy.rtf")?;
            if std::str::from_utf8(rebuilt).is_err() {
                return Err(AdapterError::ExportFailed(
                    "RTF 文本导出不是有效 UTF-8".to_string(),
                ));
            }
            return Ok(());
        }
        let (_, orig_enc) = decode_text_preserve(source)?;
        let (text, new_enc) = decode_text_preserve(rebuilt)?;
        if orig_enc.label() != new_enc.label() {
            return Err(AdapterError::ExportFailed(
                "纯文本导出编码与源文件不一致".to_string(),
            ));
        }
        if text.trim().is_empty() {
            return Err(AdapterError::ExportFailed("导出的纯文本为空".to_string()));
        }
        Ok(())
    }

    fn export_extension(&self, source_name: &str) -> Option<String> {
        if Self::is_rtf(source_name) {
            Some("txt".to_string())
        } else {
            let ext = super::extension_of(source_name);
            if ext.is_empty() {
                Some("txt".to_string())
            } else {
                Some(ext)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::domain::document_adapter::{StructuredDocument, UnitResult};

    #[test]
    fn plain_text_round_trip_preserves_whitespace_and_crlf() {
        let src = "First paragraph.\r\n\r\nSecond line one\r\nSecond line two\r\n";
        let doc = StructuredDocument::analyze(src.as_bytes(), "note.txt").unwrap();
        assert_eq!(doc.units.len(), 2);
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, "译文"))
            .collect();
        let out = String::from_utf8(doc.rebuild(&results).unwrap().bytes).unwrap();
        assert_eq!(out, "译文\r\n\r\n译文\r\n");
        assert!(out.ends_with("\r\n"));
    }

    #[test]
    fn plain_text_empty_is_rejected() {
        assert!(StructuredDocument::analyze(b" \n\n\t", "empty.txt").is_err());
    }
}
