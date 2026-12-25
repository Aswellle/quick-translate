// EPUB 导出合规夹具生成器（仅用于本地验证与 CI 的 EPUBCheck 门禁，不进入生产路径）。
//
// 用法：cargo run --example epub_fixtures -- <输出目录>
//
// 在输出目录生成 4 份合成 EPUB 3 源包（基础 / 仅脚本 / 媒体覆盖 / 固定布局+脚本+媒体）
// 以及经 `StructuredDocument::analyze → rebuild` 写回伪译文后的导出件：
//   src_*.epub       源包（应被 EPUBCheck 接受）
//   exported_*.epub  导出件（门禁对象：必须 0 fatal / 0 error）
//
// 伪译文只含 `[译]` 前缀，不包含任何用户内容。

use std::io::Write;
use std::path::PathBuf;

use quicktranslate_lib::domain::document_adapter::{StructuredDocument, UnitResult};

fn pseudo(src: &str) -> String {
    format!("[译] {}", src)
}

/// 构造一份结构合法、可被 EPUBCheck 接受的合成 EPUB 3。
///
/// 源包本身必须合规，否则导出件报错时无法区分是源包问题还是适配器引入。
fn build_synth_epub3(fixed_layout: bool, scripted: bool, media_overlay: bool) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
        let stored = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let deflated = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();
        zip.start_file("META-INF/container.xml", deflated).unwrap();
        zip.write_all(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><container version=\"1.0\" xmlns=\"urn:oasis:names:tc:opendocument:xmlns:container\"><rootfiles><rootfile full-path=\"OEBPS/content.opf\" media-type=\"application/oebps-package+xml\"/></rootfiles></container>").unwrap();

        let mut metadata_extra =
            "<meta property=\"dcterms:modified\">2026-12-25T00:00:00Z</meta>".to_string();
        if fixed_layout {
            metadata_extra.push_str("<meta property=\"rendition:layout\">pre-paginated</meta><meta property=\"rendition:orientation\">landscape</meta>");
        }
        if media_overlay {
            metadata_extra.push_str("<meta property=\"media:duration\">10s</meta><meta property=\"media:duration\" refines=\"#mo1\">10s</meta>");
        }
        let script_item = if scripted {
            "<item id=\"s1\" href=\"script.js\" media-type=\"application/javascript\"/>"
        } else {
            ""
        };
        let chap1_props = if scripted {
            " properties=\"scripted\""
        } else {
            ""
        };
        let chap1_media = if media_overlay {
            " media-overlay=\"mo1\""
        } else {
            ""
        };
        let mo_item = if media_overlay {
            "<item id=\"mo1\" href=\"mo.smil\" media-type=\"application/smil+xml\"/>"
        } else {
            ""
        };
        let audio_item = if media_overlay {
            "<item id=\"a1\" href=\"audio.mp3\" media-type=\"audio/mpeg\"/>"
        } else {
            ""
        };
        let viewport = if fixed_layout {
            "<meta name=\"viewport\" content=\"width=1200, height=800\"/>"
        } else {
            ""
        };
        let script_tag = if scripted {
            "<script type=\"text/javascript\" src=\"script.js\"></script>"
        } else {
            ""
        };

        let opf = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="bid">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf" xmlns:media="http://www.idpf.org/2007/opf">
<dc:identifier id="bid">urn:uuid:11112222-3333-4444-5555-666677778888</dc:identifier>
<dc:title>Synthetic Complex EPUB</dc:title><dc:language>en</dc:language>{metadata_extra}</metadata>
<manifest><item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/><item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>{script_item}{mo_item}{audio_item}<item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"{chap1_props}{chap1_media}/><item id="c2" href="c2.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine toc="ncx"><itemref idref="c1"/><itemref idref="c2"/></spine>
</package>"#
        );
        zip.start_file("OEBPS/content.opf", deflated).unwrap();
        zip.write_all(opf.as_bytes()).unwrap();

        let ncx = r#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
<head><meta name="dtb:uid" content="urn:uuid:11112222-3333-4444-5555-666677778888"/><meta name="dtb:depth" content="1"/><meta name="dtb:totalPageCount" content="0"/><meta name="dtb:maxPageNumber" content="0"/></head>
<docTitle><text>Synthetic Complex EPUB</text></docTitle>
<navMap><navPoint id="n1" playOrder="1"><navLabel><text>Chapter One</text></navLabel><content src="c1.xhtml"/></navPoint><navPoint id="n2" playOrder="2"><navLabel><text>Chapter Two</text></navLabel><content src="c2.xhtml"/></navPoint></navMap>
</ncx>"#;
        zip.start_file("OEBPS/toc.ncx", deflated).unwrap();
        zip.write_all(ncx.as_bytes()).unwrap();

        let nav = r#"<?xml version="1.0" encoding="UTF-8"?><html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>Nav</title></head><body><nav epub:type="toc" id="toc"><h1>Contents</h1><ol><li><a href="c1.xhtml">Chapter One</a></li><li><a href="c2.xhtml">Chapter Two</a></li></ol></nav></body></html>"#;
        zip.start_file("OEBPS/nav.xhtml", deflated).unwrap();
        zip.write_all(nav.as_bytes()).unwrap();

        let c1 = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter One</title>{viewport}{script_tag}</head>
<body><h1>Chapter One Heading</h1><p id="para1">First paragraph with &amp; entity and &#160; nonbreaking.</p><p>Clickable paragraph text.</p></body></html>"#
        );
        zip.start_file("OEBPS/c1.xhtml", deflated).unwrap();
        zip.write_all(c1.as_bytes()).unwrap();

        let c2 = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter Two</title>{viewport}</head><body><h1>Chapter Two Heading</h1><p>Second chapter body text.</p></body></html>"#
        );
        zip.start_file("OEBPS/c2.xhtml", deflated).unwrap();
        zip.write_all(c2.as_bytes()).unwrap();

        if scripted {
            zip.start_file("OEBPS/script.js", deflated).unwrap();
            zip.write_all(b"document.addEventListener('DOMContentLoaded', function() {});\n")
                .unwrap();
        }
        if media_overlay {
            zip.start_file("OEBPS/mo.smil", deflated).unwrap();
            zip.write_all(b"<?xml version=\"1.0\"?><smil xmlns=\"http://www.w3.org/ns/SMIL\" xmlns:epub=\"http://www.idpf.org/2007/ops\" version=\"3.0\"><body><par id=\"p1\"><text src=\"c1.xhtml#para1\"/><audio src=\"audio.mp3\" clipBegin=\"0s\" clipEnd=\"5s\"/></par></body></smil>").unwrap();
            zip.start_file("OEBPS/audio.mp3", deflated).unwrap();
            zip.write_all(&[0xFF, 0xFB, 0x90, 0x00, 0, 0, 0, 0])
                .unwrap();
        }
        zip.finish().unwrap();
    }
    buf
}

fn export_epub(source: &[u8], name: &str) -> Vec<u8> {
    let doc = StructuredDocument::analyze(source, name).expect("合成 EPUB 应能通过 analyze");
    let results: Vec<_> = doc
        .units
        .iter()
        .map(|u| UnitResult::done(u, pseudo(&u.source_text)))
        .collect();
    let artifact = doc.rebuild(&results).expect("合成 EPUB 应能通过 rebuild");
    // 导出件必须能被适配器重新解析且读到写回的译文，否则门禁没有意义。
    let parsed =
        StructuredDocument::analyze(&artifact.bytes, name).expect("导出件应能重新通过 analyze");
    assert!(
        parsed
            .units
            .iter()
            .any(|u| u.source_text.starts_with("[译] ")),
        "导出件应包含写回的伪译文"
    );
    assert_eq!(
        parsed.units.len(),
        doc.units.len(),
        "导出后文本单元数应一致"
    );
    artifact.bytes
}

fn main() {
    let dir = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .expect("用法: epub_fixtures <输出目录>");
    std::fs::create_dir_all(&dir).expect("无法创建输出目录");

    let cases: &[(&str, bool, bool, bool)] = &[
        ("basic", false, false, false),
        ("script_only", false, true, false),
        ("media_overlay", false, false, true),
        ("fixed_script_media", true, true, true),
    ];
    for (name, fixed, scripted, media) in cases {
        let src_name = format!("src_synth_epub3_{}.epub", name);
        let out_name = format!("exported_synth_epub3_{}.epub", name);
        let src = build_synth_epub3(*fixed, *scripted, *media);
        std::fs::write(dir.join(&src_name), &src).expect("写入源 EPUB 失败");
        let out = export_epub(&src, &src_name);
        std::fs::write(dir.join(&out_name), &out).expect("写入导出 EPUB 失败");
        println!("{} -> {} ({} bytes)", src_name, out_name, out.len());
    }
}
