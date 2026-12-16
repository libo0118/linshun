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
use crate::pinyin_match::{has_han, is_pinyin_term, matches_pinyin};

pub const FLAG_DIR: u8 = 1 << 0;
pub const FLAG_HIDDEN: u8 = 1 << 1;
pub const FLAG_LOW_PRIORITY: u8 = 1 << 2;
pub const FLAG_HAN: u8 = 1 << 3;
pub const FLAG_DELETED: u8 = 1 << 4;

const SNAPSHOT_MAGIC: &[u8; 8] = b"LNSHUN02";

/// Hot per-entry record scanned during filename queries (12 bytes; ~5.3 entries per cache line).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct EntryScan {
    pub name_id: u32,
    pub parent: u32, // u32::MAX for root
    pub flags: u8,
    pub ext_len: u8, // byte length of extension inside name (excluding '.'), 0 if none/dir
    pub _pad: u16,
}

impl EntryScan {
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
    pub fn is_han(&self) -> bool {
        (self.flags & FLAG_HAN) != 0
    }
    #[inline]
    pub fn is_deleted(&self) -> bool {
        (self.flags & FLAG_DELETED) != 0
    }
}

/// Intrusive tree links (8 bytes/entry, zero per-directory Vec/HashMap heap allocations).
#[derive(Debug, Clone, Copy)]
pub struct EntryLink {
    pub first_child: u32,
    pub next_sibling: u32,
}

impl EntryLink {
    const EMPTY: Self = Self {
        first_child: u32::MAX,
        next_sibling: u32::MAX,
    };
}

/// Deduplicated UTF-8 basename arena (WinShun-style): every distinct filename is stored once in
/// a single flat byte buffer, eliminating hundreds of thousands of small `String` heap allocations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamePool {
    pub bytes: Vec<u8>,
    /// Length = `num_names + 1`. Name `id` spans `bytes[offsets[id]..offsets[id + 1]]`.
    pub offsets: Vec<u32>,
}

impl NamePool {
    pub fn new() -> Self {
        Self {
            bytes: Vec::new(),
            offsets: vec![0],
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    #[inline]
    pub fn get(&self, id: u32) -> &str {
        let i = id as usize;
        let start = self.offsets[i] as usize;
        let end = self.offsets[i + 1] as usize;
        // Safety: we only push valid UTF-8 `&str` slices into `self.bytes` (and validate on load).
        unsafe { std::str::from_utf8_unchecked(&self.bytes[start..end]) }
    }

    #[inline]
    pub fn push_raw(&mut self, name: &str) -> u32 {
        let id = self.len() as u32;
        self.bytes.extend_from_slice(name.as_bytes());
        self.offsets.push(self.bytes.len() as u32);
        id
    }

    pub fn shrink_to_fit(&mut self) {
        self.bytes.shrink_to_fit();
        self.offsets.shrink_to_fit();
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
pub struct CompactSnapshotPayload {
    names: NamePool,
    scans: Vec<EntryScan>,
    mtimes: Vec<u32>,
    sizes: Vec<u64>,
    roots: Vec<PathBuf>,
    saved_at: i64,
}

#[inline]
fn ext_len_of_name(name: &str, is_dir: bool) -> u8 {
    if is_dir {
        return 0;
    }
    let b = name.as_bytes();
    // Match std::path::Path::extension semantics: leading dot alone (".bashrc") has no extension.
    let mut i = b.len();
    while i > 0 {
        i -= 1;
        if b[i] == b'.' {
            if i == 0 {
                return 0;
            }
            let len = b.len() - i - 1;
            return if len <= u8::MAX as usize {
                len as u8
            } else {
                0
            };
        }
    }
    0
}

#[inline]
fn clamp_mtime_u32(mtime: i64) -> u32 {
    if mtime <= 0 {
        0
    } else if mtime >= u32::MAX as i64 {
        u32::MAX
    } else {
        mtime as u32
    }
}

pub struct FileIndex {
    pub names: NamePool,
    pub scans: Vec<EntryScan>,
    pub links: Vec<EntryLink>,
    pub mtimes: Vec<u32>,
    pub sizes: Vec<u64>,
    /// Root paths and their entry IDs (usually 1-5 items).
    root_ids: Vec<(String, u32)>,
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
            names: NamePool::new(),
            scans: Vec::new(),
            links: Vec::new(),
            mtimes: Vec::new(),
            sizes: Vec::new(),
            root_ids: Vec::new(),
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

    #[inline]
    pub fn name_of(&self, id: u32) -> &str {
        self.names.get(self.scans[id as usize].name_id)
    }

    #[inline]
    pub fn ext_of(&self, id: u32) -> &str {
        let s = &self.scans[id as usize];
        if s.ext_len == 0 {
            return "";
        }
        let name = self.names.get(s.name_id);
        let start = name.len().saturating_sub(s.ext_len as usize);
        &name[start..]
    }

    /// Reconstruct full path of `id` into `buf` (cleared first), avoiding repeated allocations.
    pub fn build_path_into(&self, id: u32, buf: &mut String) {
        buf.clear();
        let mut stack_arr = [0u32; 64];
        let mut depth = 0usize;
        let mut overflow: Vec<u32> = Vec::new();

        let mut cur = id;
        while cur != u32::MAX {
            if depth < stack_arr.len() {
                stack_arr[depth] = cur;
                depth += 1;
            } else {
                overflow.push(cur);
            }
            let parent = self.scans[cur as usize].parent;
            if parent == cur {
                break;
            }
            cur = parent;
        }

        let mut first = true;
        let mut append_comp = |entry_id: u32| {
            let name = self.name_of(entry_id);
            if first {
                first = false;
                buf.push_str(name);
            } else {
                if !buf.ends_with('/') {
                    buf.push('/');
                }
                buf.push_str(name);
            }
        };

        for &eid in overflow.iter().rev() {
            append_comp(eid);
        }
        for i in (0..depth).rev() {
            append_comp(stack_arr[i]);
        }
    }

    pub fn build_path(&self, id: u32) -> String {
        let mut s = String::with_capacity(96);
        self.build_path_into(id, &mut s);
        s
    }

    /// Look up an exact normalized path by walking the intrusive tree from the matching root
    /// (O(depth * avg_fanout), zero persistent HashMap<String, u32> RAM overhead!).
    pub fn lookup_path(&self, norm_path: &str) -> Option<u32> {
        // Choose the longest root matching `norm_path`.
        let mut best: Option<(&str, u32)> = None;
        for (rpath, rid) in &self.root_ids {
            if self.scans[*rid as usize].is_deleted() {
                continue;
            }
            let matches = if rpath == "/" {
                norm_path.starts_with('/')
            } else {
                norm_path == rpath
                    || (norm_path.starts_with(rpath.as_str())
                        && norm_path.as_bytes().get(rpath.len()) == Some(&b'/'))
            };
            if matches && best.map_or(true, |(b, _)| rpath.len() > b.len()) {
                best = Some((rpath.as_str(), *rid));
            }
        }
        let (root_path, mut cur) = best?;
        let rest = if root_path == "/" {
            norm_path.trim_start_matches('/')
        } else if norm_path.len() <= root_path.len() {
            ""
        } else {
            &norm_path[root_path.len() + 1..]
        };
        if rest.is_empty() {
            return Some(cur);
        }

        for comp in rest.split('/') {
            if comp.is_empty() {
                continue;
            }
            let mut child = self.links[cur as usize].first_child;
            let mut found = None;
            while child != u32::MAX {
                let s = &self.scans[child as usize];
                if !s.is_deleted() && self.names.get(s.name_id) == comp {
                    found = Some(child);
                    break;
                }
                child = self.links[child as usize].next_sibling;
            }
            cur = found?;
        }
        Some(cur)
    }

    /// Returns true if `id` is equal to or a descendant of any directory in `dir_ids`.
    #[inline]
    fn is_under_any_dir(&self, id: u32, dir_ids: &[u32]) -> bool {
        let mut cur = id;
        while cur != u32::MAX {
            if dir_ids.contains(&cur) {
                return true;
            }
            let p = self.scans[cur as usize].parent;
            if p == cur {
                break;
            }
            cur = p;
        }
        false
    }

    /// Walk active non-directory files under `folder_roots` (or all roots if empty),
    /// maintaining a single reusable path buffer (zero per-file path String allocations!).
    pub fn for_each_file_under<F>(&self, folder_roots: &[PathBuf], mut f: F)
    where
        F: FnMut(u32, &str, &str, &str, u64, i64, u8),
    {
        let mut start_ids: Vec<(u32, String)> = Vec::new();
        if folder_roots.is_empty() {
            for (rpath, rid) in &self.root_ids {
                if !self.scans[*rid as usize].is_deleted() {
                    start_ids.push((*rid, rpath.clone()));
                }
            }
        } else {
            let mut seen = HashSet::new();
            for root in folder_roots {
                let norm = normalize_single_path(&root.to_string_lossy());
                if let Some(id) = self.lookup_path(&norm) {
                    if seen.insert(id) {
                        start_ids.push((id, norm));
                    }
                }
            }
        }

        let mut path_buf = String::with_capacity(256);
        let mut ext_buf = String::with_capacity(16);
        // Iterative DFS: stack holds (entry_id, parent_path_len)
        let mut stack: Vec<(u32, usize)> = Vec::with_capacity(256);

        for (root_id, root_path) in start_ids {
            path_buf.clear();
            path_buf.push_str(&root_path);
            let s = &self.scans[root_id as usize];
            if s.is_deleted() {
                continue;
            }
            if !s.is_dir() {
                let name = self.names.get(s.name_id);
                ext_buf.clear();
                ext_buf.push_str(self.ext_of(root_id));
                ext_buf.make_ascii_lowercase();
                f(
                    root_id,
                    &path_buf,
                    name,
                    &ext_buf,
                    self.sizes[root_id as usize],
                    self.mtimes[root_id as usize] as i64,
                    s.flags,
                );
                continue;
            }
            let base_len = path_buf.len();
            let mut child = self.links[root_id as usize].first_child;
            while child != u32::MAX {
                stack.push((child, base_len));
                child = self.links[child as usize].next_sibling;
            }

            while let Some((id, parent_len)) = stack.pop() {
                let scan = &self.scans[id as usize];
                if scan.is_deleted() {
                    continue;
                }
                path_buf.truncate(parent_len);
                if !path_buf.ends_with('/') {
                    path_buf.push('/');
                }
                let name = self.names.get(scan.name_id);
                path_buf.push_str(name);

                if scan.is_dir() {
                    let cur_len = path_buf.len();
                    let mut c = self.links[id as usize].first_child;
                    while c != u32::MAX {
                        stack.push((c, cur_len));
                        c = self.links[c as usize].next_sibling;
                    }
                } else {
                    ext_buf.clear();
                    if scan.ext_len > 0 {
                        let estart = name.len().saturating_sub(scan.ext_len as usize);
                        ext_buf.push_str(&name[estart..]);
                        ext_buf.make_ascii_lowercase();
                    }
                    f(
                        id,
                        &path_buf,
                        name,
                        &ext_buf,
                        self.sizes[id as usize],
                        self.mtimes[id as usize] as i64,
                        scan.flags,
                    );
                }
            }
        }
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
        let payload: CompactSnapshotPayload = match bincode::deserialize(&decompressed) {
            Ok(p) => p,
            Err(_) => return false,
        };
        // Validate UTF-8 and offset monotonicity once on load so `NamePool::get` is guaranteed safe.
        if std::str::from_utf8(&payload.names.bytes).is_err() {
            return false;
        }
        if payload.names.offsets.is_empty()
            || *payload.names.offsets.last().unwrap() as usize != payload.names.bytes.len()
        {
            return false;
        }
        let n = payload.scans.len();
        if payload.mtimes.len() != n || payload.sizes.len() != n {
            return false;
        }
        let num_names = payload.names.len();
        for s in &payload.scans {
            if (s.name_id as usize) >= num_names {
                return false;
            }
            if s.parent != u32::MAX && (s.parent as usize) >= n {
                return false;
            }
        }

        self.names = payload.names;
        self.scans = payload.scans;
        self.mtimes = payload.mtimes;
        self.sizes = payload.sizes;
        self.roots = payload.roots;
        self.rebuild_links();
        self.shrink_to_fit();
        self.state = IndexState::Ready;
        self.dirty = false;
        true
    }

    pub fn save_snapshot(&mut self) -> std::io::Result<()> {
        let payload = self.clone_snapshot_data();
        Self::write_snapshot_payload(payload)?;
        self.dirty = false;
        Ok(())
    }

    /// Build a compacted snapshot payload (pruning deleted entries & unreferenced names).
    pub fn clone_snapshot_data(&self) -> CompactSnapshotPayload {
        let n = self.scans.len();
        let mut old_to_new = vec![u32::MAX; n];
        let mut name_remap: HashMap<u32, u32> = HashMap::new();
        let mut new_names = NamePool::new();
        let mut new_scans = Vec::with_capacity(self.active_count);
        let mut new_mtimes = Vec::with_capacity(self.active_count);
        let mut new_sizes = Vec::with_capacity(self.active_count);

        for (i, s) in self.scans.iter().enumerate() {
            if s.is_deleted() {
                continue;
            }
            let new_id = new_scans.len() as u32;
            old_to_new[i] = new_id;
            let new_name_id = *name_remap.entry(s.name_id).or_insert_with(|| {
                new_names.push_raw(self.names.get(s.name_id))
            });
            let mut ns = *s;
            ns.name_id = new_name_id;
            new_scans.push(ns);
            new_mtimes.push(self.mtimes[i]);
            new_sizes.push(self.sizes[i]);
        }

        for ns in &mut new_scans {
            if ns.parent != u32::MAX {
                ns.parent = old_to_new
                    .get(ns.parent as usize)
                    .copied()
                    .unwrap_or(u32::MAX);
            }
        }

        CompactSnapshotPayload {
            names: new_names,
            scans: new_scans,
            mtimes: new_mtimes,
            sizes: new_sizes,
            roots: self.roots.clone(),
            saved_at: now_unix_secs(),
        }
    }

    pub fn write_snapshot_payload(payload: CompactSnapshotPayload) -> std::io::Result<()> {
        let path = Self::snapshot_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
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

    /// Order-independent 64-bit fingerprint over active entries + roots, used to skip
    /// redundant `index.bin` rewrites when nothing actually changed on disk.
    pub fn content_fingerprint(&self) -> u64 {
        #[inline]
        fn splitmix64(mut x: u64) -> u64 {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^ (x >> 31)
        }
        #[inline]
        fn fnv1a(bytes: &[u8]) -> u64 {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for &b in bytes {
                h ^= b as u64;
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            h
        }

        // Hash each active entry by (path_hash_from_parent_chain, size, mtime, flags)
        // Compute path hashes top-down via tree DFS in O(N) with zero string allocation!
        let mut xor_acc: u64 = 0;
        let mut sum_acc: u64 = 0;
        let mut active: u64 = 0;
        let mut stack: Vec<(u32, u64)> = Vec::with_capacity(256);

        for &(_, rid) in &self.root_ids {
            if !self.scans[rid as usize].is_deleted() {
                stack.push((rid, 0xcbf2_9ce4_8422_2325u64));
            }
        }
        while let Some((id, parent_h)) = stack.pop() {
            let s = &self.scans[id as usize];
            if s.is_deleted() {
                continue;
            }
            let name = self.names.get(s.name_id);
            let mut ph = splitmix64(parent_h ^ fnv1a(name.as_bytes()));
            let h = splitmix64(
                ph ^ splitmix64(self.sizes[id as usize])
                    ^ splitmix64((self.mtimes[id as usize] as u64) << 8 | (s.flags as u64)),
            );
            active += 1;
            xor_acc ^= h;
            sum_acc = sum_acc.wrapping_add(h);

            let mut c = self.links[id as usize].first_child;
            while c != u32::MAX {
                stack.push((c, ph));
                c = self.links[c as usize].next_sibling;
            }
            // silence unused mut lint
            ph ^= 0;
            let _ = ph;
        }

        let mut root_acc: u64 = 0;
        for r in &self.roots {
            root_acc = root_acc.wrapping_add(splitmix64(fnv1a(r.to_string_lossy().as_bytes())));
        }
        splitmix64(xor_acc ^ sum_acc.rotate_left(17) ^ splitmix64(active) ^ root_acc.rotate_left(33))
    }

    pub fn rebuild_links(&mut self) {
        let n = self.scans.len();
        self.links.clear();
        self.links.resize(n, EntryLink::EMPTY);
        self.root_ids.clear();
        let mut active = 0usize;

        for i in 0..n {
            let s = self.scans[i];
            if s.is_deleted() {
                continue;
            }
            active += 1;
            if s.parent == u32::MAX {
                let rpath = self.names.get(s.name_id).to_string();
                self.root_ids.push((rpath, i as u32));
            } else if (s.parent as usize) < n {
                let pid = s.parent as usize;
                let prev_head = self.links[pid].first_child;
                self.links[i].next_sibling = prev_head;
                self.links[pid].first_child = i as u32;
            }
        }
        self.active_count = active;
    }

    pub fn shrink_to_fit(&mut self) {
        self.names.shrink_to_fit();
        self.scans.shrink_to_fit();
        self.links.shrink_to_fit();
        self.mtimes.shrink_to_fit();
        self.sizes.shrink_to_fit();
        self.root_ids.shrink_to_fit();
    }

    /// Perform a full parallel scan across all effective roots and build a compact FileIndex
    /// directly without ever materializing full path strings for every file.
    pub fn build_full(cfg: &Config) -> FileIndex {
        let t0 = Instant::now();
        let (roots, mounts) = effective_file_roots(cfg);
        let low_names: HashSet<&str> = cfg.low_priority_names.iter().map(|s| s.as_str()).collect();
        let visited_dirs: Arc<Mutex<HashSet<(u64, u64)>>> = Arc::new(Mutex::new(HashSet::new()));

        let builder = Arc::new(Mutex::new(CompactBuilder::new()));

        for root in &roots {
            if let Ok(meta) = fs::symlink_metadata(root) {
                let dev_ino = (meta.dev(), meta.ino());
                if !visited_dirs.lock().unwrap().insert(dev_ino) {
                    continue;
                }
                let root_str = normalize_single_path(&root.to_string_lossy());
                let name_for_flags = root
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| root_str.clone());
                let low = cfg.is_low_priority_path(root, &name_for_flags, &low_names);
                let mut flags = FLAG_DIR;
                if low {
                    flags |= FLAG_LOW_PRIORITY;
                }
                if has_han(&root_str) {
                    flags |= FLAG_HAN;
                }
                let root_id = builder.lock().unwrap().push(
                    u32::MAX,
                    &root_str,
                    0,
                    clamp_mtime_u32(meta.mtime()),
                    flags,
                );

                walk_dir_parallel(
                    root,
                    root_id,
                    low,
                    false,
                    cfg,
                    &low_names,
                    &visited_dirs,
                    &builder,
                );
            }
        }

        let built = Arc::try_unwrap(builder).unwrap().into_inner().unwrap();
        let mut idx = built.finish(roots, mounts);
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
        let norm = normalize_single_path(&path.to_string_lossy());
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| norm.clone());
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { meta.len() };
        let mtime = clamp_mtime_u32(meta.mtime());

        // Resolve or lazily create parent entry
        let parent_id = match path.parent() {
            Some(pp) => {
                let pnorm = normalize_single_path(&pp.to_string_lossy());
                if pnorm == norm {
                    u32::MAX
                } else if let Some(pid) = self.lookup_path(&pnorm) {
                    pid
                } else {
                    match self.upsert_path(pp, cfg) {
                        Some(pid) => pid,
                        None => return None,
                    }
                }
            }
            None => u32::MAX,
        };

        let low_names: HashSet<&str> = cfg.low_priority_names.iter().map(|s| s.as_str()).collect();
        let parent_flags = if parent_id != u32::MAX {
            self.scans
                .get(parent_id as usize)
                .map(|s| s.flags)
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

        if let Some(existing_id) = self.lookup_path(&norm) {
            let idx = existing_id as usize;
            if self.sizes[idx] != size || self.mtimes[idx] != mtime || self.scans[idx].flags != flags
            {
                self.sizes[idx] = size;
                self.mtimes[idx] = mtime;
                self.scans[idx].flags = flags;
                self.scans[idx].ext_len = ext_len_of_name(&name, is_dir);
                self.dirty = true;
            }
            return Some(existing_id);
        }

        let id = self.scans.len() as u32;
        let stored_name = if parent_id == u32::MAX {
            norm.as_str()
        } else {
            name.as_str()
        };
        let name_id = self.names.push_raw(stored_name);
        let ext_len = ext_len_of_name(stored_name, is_dir);

        self.scans.push(EntryScan {
            name_id,
            parent: parent_id,
            flags,
            ext_len,
            _pad: 0,
        });
        let mut link = EntryLink::EMPTY;
        if parent_id != u32::MAX {
            link.next_sibling = self.links[parent_id as usize].first_child;
            self.links[parent_id as usize].first_child = id;
        } else {
            self.root_ids.push((norm, id));
        }
        self.links.push(link);
        self.mtimes.push(mtime);
        self.sizes.push(size);
        self.active_count += 1;
        self.dirty = true;
        Some(id)
    }

    pub fn remove_path_tree(&mut self, path: &Path) -> Vec<String> {
        let norm = normalize_single_path(&path.to_string_lossy());
        let Some(root_id) = self.lookup_path(&norm) else {
            return Vec::new();
        };

        // Unlink root_id from its parent's singly-linked child list
        let parent = self.scans[root_id as usize].parent;
        if parent != u32::MAX {
            let mut cur = self.links[parent as usize].first_child;
            let mut prev = u32::MAX;
            while cur != u32::MAX {
                let next = self.links[cur as usize].next_sibling;
                if cur == root_id {
                    if prev == u32::MAX {
                        self.links[parent as usize].first_child = next;
                    } else {
                        self.links[prev as usize].next_sibling = next;
                    }
                    break;
                }
                prev = cur;
                cur = next;
            }
        }

        let mut removed = Vec::new();
        let mut stack = vec![root_id];
        while let Some(id) = stack.pop() {
            let idx = id as usize;
            if !self.scans[idx].is_deleted() {
                removed.push(self.build_path(id));
                self.scans[idx].flags |= FLAG_DELETED;
                self.active_count = self.active_count.saturating_sub(1);
            }
            let mut c = self.links[idx].first_child;
            self.links[idx].first_child = u32::MAX;
            while c != u32::MAX {
                let next = self.links[c as usize].next_sibling;
                stack.push(c);
                c = next;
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
        let mut resolved_folder_ids: Vec<u32> = Vec::new();
        let mut unresolved_folders: Vec<String> = Vec::new();
        for f in &folder_filters {
            if f == "/" {
                resolved_folder_ids.clear();
                unresolved_folders.clear();
                break;
            }
            if let Some(id) = self.lookup_path(f) {
                resolved_folder_ids.push(id);
            } else {
                unresolved_folders.push(f.clone());
            }
        }
        let has_folder_filter =
            !resolved_folder_ids.is_empty() || !unresolved_folders.is_empty();

        let size_filter = req.size.as_deref().and_then(SizeRange::parse);
        let limit = req.limit.clamp(1, 500);
        let now = now_unix_secs();

        let matches: Vec<(i32, u32)> = self
            .scans
            .par_iter()
            .enumerate()
            .map_init(
                || String::with_capacity(256),
                |path_buf, (i, s)| {
                    if s.is_deleted() {
                        return None;
                    }
                    let id = i as u32;
                    match req.kind.as_str() {
                        "files" if s.is_dir() => return None,
                        "folders" if !s.is_dir() => return None,
                        _ => {}
                    }
                    if has_folder_filter {
                        let in_resolved = !resolved_folder_ids.is_empty()
                            && self.is_under_any_dir(id, &resolved_folder_ids);
                        if !in_resolved {
                            if unresolved_folders.is_empty() {
                                return None;
                            }
                            self.build_path_into(id, path_buf);
                            if !matches_any_folder(path_buf, &unresolved_folders) {
                                return None;
                            }
                        }
                    }
                    if let Some(sr) = &size_filter {
                        if s.is_dir() || !sr.matches(self.sizes[i]) {
                            return None;
                        }
                    }
                    let score = parsed.score_entry(self, id, now, path_buf)?;
                    Some((score, id))
                },
            )
            .filter_map(|x| x)
            .collect();

        let total_matched = matches.len();
        let mut scored = matches;
        sort_matches(&mut scored, self, &req.sort);

        let truncated = total_matched > limit;
        scored.truncate(limit);

        let items = scored
            .into_iter()
            .map(|(_, id)| self.entry_to_item(id))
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
        let mut resolved_folder_ids: Vec<u32> = Vec::new();
        let mut unresolved_folders: Vec<String> = Vec::new();
        for f in &folder_filters {
            if f == "/" {
                resolved_folder_ids.clear();
                unresolved_folders.clear();
                break;
            }
            if let Some(id) = self.lookup_path(f) {
                resolved_folder_ids.push(id);
            } else {
                unresolved_folders.push(f.clone());
            }
        }
        let has_folder_filter =
            !resolved_folder_ids.is_empty() || !unresolved_folders.is_empty();

        let exts: HashSet<String> = req
            .extensions
            .iter()
            .map(|s| s.trim_start_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let size_filter = req.size.as_deref().and_then(SizeRange::parse);
        let cutoff = if req.days > 0 {
            Some(clamp_mtime_u32(
                now_unix_secs() - (req.days as i64) * 86_400,
            ))
        } else {
            None
        };
        let limit = req.limit.clamp(1, 500);

        let mut matches: Vec<(u32, u32)> = self
            .scans
            .par_iter()
            .enumerate()
            .map_init(
                || String::with_capacity(256),
                |path_buf, (i, s)| {
                    if s.is_deleted() {
                        return None;
                    }
                    if !req.include_system && s.is_low_priority() {
                        return None;
                    }
                    if !req.include_hidden && s.is_hidden() {
                        return None;
                    }
                    match req.kind.as_str() {
                        "files" if s.is_dir() => return None,
                        "folders" if !s.is_dir() => return None,
                        _ => {}
                    }
                    let id = i as u32;
                    if let Some(cut) = cutoff {
                        if self.mtimes[i] < cut {
                            return None;
                        }
                    }
                    if !exts.is_empty() {
                        let ext = self.ext_of(id);
                        if ext.is_empty() || !exts.iter().any(|x| eq_ascii_ci(ext, x)) {
                            return None;
                        }
                    }
                    if let Some(sr) = &size_filter {
                        if s.is_dir() || !sr.matches(self.sizes[i]) {
                            return None;
                        }
                    }
                    if has_folder_filter {
                        let in_resolved = !resolved_folder_ids.is_empty()
                            && self.is_under_any_dir(id, &resolved_folder_ids);
                        if !in_resolved {
                            if unresolved_folders.is_empty() {
                                return None;
                            }
                            self.build_path_into(id, path_buf);
                            if !matches_any_folder(path_buf, &unresolved_folders) {
                                return None;
                            }
                        }
                    }
                    Some((self.mtimes[i], id))
                },
            )
            .filter_map(|x| x)
            .collect();

        let total = matches.len();
        matches.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let truncated = total > limit;
        matches.truncate(limit);

        let items = matches
            .into_iter()
            .map(|(_, id)| self.entry_to_item(id))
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
        let Some(dir_id) = self.lookup_path(&norm) else {
            return Err(format!(
                "Folder not found in index: {} (check with get_file_info)",
                norm
            ));
        };
        let dir_entry = &self.scans[dir_id as usize];
        if dir_entry.is_deleted() || !dir_entry.is_dir() {
            return Err(format!("Path is not an indexed directory: {}", norm));
        }

        let size_filter = req.size.as_deref().and_then(SizeRange::parse);
        let limit = req.limit.clamp(1, 1000);
        let mut kids: Vec<u32> = Vec::new();
        let mut cur = self.links[dir_id as usize].first_child;
        while cur != u32::MAX {
            let s = &self.scans[cur as usize];
            if !s.is_deleted() {
                let kind_ok = match req.kind.as_str() {
                    "files" => !s.is_dir(),
                    "folders" => s.is_dir(),
                    _ => true,
                };
                let size_ok = match &size_filter {
                    Some(sr) => !s.is_dir() && sr.matches(self.sizes[cur as usize]),
                    None => true,
                };
                if kind_ok && size_ok {
                    kids.push(cur);
                }
            }
            cur = self.links[cur as usize].next_sibling;
        }

        kids.sort_by(|&a, &b| {
            let sa = &self.scans[a as usize];
            let sb = &self.scans[b as usize];
            sb.is_dir()
                .cmp(&sa.is_dir())
                .then_with(|| cmp_ascii_ci(self.name_of(a), self.name_of(b)))
        });

        let total = kids.len();
        let truncated = total > limit;
        kids.truncate(limit);
        let items = kids
            .into_iter()
            .map(|id| self.entry_to_item(id))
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
            .lookup_path(&norm)
            .map(|id| !self.scans[id as usize].is_deleted())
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

    fn entry_to_item(&self, id: u32) -> FileItem {
        let s = &self.scans[id as usize];
        let ext = self.ext_of(id);
        FileItem {
            path: self.build_path(id),
            name: self.name_of(id).to_string(),
            kind: if s.is_dir() { "folder" } else { "file" }.to_string(),
            size: if s.is_dir() {
                None
            } else {
                Some(self.sizes[id as usize])
            },
            modified: format_iso8601(self.mtimes[id as usize] as i64),
            extension: if ext.is_empty() {
                None
            } else {
                Some(ext.to_ascii_lowercase())
            },
        }
    }

    /// Check if any ancestor directory of `id` has a name containing `needle_lower` (ASCII CI).
    #[inline]
    fn any_ancestor_name_contains_ci(&self, id: u32, needle_lower: &[u8]) -> bool {
        let mut cur = self.scans[id as usize].parent;
        while cur != u32::MAX {
            let name = self.name_of(cur);
            if contains_ascii_ci(name.as_bytes(), needle_lower) {
                return true;
            }
            let p = self.scans[cur as usize].parent;
            if p == cur {
                break;
            }
            cur = p;
        }
        false
    }
}

/// Compact build accumulator used ONLY during `build_full()` — interns basenames on the fly
/// and drops its temporary dedup hash table immediately on `finish()`, keeping peak RAM minimal.
#[derive(Debug)]
struct CompactBuilder {
    names: NamePool,
    name_intern: HashMap<String, u32>,
    scans: Vec<EntryScan>,
    mtimes: Vec<u32>,
    sizes: Vec<u64>,
}

impl CompactBuilder {
    fn new() -> Self {
        Self {
            names: NamePool::new(),
            name_intern: HashMap::with_capacity(65536),
            scans: Vec::with_capacity(65536),
            mtimes: Vec::with_capacity(65536),
            sizes: Vec::with_capacity(65536),
        }
    }

    fn intern(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.name_intern.get(name) {
            return id;
        }
        let id = self.names.push_raw(name);
        self.name_intern.insert(name.to_string(), id);
        id
    }

    fn push(&mut self, parent: u32, name: &str, size: u64, mtime: u32, flags: u8) -> u32 {
        let id = self.scans.len() as u32;
        let name_id = self.intern(name);
        let is_dir = (flags & FLAG_DIR) != 0;
        let ext_len = ext_len_of_name(name, is_dir);
        self.scans.push(EntryScan {
            name_id,
            parent,
            flags,
            ext_len,
            _pad: 0,
        });
        self.mtimes.push(mtime);
        self.sizes.push(size);
        id
    }

    fn finish(self, roots: Vec<PathBuf>, mounts: Vec<MountInfo>) -> FileIndex {
        // Drop `name_intern` immediately so it never stays resident!
        drop(self.name_intern);
        let mut idx = FileIndex {
            names: self.names,
            scans: self.scans,
            links: Vec::new(),
            mtimes: self.mtimes,
            sizes: self.sizes,
            root_ids: Vec::new(),
            roots,
            mounts,
            state: IndexState::Ready,
            dirty: true,
            last_scan_ms: 0,
            active_count: 0,
        };
        idx.rebuild_links();
        idx.shrink_to_fit();
        idx
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_dir_parallel(
    dir: &Path,
    dir_id: u32,
    parent_low: bool,
    parent_hidden: bool,
    cfg: &Config,
    low_names: &HashSet<&str>,
    visited_dirs: &Arc<Mutex<HashSet<(u64, u64)>>>,
    builder: &Arc<Mutex<CompactBuilder>>,
) {
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };

    // Temporary batch per directory only (dozens of items, immediately flushed & dropped).
    let mut local_files: Vec<(String, u64, u32, u8)> = Vec::new();
    let mut local_dirs: Vec<(PathBuf, String, u32, u8, bool, bool)> = Vec::new();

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
        let mtime = clamp_mtime_u32(meta.mtime());

        if is_dir {
            let dev_ino = (meta.dev(), meta.ino());
            if !visited_dirs.lock().unwrap().insert(dev_ino) {
                continue;
            }
            local_dirs.push((path, name, mtime, flags, low, hidden));
        } else {
            local_files.push((name, meta.len(), mtime, flags));
        }
    }

    let mut subdirs: Vec<(PathBuf, u32, bool, bool)> = Vec::with_capacity(local_dirs.len());
    if !local_files.is_empty() || !local_dirs.is_empty() {
        let mut b = builder.lock().unwrap();
        for (name, size, mtime, flags) in local_files {
            b.push(dir_id, &name, size, mtime, flags);
        }
        for (path, name, mtime, flags, low, hidden) in local_dirs {
            let sub_id = b.push(dir_id, &name, 0, mtime, flags);
            subdirs.push((path, sub_id, low, hidden));
        }
    }

    if subdirs.len() >= 2 {
        subdirs.into_par_iter().for_each(|(sub, sub_id, low, hidden)| {
            walk_dir_parallel(
                &sub,
                sub_id,
                low,
                hidden,
                cfg,
                low_names,
                visited_dirs,
                builder,
            );
        });
    } else {
        for (sub, sub_id, low, hidden) in subdirs {
            walk_dir_parallel(
                &sub,
                sub_id,
                low,
                hidden,
                cfg,
                low_names,
                visited_dirs,
                builder,
            );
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

    fn score_entry(
        &self,
        idx: &FileIndex,
        id: u32,
        now: i64,
        path_buf: &mut String,
    ) -> Option<i32> {
        let s = &idx.scans[id as usize];
        if self.branches.is_empty() {
            let mut sc = 100;
            if s.is_low_priority() {
                sc -= 40;
            }
            if s.is_hidden() {
                sc -= 20;
            }
            return Some(sc);
        }

        let mut best: Option<i32> = None;
        for branch in &self.branches {
            if let Some(sc) = score_branch(branch, idx, id, now, path_buf) {
                best = Some(best.map_or(sc, |prev| prev.max(sc)));
            }
        }
        best
    }
}

fn score_branch(
    branch: &Branch,
    idx: &FileIndex,
    id: u32,
    now: i64,
    path_buf: &mut String,
) -> Option<i32> {
    let s = &idx.scans[id as usize];
    let name = idx.name_of(id);
    let mut score = 0i32;
    let mut path_built = false;

    for term in &branch.terms {
        match term {
            Term::Ext { exts, negated } => {
                let ext = idx.ext_of(id);
                let hit = !s.is_dir() && !ext.is_empty() && exts.iter().any(|x| eq_ascii_ci(ext, x));
                if hit == *negated {
                    return None;
                }
                if hit {
                    score += 30;
                }
            }
            Term::Size { range, negated } => {
                let hit = !s.is_dir() && range.matches(idx.sizes[id as usize]);
                if hit == *negated {
                    return None;
                }
            }
            Term::Wildcard { regex, negated } => {
                // `wildcard_to_regex` already sets `(?i)`, so no need to lowercase `name`!
                let hit = regex.is_match(name);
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
                let nb = raw_lower.as_bytes();
                let term_score = if *is_path {
                    if !path_built {
                        idx.build_path_into(id, path_buf);
                        path_built = true;
                    }
                    if contains_ascii_ci(path_buf.as_bytes(), nb) {
                        Some(40)
                    } else {
                        None
                    }
                } else if eq_ascii_ci(name, raw_lower) {
                    Some(120)
                } else if starts_with_ascii_ci(name, raw_lower) {
                    Some(90)
                } else if contains_ascii_ci(name.as_bytes(), nb) {
                    Some(65)
                } else if *pinyin && s.is_han() && matches_pinyin(name, raw_lower) {
                    Some(55)
                } else if idx.any_ancestor_name_contains_ci(id, nb) {
                    // Since `!is_path` guarantees `raw_lower` contains no '/', matching any
                    // ancestor name is exact without reconstructing the full path string!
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

    if s.is_low_priority() {
        score -= 45;
    }
    if s.is_hidden() {
        score -= 20;
    }
    let age_days = (now - idx.mtimes[id as usize] as i64).max(0) / 86_400;
    if age_days < 14 {
        score += 14 - age_days as i32;
    }
    Some(score)
}

#[inline]
fn eq_ascii_ci(a: &str, b_lower: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b_lower.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    for i in 0..ab.len() {
        if ab[i].to_ascii_lowercase() != bb[i] {
            return false;
        }
    }
    true
}

#[inline]
fn starts_with_ascii_ci(a: &str, prefix_lower: &str) -> bool {
    let ab = a.as_bytes();
    let pb = prefix_lower.as_bytes();
    if ab.len() < pb.len() {
        return false;
    }
    for i in 0..pb.len() {
        if ab[i].to_ascii_lowercase() != pb[i] {
            return false;
        }
    }
    true
}

#[inline]
fn cmp_ascii_ci(a: &str, b: &str) -> std::cmp::Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let n = ab.len().min(bb.len());
    for i in 0..n {
        let ord = ab[i].to_ascii_lowercase().cmp(&bb[i].to_ascii_lowercase());
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    ab.len().cmp(&bb.len())
}

/// Zero-allocation ASCII case-insensitive substring check (`needle_lower` must be pre-lowercased).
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

fn sort_matches(scored: &mut [(i32, u32)], idx: &FileIndex, sort: &str) {
    match sort {
        "modified" => scored.sort_unstable_by(|a, b| {
            idx.mtimes[b.1 as usize]
                .cmp(&idx.mtimes[a.1 as usize])
                .then_with(|| b.0.cmp(&a.0))
        }),
        "oldest" => scored.sort_unstable_by(|a, b| {
            idx.mtimes[a.1 as usize]
                .cmp(&idx.mtimes[b.1 as usize])
                .then_with(|| b.0.cmp(&a.0))
        }),
        "name" => scored
            .sort_unstable_by(|a, b| cmp_ascii_ci(idx.name_of(a.1), idx.name_of(b.1))),
        "folder" => {
            // Sort by reconstructed path only when explicitly requested
            scored.sort_by_cached_key(|&(_, id)| idx.build_path(id));
        }
        "type" => scored.sort_unstable_by(|a, b| {
            cmp_ascii_ci(idx.ext_of(a.1), idx.ext_of(b.1))
                .then_with(|| cmp_ascii_ci(idx.name_of(a.1), idx.name_of(b.1)))
        }),
        "largest" => scored
            .sort_unstable_by(|a, b| idx.sizes[b.1 as usize].cmp(&idx.sizes[a.1 as usize])),
        "smallest" => scored
            .sort_unstable_by(|a, b| idx.sizes[a.1 as usize].cmp(&idx.sizes[b.1 as usize])),
        _ => scored.sort_unstable_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| idx.mtimes[b.1 as usize].cmp(&idx.mtimes[a.1 as usize]))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn build_sample_tree(order_b_first: bool) -> FileIndex {
        let mut b = CompactBuilder::new();
        let root = b.push(u32::MAX, "/", 0, 100, FLAG_DIR);
        let w = b.push(root, "w", 0, 100, FLAG_DIR);
        if order_b_first {
            b.push(w, "b.rs", 20, 200, 0);
            b.push(w, "a.rs", 10, 100, 0);
        } else {
            b.push(w, "a.rs", 10, 100, 0);
            b.push(w, "b.rs", 20, 200, 0);
        }
        b.finish(vec![PathBuf::from("/")], Vec::new())
    }

    #[test]
    fn content_fingerprint_is_order_independent_and_change_sensitive() {
        let a = build_sample_tree(false);
        let mut b = build_sample_tree(true);
        assert_eq!(a.content_fingerprint(), b.content_fingerprint());

        let bid = b.lookup_path("/w/b.rs").unwrap();
        b.mtimes[bid as usize] = 201;
        assert_ne!(a.content_fingerprint(), b.content_fingerprint());
    }

    #[test]
    fn compact_tree_lookup_search_pinyin_and_remove() {
        let mut b = CompactBuilder::new();
        let root = b.push(u32::MAX, "/", 0, 100, FLAG_DIR);
        let docs = b.push(root, "docs", 0, 100, FLAG_DIR);
        let sub = b.push(docs, "sub", 0, 100, FLAG_DIR);
        let f1 = b.push(docs, "年度报告.pdf", 4096, 1700000000, FLAG_HAN);
        let f2 = b.push(sub, "README.md", 128, 1700000001, 0);
        // Same basename in another folder should share NamePool ID!
        let f3 = b.push(docs, "README.md", 256, 1700000002, 0);
        let mut idx = b.finish(vec![PathBuf::from("/")], Vec::new());

        assert_eq!(idx.scans[f2 as usize].name_id, idx.scans[f3 as usize].name_id);
        assert_eq!(idx.build_path(f1), "/docs/年度报告.pdf");
        assert_eq!(idx.build_path(f2), "/docs/sub/README.md");
        assert_eq!(idx.lookup_path("/docs/sub/README.md"), Some(f2));
        assert_eq!(idx.lookup_path("/docs/年度报告.pdf"), Some(f1));

        // Pinyin search
        let res = idx.search_files(&SearchFilesRequest {
            query: "ndbg ext:pdf".into(),
            kind: "files".into(),
            sort: "relevance".into(),
            limit: 10,
            folders: vec!["/docs".into()],
            size: None,
        });
        assert_eq!(res.returned, 1);
        assert_eq!(res.items[0].path, "/docs/年度报告.pdf");

        // List folder
        let lf = idx
            .list_folder(&ListFolderRequest {
                path: "/docs".into(),
                kind: "all".into(),
                limit: 20,
                size: None,
            })
            .unwrap();
        assert_eq!(lf.total, 3);
        assert_eq!(lf.items[0].kind, "folder");

        // Remove subtree
        let removed = idx.remove_path_tree(Path::new("/docs/sub"));
        assert_eq!(removed.len(), 2);
        assert_eq!(idx.lookup_path("/docs/sub/README.md"), None);
        assert_eq!(idx.lookup_path("/docs/README.md"), Some(f3));
    }
}
