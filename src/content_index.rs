use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::extract::{
    extract_file, floor_char_boundary, is_document_ext, locate_match, DocKind, MatchLocation,
};
use crate::file_index::{
    format_iso8601, matches_any_folder, normalize_folder_filters, normalize_single_path,
    tokenize_query, wildcard_to_regex, FileIndex,
};
use crate::pinyin_match::is_han;

const CONTENT_MAGIC: &[u8; 8] = b"LNCONT01";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocMeta {
    pub id: u32,
    pub path: String,
    pub name: String,
    pub ext_lower: String,
    pub mtime: i64,
    pub size: u64,
    pub is_document: bool,
    pub low_priority: bool,
    /// Hex prefix of SHA-256 of extracted text (used as filename under data/texts/<hash>.lz4 for documents).
    pub text_hash: String,
    pub active: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct ContentSnapshot {
    docs: Vec<DocMeta>,
    postings: Vec<(u64, Vec<u32>)>,
}

pub struct ContentStats {
    pub reading: AtomicBool,
    pub pending: AtomicUsize,
    pub indexed_files: AtomicUsize,
    pub indexed_documents: AtomicUsize,
}

impl ContentStats {
    pub fn new() -> Self {
        Self {
            reading: AtomicBool::new(false),
            pending: AtomicUsize::new(0),
            indexed_files: AtomicUsize::new(0),
            indexed_documents: AtomicUsize::new(0),
        }
    }
}

pub struct ContentIndex {
    pub docs: Vec<DocMeta>,
    pub path_to_doc: HashMap<String, u32>,
    /// Inverted index: gram_key -> sorted unique doc_ids.
    pub postings: HashMap<u64, Vec<u32>>,
    pub dirty: bool,
    pub stats: Arc<ContentStats>,
}

impl ContentIndex {
    pub fn new() -> Self {
        Self {
            docs: Vec::new(),
            path_to_doc: HashMap::new(),
            postings: HashMap::new(),
            dirty: false,
            stats: Arc::new(ContentStats::new()),
        }
    }

    pub fn snapshot_path() -> PathBuf {
        Config::data_dir().join("content.bin")
    }

    pub fn text_cache_path(hash: &str) -> PathBuf {
        Config::data_dir().join("texts").join(format!("{}.lz4", hash))
    }

    pub fn load_snapshot(&mut self) -> bool {
        let path = Self::snapshot_path();
        let bytes = match fs::read(&path) {
            Ok(b) if b.len() > CONTENT_MAGIC.len() && &b[..8] == CONTENT_MAGIC => b,
            _ => return false,
        };
        let decompressed = match lz4_flex::decompress_size_prepended(&bytes[8..]) {
            Ok(d) => d,
            Err(_) => return false,
        };
        let snap: ContentSnapshot = match bincode::deserialize(&decompressed) {
            Ok(s) => s,
            Err(_) => return false,
        };
        self.docs = snap.docs;
        self.path_to_doc.clear();
        let mut active_files = 0usize;
        let mut active_docs = 0usize;
        for d in &self.docs {
            if d.active {
                self.path_to_doc.insert(d.path.clone(), d.id);
                active_files += 1;
                if d.is_document {
                    active_docs += 1;
                }
            }
        }
        self.postings = snap.postings.into_iter().collect();
        self.stats
            .indexed_files
            .store(active_files, Ordering::Relaxed);
        self.stats
            .indexed_documents
            .store(active_docs, Ordering::Relaxed);
        self.dirty = false;
        true
    }

    pub fn save_snapshot(&mut self) -> std::io::Result<()> {
        let path = Self::snapshot_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Compact out inactive docs & prune deleted doc_ids from postings on save.
        let mut old_to_new: HashMap<u32, u32> = HashMap::new();
        let mut new_docs = Vec::new();
        for d in &self.docs {
            if d.active {
                let new_id = new_docs.len() as u32;
                old_to_new.insert(d.id, new_id);
                let mut cloned = d.clone();
                cloned.id = new_id;
                new_docs.push(cloned);
            }
        }
        let mut new_postings: Vec<(u64, Vec<u32>)> = Vec::with_capacity(self.postings.len());
        for (&gram, ids) in &self.postings {
            let mut remapped: Vec<u32> = ids
                .iter()
                .filter_map(|old| old_to_new.get(old).copied())
                .collect();
            remapped.sort_unstable();
            remapped.dedup();
            if !remapped.is_empty() {
                new_postings.push((gram, remapped));
            }
        }

        let snap = ContentSnapshot {
            docs: new_docs,
            postings: new_postings,
        };
        let raw = bincode::serialize(&snap)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        let compressed = lz4_flex::compress_prepend_size(&raw);
        let mut out = Vec::with_capacity(8 + compressed.len());
        out.extend_from_slice(CONTENT_MAGIC);
        out.extend_from_slice(&compressed);

        let tmp = path.with_extension(format!("bin.tmp.{}", std::process::id()));
        fs::write(&tmp, &out)?;
        fs::rename(&tmp, &path)?;

        // Adopt compacted structures in memory too.
        self.docs = snap.docs;
        self.path_to_doc.clear();
        let mut active_docs = 0usize;
        for d in &self.docs {
            self.path_to_doc.insert(d.path.clone(), d.id);
            if d.is_document {
                active_docs += 1;
            }
        }
        self.postings = snap.postings.into_iter().collect();
        self.stats
            .indexed_files
            .store(self.docs.len(), Ordering::Relaxed);
        self.stats
            .indexed_documents
            .store(active_docs, Ordering::Relaxed);
        self.dirty = false;
        Ok(())
    }

    pub fn remove_path(&mut self, path: &str) {
        if let Some(id) = self.path_to_doc.remove(path) {
            if let Some(d) = self.docs.get_mut(id as usize) {
                if d.active {
                    d.active = false;
                    self.stats.indexed_files.fetch_sub(1, Ordering::Relaxed);
                    if d.is_document {
                        self.stats.indexed_documents.fetch_sub(1, Ordering::Relaxed);
                    }
                    self.dirty = true;
                }
            }
        }
    }

    pub fn upsert_extracted(
        &mut self,
        path: String,
        name: String,
        ext_lower: String,
        mtime: i64,
        size: u64,
        is_document: bool,
        low_priority: bool,
        text_hash: String,
        grams: Vec<u64>,
    ) {
        // Deactivate previous version if exists
        if let Some(old_id) = self.path_to_doc.remove(&path) {
            if let Some(old) = self.docs.get_mut(old_id as usize) {
                if old.active {
                    old.active = false;
                    self.stats.indexed_files.fetch_sub(1, Ordering::Relaxed);
                    if old.is_document {
                        self.stats.indexed_documents.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            }
        }

        let id = self.docs.len() as u32;
        self.docs.push(DocMeta {
            id,
            path: path.clone(),
            name,
            ext_lower,
            mtime,
            size,
            is_document,
            low_priority,
            text_hash,
            active: true,
        });
        self.path_to_doc.insert(path, id);
        for g in grams {
            let list = self.postings.entry(g).or_default();
            if list.last().copied() != Some(id) {
                list.push(id);
            }
        }
        self.stats.indexed_files.fetch_add(1, Ordering::Relaxed);
        if is_document {
            self.stats.indexed_documents.fetch_add(1, Ordering::Relaxed);
        }
        self.dirty = true;
    }

    pub fn needs_index(&self, path: &str, mtime: i64, size: u64) -> bool {
        match self.path_to_doc.get(path) {
            Some(&id) => {
                let d = &self.docs[id as usize];
                !d.active || d.mtime != mtime || d.size != size
            }
            None => true,
        }
    }

    /// Background incremental indexing pass over eligible files in FileIndex under `content_roots`.
    pub fn run_indexing_pass(
        content_lock: &Arc<RwLock<ContentIndex>>,
        file_lock: &Arc<RwLock<FileIndex>>,
        content_roots: &[PathBuf],
        cfg: &Config,
    ) {
        if !cfg.content_enabled {
            return;
        }
        let text_exts = cfg.text_ext_set();
        let doc_exts = cfg.doc_ext_set();
        let root_strs: Vec<String> = content_roots
            .iter()
            .map(|p| normalize_single_path(&p.to_string_lossy()))
            .collect();

        // 1. Collect candidate files that are new or modified since last content index.
        let candidates: Vec<(String, String, String, i64, u64, bool, bool)> = {
            let fidx = match file_lock.read() {
                Ok(g) => g,
                Err(_) => return,
            };
            let cidx = match content_lock.read() {
                Ok(g) => g,
                Err(_) => return,
            };
            let mut list = Vec::new();
            for e in &fidx.entries {
                if e.is_deleted() || e.is_dir() || e.is_low_priority() || e.is_hidden() {
                    continue;
                }
                if !root_strs.is_empty() && !matches_any_folder(&e.path, &root_strs) {
                    continue;
                }
                let is_doc = cfg.content_documents && doc_exts.contains(&e.ext_lower);
                let is_txt = text_exts.contains(&e.ext_lower);
                if !is_doc && !is_txt {
                    continue;
                }
                let max_sz = if is_doc {
                    cfg.max_document_bytes
                } else {
                    cfg.max_text_bytes
                };
                if e.size == 0 || e.size > max_sz {
                    continue;
                }
                if cidx.needs_index(&e.path, e.mtime, e.size) {
                    list.push((
                        e.path.clone(),
                        e.name.clone(),
                        e.ext_lower.clone(),
                        e.mtime,
                        e.size,
                        is_doc,
                        e.is_low_priority(),
                    ));
                }
            }
            // Index newest files first so recent work is immediately searchable!
            list.sort_unstable_by(|a, b| b.3.cmp(&a.3));
            list
        };

        let stats = {
            let cidx = content_lock.read().unwrap();
            Arc::clone(&cidx.stats)
        };
        stats.pending.store(candidates.len(), Ordering::Relaxed);
        if candidates.is_empty() {
            return;
        }
        stats.reading.store(true, Ordering::Relaxed);

        let threads = cfg.effective_content_threads();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .ok();

        for chunk in candidates.chunks(64) {
            let process_one = |(path, name, ext, mtime, size, is_doc, low): &(
                String,
                String,
                String,
                i64,
                u64,
                bool,
                bool,
            )| {
                let p = Path::new(path);
                let Ok(extracted) = extract_file(p, cfg) else {
                    return None;
                };
                if extracted.text.is_empty() {
                    return Some((
                        path.clone(),
                        name.clone(),
                        ext.clone(),
                        *mtime,
                        *size,
                        *is_doc,
                        *low,
                        String::new(),
                        Vec::new(),
                    ));
                }
                let grams = extract_unique_grams(&extracted.text);
                let text_hash = if *is_doc {
                    let h = hash_text(&extracted.text);
                    let cache_path = ContentIndex::text_cache_path(&h);
                    if !cache_path.exists() {
                        let compressed = lz4_flex::compress_prepend_size(extracted.text.as_bytes());
                        let tmp = cache_path.with_extension(format!("tmp.{}", std::process::id()));
                        if fs::write(&tmp, compressed).is_ok() {
                            let _ = fs::rename(&tmp, &cache_path);
                        }
                    }
                    h
                } else {
                    String::new()
                };
                Some((
                    path.clone(),
                    name.clone(),
                    ext.clone(),
                    *mtime,
                    *size,
                    *is_doc,
                    *low,
                    text_hash,
                    grams,
                ))
            };

            let results: Vec<_> = if let Some(ref tp) = pool {
                tp.install(|| chunk.par_iter().filter_map(process_one).collect())
            } else {
                chunk.par_iter().filter_map(process_one).collect()
            };

            if let Ok(mut cidx) = content_lock.write() {
                for (path, name, ext, mtime, size, is_doc, low, hash, grams) in results {
                    cidx.upsert_extracted(path, name, ext, mtime, size, is_doc, low, hash, grams);
                }
            }
            let prev = stats.pending.load(Ordering::Relaxed);
            stats
                .pending
                .store(prev.saturating_sub(chunk.len()), Ordering::Relaxed);
        }

        stats.pending.store(0, Ordering::Relaxed);
        stats.reading.store(false, Ordering::Relaxed);

        if let Ok(mut cidx) = content_lock.write() {
            if cidx.dirty {
                let _ = cidx.save_snapshot();
            }
        }
    }

    pub fn index_single_path(
        content_lock: &Arc<RwLock<ContentIndex>>,
        file_lock: &Arc<RwLock<FileIndex>>,
        path: &Path,
        cfg: &Config,
    ) {
        let path_str = normalize_single_path(&path.to_string_lossy());
        if !path.is_file() {
            if let Ok(mut cidx) = content_lock.write() {
                cidx.remove_path(&path_str);
            }
            return;
        }
        let ext = path
            .extension()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let is_doc = cfg.content_documents && cfg.doc_ext_set().contains(&ext);
        let is_txt = cfg.text_ext_set().contains(&ext);
        if !is_doc && !is_txt {
            return;
        }
        let Ok(meta) = fs::metadata(path) else { return };
        let max_sz = if is_doc {
            cfg.max_document_bytes
        } else {
            cfg.max_text_bytes
        };
        if meta.len() == 0 || meta.len() > max_sz {
            return;
        }
        let low_priority = file_lock
            .read()
            .ok()
            .and_then(|f| f.path_to_id.get(&path_str).copied().map(|id| f.entries[id as usize].is_low_priority()))
            .unwrap_or(false);
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| path_str.clone());
        let mtime = std::os::unix::fs::MetadataExt::mtime(&meta);
        let size = meta.len();

        let Ok(extracted) = extract_file(path, cfg) else {
            return;
        };
        let grams = extract_unique_grams(&extracted.text);
        let hash = if is_doc && !extracted.text.is_empty() {
            let h = hash_text(&extracted.text);
            let cache_path = Self::text_cache_path(&h);
            if !cache_path.exists() {
                let compressed = lz4_flex::compress_prepend_size(extracted.text.as_bytes());
                let _ = fs::write(&cache_path, compressed);
            }
            h
        } else {
            String::new()
        };
        if let Ok(mut cidx) = content_lock.write() {
            cidx.upsert_extracted(path_str, name, ext, mtime, size, is_doc, low_priority, hash, grams);
        }
    }

    pub fn search_content(
        &self,
        req: &SearchContentRequest,
        file_index: &FileIndex,
        cfg: &Config,
    ) -> Result<SearchContentResponse, String> {
        let t0 = Instant::now();
        let timeout_ms = req.timeout_ms.clamp(200, 30_000);
        let deadline = t0 + Duration::from_millis(timeout_ms);
        let limit = req.limit.clamp(1, 200);
        let folder_filters = normalize_folder_filters(&req.folders);

        let parsed = ParsedContentQuery::parse(&req.query, req.regex)?;
        if parsed.branches.is_empty() {
            return Err("Content query is empty".into());
        }

        // 1. Candidate generation via inverted index (union of branch intersections).
        let mut candidate_ids: Vec<u32> = Vec::new();
        let mut needs_full_scan = false;

        for branch in &parsed.branches {
            let grams = branch.required_grams();
            if grams.is_empty() {
                needs_full_scan = true;
                break;
            }
            if let Some(hit_ids) = self.intersect_grams(&grams) {
                candidate_ids.extend(hit_ids);
            }
        }

        if needs_full_scan {
            candidate_ids = self
                .docs
                .iter()
                .filter(|d| d.active)
                .map(|d| d.id)
                .collect();
        } else {
            candidate_ids.sort_unstable();
            candidate_ids.dedup();
        }

        // Filter candidates by folders, ext/name filter, and include_system.
        let mut candidate_metas: Vec<DocMeta> = candidate_ids
            .into_iter()
            .filter_map(|id| self.docs.get(id as usize))
            .filter(|d| d.active)
            .filter(|d| {
                if !folder_filters.is_empty() {
                    if !matches_any_folder(&d.path, &folder_filters) {
                        return false;
                    }
                } else if !req.include_system && d.low_priority {
                    return false;
                }
                parsed.matches_file_filter(&d.name, &d.ext_lower)
            })
            .cloned()
            .collect();

        // Also include up to 128 on-demand unindexed files when searching explicit folders
        // (or very recent files not yet picked up by background pass).
        let indexed_paths: HashSet<String> = candidate_metas.iter().map(|d| d.path.clone()).collect();
        let text_exts = cfg.text_ext_set();
        let doc_exts = cfg.doc_ext_set();
        let mut extras: Vec<DocMeta> = Vec::new();
        let extra_cap = if !folder_filters.is_empty() { 256 } else { 48 };
        for e in &file_index.entries {
            if e.is_deleted() || e.is_dir() {
                continue;
            }
            if self.path_to_doc.contains_key(&e.path) || indexed_paths.contains(&e.path) {
                continue;
            }
            if !folder_filters.is_empty() {
                if !matches_any_folder(&e.path, &folder_filters) {
                    continue;
                }
            } else if e.is_low_priority() || e.is_hidden() {
                continue;
            }
            let is_doc = cfg.content_documents && doc_exts.contains(&e.ext_lower);
            let is_txt = text_exts.contains(&e.ext_lower);
            if !is_doc && !is_txt {
                continue;
            }
            if !parsed.matches_file_filter(&e.name, &e.ext_lower) {
                continue;
            }
            let max_sz = if is_doc {
                cfg.max_document_bytes
            } else {
                cfg.max_text_bytes
            };
            if e.size == 0 || e.size > max_sz {
                continue;
            }
            extras.push(DocMeta {
                id: u32::MAX,
                path: e.path.clone(),
                name: e.name.clone(),
                ext_lower: e.ext_lower.clone(),
                mtime: e.mtime,
                size: e.size,
                is_document: is_doc,
                low_priority: e.is_low_priority(),
                text_hash: String::new(),
                active: true,
            });
        }
        extras.sort_unstable_by(|a, b| b.mtime.cmp(&a.mtime));
        extras.truncate(extra_cap);
        candidate_metas.extend(extras);

        // Sort newest first so partial timeout results favor recent files.
        candidate_metas.sort_unstable_by(|a, b| b.mtime.cmp(&a.mtime));
        let files_candidates = candidate_metas.len();

        // 2. Parallel verification with deadline.
        let timed_out = AtomicBool::new(false);
        let checked = AtomicUsize::new(0);

        let mut hits: Vec<ContentMatchItem> = candidate_metas
            .par_iter()
            .filter_map(|doc| {
                if Instant::now() >= deadline {
                    timed_out.store(true, Ordering::Relaxed);
                    return None;
                }
                checked.fetch_add(1, Ordering::Relaxed);
                let text = load_doc_text(doc, cfg)?;
                let (byte_pos, score) = parsed.verify_text(&text)?;
                let (location, snippet) = locate_match(&text, &doc.ext_lower, byte_pos);
                Some(ContentMatchItem {
                    path: doc.path.clone(),
                    name: doc.name.clone(),
                    modified: format_iso8601(doc.mtime),
                    location,
                    snippet,
                    score,
                })
            })
            .collect();

        hits.sort_unstable_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.modified.cmp(&a.modified))
        });

        let truncated = hits.len() > limit;
        hits.truncate(limit);
        let complete = !timed_out.load(Ordering::Relaxed);
        let note = if !complete {
            Some("Search reached timeout_ms before checking all candidates; narrow folders/ext or raise timeout_ms.".into())
        } else if self.stats.reading.load(Ordering::Relaxed) {
            Some("Content index is still building in the background; more files may match once ready.".into())
        } else {
            None
        };

        Ok(SearchContentResponse {
            returned: hits.len(),
            items: hits,
            truncated,
            complete,
            files_checked: checked.load(Ordering::Relaxed),
            files_candidates,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            note,
        })
    }

    pub fn read_file_text(&self, req: &ReadFileTextRequest, cfg: &Config) -> Result<ReadFileTextResponse, String> {
        let norm = normalize_single_path(&req.path);
        let p = Path::new(&norm);
        let meta = fs::metadata(p).map_err(|_| format!("File not found: {}", norm))?;
        if meta.is_dir() {
            return Err("This is a folder; list it with list_folder.".into());
        }
        let ext = p
            .extension()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let mtime = std::os::unix::fs::MetadataExt::mtime(&meta);
        let size = meta.len();

        // Try cached extracted document text first if up to date
        let mut cached_text: Option<String> = None;
        if is_document_ext(&ext) {
            if let Some(&id) = self.path_to_doc.get(&norm) {
                let d = &self.docs[id as usize];
                if d.active && d.mtime == mtime && d.size == size && !d.text_hash.is_empty() {
                    if let Ok(comp) = fs::read(Self::text_cache_path(&d.text_hash)) {
                        if let Ok(raw) = lz4_flex::decompress_size_prepended(&comp) {
                            if let Ok(s) = String::from_utf8(raw) {
                                cached_text = Some(s);
                            }
                        }
                    }
                }
            }
        }

        let (full_text, kind_str, cut, note, encoding) = if let Some(txt) = cached_text {
            (txt, "document".to_string(), false, None, Some("utf-8".to_string()))
        } else {
            let extracted = extract_file(p, cfg)?;
            let k = match extracted.kind {
                DocKind::Document => "document",
                DocKind::Text => "text",
            };
            (
                extracted.text,
                k.to_string(),
                extracted.cut,
                extracted.note,
                extracted.encoding,
            )
        };

        let total_chars = full_text.chars().count();
        let max_chars = req.max_chars.clamp(200, 100_000);

        // Line-based slicing mode when `start_line` or `max_lines` is explicitly requested
        if req.start_line.is_some() || req.max_lines.is_some() {
            let all_lines: Vec<&str> = full_text.lines().collect();
            let total_lines = all_lines.len();
            let start_1 = req.start_line.unwrap_or(1).max(1);
            let start_idx = start_1.saturating_sub(1).min(total_lines);
            let max_lines = req.max_lines.unwrap_or(200).clamp(1, 2000);
            let with_nums = req.line_numbers;

            let mut out = String::new();
            let mut taken = 0usize;
            for (i, line) in all_lines[start_idx..].iter().enumerate() {
                if taken >= max_lines {
                    break;
                }
                let formatted = if with_nums {
                    format!("{}\t{}\n", start_idx + i + 1, line)
                } else {
                    format!("{}\n", line)
                };
                if !out.is_empty() && out.chars().count() + formatted.chars().count() > max_chars {
                    break;
                }
                out.push_str(&formatted);
                taken += 1;
            }
            let next_line = if start_idx + taken < total_lines {
                Some(start_idx + taken + 1)
            } else {
                None
            };
            return Ok(ReadFileTextResponse {
                path: norm,
                kind: kind_str,
                text: out,
                chars: total_chars,
                offset: 0,
                next_offset: None,
                cut,
                note,
                encoding,
                total_lines: Some(total_lines),
                start_line: Some(start_1),
                next_line,
            });
        }

        // Default char-offset pagination mode (optionally with 1-based line numbers)
        let offset = req.offset.min(total_chars);
        let raw_slice: String = full_text.chars().skip(offset).take(max_chars).collect();
        let slice_chars = raw_slice.chars().count();
        let next_offset = if offset + slice_chars < total_chars {
            Some(offset + slice_chars)
        } else {
            None
        };

        let (text, total_lines, start_line) = if req.line_numbers {
            let prefix_newlines = full_text.chars().take(offset).filter(|&c| c == '\n').count();
            let first_line_no = prefix_newlines + 1;
            let total_l = full_text.lines().count();
            let mut numbered = String::with_capacity(raw_slice.len() + 256);
            for (i, l) in raw_slice.split('\n').enumerate() {
                if i > 0 {
                    numbered.push('\n');
                }
                numbered.push_str(&format!("{}\t{}", first_line_no + i, l));
            }
            (numbered, Some(total_l), Some(first_line_no))
        } else {
            (raw_slice, None, None)
        };

        Ok(ReadFileTextResponse {
            path: norm,
            kind: kind_str,
            text,
            chars: total_chars,
            offset,
            next_offset,
            cut,
            note,
            encoding,
            total_lines,
            start_line,
            next_line: None,
        })
    }

    fn intersect_grams(&self, grams: &[u64]) -> Option<Vec<u32>> {
        let mut lists: Vec<&Vec<u32>> = Vec::with_capacity(grams.len());
        for g in grams {
            match self.postings.get(g) {
                Some(l) if !l.is_empty() => lists.push(l),
                _ => return None,
            }
        }
        lists.sort_by_key(|l| l.len());
        let mut cur = lists[0].clone();
        for next in &lists[1..] {
            cur = intersect_sorted(&cur, next);
            if cur.is_empty() {
                return None;
            }
        }
        Some(cur)
    }
}

fn load_doc_text(doc: &DocMeta, cfg: &Config) -> Option<String> {
    if doc.is_document && !doc.text_hash.is_empty() {
        let cp = ContentIndex::text_cache_path(&doc.text_hash);
        if let Ok(comp) = fs::read(&cp) {
            if let Ok(raw) = lz4_flex::decompress_size_prepended(&comp) {
                if let Ok(s) = String::from_utf8(raw) {
                    return Some(s);
                }
            }
        }
    }
    extract_file(Path::new(&doc.path), cfg).ok().map(|e| e.text)
}

fn intersect_sorted(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

fn hash_text(s: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(s.as_bytes());
    let digest = hasher.finalize();
    // 12 bytes = 96-bit fingerprint (24 hex chars), matching WinShun's 96-bit SHA-256 fingerprint.
    let mut hex = String::with_capacity(24);
    for b in &digest[..12] {
        hex.push_str(&format!("{:02x}", b));
    }
    hex
}

// ---- Gram Extraction: CJK 1-gram & 2-gram + ASCII 3-gram (lowercase folded) ----

#[inline]
fn gram_cjk1(c: char) -> u64 {
    (1u64 << 60) | (c as u64)
}

#[inline]
fn gram_cjk2(a: char, b: char) -> u64 {
    (2u64 << 60) | (((a as u64) & 0x1FFFFF) << 21) | ((b as u64) & 0x1FFFFF)
}

#[inline]
fn gram_ascii3(a: u8, b: u8, c: u8) -> u64 {
    (3u64 << 60) | ((a as u64) << 16) | ((b as u64) << 8) | (c as u64)
}

pub fn extract_unique_grams(text: &str) -> Vec<u64> {
    let mut set: HashSet<u64> = HashSet::with_capacity(text.len().min(65536) / 2);
    let mut prev_cjk: Option<char> = None;
    let mut ascii_win = [0u8; 3];
    let mut ascii_len = 0usize;

    for ch in text.chars() {
        if is_han(ch) {
            set.insert(gram_cjk1(ch));
            if let Some(p) = prev_cjk {
                set.insert(gram_cjk2(p, ch));
            }
            prev_cjk = Some(ch);
            ascii_len = 0;
        } else if ch.is_ascii() {
            prev_cjk = None;
            let b = ch.to_ascii_lowercase() as u8;
            if b == b'\r' || b == b'\n' {
                ascii_len = 0;
                continue;
            }
            if ascii_len < 3 {
                ascii_win[ascii_len] = b;
                ascii_len += 1;
            } else {
                ascii_win[0] = ascii_win[1];
                ascii_win[1] = ascii_win[2];
                ascii_win[2] = b;
            }
            if ascii_len == 3 {
                set.insert(gram_ascii3(ascii_win[0], ascii_win[1], ascii_win[2]));
            }
        } else {
            prev_cjk = None;
            ascii_len = 0;
        }
    }
    set.into_iter().collect()
}

fn extract_query_grams(s: &str) -> Vec<u64> {
    let mut out = Vec::new();
    let mut prev_cjk: Option<char> = None;
    let mut ascii_win = [0u8; 3];
    let mut ascii_len = 0usize;
    let mut has_cjk2 = false;

    for ch in s.chars() {
        if is_han(ch) {
            if let Some(p) = prev_cjk {
                out.push(gram_cjk2(p, ch));
                has_cjk2 = true;
            }
            prev_cjk = Some(ch);
            ascii_len = 0;
        } else if ch.is_ascii() {
            prev_cjk = None;
            let b = ch.to_ascii_lowercase() as u8;
            if ascii_len < 3 {
                ascii_win[ascii_len] = b;
                ascii_len += 1;
            } else {
                ascii_win[0] = ascii_win[1];
                ascii_win[1] = ascii_win[2];
                ascii_win[2] = b;
            }
            if ascii_len == 3 {
                out.push(gram_ascii3(ascii_win[0], ascii_win[1], ascii_win[2]));
            }
        } else {
            prev_cjk = None;
            ascii_len = 0;
        }
    }
    // If query has single Han chars (no adjacent CJK pair), include CJK 1-grams
    if !has_cjk2 {
        for ch in s.chars() {
            if is_han(ch) {
                out.push(gram_cjk1(ch));
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Extract mandatory literal runs from a regex pattern so we can prefilter candidates with the inverted index.
/// Stops cleanly if top-level alternation `|` is present.
fn extract_regex_literals(pat: &str) -> Vec<String> {
    if pat.contains('|') {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0;
    let mut in_class = false;
    while i < chars.len() {
        let c = chars[i];
        if in_class {
            if c == '\\' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if c == ']' {
                in_class = false;
            }
            i += 1;
            continue;
        }
        match c {
            '[' => {
                if cur.len() >= 3 {
                    out.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                in_class = true;
                i += 1;
            }
            '\\' => {
                if i + 1 < chars.len() {
                    let next = chars[i + 1];
                    if matches!(next, '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '^' | '$' | '-' | '_' | '/' | '\\') {
                        cur.push(next);
                    } else {
                        if cur.len() >= 3 {
                            out.push(std::mem::take(&mut cur));
                        } else {
                            cur.clear();
                        }
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '.' | '^' | '$' | '(' | ')' | '{' | '}' => {
                if cur.len() >= 3 {
                    out.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                i += 1;
            }
            '*' | '?' => {
                // Previous char is optional! Pop it before flushing.
                cur.pop();
                if cur.len() >= 3 {
                    out.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                i += 1;
            }
            '+' => {
                if cur.len() >= 3 {
                    out.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                i += 1;
            }
            _ => {
                cur.push(c);
                i += 1;
            }
        }
    }
    if cur.len() >= 3 || cur.chars().any(is_han) {
        out.push(cur);
    }
    out
}

// ---- Content Query Parsing & Verification ----

enum ContentTerm {
    Literal { raw_lower: String, regex: Regex },
    Regex { regex: Regex, literals: Vec<String> },
}

struct ContentBranch {
    terms: Vec<ContentTerm>,
}

impl ContentBranch {
    fn required_grams(&self) -> Vec<u64> {
        let mut all = Vec::new();
        for t in &self.terms {
            match t {
                ContentTerm::Literal { raw_lower, .. } => {
                    all.extend(extract_query_grams(raw_lower));
                }
                ContentTerm::Regex { literals, .. } => {
                    for lit in literals {
                        all.extend(extract_query_grams(lit));
                    }
                }
            }
        }
        all.sort_unstable();
        all.dedup();
        all
    }
}

struct ParsedContentQuery {
    branches: Vec<ContentBranch>,
    ext_filter: HashSet<String>,
    name_wildcards: Vec<Regex>,
}

impl ParsedContentQuery {
    fn parse(query: &str, all_regex: bool) -> Result<Self, String> {
        let tokens = tokenize_query(query);
        let mut branches = Vec::new();
        let mut current = Vec::new();
        let mut ext_filter = HashSet::new();
        let mut name_wildcards = Vec::new();

        for (tok, quoted) in tokens {
            if !quoted && tok == "|" {
                if !current.is_empty() {
                    branches.push(ContentBranch {
                        terms: std::mem::take(&mut current),
                    });
                }
                continue;
            }
            if !quoted && !all_regex {
                let lower = tok.to_ascii_lowercase();
                if lower.starts_with("ext:") && lower.len() > 4 {
                    for e in lower[4..].split(|c| c == ',' || c == ';') {
                        let clean = e.trim_start_matches('.').to_string();
                        if !clean.is_empty() {
                            ext_filter.insert(clean);
                        }
                    }
                    continue;
                }
                if (lower.starts_with("*.") || lower.contains('*')) && !lower.starts_with("regex:") {
                    if let Some(rx) = wildcard_to_regex(&lower) {
                        name_wildcards.push(rx);
                        continue;
                    }
                }
            }

            let is_rx = all_regex || (!quoted && tok.starts_with("regex:") && tok.len() > 6);
            if is_rx {
                let pat = if !all_regex && tok.starts_with("regex:") {
                    &tok[6..]
                } else {
                    tok.as_str()
                };
                let rx = RegexBuilder::new(pat)
                    .case_insensitive(true)
                    .multi_line(true)
                    .size_limit(4 * 1024 * 1024)
                    .build()
                    .map_err(|e| format!("Invalid regex '{}': {}", pat, e))?;
                let literals = extract_regex_literals(pat);
                current.push(ContentTerm::Regex { regex: rx, literals });
            } else {
                let rx = RegexBuilder::new(&regex::escape(&tok))
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| format!("Query compile error: {}", e))?;
                current.push(ContentTerm::Literal {
                    raw_lower: tok.to_ascii_lowercase(),
                    regex: rx,
                });
            }
        }

        if !current.is_empty() {
            branches.push(ContentBranch { terms: current });
        }

        Ok(Self {
            branches,
            ext_filter,
            name_wildcards,
        })
    }

    fn matches_file_filter(&self, name: &str, ext_lower: &str) -> bool {
        if !self.ext_filter.is_empty() && !self.ext_filter.contains(ext_lower) {
            return false;
        }
        if !self.name_wildcards.is_empty() {
            let nl = name.to_ascii_lowercase();
            if !self.name_wildcards.iter().any(|rx| rx.is_match(&nl)) {
                return false;
            }
        }
        true
    }

    fn verify_text(&self, text: &str) -> Option<(usize, i32)> {
        let mut best: Option<(usize, i32)> = None;
        for branch in &self.branches {
            let mut first_pos: Option<usize> = None;
            let mut score = 0i32;
            let mut ok = true;
            for term in &branch.terms {
                let m = match term {
                    ContentTerm::Literal { regex, .. } => regex.find(text),
                    ContentTerm::Regex { regex, .. } => regex.find(text),
                };
                match m {
                    Some(hit) => {
                        if first_pos.is_none() || hit.start() < first_pos.unwrap() {
                            first_pos = Some(hit.start());
                        }
                        // Bonus for multiple hits (capped cheaply via first 32 KB check)
                        let sample_end = floor_char_boundary(text, text.len().min(32 * 1024));
                        let extra = match term {
                            ContentTerm::Literal { regex, .. } => {
                                regex.find_iter(&text[..sample_end]).take(10).count()
                            }
                            ContentTerm::Regex { regex, .. } => {
                                regex.find_iter(&text[..sample_end]).take(10).count()
                            }
                        };
                        score += 50 + (extra as i32) * 5;
                    }
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                if let Some(pos) = first_pos {
                    if best.map_or(true, |(_, bs)| score > bs) {
                        best = Some((pos, score));
                    }
                }
            }
        }
        best
    }
}

// ---- Request / Response DTOs ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchContentRequest {
    pub query: String,
    #[serde(default)]
    pub regex: bool,
    #[serde(default = "default_content_limit")]
    pub limit: usize,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub include_system: bool,
    #[serde(default)]
    pub folders: Vec<String>,
}

fn default_content_limit() -> usize {
    25
}
fn default_timeout_ms() -> u64 {
    5000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentMatchItem {
    pub path: String,
    pub name: String,
    pub modified: String,
    pub location: MatchLocation,
    pub snippet: String,
    pub score: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchContentResponse {
    pub items: Vec<ContentMatchItem>,
    pub returned: usize,
    pub truncated: bool,
    pub complete: bool,
    pub files_checked: usize,
    pub files_candidates: usize,
    pub elapsed_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadFileTextRequest {
    pub path: String,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_max_chars")]
    pub max_chars: usize,
    #[serde(default)]
    pub line_numbers: bool,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub max_lines: Option<usize>,
}

fn default_max_chars() -> usize {
    20_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadFileTextResponse {
    pub path: String,
    pub kind: String,
    pub text: String,
    pub chars: usize,
    pub offset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    pub cut: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_lines: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_line: Option<usize>,
}
