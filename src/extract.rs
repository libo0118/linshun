use chardetng::EncodingDetector;
use encoding_rs::{UTF_16BE, UTF_16LE};
use quick_xml::events::Event;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use zip::ZipArchive;

use crate::config::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    Text,
    Document,
}

#[derive(Debug, Clone)]
pub struct ExtractedDoc {
    pub text: String,
    pub kind: DocKind,
    pub cut: bool,
    pub note: Option<String>,
    pub encoding: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchLocation {
    pub kind: String, // "line" | "page" | "slide" | "row" | "document"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sheet: Option<String>,
}

pub fn is_document_ext(ext_lower: &str) -> bool {
    matches!(ext_lower, "pdf" | "docx" | "xlsx" | "pptx")
}

pub fn extract_file(path: &Path, cfg: &Config) -> Result<ExtractedDoc, String> {
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let meta = fs::metadata(path).map_err(|e| format!("Cannot read metadata: {}", e))?;
    if !meta.is_file() {
        return Err("Path is not a regular file".into());
    }
    let is_doc = is_document_ext(&ext);
    let max_bytes = if is_doc {
        cfg.max_document_bytes
    } else {
        cfg.max_text_bytes
    };

    if is_doc {
        if meta.len() > max_bytes {
            return Ok(ExtractedDoc {
                text: String::new(),
                kind: DocKind::Document,
                cut: true,
                note: Some(format!(
                    "Document exceeds size limit ({} bytes > {} bytes)",
                    meta.len(),
                    max_bytes
                )),
                encoding: None,
            });
        }
        let raw = fs::read(path).map_err(|e| format!("Failed to read file: {}", e))?;
        let extracted = match ext.as_str() {
            "docx" => extract_docx(&raw),
            "xlsx" => extract_xlsx(&raw),
            "pptx" => extract_pptx(&raw),
            "pdf" => extract_pdf(path, &raw),
            _ => Err("Unsupported document format".into()),
        };
        match extracted {
            Ok(text) => {
                let (clipped, cut) = truncate_chars(text, cfg.max_extracted_chars);
                let note = if clipped.trim().is_empty() {
                    Some("No extractable text found (file may be scanned/image-only or encrypted)".into())
                } else {
                    None
                };
                Ok(ExtractedDoc {
                    text: clipped,
                    kind: DocKind::Document,
                    cut,
                    note,
                    encoding: Some("utf-8".into()),
                })
            }
            Err(err) => Ok(ExtractedDoc {
                text: String::new(),
                kind: DocKind::Document,
                cut: false,
                note: Some(err),
                encoding: None,
            }),
        }
    } else {
        let mut f = File::open(path).map_err(|e| format!("Failed to open file: {}", e))?;
        let to_read = meta.len().min(max_bytes) as usize;
        let mut buf = vec![0u8; to_read];
        let mut read_total = 0;
        while read_total < to_read {
            match f.read(&mut buf[read_total..]) {
                Ok(0) => break,
                Ok(n) => read_total += n,
                Err(e) => return Err(format!("Read error: {}", e)),
            }
        }
        buf.truncate(read_total);
        let file_cut = meta.len() > max_bytes;
        if looks_binary(&buf) {
            return Ok(ExtractedDoc {
                text: String::new(),
                kind: DocKind::Text,
                cut: false,
                note: Some("Binary file (no readable text)".into()),
                encoding: None,
            });
        }
        let (decoded, enc_name) = decode_text_bytes(&buf);
        let (clipped, char_cut) = truncate_chars(decoded, cfg.max_extracted_chars);
        Ok(ExtractedDoc {
            text: clipped,
            kind: DocKind::Text,
            cut: file_cut || char_cut,
            note: None,
            encoding: Some(enc_name),
        })
    }
}

fn looks_binary(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    // Allow UTF-16 BOM
    if bytes.len() >= 2
        && ((bytes[0] == 0xFF && bytes[1] == 0xFE) || (bytes[0] == 0xFE && bytes[1] == 0xFF))
    {
        return false;
    }
    let check_len = bytes.len().min(8192);
    bytes[..check_len].contains(&0)
}

fn decode_text_bytes(bytes: &[u8]) -> (String, String) {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return (
            String::from_utf8_lossy(&bytes[3..]).into_owned(),
            "utf-8-bom".into(),
        );
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (s, _, _) = UTF_16LE.decode(&bytes[2..]);
        return (s.into_owned(), "utf-16le".into());
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (s, _, _) = UTF_16BE.decode(&bytes[2..]);
        return (s.into_owned(), "utf-16be".into());
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return (s.to_string(), "utf-8".into());
    }
    let mut det = EncodingDetector::new();
    let sample_len = bytes.len().min(64 * 1024);
    det.feed(&bytes[..sample_len], sample_len == bytes.len());
    let enc = det.guess(None, true);
    let (s, _, _) = enc.decode(bytes);
    (s.into_owned(), enc.name().to_ascii_lowercase())
}

fn truncate_chars(s: String, max_chars: usize) -> (String, bool) {
    if s.len() <= max_chars {
        return (s, false);
    }
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (s[..byte_idx].to_string(), true),
        None => (s, false),
    }
}

// ---- DOCX Extraction ----

fn extract_docx(raw: &[u8]) -> Result<String, String> {
    let mut zip = ZipArchive::new(Cursor::new(raw)).map_err(|e| format!("Invalid DOCX zip: {}", e))?;
    let mut out = String::new();
    let targets = [
        "word/document.xml",
        "word/header1.xml",
        "word/footer1.xml",
        "word/footnotes.xml",
    ];
    for name in targets {
        if let Ok(mut file) = zip.by_name(name) {
            let mut xml = String::new();
            if file.read_to_string(&mut xml).is_ok() {
                parse_docx_xml(&xml, &mut out);
                if !out.ends_with('\n') && !out.is_empty() {
                    out.push('\n');
                }
            }
        }
    }
    Ok(out)
}

fn parse_docx_xml(xml: &str, out: &mut String) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut in_text = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name();
                if name.as_ref() == b"t" {
                    in_text = true;
                } else if name.as_ref() == b"tab" {
                    out.push('\t');
                } else if name.as_ref() == b"br" || name.as_ref() == b"cr" {
                    out.push('\n');
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.local_name();
                if name.as_ref() == b"tab" {
                    out.push('\t');
                } else if name.as_ref() == b"br" || name.as_ref() == b"cr" {
                    out.push('\n');
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name();
                if name.as_ref() == b"t" {
                    in_text = false;
                } else if name.as_ref() == b"p" || name.as_ref() == b"tr" {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                } else if name.as_ref() == b"tc" {
                    if !out.ends_with('\t') && !out.ends_with('\n') {
                        out.push('\t');
                    }
                }
            }
            Ok(Event::Text(e)) if in_text => {
                if let Ok(txt) = e.unescape() {
                    out.push_str(&txt);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
}

// ---- PPTX Extraction ----

fn extract_pptx(raw: &[u8]) -> Result<String, String> {
    let mut zip = ZipArchive::new(Cursor::new(raw)).map_err(|e| format!("Invalid PPTX zip: {}", e))?;
    let mut slides: Vec<(usize, String)> = Vec::new();
    for i in 0..zip.len() {
        if let Ok(file) = zip.by_index(i) {
            let name = file.name().to_string();
            if let Some(rest) = name.strip_prefix("ppt/slides/slide") {
                if let Some(num_str) = rest.strip_suffix(".xml") {
                    if let Ok(num) = num_str.parse::<usize>() {
                        slides.push((num, name));
                    }
                }
            }
        }
    }
    slides.sort_by_key(|(n, _)| *n);

    let mut out = String::new();
    for (num, path) in slides {
        if let Ok(mut file) = zip.by_name(&path) {
            let mut xml = String::new();
            if file.read_to_string(&mut xml).is_ok() {
                let mut slide_text = String::new();
                parse_pptx_xml(&xml, &mut slide_text);
                if !slide_text.trim().is_empty() {
                    out.push_str(&format!("[slide {}]\n", num));
                    out.push_str(slide_text.trim());
                    out.push('\n');
                }
            }
        }
    }
    Ok(out)
}

fn parse_pptx_xml(xml: &str, out: &mut String) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut in_text = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if e.local_name().as_ref() == b"t" {
                    in_text = true;
                }
            }
            Ok(Event::End(e)) => {
                let ln = e.local_name();
                if ln.as_ref() == b"t" {
                    in_text = false;
                } else if ln.as_ref() == b"p" || ln.as_ref() == b"tr" {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                } else if ln.as_ref() == b"tc" {
                    out.push('\t');
                }
            }
            Ok(Event::Text(e)) if in_text => {
                if let Ok(txt) = e.unescape() {
                    out.push_str(&txt);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
}

// ---- XLSX Extraction ----

fn extract_xlsx(raw: &[u8]) -> Result<String, String> {
    let mut zip = ZipArchive::new(Cursor::new(raw)).map_err(|e| format!("Invalid XLSX zip: {}", e))?;

    // 1. Read shared strings
    let shared_strings = if let Ok(mut f) = zip.by_name("xl/sharedStrings.xml") {
        let mut xml = String::new();
        let _ = f.read_to_string(&mut xml);
        parse_xlsx_shared_strings(&xml)
    } else {
        Vec::new()
    };

    // 2. Map sheet rId -> target path from xl/_rels/workbook.xml.rels
    let rels = if let Ok(mut f) = zip.by_name("xl/_rels/workbook.xml.rels") {
        let mut xml = String::new();
        let _ = f.read_to_string(&mut xml);
        parse_xlsx_rels(&xml)
    } else {
        HashMap::new()
    };

    // 3. Read sheet names and rIds from xl/workbook.xml
    let mut sheets: Vec<(String, String)> = if let Ok(mut f) = zip.by_name("xl/workbook.xml") {
        let mut xml = String::new();
        let _ = f.read_to_string(&mut xml);
        parse_xlsx_sheets(&xml, &rels)
    } else {
        Vec::new()
    };

    // Fallback if workbook.xml didn't resolve paths
    if sheets.is_empty() {
        let mut found = Vec::new();
        for i in 0..zip.len() {
            if let Ok(file) = zip.by_index(i) {
                let name = file.name().to_string();
                if name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml") {
                    let label = Path::new(&name)
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| "Sheet".into());
                    found.push((label, name));
                }
            }
        }
        found.sort_by(|a, b| a.1.cmp(&b.1));
        sheets = found;
    }

    let mut out = String::new();
    for (sheet_name, target) in sheets {
        if let Ok(mut f) = zip.by_name(&target) {
            let mut xml = String::new();
            if f.read_to_string(&mut xml).is_ok() {
                let mut sheet_body = String::new();
                parse_xlsx_sheet_xml(&xml, &shared_strings, &mut sheet_body);
                if !sheet_body.trim().is_empty() {
                    out.push_str(&format!("[sheet {}]\n", sheet_name));
                    out.push_str(&sheet_body);
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
            }
        }
    }
    Ok(out)
}

fn parse_xlsx_shared_strings(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut buf = Vec::new();
    let mut in_si = false;
    let mut in_t = false;
    let mut cur = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"si" => {
                    in_si = true;
                    cur.clear();
                }
                b"t" if in_si => in_t = true,
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"t" => in_t = false,
                b"si" => {
                    in_si = false;
                    out.push(std::mem::take(&mut cur));
                }
                _ => {}
            },
            Ok(Event::Text(e)) if in_si && in_t => {
                if let Ok(txt) = e.unescape() {
                    cur.push_str(&txt);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn parse_xlsx_rels(xml: &str) -> HashMap<String, String> {
    let mut reader = Reader::from_str(xml);
    let mut map = HashMap::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) if e.local_name().as_ref() == b"Relationship" => {
                let mut id = String::new();
                let mut target = String::new();
                for attr in e.attributes().flatten() {
                    match attr.key.local_name().as_ref() {
                        b"Id" => id = attr.unescape_value().unwrap_or_default().into_owned(),
                        b"Target" => target = attr.unescape_value().unwrap_or_default().into_owned(),
                        _ => {}
                    }
                }
                if !id.is_empty() && !target.is_empty() {
                    let norm = if target.starts_with('/') {
                        target.trim_start_matches('/').to_string()
                    } else if target.starts_with("xl/") {
                        target
                    } else {
                        format!("xl/{}", target.trim_start_matches("./"))
                    };
                    map.insert(id, norm);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    map
}

fn parse_xlsx_sheets(xml: &str, rels: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) if e.local_name().as_ref() == b"sheet" => {
                let mut name = String::new();
                let mut rid = String::new();
                for attr in e.attributes().flatten() {
                    match attr.key.local_name().as_ref() {
                        b"name" => name = attr.unescape_value().unwrap_or_default().into_owned(),
                        b"id" => rid = attr.unescape_value().unwrap_or_default().into_owned(),
                        _ => {}
                    }
                }
                if let Some(target) = rels.get(&rid) {
                    out.push((name, target.clone()));
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn parse_xlsx_sheet_xml(xml: &str, shared: &[String], out: &mut String) {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut cur_row_num: usize = 0;
    let mut row_cells: Vec<String> = Vec::new();
    let mut cell_type = String::new();
    let mut in_v = false;
    let mut in_t = false;
    let mut cell_val = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"row" => {
                    row_cells.clear();
                    cur_row_num += 1;
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"r" {
                            if let Ok(v) = attr.unescape_value().unwrap_or_default().parse::<usize>() {
                                cur_row_num = v;
                            }
                        }
                    }
                }
                b"c" => {
                    cell_type.clear();
                    cell_val.clear();
                    for attr in e.attributes().flatten() {
                        if attr.key.local_name().as_ref() == b"t" {
                            cell_type = attr.unescape_value().unwrap_or_default().into_owned();
                        }
                    }
                }
                b"v" => in_v = true,
                b"t" => in_t = true,
                _ => {}
            },
            Ok(Event::Text(e)) if in_v || in_t => {
                if let Ok(txt) = e.unescape() {
                    cell_val.push_str(&txt);
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                b"v" => in_v = false,
                b"t" => in_t = false,
                b"c" => {
                    let resolved = if cell_type == "s" {
                        cell_val
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .and_then(|idx| shared.get(idx))
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        std::mem::take(&mut cell_val)
                    };
                    let cleaned = resolved.replace(['\r', '\n'], " ");
                    if !cleaned.trim().is_empty() {
                        row_cells.push(cleaned);
                    }
                }
                b"row" => {
                    if !row_cells.is_empty() {
                        out.push_str(&format!("[row {}] ", cur_row_num));
                        out.push_str(&row_cells.join("\t"));
                        out.push('\n');
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
}

// ---- PDF Extraction (pure-Rust lopdf + optional system pdftotext fallback) ----

fn extract_pdf(path: &Path, raw: &[u8]) -> Result<String, String> {
    let mut pure_out = String::new();
    let mut page_count = 0usize;

    if let Ok(doc) = lopdf::Document::load_mem(raw) {
        let mut pages: Vec<u32> = doc.get_pages().keys().copied().collect();
        pages.sort_unstable();
        page_count = pages.len();
        for pno in pages {
            if let Ok(txt) = doc.extract_text(&[pno]) {
                let cleaned = txt.trim();
                if !cleaned.is_empty() {
                    pure_out.push_str(&format!("[page {}]\n{}\n", pno, cleaned));
                }
            }
        }
    }

    // If pure-Rust lopdf extracted substantial readable text, use it directly.
    let readable_chars = pure_out
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '\u{FFFD}')
        .count();
    if readable_chars >= 16 || page_count == 0 {
        if !pure_out.is_empty() {
            return Ok(pure_out);
        }
    }

    // Optional fallback to `pdftotext` (poppler-utils) if present on the machine (great for CJK CID-font PDFs).
    if let Ok(output) = Command::new("pdftotext")
        .arg("-enc")
        .arg("UTF-8")
        .arg(path)
        .arg("-")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if output.status.success() {
            let full = String::from_utf8_lossy(&output.stdout);
            let mut formatted = String::new();
            for (idx, page) in full.split('\x0c').enumerate() {
                let trimmed = page.trim();
                if !trimmed.is_empty() {
                    formatted.push_str(&format!("[page {}]\n{}\n", idx + 1, trimmed));
                }
            }
            if !formatted.is_empty() {
                return Ok(formatted);
            }
        }
    }

    if !pure_out.is_empty() {
        Ok(pure_out)
    } else {
        Ok(String::new())
    }
}

// ---- Location & Snippet Extraction ----

pub fn locate_match(text: &str, ext_lower: &str, byte_pos: usize) -> (MatchLocation, String) {
    let safe_pos = floor_char_boundary(text, byte_pos.min(text.len()));
    let prefix = &text[..safe_pos];

    // Find current line bounds
    let line_start = prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_end = text[safe_pos..]
        .find('\n')
        .map(|i| safe_pos + i)
        .unwrap_or(text.len());
    let line_str = text[line_start..line_end].trim_end_matches('\r');
    let line_no = prefix.bytes().filter(|&b| b == b'\n').count() + 1;

    let snippet = build_snippet(line_str, safe_pos.saturating_sub(line_start), 220);

    match ext_lower {
        "pdf" => {
            let page = find_last_marker_usize(prefix, "[page ").unwrap_or(1);
            (
                MatchLocation {
                    kind: "page".into(),
                    line: None,
                    number: Some(page),
                    sheet: None,
                },
                snippet,
            )
        }
        "pptx" => {
            let slide = find_last_marker_usize(prefix, "[slide ").unwrap_or(1);
            (
                MatchLocation {
                    kind: "slide".into(),
                    line: None,
                    number: Some(slide),
                    sheet: None,
                },
                snippet,
            )
        }
        "xlsx" => {
            let sheet = find_last_marker_str(prefix, "[sheet ");
            let row = if let Some(rest) = line_str.strip_prefix("[row ") {
                rest.split(']').next().and_then(|s| s.parse::<usize>().ok())
            } else {
                None
            };
            let clean_snippet = line_str
                .strip_prefix("[row ")
                .and_then(|r| r.split_once("] "))
                .map(|(_, body)| build_snippet(body, 0, 220))
                .unwrap_or(snippet);
            (
                MatchLocation {
                    kind: "row".into(),
                    line: None,
                    number: row.or(Some(line_no)),
                    sheet,
                },
                clean_snippet,
            )
        }
        "docx" => (
            MatchLocation {
                kind: "document".into(),
                line: Some(line_no),
                number: None,
                sheet: None,
            },
            snippet,
        ),
        _ => (
            MatchLocation {
                kind: "line".into(),
                line: Some(line_no),
                number: None,
                sheet: None,
            },
            snippet,
        ),
    }
}

fn find_last_marker_usize(prefix: &str, marker: &str) -> Option<usize> {
    let idx = prefix.rfind(marker)?;
    let after = &prefix[idx + marker.len()..];
    let end = after.find(']')?;
    after[..end].trim().parse::<usize>().ok()
}

fn find_last_marker_str(prefix: &str, marker: &str) -> Option<String> {
    let idx = prefix.rfind(marker)?;
    let after = &prefix[idx + marker.len()..];
    let end = after.find(']')?;
    Some(after[..end].trim().to_string())
}

fn build_snippet(line: &str, match_rel: usize, max_chars: usize) -> String {
    let total_chars = line.chars().count();
    if total_chars <= max_chars {
        return line.trim().to_string();
    }
    let rel_chars = line[..floor_char_boundary(line, match_rel.min(line.len()))]
        .chars()
        .count();
    let half = max_chars / 2;
    let start_char = rel_chars.saturating_sub(half);
    let end_char = (start_char + max_chars).min(total_chars);
    let slice: String = line
        .chars()
        .skip(start_char)
        .take(end_char - start_char)
        .collect();
    let mut out = String::new();
    if start_char > 0 {
        out.push_str("…");
    }
    out.push_str(slice.trim());
    if end_char < total_chars {
        out.push_str("…");
    }
    out
}

pub fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}
