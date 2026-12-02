use chrono::{DateTime, SecondsFormat, Utc};
use rayon::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::config::Config;
use crate::mounts::{effective_file_roots, MountInfo};
use crate::pinyin_match::{has_han, is_pinyin_term, PinyinName};

pub const FLAG_DIR: u8 = 1 << 0;
pub const FLAG_HIDDEN: u8 = 1 << 1;
pub const FLAG_LOW_PRIORITY: u8 = 1 << 2;
pub const FLAG_HAN: u8 = 1 << 3;
pub const FLAG_DELETED: u8 = 1 << 4;

const SNAPSHOT_MAGIC: &[u8; 8] = b"LNSHUN01";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub id: u32,
    pub parent: u32, // u32::MAX for root
    pub path: String,
    pub name: String,
    pub name_lower: String,
    pub ext_lower: String,
    pub size: u64,
    pub mtime: i64, // UTC unix seconds
    pub flags: u8,
}

impl FileEntry {
    #[inline]
    pub fn is_dir(&self) -> bool {
        (self.flags & FLAG_DIR) != 0
    }
    #[inline]
    pub fn is_hidden(&self) -> bool {
        (self.flags & FLAG_HIDDEN) != 0
    }
    #[inline]
    pub fn is_low_priority(&self) -> bool {
        (self.flags & FLAG_LOW_PRIORITY) != 0
    }
    #[inline]
    pub fn is_deleted(&self) -> bool {
        (self.flags & FLAG_DELETED) != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IndexState {
    Loading,
    Building,
    Ready,
}

#[derive(Debug, Serialize, Deserialize)]
struct SnapshotPayload {
    entries: Vec<FileEntry>,
    roots: Vec<PathBuf>,
    saved_at: i64,
}

pub struct FileIndex {
    pub entries: Vec<FileEntry>,
    /// Parallel vector aligned with `entries` storing precomputed Pinyin matchers for Han names.
    pinyin: Vec<Option<PinyinName>>,
    pub path_to_id: HashMap<String, u32>,
    pub children: HashMap<u32, Vec<u32>>,
    pub roots: Vec<PathBuf>,
    pub mounts: Vec<MountInfo>,
    pub state: IndexState,
    pub dirty: bool,
    pub last_scan_ms: u64,
    pub active_count: usize,
}

impl FileIndex {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            pinyin: Vec::new(),
            path_to_id: HashMap::new(),
            children: HashMap::new(),
            roots: Vec::new(),
            mounts: Vec::new(),
            state: IndexState::Loading,
            dirty: false,
            last_scan_ms: 0,
            active_count: 0,
        }
    }

    pub fn snapshot_path() -> PathBuf {
        Config::data_dir().join("index.bin")
    }

    pub fn load_snapshot(&mut self) -> bool {
        let path = Self::snapshot_path();
        let bytes = match fs::read(&path) {
            Ok(b) if b.len() > SNAPSHOT_MAGIC.len() && &b[..8] == SNAPSHOT_MAGIC => b,
            _ => return false,
        };
        let decompressed = match lz4_flex::decompress_size_prepended(&bytes[8..]) {
            Ok(d) => d,
            Err(_) => return false,
        };
        let payload: SnapshotPayload = match bincode::deserialize(&decompressed) {
            Ok(p) => p,
            Err(_) => return false,
        };
        self.entries = payload.entries;
        self.roots = payload.roots;
        self.rebuild_aux();
        self.state = IndexState::Ready;
        self.dirty = false;
        true
    }

    pub fn save_snapshot(&mut self) -> std::io::Result<()> {
        let active: Vec<FileEntry> = self
            .entries
            .iter()
            .filter(|e| !e.is_deleted())
            .cloned()
            .collect();
        Self::write_snapshot_payload(active, self.roots.clone())?;
        self.dirty = false;
        Ok(())
    }

    pub fn clone_snapshot_data(&self) -> (Vec<FileEntry>, Vec<PathBuf>) {
        let active: Vec<FileEntry> = self
            .entries
            .iter()
            .filter(|e| !e.is_deleted())
            .cloned()
            .collect();
        (active, self.roots.clone())
    }

    pub fn write_snapshot_payload(active: Vec<FileEntry>, roots: Vec<PathBuf>) -> std::io::Result<()> {
        let path = Self::snapshot_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let payload = SnapshotPayload {
            entries: active,
            roots,
            saved_at: now_unix_secs(),
        };
        let raw = bincode::serialize(&payload)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        let compressed = lz4_flex::compress_prepend_size(&raw);
        let mut out = Vec::with_capacity(8 + compressed.len());
        out.extend_from_slice(SNAPSHOT_MAGIC);
        out.extend_from_slice(&compressed);

        let tmp = path.with_extension(format!("bin.tmp.{}", std::process::id()));
        fs::write(&tmp, &out)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn rebuild_aux(&mut self) {
        self.path_to_id.clear();
        self.children.clear();
        self.pinyin.clear();
        self.pinyin.reserve(self.entries.len());
        self.path_to_id.reserve(self.entries.len());

        // Reassign clean sequential IDs and fix parent links via path map if compacted.
        let mut active = 0usize;
        for (idx, e) in self.entries.iter_mut().enumerate() {
            e.id = idx as u32;
            if !e.is_deleted() {
                self.path_to_id.insert(e.path.clone(), e.id);
                active += 1;
            }
            let py = if (e.flags & FLAG_HAN) != 0 {
                PinyinName::build(&e.name)
            } else {
                None
            };
            self.pinyin.push(py);
        }
        // Re-link parent IDs safely from path parent so snapshots compacted out-of-order remain consistent.
        for idx in 0..self.entries.len() {
            if self.entries[idx].is_deleted() {
                continue;
            }
            let parent_id = Path::new(&self.entries[idx].path)
                .parent()
                .and_then(|p| p.to_str())
                .and_then(|ps| {
                    if ps == self.entries[idx].path {
                        None
                    } else {
                        self.path_to_id.get(ps).copied()
                    }
                })
                .unwrap_or(u32::MAX);
            self.entries[idx].parent = parent_id;
            if parent_id != u32::MAX {
                self.children.entry(parent_id).or_default().push(idx as u32);
            }
        }
        self.active_count = active;
    }

    /// Perform a full parallel scan across all effective roots and return a new built index.
    pub fn build_full(cfg: &Config) -> FileIndex {
        let t0 = Instant::now();
        let (roots, mounts) = effective_file_roots(cfg);
        let low_names: HashSet<&str> = cfg.low_priority_names.iter().map(|s| s.as_str()).collect();
        let visited_dirs: Arc<Mutex<HashSet<(u64, u64)>>> = Arc::new(Mutex::new(HashSet::new()));
        let collected: Arc<Mutex<Vec<FileEntry>>> = Arc::new(Mutex::new(Vec::with_capacity(65536)));

        for root in &roots {
            if let Ok(meta) = fs::symlink_metadata(root) {
                let dev_ino = (meta.dev(), meta.ino());
                if !visited_dirs.lock().unwrap().insert(dev_ino) {
                    continue;
                }
                let root_str = root.to_string_lossy().to_string();
                let name = root
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| root_str.clone());
                let low = cfg.is_low_priority_path(root, &name, &low_names);
                let mut flags = FLAG_DIR;
                if low {
                    flags |= FLAG_LOW_PRIORITY;
                }
                if has_han(&name) {
                    flags |= FLAG_HAN;
                }
                collected.lock().unwrap().push(FileEntry {
                    id: 0,
                    parent: u32::MAX,
                    path: root_str,
                    name_lower: name.to_ascii_lowercase(),
                    name,
                    ext_lower: String::new(),
                    size: 0,
                    mtime: meta.mtime(),
                    flags,
                });

                walk_dir_parallel(
                    root,
                    low,
                    false,
                    cfg,
                    &low_names,
                    &visited_dirs,
                    &collected,
                );
            }
        }

        let mut idx = FileIndex::new();
        idx.entries = Arc::try_unwrap(collected).unwrap().into_inner().unwrap();
        idx.roots = roots;
        idx.mounts = mounts;
        idx.rebuild_aux();
        idx.state = IndexState::Ready;
        idx.dirty = true;
        idx.last_scan_ms = t0.elapsed().as_millis() as u64;
        idx
    }

    pub fn upsert_path(&mut self, path: &Path, cfg: &Config) -> Option<u32> {
        if cfg.is_excluded(path) {
            return None;
        }
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(_) => {
                self.remove_path_tree(path);
                return None;
            }
        };
        if meta.file_type().is_symlink() {
            return None;
        }
        let path_str = path.to_string_lossy().to_string();
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| path_str.clone());
        let is_dir = meta.is_dir();
        let ext_lower = if is_dir {
            String::new()
        } else {
            path.extension()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default()
        };
        let parent_id = path
            .parent()
            .and_then(|p| p.to_str())
            .and_then(|ps| {
                if ps == path_str {
                    None
                } else {
                    self.path_to_id.get(ps).copied()
                }
            })
            .unwrap_or(u32::MAX);

        let low_names: HashSet<&str> = cfg.low_priority_names.iter().map(|s| s.as_str()).collect();
        let parent_flags = if parent_id != u32::MAX {
            self.entries
                .get(parent_id as usize)
                .map(|e| e.flags)
                .unwrap_or(0)
        } else {
            0
        };
        let mut flags = 0u8;
        if is_dir {
            flags |= FLAG_DIR;
        }
        if (parent_flags & FLAG_HIDDEN) != 0 || (name.starts_with('.') && name.len() > 1) {
            flags |= FLAG_HIDDEN;
        }
        if (parent_flags & FLAG_LOW_PRIORITY) != 0
            || cfg.is_low_priority_path(path, &name, &low_names)
        {
            flags |= FLAG_LOW_PRIORITY;
        }
        if has_han(&name) {
            flags |= FLAG_HAN;
        }

        let size = if is_dir { 0 } else { meta.len() };
        let mtime = meta.mtime();

        if let Some(&existing_id) = self.path_to_id.get(&path_str) {
            let e = &mut self.entries[existing_id as usize];
            e.size = size;
            e.mtime = mtime;
            e.flags = flags;
            self.dirty = true;
            return Some(existing_id);
        }

        let id = self.entries.len() as u32;
        let py = if (flags & FLAG_HAN) != 0 {
            PinyinName::build(&name)
        } else {
            None
        };
        let entry = FileEntry {
            id,
            parent: parent_id,
            path: path_str.clone(),
            name_lower: name.to_ascii_lowercase(),
            name,
            ext_lower,
            size,
            mtime,
            flags,
        };
        self.entries.push(entry);
        self.pinyin.push(py);
        self.path_to_id.insert(path_str, id);
        if parent_id != u32::MAX {
            self.children.entry(parent_id).or_default().push(id);
        }
        self.active_count += 1;
        self.dirty = true;
        Some(id)
    }

    pub fn remove_path_tree(&mut self, path: &Path) -> Vec<String> {
        let key = path.to_string_lossy().to_string();
        let Some(root_id) = self.path_to_id.remove(&key) else {
            return Vec::new();
        };
        let mut removed = Vec::new();
        let mut stack = vec![root_id];
        while let Some(id) = stack.pop() {
            if let Some(e) = self.entries.get_mut(id as usize) {
                if !e.is_deleted() {
                    e.flags |= FLAG_DELETED;
                    self.path_to_id.remove(&e.path);
                    removed.push(e.path.clone());
                    self.active_count = self.active_count.saturating_sub(1);
                }
            }
            if let Some(kids) = self.children.remove(&id) {
                stack.extend(kids);
            }
        }
        if !removed.is_empty() {
            self.dirty = true;
        }
        removed
    }

    pub fn search_files(&self, req: &SearchFilesRequest) -> SearchFilesResponse {
        let t0 = Instant::now();
        let parsed = ParsedFileQuery::parse(&req.query);
        let folder_filters = normalize_folder_filters(&req.folders);
        let size_filter = req.size.as_deref().and_then(SizeRange::parse);
        let limit = req.limit.clamp(1, 500);
        let now = now_unix_secs();

        let matches: Vec<(i32, u32)> = self
            .entries
            .par_iter()
            .enumerate()
            .filter_map(|(i, e)| {
                if e.is_deleted() {
                    return None;
                }
                match req.kind.as_str() {
                    "files" if e.is_dir() => return None,
                    "folders" if !e.is_dir() => return None,
                    _ => {}
                }
                if !folder_filters.is_empty() && !matches_any_folder(&e.path, &folder_filters) {
                    return None;
                }
                if let Some(sr) = &size_filter {
                    if e.is_dir() || !sr.matches(e.size) {
                        return None;
                    }
                }
                let py = self.pinyin.get(i).and_then(|p| p.as_ref());
                let score = parsed.score_entry(e, py, now)?;
                Some((score, e.id))
            })
            .collect();

        let total_matched = matches.len();
        let mut scored = matches;
        sort_matches(&mut scored, &self.entries, &req.sort);

        let truncated = total_matched > limit;
        scored.truncate(limit);

        let items = scored
            .into_iter()
            .map(|(_, id)| entry_to_item(&self.entries[id as usize]))
            .collect::<Vec<_>>();

        SearchFilesResponse {
            returned: items.len(),
            items,
            truncated,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            index_state: if self.state == IndexState::Ready {
                None
            } else {
                Some(index_state_str(self.state).to_string())
            },
        }
    }

    pub fn recent_files(&self, req: &RecentFilesRequest) -> SearchFilesResponse {
        let t0 = Instant::now();
        let folder_filters = req
            .folder
            .as_ref()
            .map(|f| normalize_folder_filters(&[f.clone()]))
            .unwrap_or_default();
        let exts: HashSet<String> = req
            .extensions
            .iter()
            .map(|s| s.trim_start_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let size_filter = req.size.as_deref().and_then(SizeRange::parse);
        let cutoff = if req.days > 0 {
            Some(now_unix_secs() - (req.days as i64) * 86_400)
        } else {
            None
        };
        let limit = req.limit.clamp(1, 500);

        let mut matches: Vec<(i64, u32)> = self
            .entries
            .par_iter()
            .filter_map(|e| {
                if e.is_deleted() {
                    return None;
                }
                if !req.include_system && e.is_low_priority() {
                    return None;
                }
                if !req.include_hidden && e.is_hidden() {
                    return None;
                }
                match req.kind.as_str() {
                    "files" if e.is_dir() => return None,
                    "folders" if !e.is_dir() => return None,
                    _ => {}
                }
                if !folder_filters.is_empty() && !matches_any_folder(&e.path, &folder_filters) {
                    return None;
                }
                if !exts.is_empty() && !exts.contains(&e.ext_lower) {
                    return None;
                }
                if let Some(cut) = cutoff {
                    if e.mtime < cut {
                        return None;
                    }
                }
                if let Some(sr) = &size_filter {
                    if e.is_dir() || !sr.matches(e.size) {
                        return None;
                    }
                }
                Some((e.mtime, e.id))
            })
            .collect();

        let total = matches.len();
        matches.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let truncated = total > limit;
        matches.truncate(limit);

        let items = matches
            .into_iter()
            .map(|(_, id)| entry_to_item(&self.entries[id as usize]))
            .collect::<Vec<_>>();

        SearchFilesResponse {
            returned: items.len(),
            items,
            truncated,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            index_state: if self.state == IndexState::Ready {
                None
            } else {
                Some(index_state_str(self.state).to_string())
            },
        }
    }

    pub fn list_folder(&self, req: &ListFolderRequest) -> Result<ListFolderResponse, String> {
        let norm = normalize_single_path(&req.path);
        let Some(&dir_id) = self.path_to_id.get(&norm) else {
            return Err(format!(
                "Folder not found in index: {} (check with get_file_info)",
                norm
            ));
        };
        let dir_entry = &self.entries[dir_id as usize];
        if dir_entry.is_deleted() || !dir_entry.is_dir() {
            return Err(format!("Path is not an indexed directory: {}", norm));
        }

        let size_filter = req.size.as_deref().and_then(SizeRange::parse);
        let limit = req.limit.clamp(1, 1000);
        let mut kids: Vec<u32> = self
            .children
            .get(&dir_id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|&id| {
                let e = &self.entries[id as usize];
                if e.is_deleted() {
                    return false;
                }
                match req.kind.as_str() {
                    "files" if e.is_dir() => return false,
                    "folders" if !e.is_dir() => return false,
                    _ => {}
                }
                if let Some(sr) = &size_filter {
                    if e.is_dir() || !sr.matches(e.size) {
                        return false;
                    }
                }
                true
            })
            .collect();

        kids.sort_by(|&a, &b| {
            let ea = &self.entries[a as usize];
            let eb = &self.entries[b as usize];
            eb.is_dir()
                .cmp(&ea.is_dir())
                .then_with(|| ea.name_lower.cmp(&eb.name_lower))
        });

        let total = kids.len();
        let truncated = total > limit;
        kids.truncate(limit);
        let items = kids
            .into_iter()
            .map(|id| entry_to_item(&self.entries[id as usize]))
            .collect::<Vec<_>>();

        Ok(ListFolderResponse {
            path: norm,
            returned: items.len(),
            items,
            total,
            truncated,
        })
    }

    pub fn get_file_info(&self, raw_path: &str) -> FileInfoResponse {
        let norm = normalize_single_path(raw_path);
        let p = Path::new(&norm);
        let indexed = self
            .path_to_id
            .get(&norm)
            .and_then(|&id| self.entries.get(id as usize))
            .map(|e| !e.is_deleted())
            .unwrap_or(false);

        match fs::symlink_metadata(p) {
            Ok(meta) => {
                let is_dir = meta.is_dir();
                let name = p
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| norm.clone());
                let ext = if is_dir {
                    String::new()
                } else {
                    p.extension()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default()
                };
                let mode = meta.mode();
                let read_only = (mode & 0o222) == 0;
                let hidden = name.starts_with('.') && name.len() > 1;
                FileInfoResponse {
                    exists: true,
                    path: norm,
                    name,
                    kind: if is_dir { "folder" } else { "file" }.to_string(),
                    size: if is_dir { None } else { Some(meta.len()) },
                    created: meta
                        .created()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| format_iso8601(d.as_secs() as i64)),
                    modified: Some(format_iso8601(meta.mtime())),
                    accessed: Some(format_iso8601(meta.atime())),
                    extension: ext,
                    hidden,
                    read_only,
                    permissions_octal: Some(format!("{:o}", mode & 0o7777)),
                    indexed,
                }
            }
            Err(_) => FileInfoResponse {
                exists: false,
                path: norm,
                name: String::new(),
                kind: String::new(),
                size: None,
                created: None,
                modified: None,
                accessed: None,
                extension: String::new(),
                hidden: false,
                read_only: false,
                permissions_octal: None,
                indexed,
            },
        }
    }
}

fn walk_dir_parallel(
    dir: &Path,
    parent_low: bool,
    parent_hidden: bool,
    cfg: &Config,
    low_names: &HashSet<&str>,
    visited_dirs: &Arc<Mutex<HashSet<(u64, u64)>>>,
    collected: &Arc<Mutex<Vec<FileEntry>>>,
) {
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };

    let mut local_entries: Vec<FileEntry> = Vec::new();
    let mut subdirs: Vec<(PathBuf, bool, bool)> = Vec::new();

    for entry_res in read_dir {
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if cfg.is_excluded(&path) {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        let is_dir = ft.is_dir();
        let name = entry.file_name().to_string_lossy().to_string();
        let hidden = parent_hidden || (name.starts_with('.') && name.len() > 1);
        let low = parent_low || cfg.is_low_priority_path(&path, &name, low_names);

        if is_dir {
            let dev_ino = (meta.dev(), meta.ino());
            let inserted = visited_dirs.lock().unwrap().insert(dev_ino);
            if !inserted {
                continue;
            }
            subdirs.push((path.clone(), low, hidden));
        }

        let mut flags = 0u8;
        if is_dir {
            flags |= FLAG_DIR;
        }
        if hidden {
            flags |= FLAG_HIDDEN;
        }
        if low {
            flags |= FLAG_LOW_PRIORITY;
        }
        if has_han(&name) {
            flags |= FLAG_HAN;
        }

        let ext_lower = if is_dir {
            String::new()
        } else {
            path.extension()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default()
        };

        local_entries.push(FileEntry {
            id: 0,
            parent: u32::MAX,
            path: path.to_string_lossy().to_string(),
            name_lower: name.to_ascii_lowercase(),
            name,
            ext_lower,
            size: if is_dir { 0 } else { meta.len() },
            mtime: meta.mtime(),
            flags,
        });
    }

    if !local_entries.is_empty() {
        collected.lock().unwrap().extend(local_entries);
    }

    if subdirs.len() >= 2 {
        subdirs.into_par_iter().for_each(|(sub, low, hidden)| {
            walk_dir_parallel(&sub, low, hidden, cfg, low_names, visited_dirs, collected);
        });
    } else {
        for (sub, low, hidden) in subdirs {
            walk_dir_parallel(&sub, low, hidden, cfg, low_names, visited_dirs, collected);
        }
    }
}

// ---- Query Parsing & Matching ----

#[derive(Debug)]
enum Term {
    Text {
        raw_lower: String,
        is_path: bool,
        pinyin: bool,
        negated: bool,
    },
    Wildcard {
        regex: Regex,
        negated: bool,
    },
    Ext {
        exts: HashSet<String>,
        negated: bool,
    },
    Size {
        range: SizeRange,
        negated: bool,
    },
}

#[derive(Debug)]
struct Branch {
    terms: Vec<Term>,
}

#[derive(Debug)]
struct ParsedFileQuery {
    branches: Vec<Branch>,
}

impl ParsedFileQuery {
    fn parse(query: &str) -> Self {
        let tokens = tokenize_query(query);
        let mut branches = Vec::new();
        let mut current = Vec::new();

        for (tok, quoted) in tokens {
            if !quoted && tok == "|" {
                if !current.is_empty() {
                    branches.push(Branch {
                        terms: std::mem::take(&mut current),
                    });
                }
                continue;
            }
            let (negated, body) = if !quoted && tok.starts_with('!') && tok.len() > 1 {
                (true, &tok[1..])
            } else {
                (false, tok.as_str())
            };
            let lower = body.to_ascii_lowercase();

            if !quoted && lower.starts_with("ext:") && lower.len() > 4 {
                let exts: HashSet<String> = lower[4..]
                    .split(|c| c == ',' || c == ';')
                    .map(|s| s.trim_start_matches('.').to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !exts.is_empty() {
                    current.push(Term::Ext { exts, negated });
                    continue;
                }
            }
            if !quoted && lower.starts_with("size:") && lower.len() > 5 {
                if let Some(range) = SizeRange::parse(&lower[5..]) {
                    current.push(Term::Size { range, negated });
                    continue;
                }
            }
            if !quoted && (lower.contains('*') || lower.contains('?')) {
                if let Some(rx) = wildcard_to_regex(&lower) {
                    current.push(Term::Wildcard { regex: rx, negated });
                    continue;
                }
            }

            let is_path = body.contains('/');
            let pinyin = !quoted && !negated && !is_path && is_pinyin_term(&lower);
            current.push(Term::Text {
                raw_lower: lower,
                is_path,
                pinyin,
                negated,
            });
        }

        if !current.is_empty() {
            branches.push(Branch { terms: current });
        }
        Self { branches }
    }

    fn score_entry(&self, e: &FileEntry, py: Option<&PinyinName>, now: i64) -> Option<i32> {
        if self.branches.is_empty() {
            let mut s = 100;
            if e.is_low_priority() {
                s -= 40;
            }
            if e.is_hidden() {
                s -= 20;
            }
            return Some(s);
        }

        let mut best: Option<i32> = None;
        for branch in &self.branches {
            if let Some(sc) = score_branch(branch, e, py, now) {
                best = Some(best.map_or(sc, |prev| prev.max(sc)));
            }
        }
        best
    }
}

fn score_branch(branch: &Branch, e: &FileEntry, py: Option<&PinyinName>, now: i64) -> Option<i32> {
    let mut score = 0i32;

    for term in &branch.terms {
        match term {
            Term::Ext { exts, negated } => {
                let hit = !e.is_dir() && exts.contains(&e.ext_lower);
                if hit == *negated {
                    return None;
                }
                if hit {
                    score += 30;
                }
            }
            Term::Size { range, negated } => {
                let hit = !e.is_dir() && range.matches(e.size);
                if hit == *negated {
                    return None;
                }
            }
            Term::Wildcard { regex, negated } => {
                let hit = regex.is_match(&e.name_lower);
                if hit == *negated {
                    return None;
                }
                if hit {
                    score += 45;
                }
            }
            Term::Text {
                raw_lower,
                is_path,
                pinyin,
                negated,
            } => {
                let term_score = if *is_path {
                    if contains_ascii_ci(e.path.as_bytes(), raw_lower.as_bytes()) {
                        Some(40)
                    } else {
                        None
                    }
                } else if e.name_lower == *raw_lower {
                    Some(120)
                } else if e.name_lower.starts_with(raw_lower.as_str()) {
                    Some(90)
                } else if e.name_lower.contains(raw_lower.as_str()) {
                    Some(65)
                } else if *pinyin && py.map(|p| p.matches(raw_lower)).unwrap_or(false) {
                    Some(55)
                } else if contains_ascii_ci(e.path.as_bytes(), raw_lower.as_bytes()) {
                    Some(25)
                } else {
                    None
                };

                if *negated {
                    if term_score.is_some() {
                        return None;
                    }
                } else {
                    score += term_score?;
                }
            }
        }
    }

    if e.is_low_priority() {
        score -= 45;
    }
    if e.is_hidden() {
        score -= 20;
    }
    // Slight recency boost (up to +15 for files modified within the last 14 days).
    let age_days = (now - e.mtime).max(0) / 86_400;
    if age_days < 14 {
        score += 14 - age_days as i32;
    }
    Some(score)
}

/// Zero-allocation ASCII case-insensitive substring check (`needle_lower` must be pre-lowercased).
/// Works identically for UTF-8 multibyte bytes since non-ASCII bytes (>= 0x80) are untouched by `to_ascii_lowercase`.
#[inline]
fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return true;
    }
    if haystack.len() < nlen {
        return false;
    }
    let first = needle_lower[0];
    let last_start = haystack.len() - nlen;
    let mut i = 0;
    while i <= last_start {
        if haystack[i].to_ascii_lowercase() == first {
            let mut j = 1;
            while j < nlen && haystack[i + j].to_ascii_lowercase() == needle_lower[j] {
                j += 1;
            }
            if j == nlen {
                return true;
            }
        }
        i += 1;
    }
    false
}

pub fn tokenize_query(input: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        if chars[i] == '"' {
            i += 1;
            let mut buf = String::new();
            while i < chars.len() && chars[i] != '"' {
                buf.push(chars[i]);
                i += 1;
            }
            if i < chars.len() && chars[i] == '"' {
                i += 1;
            }
            if !buf.is_empty() {
                out.push((buf, true));
            }
        } else if chars[i] == '|' {
            out.push(("|".to_string(), false));
            i += 1;
        } else {
            let mut buf = String::new();
            while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '|' {
                buf.push(chars[i]);
                i += 1;
            }
            if !buf.is_empty() {
                out.push((buf, false));
            }
        }
    }
    out
}

pub fn wildcard_to_regex(pat: &str) -> Option<Regex> {
    let mut rx = String::from("(?i)^");
    for ch in pat.chars() {
        match ch {
            '*' => rx.push_str(".*"),
            '?' => rx.push('.'),
            c => rx.push_str(&regex::escape(&c.to_string())),
        }
    }
    rx.push('$');
    Regex::new(&rx).ok()
}

#[derive(Debug, Clone)]
pub struct SizeRange {
    pub min: Option<u64>,
    pub max: Option<u64>,
}

impl SizeRange {
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        if s.is_empty() {
            return None;
        }
        if let Some((a, b)) = s.split_once("..") {
            let min = if a.is_empty() { None } else { parse_size_bytes(a) };
            let max = if b.is_empty() { None } else { parse_size_bytes(b) };
            if min.is_none() && max.is_none() {
                return None;
            }
            return Some(Self { min, max });
        }
        if let Some(rest) = s.strip_prefix(">=") {
            return Some(Self {
                min: Some(parse_size_bytes(rest)?),
                max: None,
            });
        }
        if let Some(rest) = s.strip_prefix('>') {
            return Some(Self {
                min: Some(parse_size_bytes(rest)?.saturating_add(1)),
                max: None,
            });
        }
        if let Some(rest) = s.strip_prefix("<=") {
            return Some(Self {
                min: None,
                max: Some(parse_size_bytes(rest)?),
            });
        }
        if let Some(rest) = s.strip_prefix('<') {
            return Some(Self {
                min: None,
                max: Some(parse_size_bytes(rest)?.saturating_sub(1)),
            });
        }
        let exact = parse_size_bytes(&s)?;
        Some(Self {
            min: Some(exact),
            max: Some(exact),
        })
    }

    pub fn matches(&self, bytes: u64) -> bool {
        if let Some(min) = self.min {
            if bytes < min {
                return false;
            }
        }
        if let Some(max) = self.max {
            if bytes > max {
                return false;
            }
        }
        true
    }
}

fn parse_size_bytes(s: &str) -> Option<u64> {
    let s = s.trim();
    let idx = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let num: f64 = s[..idx].parse().ok()?;
    let unit = s[idx..].trim();
    let mult: f64 = match unit {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((num * mult) as u64)
}

fn sort_matches(scored: &mut [(i32, u32)], entries: &[FileEntry], sort: &str) {
    match sort {
        "modified" => scored.sort_unstable_by(|a, b| {
            entries[b.1 as usize]
                .mtime
                .cmp(&entries[a.1 as usize].mtime)
                .then_with(|| b.0.cmp(&a.0))
        }),
        "oldest" => scored.sort_unstable_by(|a, b| {
            entries[a.1 as usize]
                .mtime
                .cmp(&entries[b.1 as usize].mtime)
                .then_with(|| b.0.cmp(&a.0))
        }),
        "name" => scored.sort_unstable_by(|a, b| {
            entries[a.1 as usize]
                .name_lower
                .cmp(&entries[b.1 as usize].name_lower)
        }),
        "folder" => scored.sort_unstable_by(|a, b| {
            entries[a.1 as usize]
                .path
                .cmp(&entries[b.1 as usize].path)
        }),
        "type" => scored.sort_unstable_by(|a, b| {
            entries[a.1 as usize]
                .ext_lower
                .cmp(&entries[b.1 as usize].ext_lower)
                .then_with(|| {
                    entries[a.1 as usize]
                        .name_lower
                        .cmp(&entries[b.1 as usize].name_lower)
                })
        }),
        "largest" => scored.sort_unstable_by(|a, b| {
            entries[b.1 as usize]
                .size
                .cmp(&entries[a.1 as usize].size)
        }),
        "smallest" => scored.sort_unstable_by(|a, b| {
            entries[a.1 as usize]
                .size
                .cmp(&entries[b.1 as usize].size)
        }),
        _ => scored.sort_unstable_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| {
                entries[b.1 as usize]
                    .mtime
                    .cmp(&entries[a.1 as usize].mtime)
            })
        }),
    }
}

pub fn normalize_single_path(p: &str) -> String {
    let trimmed = p.trim();
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        Config::home_dir().join(rest).to_string_lossy().to_string()
    } else if trimmed == "~" {
        Config::home_dir().to_string_lossy().to_string()
    } else {
        trimmed.to_string()
    };
    if expanded.len() > 1 {
        expanded.trim_end_matches('/').to_string()
    } else {
        expanded
    }
}

pub fn normalize_folder_filters(folders: &[String]) -> Vec<String> {
    folders
        .iter()
        .map(|f| normalize_single_path(f))
        .filter(|f| !f.is_empty())
        .collect()
}

pub fn matches_any_folder(path: &str, folders: &[String]) -> bool {
    for f in folders {
        if f == "/" {
            return true;
        }
        if path == f {
            return true;
        }
        if path.starts_with(f.as_str()) && path.as_bytes().get(f.len()) == Some(&b'/') {
            return true;
        }
    }
    false
}

pub fn format_iso8601(unix_secs: i64) -> String {
    DateTime::<Utc>::from_timestamp(unix_secs, 0)
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_default()
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn index_state_str(s: IndexState) -> &'static str {
    match s {
        IndexState::Loading => "loading",
        IndexState::Building => "building",
        IndexState::Ready => "ready",
    }
}

fn entry_to_item(e: &FileEntry) -> FileItem {
    FileItem {
        path: e.path.clone(),
        name: e.name.clone(),
        kind: if e.is_dir() { "folder" } else { "file" }.to_string(),
        size: if e.is_dir() { None } else { Some(e.size) },
        modified: format_iso8601(e.mtime),
        extension: if e.ext_lower.is_empty() {
            None
        } else {
            Some(e.ext_lower.clone())
        },
    }
}

// ---- Request / Response DTOs ----

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileItem {
    pub path: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    pub modified: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extension: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchFilesRequest {
    pub query: String,
    #[serde(default = "default_kind_all")]
    pub kind: String,
    #[serde(default = "default_sort_rel")]
    pub sort: String,
    #[serde(default = "default_file_limit")]
    pub limit: usize,
    #[serde(default)]
    pub folders: Vec<String>,
    #[serde(default)]
    pub size: Option<String>,
}

fn default_kind_all() -> String {
    "all".into()
}
fn default_sort_rel() -> String {
    "relevance".into()
}
fn default_file_limit() -> usize {
    50
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchFilesResponse {
    pub items: Vec<FileItem>,
    pub returned: usize,
    pub truncated: bool,
    pub elapsed_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_state: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentFilesRequest {
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub days: u64,
    #[serde(default = "default_kind_files")]
    pub kind: String,
    #[serde(default)]
    pub include_system: bool,
    #[serde(default)]
    pub include_hidden: bool,
    #[serde(default = "default_file_limit")]
    pub limit: usize,
    #[serde(default)]
    pub size: Option<String>,
}

fn default_kind_files() -> String {
    "files".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListFolderRequest {
    pub path: String,
    #[serde(default = "default_kind_all")]
    pub kind: String,
    #[serde(default = "default_folder_limit")]
    pub limit: usize,
    #[serde(default)]
    pub size: Option<String>,
}

fn default_folder_limit() -> usize {
    200
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListFolderResponse {
    pub path: String,
    pub items: Vec<FileItem>,
    pub returned: usize,
    pub total: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileInfoResponse {
    pub exists: bool,
    pub path: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accessed: Option<String>,
    pub extension: String,
    pub hidden: bool,
    pub read_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions_octal: Option<String>,
    pub indexed: bool,
}

#[allow(dead_code)]
pub struct WatchStats {
    pub watched_dirs: AtomicU64,
    pub capped: AtomicBool,
    pub kernel_limit: AtomicU64,
}

impl WatchStats {
    pub fn new(kernel_limit: Option<usize>) -> Self {
        Self {
            watched_dirs: AtomicU64::new(0),
            capped: AtomicBool::new(false),
            kernel_limit: AtomicU64::new(kernel_limit.unwrap_or(0) as u64),
        }
    }
}
