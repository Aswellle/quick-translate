// EPUB 适配器：沿 META-INF/container.xml → OPF → spine 顺序读取 XHTML 正文，
// 只替换可见文本节点；OPF、导航/NCX、CSS、字体、图片、音视频、媒体叠加层
// 及其它资源条目原样保留。

use std::collections::{HashMap, HashSet};

use crate::domain::document_import::{resolve_zip_path, DocFormat};

use super::html::{escape_html_attr, escape_html_text, extract_with_part};
use super::patch::{apply_spans, single_line};
use super::text_encoding::{decode_text_preserve, encode_text_preserve};
use super::xml_patch::{attr_value, scan_xml, XmlEvent};
use super::zip_patch::{
    list_entries, read_entries_text, read_entry, rebuild_zip, verify_mimetype,
    verify_untouched_parts,
};
use super::{
    base_capabilities, dedup_warnings, AdapterAnalysis, AdapterError, DocumentAdapter,
    DocumentManifest, DocumentWarning, ExportArtifact, PackagePartSummary, StructurePreservation,
    TextAnchor, TextRole, TextUnit,
};

pub(crate) static EPUB_ADAPTER: EpubAdapter = EpubAdapter;

pub(crate) struct EpubAdapter;

const EPUB_MIMETYPE: &str = "application/epub+zip";
const CONTAINER: &str = "META-INF/container.xml";

fn dirname(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
}

fn find_opf_path(source: &[u8], entries: &[PackagePartSummary]) -> Result<String, AdapterError> {
    if !entries.iter().any(|e| e.path == CONTAINER) {
        return Err(AdapterError::MalformedArchive(
            "EPUB 缺少 META-INF/container.xml".to_string(),
        ));
    }
    let sources = read_entries_text(source, &[CONTAINER.to_string()])?;
    let xml = sources.get(CONTAINER).unwrap();
    let mut opf = None;
    scan_xml(xml, |event| {
        if let XmlEvent::Start { local, attrs, .. } = event {
            if local == "rootfile" && opf.is_none() {
                if let Some(path) = attr_value(&attrs, "full-path") {
                    let resolved = resolve_zip_path("", path).ok_or_else(|| {
                        AdapterError::MalformedArchive(
                            "container.xml 的 rootfile 路径不合法".to_string(),
                        )
                    })?;
                    opf = Some(resolved);
                }
            }
        }
        Ok(())
    })?;
    let opf = opf.ok_or_else(|| {
        AdapterError::MalformedArchive("container.xml 中没有 rootfile".to_string())
    })?;
    if !entries.iter().any(|e| e.path == opf) {
        return Err(AdapterError::MalformedArchive(format!(
            "EPUB 缺少 OPF：{}",
            opf
        )));
    }
    Ok(opf)
}

struct OpfInfo {
    spine: Vec<String>,
    has_scripts: bool,
}

fn parse_opf(
    xml: &str,
    opf_path: &str,
    existing: &HashSet<String>,
) -> Result<OpfInfo, AdapterError> {
    let base = dirname(opf_path);
    let mut manifest: HashMap<String, (String, String, String)> = HashMap::new();
    let mut spine_ids = Vec::new();
    let mut has_scripts = false;
    scan_xml(xml, |event| {
        if let XmlEvent::Start { local, attrs, .. } = event {
            match local.as_str() {
                "item" => {
                    let id = attr_value(&attrs, "id").unwrap_or("").to_string();
                    let href = attr_value(&attrs, "href").unwrap_or("");
                    let media = attr_value(&attrs, "media-type")
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let props = attr_value(&attrs, "properties").unwrap_or("").to_string();
                    if let Some(path) = resolve_zip_path(&base, href) {
                        if existing.contains(&path) {
                            manifest.insert(id.clone(), (path.clone(), media, props));
                        }
                    }
                }
                "itemref" => {
                    if let Some(idref) = attr_value(&attrs, "idref") {
                        spine_ids.push(idref.to_string());
                    }
                }
                _ => {}
            }
        }
        Ok(())
    })?;
    let mut spine = Vec::new();
    for id in spine_ids {
        if let Some((path, media, props)) = manifest.get(&id) {
            let is_xhtml = media.contains("xhtml")
                || media.contains("html")
                || path.ends_with(".xhtml")
                || path.ends_with(".html")
                || path.ends_with(".htm");
            if props.split_whitespace().any(|p| p == "scripted") {
                has_scripts = true;
            }
            // 导航文档（properties="nav"）即使出现在 spine 中也保持原样，
            // 不默认修改目录文字（与 OPF/nav 保留策略一致）。
            if props.split_whitespace().any(|p| p == "nav") {
                continue;
            }
            if is_xhtml && !spine.contains(path) {
                spine.push(path.clone());
            }
        }
    }
    if spine.is_empty() {
        return Err(AdapterError::MalformedArchive(
            "EPUB 的 spine 中没有可读取的 XHTML 文档".to_string(),
        ));
    }
    Ok(OpfInfo { spine, has_scripts })
}

fn discover_spine(source: &[u8], entries: &[PackagePartSummary]) -> Result<OpfInfo, AdapterError> {
    let opf_path = find_opf_path(source, entries)?;
    let sources = read_entries_text(source, std::slice::from_ref(&opf_path))?;
    let opf_xml = sources.get(&opf_path).unwrap();
    let existing: HashSet<String> = entries
        .iter()
        .filter(|e| e.role != "directory")
        .map(|e| e.path.clone())
        .collect();
    parse_opf(opf_xml, &opf_path, &existing)
}

impl DocumentAdapter for EpubAdapter {
    fn format(&self) -> DocFormat {
        DocFormat::Epub
    }

    fn analyze(&self, source: &[u8], _file_name: &str) -> Result<AdapterAnalysis, AdapterError> {
        verify_mimetype(source, EPUB_MIMETYPE)?;
        let mut parts = list_entries(source)?;
        let info = discover_spine(source, &parts)?;
        let spine_set: HashSet<&str> = info.spine.iter().map(|s| s.as_str()).collect();
        for p in &mut parts {
            if spine_set.contains(p.path.as_str()) {
                p.role = "epub_xhtml".to_string();
            } else if p.path == "mimetype" {
                p.role = "epub_mimetype".to_string();
            } else if p.role != "directory" {
                p.role = "preserved".to_string();
            }
        }
        let mut units = Vec::new();
        let mut warnings = Vec::new();
        for part in &info.spine {
            let bytes = read_entry(source, part)?;
            let (decoded, _) = decode_text_preserve(&bytes)?;
            let extracted = extract_with_part(&decoded, part, "epub")?;
            units.extend(extracted.units);
            warnings.extend(extracted.warnings);
        }
        if info.has_scripts {
            warnings.push(DocumentWarning::new(
                "epub_scripts_preserved",
                "EPUB 中的脚本与交互内容保持原样，不会执行",
            ));
        }
        warnings.push(DocumentWarning::new(
            "epub_preserved_resources",
            "翻译 spine 正文文本与提示类属性（alt/title/aria-label 等）；OPF、目录、CSS、字体、图片与媒体资源保持原样",
        ));
        let caps = base_capabilities(
            "epub",
            DocFormat::Epub,
            StructurePreservation::Full,
            true,
            true,
            "epub",
            EPUB_MIMETYPE,
        );
        Ok(AdapterAnalysis {
            capabilities: caps,
            parts,
            warnings: dedup_warnings(warnings),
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
        let mut per_part: HashMap<String, (Vec<super::RawSpan>, Vec<String>)> = HashMap::new();
        for (unit, translation) in units.iter().zip(translations.iter()) {
            let Some(translated) = translation else {
                continue;
            };
            let TextAnchor::TextSpans { part, spans } = &unit.anchor else {
                return Err(AdapterError::InvalidAnchor(
                    "EPUB 文本单元锚点类型错误".to_string(),
                ));
            };
            if spans.len() != 1 {
                return Err(AdapterError::InvalidAnchor(
                    "EPUB 文本单元锚点格式错误".to_string(),
                ));
            }
            let line = single_line(translated);
            let escaped = if unit.role == TextRole::Attribute {
                escape_html_attr(&line)
            } else {
                escape_html_text(&line)
            };
            let replacement = format!("{}{}{}", unit.leading_ws, escaped, unit.trailing_ws);
            let entry = per_part.entry(part.clone()).or_default();
            entry.0.push(spans[0].clone());
            entry.1.push(replacement);
        }
        let mut replacements: HashMap<String, Vec<u8>> = HashMap::new();
        for (part, (spans, repls)) in per_part {
            let bytes = read_entry(source, &part)?;
            let (decoded, encoding) = decode_text_preserve(&bytes)?;
            let patched = apply_spans(&decoded, &spans, &repls, &part)?;
            replacements.insert(part, encode_text_preserve(&patched, encoding)?);
        }
        let bytes = rebuild_zip(source, &replacements)?;
        Ok(ExportArtifact {
            extension: manifest.export_extension.clone(),
            mime_type: manifest.mime_type.clone(),
            bytes,
            structure_preservation: StructurePreservation::Full,
            warnings: manifest.warnings.clone(),
            stats: super::ExportStats::default_for(units.len()),
        })
    }

    fn validate_rebuild(
        &self,
        source: &[u8],
        manifest: &DocumentManifest,
        rebuilt: &[u8],
    ) -> Result<(), AdapterError> {
        verify_mimetype(rebuilt, EPUB_MIMETYPE)?;
        let modified: HashSet<String> = manifest
            .parts
            .iter()
            .filter(|p| p.role == "epub_xhtml")
            .map(|p| p.path.clone())
            .collect();
        verify_untouched_parts(source, rebuilt, &modified)?;
        for part in &modified {
            let bytes = read_entry(rebuilt, part)?;
            let (decoded, _) = decode_text_preserve(&bytes)?;
            let _ = extract_with_part(&decoded, part, "epub")?;
        }
        Ok(())
    }

    fn export_extension(&self, source_name: &str) -> Option<String> {
        let ext = super::extension_of(source_name);
        if ext.is_empty() {
            Some("epub".to_string())
        } else {
            Some(ext)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{StructuredDocument, UnitResult};
    use std::io::Write;

    fn build_epub(entries: &[(&str, &[u8])], extra: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let stored = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            zip.start_file("mimetype", stored).unwrap();
            zip.write_all(b"application/epub+zip").unwrap();
            let deflated = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, data) in entries {
                zip.start_file(*name, deflated).unwrap();
                zip.write_all(data).unwrap();
            }
            for (name, data) in extra {
                zip.start_file(*name, deflated).unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn epub_follows_spine_and_preserves_resources() {
        let container = r#"<?xml version="1.0"?><container xmlns="urn:oasis:names:tc:opendocument:xmlns:container" version="1.0"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
        let opf = r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><manifest>
<item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
<item id="css" href="style.css" media-type="text/css"/>
<item id="c1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
<item id="c2" href="text/ch2.xhtml" media-type="application/xhtml+xml"/>
</manifest><spine><itemref idref="nav"/><itemref idref="c1"/><itemref idref="c2"/></spine></package>"#;
        let ch1 = br#"<?xml version="1.0" encoding="UTF-8"?><html xmlns="http://www.w3.org/1999/xhtml"><head><title>Head</title><link rel="stylesheet" href="../style.css"/></head><body><h1>Chapter One</h1><p>Hello <b>reader</b> &amp; friend.</p><script>evil()</script></body></html>"#;
        let ch2 = br#"<html><body><p>Second chapter</p><img src="../img/a.png" alt="cover"/></body></html>"#;
        let nav =
            b"<html><body><nav><a href='text/ch1.xhtml'>Table of Contents</a></nav></body></html>";
        let css = b"h1 { color: red; }";
        let img = &[9u8, 8, 7, 6];
        let bytes = build_epub(
            &[
                ("META-INF/container.xml", container.as_bytes()),
                ("OEBPS/content.opf", opf.as_bytes()),
                ("OEBPS/nav.xhtml", nav),
                ("OEBPS/style.css", css),
                ("OEBPS/text/ch1.xhtml", ch1),
                ("OEBPS/text/ch2.xhtml", ch2),
            ],
            &[("OEBPS/img/a.png", img)],
        );
        let doc = StructuredDocument::analyze(&bytes, "book.epub").unwrap();
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"Chapter One"));
        assert!(texts.contains(&"Hello"));
        assert!(texts.contains(&"reader"));
        assert!(texts.contains(&"Second chapter"));
        assert!(!texts.iter().any(|t| t.contains("Table of Contents")));
        assert!(!texts.iter().any(|t| t.contains("Head")));
        assert!(!texts.iter().any(|t| t.contains("evil")));
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&artifact.bytes)).unwrap();
        let mut nav_out = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("OEBPS/nav.xhtml").unwrap(),
            &mut nav_out,
        )
        .unwrap();
        assert!(nav_out.contains("Table of Contents"));
        assert!(!nav_out.contains("译"), "spine 中的 nav 文档也必须保持原样");
        let mut css_out = Vec::new();
        std::io::Read::read_to_end(
            &mut archive.by_name("OEBPS/style.css").unwrap(),
            &mut css_out,
        )
        .unwrap();
        assert_eq!(css_out, css);
        let mut img_out = Vec::new();
        std::io::Read::read_to_end(
            &mut archive.by_name("OEBPS/img/a.png").unwrap(),
            &mut img_out,
        )
        .unwrap();
        assert_eq!(img_out, img);
        let out = StructuredDocument::analyze(&artifact.bytes, "out.epub").unwrap();
        let out_texts: Vec<_> = out.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(out_texts.contains(&"译Chapter One"));
    }

    #[test]
    fn epub_translates_image_alt_and_escapes_quotes() {
        let container = r#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
        let opf = r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata><title>T</title><language>en</language></metadata><manifest><item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c1"/></spine></package>"#;
        let ch1 = br#"<?xml version="1.0" encoding="UTF-8"?><html xmlns="http://www.w3.org/1999/xhtml"><body><img src="a.png" alt="Cover image" title="Front cover"/><p>Body text</p></body></html>"#;
        let bytes = build_epub(
            &[
                ("META-INF/container.xml", container.as_bytes()),
                ("OEBPS/content.opf", opf.as_bytes()),
                ("OEBPS/c1.xhtml", ch1),
            ],
            &[],
        );
        let doc = StructuredDocument::analyze(&bytes, "book.epub").unwrap();
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| {
                let out = if u.role == super::TextRole::Attribute {
                    "封面 \"图\" '像'"
                } else {
                    "正文"
                };
                UnitResult::done(u, out)
            })
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&artifact.bytes)).unwrap();
        let mut c1_out = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("OEBPS/c1.xhtml").unwrap(), &mut c1_out)
            .unwrap();
        assert!(
            c1_out.contains(r#"alt="封面 &quot;图&quot; &#39;像&#39;"#),
            "{c1_out}"
        );
        assert!(
            c1_out.contains(r#"title="封面 &quot;图&quot; &#39;像&#39;""#),
            "{c1_out}"
        );
        assert!(c1_out.contains(r#"src="a.png""#));
        assert!(c1_out.contains("<p>正文</p>"));
    }

    #[test]
    fn epub_validate_rebuild_rejects_tampered_stylesheets_scripts_and_opf() {
        use super::{DocumentAdapter, EpubAdapter};
        let container = r#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
        let opf = r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata><title>T</title><language>en</language></metadata><manifest><item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/><item id="css" href="style.css" media-type="text/css"/><item id="js" href="app.js" media-type="application/javascript"/></manifest><spine><itemref idref="c1"/></spine></package>"#;
        let ch1 = br#"<?xml version="1.0" encoding="UTF-8"?><html xmlns="http://www.w3.org/1999/xhtml"><body><p title="Chapter tip">Original body</p></body></html>"#;
        let css = b"p { color: black; }";
        let js = b"console.log(1);";
        let entries: [(&str, &[u8]); 5] = [
            ("META-INF/container.xml", container.as_bytes()),
            ("OEBPS/content.opf", opf.as_bytes()),
            ("OEBPS/c1.xhtml", ch1),
            ("OEBPS/style.css", css),
            ("OEBPS/app.js", js),
        ];
        let bytes = build_epub(&entries, &[]);
        let doc = StructuredDocument::analyze(&bytes, "book.epub").unwrap();

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("[{}]", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        assert!(EpubAdapter
            .validate_rebuild(&bytes, &doc.manifest, &artifact.bytes)
            .is_ok());
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&artifact.bytes)).unwrap();
        let mut xhtml = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("OEBPS/c1.xhtml").unwrap(), &mut xhtml)
            .unwrap();
        assert!(xhtml.contains(r#"title="[Chapter tip]""#), "{xhtml}");
        drop(archive);

        for target in [
            "OEBPS/style.css",
            "OEBPS/app.js",
            "OEBPS/content.opf",
            "mimetype",
        ] {
            let mut out = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let opts = zip::write::SimpleFileOptions::default().compression_method(
                if target == "mimetype" {
                    zip::CompressionMethod::Stored
                } else {
                    zip::CompressionMethod::Deflated
                },
            );
            let mut src_archive =
                zip::ZipArchive::new(std::io::Cursor::new(&artifact.bytes)).unwrap();
            for i in 0..src_archive.len() {
                let mut f = src_archive.by_index(i).unwrap();
                let name = f.name().to_string();
                let mut buf = Vec::new();
                std::io::Read::read_to_end(&mut f, &mut buf).unwrap();
                drop(f);
                if name == target {
                    buf.extend_from_slice(b"/*tampered*/");
                }
                out.start_file(name, opts).unwrap();
                std::io::Write::write_all(&mut out, &buf).unwrap();
            }
            let tampered = out.finish().unwrap().into_inner();
            assert!(
                EpubAdapter
                    .validate_rebuild(&bytes, &doc.manifest, &tampered)
                    .is_err(),
                "被篡改的非正文部件 {target} 必须被 validate_rebuild 拒绝"
            );
        }
    }

    #[test]
    fn epub_malformed_or_missing_manifest_fails_closed() {
        let container = r#"<?xml version="1.0"?><container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;

        // 缺少 container.xml
        let no_container = build_epub(
            &[("OEBPS/a.xhtml", b"<html><body><p>x</p></body></html>")],
            &[],
        );
        assert!(StructuredDocument::analyze(&no_container, "bad.epub").is_err());

        // container 指向不存在的 OPF
        let missing_opf = build_epub(&[("META-INF/container.xml", container.as_bytes())], &[]);
        assert!(StructuredDocument::analyze(&missing_opf, "bad.epub").is_err());

        // manifest 条目路径穿越
        let traversal_opf = r#"<package xmlns="http://www.idpf.org/2007/opf" version="3.0"><manifest><item id="c1" href="../../evil.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c1"/></spine></package>"#;
        let traversal = build_epub(
            &[
                ("META-INF/container.xml", container.as_bytes()),
                ("OEBPS/content.opf", traversal_opf.as_bytes()),
                ("OEBPS/a.xhtml", b"<html><body><p>x</p></body></html>"),
            ],
            &[],
        );
        assert!(StructuredDocument::analyze(&traversal, "bad.epub").is_err());

        // spine 为空
        let empty_spine_opf = r#"<package xmlns="http://www.idpf.org/2007/opf" version="3.0"><manifest><item id="c1" href="a.xhtml" media-type="application/xhtml+xml"/></manifest><spine></spine></package>"#;
        let empty_spine = build_epub(
            &[
                ("META-INF/container.xml", container.as_bytes()),
                ("OEBPS/content.opf", empty_spine_opf.as_bytes()),
                ("OEBPS/a.xhtml", b"<html><body><p>x</p></body></html>"),
            ],
            &[],
        );
        assert!(StructuredDocument::analyze(&empty_spine, "bad.epub").is_err());

        // container XML 含 DTD
        let dtd_container = b"<!DOCTYPE container><container><rootfiles><rootfile full-path=\"x.opf\"/></rootfiles></container>";
        let dtd = build_epub(
            &[
                ("META-INF/container.xml", dtd_container),
                ("OEBPS/x.opf", b"<package/>"),
            ],
            &[],
        );
        assert!(StructuredDocument::analyze(&dtd, "bad.epub").is_err());
    }

    /// 含脚本、固定布局声明与媒体覆盖的 EPUB 3：只翻译 spine 正文，
    /// 脚本/SMIL/音频/OPF/NCX/导航逐字节保持原样，并给出保留告警。
    #[test]
    fn epub_scripted_fixed_layout_media_overlay_stay_intact() {
        fn read_zip_entry(bytes: &[u8], name: &str) -> Vec<u8> {
            let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
            let mut out = Vec::new();
            std::io::Read::read_to_end(&mut archive.by_name(name).unwrap(), &mut out).unwrap();
            out
        }

        let container = r#"<?xml version="1.0" encoding="UTF-8"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
        let opf = r##"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="bid">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf" xmlns:media="http://www.idpf.org/2007/opf">
<dc:identifier id="bid">urn:uuid:11112222-3333-4444-5555-666677778888</dc:identifier>
<dc:title>Complex</dc:title><dc:language>en</dc:language><meta property="dcterms:modified">2026-12-25T00:00:00Z</meta><meta property="rendition:layout">pre-paginated</meta><meta property="rendition:orientation">landscape</meta><meta property="media:duration">10s</meta><meta property="media:duration" refines="#mo1">10s</meta></metadata>
<manifest><item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/><item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/><item id="s1" href="script.js" media-type="application/javascript"/><item id="mo1" href="mo.smil" media-type="application/smil+xml"/><item id="a1" href="audio.mp3" media-type="audio/mpeg"/><item id="c1" href="c1.xhtml" media-type="application/xhtml+xml" properties="scripted" media-overlay="mo1"/><item id="c2" href="c2.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine toc="ncx"><itemref idref="c1"/><itemref idref="c2"/></spine>
</package>"##;
        let ncx = br#"<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1"><head/><docTitle><text>Complex</text></docTitle><navMap><navPoint id="n1" playOrder="1"><navLabel><text>Chapter One</text></navLabel><content src="c1.xhtml"/></navPoint></navMap></ncx>"#;
        let nav = br#"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>Nav</title></head><body><nav epub:type="toc" id="toc"><ol><li><a href="c1.xhtml">Chapter One</a></li></ol></nav></body></html>"#;
        let c1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter One</title><meta name="viewport" content="width=1200, height=800"/><script type="text/javascript" src="script.js"></script></head>
<body><h1>Chapter One Heading</h1><p id="para1">First paragraph &amp; entity.</p></body></html>"#;
        let c2 = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter Two</title><meta name="viewport" content="width=1200, height=800"/></head><body><h1>Chapter Two Heading</h1><p>Second chapter body.</p></body></html>"#;
        let script_js = b"document.addEventListener('DOMContentLoaded', function() {});\n";
        let smil = br#"<?xml version="1.0"?><smil xmlns="http://www.w3.org/ns/SMIL" xmlns:epub="http://www.idpf.org/2007/ops" version="3.0"><body><par id="p1"><text src="c1.xhtml#para1"/><audio src="audio.mp3" clipBegin="0s" clipEnd="5s"/></par></body></smil>"#;
        let audio: &[u8] = &[0xFF, 0xFB, 0x90, 0x00, 0, 0, 0, 0];

        let bytes = build_epub(
            &[
                ("META-INF/container.xml", container.as_bytes()),
                ("OEBPS/content.opf", opf.as_bytes()),
                ("OEBPS/nav.xhtml", nav),
                ("OEBPS/toc.ncx", ncx),
                ("OEBPS/c1.xhtml", c1),
                ("OEBPS/c2.xhtml", c2),
                ("OEBPS/script.js", script_js),
                ("OEBPS/mo.smil", smil),
                ("OEBPS/audio.mp3", audio),
            ],
            &[],
        );

        let doc = StructuredDocument::analyze(&bytes, "complex.epub").unwrap();
        let codes: Vec<_> = doc
            .manifest
            .warnings
            .iter()
            .map(|w| w.code.as_str())
            .collect();
        assert!(
            codes.contains(&"epub_scripts_preserved"),
            "声明 scripted 的 EPUB 必须给出脚本保留告警: {codes:?}"
        );
        assert!(codes.contains(&"epub_preserved_resources"));
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"Chapter One Heading"));
        assert!(texts.contains(&"First paragraph & entity."));
        assert!(texts.contains(&"Second chapter body."));
        assert!(
            !texts.iter().any(|t| t.contains("DOMContentLoaded")),
            "脚本内容不得进入翻译单元"
        );
        assert!(!texts.iter().any(|t| t.contains("audio.mp3")));

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();

        // 非 spine 资源与 OPF/NCX/导航逐字节不变
        assert_eq!(
            read_zip_entry(&artifact.bytes, "OEBPS/script.js"),
            script_js
        );
        assert_eq!(read_zip_entry(&artifact.bytes, "OEBPS/mo.smil"), smil);
        assert_eq!(read_zip_entry(&artifact.bytes, "OEBPS/audio.mp3"), audio);
        assert_eq!(
            read_zip_entry(&artifact.bytes, "OEBPS/content.opf"),
            opf.as_bytes()
        );
        assert_eq!(read_zip_entry(&artifact.bytes, "OEBPS/toc.ncx"), ncx);
        assert_eq!(read_zip_entry(&artifact.bytes, "OEBPS/nav.xhtml"), nav);
        // XHTML 只替换文本节点：script 标签与固定布局 viewport 元数据保持
        let c1_out = String::from_utf8(read_zip_entry(&artifact.bytes, "OEBPS/c1.xhtml")).unwrap();
        assert!(c1_out.contains("译Chapter One Heading"));
        assert!(c1_out.contains(r#"<script type="text/javascript" src="script.js"></script>"#));
        assert!(c1_out.contains(r#"content="width=1200, height=800""#));

        let parsed = StructuredDocument::analyze(&artifact.bytes, "out.epub").unwrap();
        let codes: Vec<_> = parsed
            .manifest
            .warnings
            .iter()
            .map(|w| w.code.as_str())
            .collect();
        assert!(codes.contains(&"epub_scripts_preserved"));
        assert!(parsed
            .units
            .iter()
            .any(|u| u.source_text == "译Chapter One Heading"));
    }

    /// 基础 EPUB 2（spine `toc` 指向 NCX、无 nav 文档）：正文照常翻译，
    /// NCX 目录保持原样且不进入翻译单元。
    #[test]
    fn epub2_with_ncx_is_analyzed_and_rebuilt_without_nav() {
        let container = r#"<?xml version="1.0"?><container xmlns="urn:oasis:names:tc:opendocument:xmlns:container" version="1.0"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
        let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="bid">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="bid">urn:uuid:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee</dc:identifier><dc:title>Old Book</dc:title><dc:language>en</dc:language></metadata>
<manifest><item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/><item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine toc="ncx"><itemref idref="c1"/></spine>
</package>"#;
        let ncx = br#"<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1"><head/><docTitle><text>Old Book</text></docTitle><navMap><navPoint id="n1" playOrder="1"><navLabel><text>Chapter One</text></navLabel><content src="ch1.xhtml"/></navPoint></navMap></ncx>"#;
        let ch1 = br#"<?xml version="1.0" encoding="UTF-8"?><html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter One</title></head><body><h1>Old Chapter</h1><p>Legacy EPUB 2 body.</p></body></html>"#;
        let bytes = build_epub(
            &[
                ("META-INF/container.xml", container.as_bytes()),
                ("OEBPS/content.opf", opf.as_bytes()),
                ("OEBPS/toc.ncx", ncx),
                ("OEBPS/ch1.xhtml", ch1),
            ],
            &[],
        );
        let doc = StructuredDocument::analyze(&bytes, "old.epub").unwrap();
        let codes: Vec<_> = doc
            .manifest
            .warnings
            .iter()
            .map(|w| w.code.as_str())
            .collect();
        assert!(codes.contains(&"epub_preserved_resources"));
        assert!(!codes.contains(&"epub_scripts_preserved"));
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"Old Chapter"));
        assert!(texts.contains(&"Legacy EPUB 2 body."));
        assert!(
            !texts.iter().any(|t| t.contains("Chapter One")),
            "NCX 目录文字与 head 标题不参与翻译"
        );

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&artifact.bytes)).unwrap();
        let mut ncx_out = Vec::new();
        std::io::Read::read_to_end(&mut archive.by_name("OEBPS/toc.ncx").unwrap(), &mut ncx_out)
            .unwrap();
        assert_eq!(ncx_out, ncx);
        drop(archive);
        let parsed = StructuredDocument::analyze(&artifact.bytes, "out.epub").unwrap();
        assert!(parsed
            .units
            .iter()
            .any(|u| u.source_text == "译Old Chapter"));
    }
}
