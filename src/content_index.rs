use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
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
    tokenize_query, wildcard_to_regex, FileIndex, FLAG_HIDDEN, FLAG_LOW_PRIORITY,
};
use crate::pinyin_match::is_han;

const CONTENT_META_MAGIC: &[u8; 8] = b"LNCMET02";
const SEGMENT_MAGIC: &[u8; 8] = b"LNSEG001";
const SEGMENT_HEADER_LEN: usize = 32;
const TERM_ENTRY_LEN: usize = 16;
/// Flush in-memory delta postings to an immutable disk segment once this many posting pairs accumulate.
const MEM_POSTING_FLUSH_THRESHOLD: usize = 1_500_000;
/// Compact segments once segment count reaches this threshold.
const COMPACT_MAX_SEGMENTS: usize = 8;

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
struct ContentMetaSnapshot {
    docs: Vec<DocMeta>,
    segment_ids: Vec<u64>,
    next_segment_id: u64,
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

// ---- Read-only mmap disk segment (LNSEG001: delta+varint postings + sorted 16B term dict) ----

struct MmapRegion {
    ptr: *mut libc::c_void,
    len: usize,
}

// Safety: MmapRegion maps an immutable read-only file (`PROT_READ | MAP_SHARED`) that is never
// mutated in place after atomic rename and is unmapped strictly on Drop.
unsafe impl Send for MmapRegion {}
unsafe impl Sync for MmapRegion {}

impl MmapRegion {
    fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        if len < SEGMENT_HEADER_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "segment shorter than header",
            ));
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { ptr, len })
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }

    fn advise_cold(&self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                libc::madvise(self.ptr, self.len, libc::MADV_DONTNEED);
            }
        }
    }
}

impl Drop for MmapRegion {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                libc::munmap(self.ptr, self.len);
            }
        }
    }
}

struct MmapSegment {
    id: u64,
    region: MmapRegion,
    num_terms: usize,
    dict_offset: usize,
    postings_offset: usize,
}

impl MmapSegment {
    fn open(id: u64, path: &Path) -> io::Result<Self> {
        let region = MmapRegion::open(path)?;
        let bytes = region.as_bytes();
        if &bytes[0..8] != SEGMENT_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad segment magic",
            ));
        }
        let num_terms = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let dict_offset = u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as usize;
        let postings_offset = u64::from_le_bytes(bytes[24..32].try_into().unwrap()) as usize;
        let dict_bytes = num_terms
            .checked_mul(TERM_ENTRY_LEN)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "dict overflow"))?;
        if postings_offset < SEGMENT_HEADER_LEN
            || postings_offset > dict_offset
            || dict_offset.checked_add(dict_bytes).map_or(true, |end| end > bytes.len())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "corrupt segment offsets",
            ));
        }
        Ok(Self {
            id,
            region,
            num_terms,
            dict_offset,
            postings_offset,
        })
    }

    #[inline]
    fn byte_len(&self) -> usize {
        self.region.len
    }

    #[inline]
    fn term_at(&self, idx: usize) -> (u64, u32, u32) {
        let b = self.region.as_bytes();
        let off = self.dict_offset + idx * TERM_ENTRY_LEN;
        let gram = u64::from_le_bytes(b[off..off + 8].try_into().unwrap());
        let post_off = u32::from_le_bytes(b[off + 8..off + 12].try_into().unwrap());
        let post_len = u32::from_le_bytes(b[off + 12..off + 16].try_into().unwrap());
        (gram, post_off, post_len)
    }

    #[inline]
    fn posting_slice(&self, post_off: u32, post_len: u32) -> &[u8] {
        let start = self.postings_offset + post_off as usize;
        let end = start + post_len as usize;
        let b = self.region.as_bytes();
        if end <= self.dict_offset && end <= b.len() {
            &b[start..end]
        } else {
            &[]
        }
    }

    /// Binary search for `target_gram` in the mmap'd sorted dictionary (~150 ns, zero heap alloc).
    fn find_gram(&self, target_gram: u64) -> Option<(u32, u32)> {
        let mut lo = 0usize;
        let mut hi = self.num_terms;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (g, poff, plen) = self.term_at(mid);
            match g.cmp(&target_gram) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some((poff, plen)),
            }
        }
        None
    }

    fn decode_gram(&self, target_gram: u64, out: &mut Vec<u32>) {
        if let Some((poff, plen)) = self.find_gram(target_gram) {
            decode_delta_varints(self.posting_slice(poff, plen), out);
        }
    }

    fn advise_cold(&self) {
        self.region.advise_cold();
    }
}

#[inline]
fn encode_delta_varints(ids: &[u32], out: &mut Vec<u8>) {
    let mut prev = 0u32;
    for (idx, &id) in ids.iter().enumerate() {
        let mut v = if idx == 0 { id } else { id - prev };
        prev = id;
        loop {
            let mut byte = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if v == 0 {
                break;
            }
        }
    }
}

#[inline]
fn decode_delta_varints(bytes: &[u8], out: &mut Vec<u32>) {
    let mut i = 0usize;
    let mut acc = 0u32;
    let mut first = true;
    while i < bytes.len() {
        let mut val = 0u32;
        let mut shift = 0u32;
        loop {
            if i >= bytes.len() {
                return;
            }
            let b = bytes[i];
            i += 1;
            if shift < 32 {
                val |= ((b & 0x7F) as u32) << shift;
            }
            if (b & 0x80) == 0 {
                break;
            }
            shift += 7;
        }
        acc = if first {
            first = false;
            val
        } else {
            acc.wrapping_add(val)
        };
        out.push(acc);
    }
}

fn write_segment_from_sorted_iter<I>(path: &Path, sorted_terms: I) -> io::Result<()>
where
    I: Iterator<Item = (u64, Vec<u32>)>,
{
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("bin.tmp.{}", std::process::id()));
    let file = File::create(&tmp)?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);

    // Placeholder 32-byte header
    writer.write_all(&[0u8; SEGMENT_HEADER_LEN])?;

    let mut dict: Vec<(u64, u32, u32)> = Vec::new();
    let mut varint_buf: Vec<u8> = Vec::with_capacity(1024);
    let mut post_off: u64 = 0;

    for (gram, ids) in sorted_terms {
        if ids.is_empty() {
            continue;
        }
        if post_off > u32::MAX as u64 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "segment exceeds 4 GiB postings limit",
            ));
        }
        varint_buf.clear();
        encode_delta_varints(&ids, &mut varint_buf);
        writer.write_all(&varint_buf)?;
        dict.push((gram, post_off as u32, varint_buf.len() as u32));
        post_off += varint_buf.len() as u64;
    }

    let dict_offset = SEGMENT_HEADER_LEN as u64 + post_off;
    for &(gram, poff, plen) in &dict {
        writer.write_all(&gram.to_le_bytes())?;
        writer.write_all(&poff.to_le_bytes())?;
        writer.write_all(&plen.to_le_bytes())?;
    }
    writer.flush()?;

    let mut file = writer.into_inner().map_err(|e| e.into_error())?;
    file.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; SEGMENT_HEADER_LEN];
    header[0..8].copy_from_slice(SEGMENT_MAGIC);
    header[8..12].copy_from_slice(&(dict.len() as u32).to_le_bytes());
    header[12..16].copy_from_slice(&0u32.to_le_bytes());
    header[16..24].copy_from_slice(&dict_offset.to_le_bytes());
    header[24..32].copy_from_slice(&(SEGMENT_HEADER_LEN as u64).to_le_bytes());
    file.write_all(&header)?;
    file.flush()?;
    drop(file);

    fs::rename(&tmp, path)?;
    Ok(())
}

pub struct ContentIndex {
    data_dir: PathBuf,
    pub docs: Vec<DocMeta>,
    pub path_to_doc: HashMap<String, u32>,
    /// Immutable disk-backed mmap inverted index segments (zero anonymous heap overhead).
    segments: Vec<MmapSegment>,
    next_segment_id: u64,
    /// Small in-memory delta postings buffer for live edits since last segment flush.
    mem_postings: HashMap<u64, Vec<u32>>,
    mem_posting_count: usize,
    pub dirty: bool,
    pub stats: Arc<ContentStats>,
}

impl ContentIndex {
    pub fn new() -> Self {
        Self::new_in_dir(Config::data_dir())
    }

    pub fn new_in_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            docs: Vec::new(),
            path_to_doc: HashMap::new(),
            segments: Vec::new(),
            next_segment_id: 1,
            mem_postings: HashMap::new(),
            mem_posting_count: 0,
            dirty: false,
            stats: Arc::new(ContentStats::new()),
        }
    }

    fn meta_snapshot_path(&self) -> PathBuf {
        self.data_dir.join("content_meta.bin")
    }

    fn segments_dir(&self) -> PathBuf {
        self.data_dir.join("segments")
    }

    fn segment_path(&self, seg_id: u64) -> PathBuf {
        self.segments_dir().join(format!("seg_{:06}.bin", seg_id))
    }

    pub fn text_cache_path(hash: &str) -> PathBuf {
        Config::data_dir().join("texts").join(format!("{}.lz4", hash))
    }

    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    pub fn total_segment_bytes(&self) -> usize {
        self.segments.iter().map(|s| s.byte_len()).sum()
    }

    pub fn advise_cold(&self) {
        for seg in &self.segments {
            seg.advise_cold();
        }
    }

    pub fn load_snapshot(&mut self) -> bool {
        let meta_path = self.meta_snapshot_path();
        let bytes = match fs::read(&meta_path) {
            Ok(b) if b.len() > CONTENT_META_MAGIC.len() && &b[..8] == CONTENT_META_MAGIC => b,
            _ => return false,
        };
        let decompressed = match lz4_flex::decompress_size_prepended(&bytes[8..]) {
            Ok(d) => d,
            Err(_) => return false,
        };
        let snap: ContentMetaSnapshot = match bincode::deserialize(&decompressed) {
            Ok(s) => s,
            Err(_) => return false,
        };

        let mut loaded_segs = Vec::with_capacity(snap.segment_ids.len());
        let mut live_seg_files: HashSet<String> = HashSet::new();
        for seg_id in &snap.segment_ids {
            let sp = self.segment_path(*seg_id);
            match MmapSegment::open(*seg_id, &sp) {
                Ok(seg) => {
                    seg.advise_cold();
                    if let Some(fname) = sp.file_name().and_then(|s| s.to_str()) {
                        live_seg_files.insert(fname.to_string());
                    }
                    loaded_segs.push(seg);
                }
                Err(_) => return false,
            }
        }

        // Clean up any orphaned segment files from interrupted runs & obsolete monolithic content.bin.
        if let Ok(rd) = fs::read_dir(self.segments_dir()) {
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().to_string();
                if !live_seg_files.contains(&name) {
                    let _ = fs::remove_file(ent.path());
                }
            }
        }
        let legacy = self.data_dir.join("content.bin");
        if legacy.exists() {
            let _ = fs::remove_file(legacy);
        }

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
        self.segments = loaded_segs;
        self.next_segment_id = snap
            .next_segment_id
            .max(snap.segment_ids.iter().copied().max().unwrap_or(0) + 1);
        self.mem_postings.clear();
        self.mem_posting_count = 0;
        self.stats
            .indexed_files
            .store(active_files, Ordering::Relaxed);
        self.stats
            .indexed_documents
            .store(active_docs, Ordering::Relaxed);
        self.dirty = false;
        true
    }

    fn write_meta_snapshot(&self) -> io::Result<()> {
        fs::create_dir_all(&self.data_dir)?;
        let snap = ContentMetaSnapshot {
            docs: self.docs.clone(),
            segment_ids: self.segments.iter().map(|s| s.id).collect(),
            next_segment_id: self.next_segment_id,
        };
        let raw = bincode::serialize(&snap)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        let compressed = lz4_flex::compress_prepend_size(&raw);
        let mut out = Vec::with_capacity(8 + compressed.len());
        out.extend_from_slice(CONTENT_META_MAGIC);
        out.extend_from_slice(&compressed);

        let path = self.meta_snapshot_path();
        let tmp = path.with_extension(format!("bin.tmp.{}", std::process::id()));
        fs::write(&tmp, &out)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Flush ONLY the small in-memory delta postings buffer to a new immutable mmap disk segment,
    /// freeing heap RAM immediately without rewriting existing segments.
    pub fn flush_mem_to_segment(&mut self) -> io::Result<bool> {
        if self.mem_postings.is_empty() {
            return Ok(false);
        }
        let mut entries: Vec<(u64, Vec<u32>)> = std::mem::take(&mut self.mem_postings)
            .into_iter()
            .filter_map(|(gram, mut ids)| {
                ids.sort_unstable();
                ids.dedup();
                if ids.is_empty() {
                    None
                } else {
                    Some((gram, ids))
                }
            })
            .collect();
        self.mem_postings.shrink_to_fit();
        self.mem_posting_count = 0;
        if entries.is_empty() {
            return Ok(false);
        }
        entries.sort_unstable_by_key(|(g, _)| *g);

        let seg_id = self.next_segment_id;
        self.next_segment_id += 1;
        let seg_path = self.segment_path(seg_id);
        write_segment_from_sorted_iter(&seg_path, entries.into_iter())?;
        let seg = MmapSegment::open(seg_id, &seg_path)?;
        seg.advise_cold();
        self.segments.push(seg);
        Ok(true)
    }

    fn needs_compaction(&self) -> bool {
        if self.segments.len() >= COMPACT_MAX_SEGMENTS {
            return true;
        }
        let total = self.docs.len();
        let active = self.path_to_doc.len();
        let dead = total.saturating_sub(active);
        dead >= 64 && dead * 4 >= total
    }

    /// Streaming K-way merge of all disk segments + in-memory delta into 1 clean densely-remapped
    /// segment, pruning all inactive/deleted doc_ids with tiny peak RAM (~dict size only).
    pub fn compact_segments(&mut self) -> io::Result<()> {
        let mut old_to_new = vec![u32::MAX; self.docs.len()];
        let mut new_docs = Vec::with_capacity(self.path_to_doc.len());
        for d in &self.docs {
            if d.active {
                let new_id = new_docs.len() as u32;
                if (d.id as usize) < old_to_new.len() {
                    old_to_new[d.id as usize] = new_id;
                }
                let mut cloned = d.clone();
                cloned.id = new_id;
                new_docs.push(cloned);
            }
        }

        let old_seg_ids: Vec<u64> = self.segments.iter().map(|s| s.id).collect();
        let mut mem_sorted: Vec<(u64, Vec<u32>)> =
            std::mem::take(&mut self.mem_postings).into_iter().collect();
        self.mem_postings.shrink_to_fit();
        self.mem_posting_count = 0;
        mem_sorted.sort_unstable_by_key(|(g, _)| *g);

        let new_seg = if new_docs.is_empty() {
            None
        } else {
            let new_seg_id = self.next_segment_id;
            self.next_segment_id += 1;
            let new_seg_path = self.segment_path(new_seg_id);
            let seg_dir = self.segments_dir();
            fs::create_dir_all(&seg_dir)?;

            let tmp = new_seg_path.with_extension(format!("bin.tmp.{}", std::process::id()));
            let file = File::create(&tmp)?;
            let mut writer = BufWriter::with_capacity(64 * 1024, file);
            writer.write_all(&[0u8; SEGMENT_HEADER_LEN])?;

            let num_segs = self.segments.len();
            let mem_src = num_segs;
            let mut seg_cursors = vec![0usize; num_segs];
            let mut mem_cursor = 0usize;
            let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::with_capacity(num_segs + 1);

            for s in 0..num_segs {
                if self.segments[s].num_terms > 0 {
                    let (g, _, _) = self.segments[s].term_at(0);
                    heap.push(Reverse((g, s)));
                }
            }
            if !mem_sorted.is_empty() {
                heap.push(Reverse((mem_sorted[0].0, mem_src)));
            }

            let mut dict: Vec<(u64, u32, u32)> = Vec::new();
            let mut raw_ids: Vec<u32> = Vec::with_capacity(256);
            let mut merged_ids: Vec<u32> = Vec::with_capacity(256);
            let mut varint_buf: Vec<u8> = Vec::with_capacity(512);
            let mut post_off: u64 = 0;

            while let Some(&Reverse((cur_gram, _))) = heap.peek() {
                merged_ids.clear();
                while let Some(&Reverse((g, src))) = heap.peek() {
                    if g != cur_gram {
                        break;
                    }
                    heap.pop();
                    if src < num_segs {
                        let pos = seg_cursors[src];
                        let (_, poff, plen) = self.segments[src].term_at(pos);
                        raw_ids.clear();
                        decode_delta_varints(self.segments[src].posting_slice(poff, plen), &mut raw_ids);
                        for &old_id in &raw_ids {
                            if let Some(&new_id) = old_to_new.get(old_id as usize) {
                                if new_id != u32::MAX {
                                    merged_ids.push(new_id);
                                }
                            }
                        }
                        let next_pos = pos + 1;
                        seg_cursors[src] = next_pos;
                        if next_pos < self.segments[src].num_terms {
                            let (ng, _, _) = self.segments[src].term_at(next_pos);
                            heap.push(Reverse((ng, src)));
                        }
                    } else {
                        let ids = &mem_sorted[mem_cursor].1;
                        for &old_id in ids {
                            if let Some(&new_id) = old_to_new.get(old_id as usize) {
                                if new_id != u32::MAX {
                                    merged_ids.push(new_id);
                                }
                            }
                        }
                        mem_cursor += 1;
                        if mem_cursor < mem_sorted.len() {
                            heap.push(Reverse((mem_sorted[mem_cursor].0, mem_src)));
                        }
                    }
                }

                merged_ids.sort_unstable();
                merged_ids.dedup();
                if !merged_ids.is_empty() {
                    if post_off > u32::MAX as u64 {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            "compacted segment exceeds 4 GiB",
                        ));
                    }
                    varint_buf.clear();
                    encode_delta_varints(&merged_ids, &mut varint_buf);
                    writer.write_all(&varint_buf)?;
                    dict.push((cur_gram, post_off as u32, varint_buf.len() as u32));
                    post_off += varint_buf.len() as u64;
                }
            }

            let dict_offset = SEGMENT_HEADER_LEN as u64 + post_off;
            for &(gram, poff, plen) in &dict {
                writer.write_all(&gram.to_le_bytes())?;
                writer.write_all(&poff.to_le_bytes())?;
                writer.write_all(&plen.to_le_bytes())?;
            }
            writer.flush()?;

            let mut file = writer.into_inner().map_err(|e| e.into_error())?;
            file.seek(SeekFrom::Start(0))?;
            let mut header = [0u8; SEGMENT_HEADER_LEN];
            header[0..8].copy_from_slice(SEGMENT_MAGIC);
            header[8..12].copy_from_slice(&(dict.len() as u32).to_le_bytes());
            header[12..16].copy_from_slice(&0u32.to_le_bytes());
            header[16..24].copy_from_slice(&dict_offset.to_le_bytes());
            header[24..32].copy_from_slice(&(SEGMENT_HEADER_LEN as u64).to_le_bytes());
            file.write_all(&header)?;
            file.flush()?;
            drop(file);

            fs::rename(&tmp, &new_seg_path)?;
            let seg = MmapSegment::open(new_seg_id, &new_seg_path)?;
            seg.advise_cold();
            Some(seg)
        };

        // Drop old mmap segments first, then adopt compacted state & persist metadata.
        self.segments.clear();
        if let Some(seg) = new_seg {
            self.segments.push(seg);
        }
        self.docs = new_docs;
        self.docs.shrink_to_fit();
        self.path_to_doc.clear();
        let mut active_docs = 0usize;
        for d in &self.docs {
            self.path_to_doc.insert(d.path.clone(), d.id);
            if d.is_document {
                active_docs += 1;
            }
        }
        self.path_to_doc.shrink_to_fit();
        self.stats
            .indexed_files
            .store(self.docs.len(), Ordering::Relaxed);
        self.stats
            .indexed_documents
            .store(active_docs, Ordering::Relaxed);

        self.write_meta_snapshot()?;

        // Unlink obsolete segment files & legacy monolithic content.bin.
        for old_id in old_seg_ids {
            let _ = fs::remove_file(self.segment_path(old_id));
        }
        let legacy = self.data_dir.join("content.bin");
        if legacy.exists() {
            let _ = fs::remove_file(legacy);
        }
        self.dirty = false;
        Ok(())
    }

    /// Persist dirty content index incrementally (flushing only delta postings into a tiny new
    /// segment; full K-way compaction runs only when segment count or dead-doc ratio crosses threshold).
    pub fn save_snapshot(&mut self) -> io::Result<()> {
        if self.needs_compaction() {
            return self.compact_segments();
        }
        let _ = self.flush_mem_to_segment()?;
        if self.needs_compaction() {
            return self.compact_segments();
        }
        self.write_meta_snapshot()?;
        self.advise_cold();
        let legacy = self.data_dir.join("content.bin");
        if legacy.exists() {
            let _ = fs::remove_file(legacy);
        }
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

    /// Deactivate any indexed docs that are no longer in the current eligible path set
    /// (deleted while daemon was stopped, newly excluded in config.toml, or out of content_roots).
    pub fn prune_missing_paths(&mut self, eligible_paths: &HashSet<String>) -> usize {
        let mut pruned = 0usize;
        for d in &mut self.docs {
            if d.active && !eligible_paths.contains(&d.path) {
                d.active = false;
                self.path_to_doc.remove(&d.path);
                self.stats.indexed_files.fetch_sub(1, Ordering::Relaxed);
                if d.is_document {
                    self.stats.indexed_documents.fetch_sub(1, Ordering::Relaxed);
                }
                pruned += 1;
            }
        }
        if pruned > 0 {
            self.dirty = true;
        }
        pruned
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
            let list = self.mem_postings.entry(g).or_default();
            if list.last().copied() != Some(id) {
                list.push(id);
                self.mem_posting_count += 1;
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
    /// Also prunes stale/deleted/newly-excluded docs from the content index.
    pub fn run_indexing_pass(
        content_lock: &Arc<RwLock<ContentIndex>>,
        file_lock: &Arc<RwLock<FileIndex>>,
        content_roots: &[PathBuf],
        cfg: &Config,
        save_immediately: bool,
    ) {
        if !cfg.content_enabled {
            return;
        }
        let text_exts = cfg.text_ext_set();
        let doc_exts = cfg.doc_ext_set();
        let low_names: HashSet<&str> = cfg.low_priority_names.iter().map(|s| s.as_str()).collect();
        let root_strs: Vec<String> = content_roots
            .iter()
            .map(|p| normalize_single_path(&p.to_string_lossy()))
            .collect();

        // 1. Collect all currently eligible paths and the subset needing (re-)indexing.
        let (fidx_has_entries, eligible_paths, candidates): (
            bool,
            HashSet<String>,
            Vec<(String, String, String, i64, u64, bool, bool)>,
        ) = {
            let fidx = match file_lock.read() {
                Ok(g) => g,
                Err(_) => return,
            };
            let cidx = match content_lock.read() {
                Ok(g) => g,
                Err(_) => return,
            };
            let mut eligible = HashSet::new();
            let mut list = Vec::new();
            fidx.for_each_file_under(content_roots, |_id, path, name, ext_lower, size, mtime, _flags| {
                if !root_strs.is_empty() && !matches_any_folder(path, &root_strs) {
                    return;
                }
                if cfg.is_path_hidden_or_low_priority(Path::new(path), content_roots, &low_names) {
                    return;
                }
                let is_doc = cfg.content_documents && doc_exts.contains(ext_lower);
                let is_txt = text_exts.contains(ext_lower);
                if !is_doc && !is_txt {
                    return;
                }
                let max_sz = if is_doc {
                    cfg.max_document_bytes
                } else {
                    cfg.max_text_bytes
                };
                if size == 0 || size > max_sz {
                    return;
                }
                eligible.insert(path.to_string());
                if cidx.needs_index(path, mtime, size) {
                    list.push((
                        path.to_string(),
                        name.to_string(),
                        ext_lower.to_string(),
                        mtime,
                        size,
                        is_doc,
                        false,
                    ));
                }
            });
            // Index newest files first so recent work is immediately searchable!
            list.sort_unstable_by(|a, b| b.3.cmp(&a.3));
            (fidx.active_count > 0, eligible, list)
        };

        // 2. Prune stale/deleted/newly-excluded docs so content.bin never accumulates zombies.
        if fidx_has_entries {
            if let Ok(mut cidx) = content_lock.write() {
                cidx.prune_missing_paths(&eligible_paths);
            }
        }

        let stats = {
            let cidx = content_lock.read().unwrap();
            Arc::clone(&cidx.stats)
        };
        stats.pending.store(candidates.len(), Ordering::Relaxed);
        if candidates.is_empty() {
            if save_immediately {
                if let Ok(mut cidx) = content_lock.write() {
                    if cidx.dirty {
                        let _ = cidx.save_snapshot();
                    }
                }
            }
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
                // Spill in-memory delta postings to an immutable disk segment once threshold is hit
                // so peak RAM stays tiny even during cold initial indexing of huge directory trees.
                if cidx.mem_posting_count >= MEM_POSTING_FLUSH_THRESHOLD {
                    let _ = cidx.flush_mem_to_segment();
                }
            }
            let prev = stats.pending.load(Ordering::Relaxed);
            stats
                .pending
                .store(prev.saturating_sub(chunk.len()), Ordering::Relaxed);
        }

        stats.pending.store(0, Ordering::Relaxed);
        stats.reading.store(false, Ordering::Relaxed);

        if save_immediately {
            if let Ok(mut cidx) = content_lock.write() {
                if cidx.dirty {
                    let _ = cidx.save_snapshot();
                }
            }
        }
    }

    pub fn index_single_path(
        content_lock: &Arc<RwLock<ContentIndex>>,
        _file_lock: &Arc<RwLock<FileIndex>>,
        path: &Path,
        content_roots: &[PathBuf],
        cfg: &Config,
    ) {
        if !cfg.content_enabled {
            return;
        }
        let path_str = normalize_single_path(&path.to_string_lossy());
        if !path.is_file() {
            if let Ok(mut cidx) = content_lock.write() {
                cidx.remove_path(&path_str);
            }
            return;
        }
        let root_strs: Vec<String> = content_roots
            .iter()
            .map(|p| normalize_single_path(&p.to_string_lossy()))
            .collect();
        if !root_strs.is_empty() && !matches_any_folder(&path_str, &root_strs) {
            if let Ok(mut cidx) = content_lock.write() {
                cidx.remove_path(&path_str);
            }
            return;
        }
        let low_names: HashSet<&str> = cfg.low_priority_names.iter().map(|s| s.as_str()).collect();
        if cfg.is_path_hidden_or_low_priority(path, content_roots, &low_names) {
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
            if let Ok(mut cidx) = content_lock.write() {
                cidx.remove_path(&path_str);
            }
            return;
        }
        let mtime = std::os::unix::fs::MetadataExt::mtime(&meta);
        let size = meta.len();
        if let Ok(cidx) = content_lock.read() {
            if !cidx.needs_index(&path_str, mtime, size) {
                return;
            }
        }
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| path_str.clone());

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
            cidx.upsert_extracted(path_str, name, ext, mtime, size, is_doc, false, hash, grams);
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
        let walk_roots: Vec<PathBuf> = folder_filters.iter().map(PathBuf::from).collect();
        file_index.for_each_file_under(&walk_roots, |_id, path, name, ext_lower, size, mtime, flags| {
            if self.path_to_doc.contains_key(path) || indexed_paths.contains(path) {
                return;
            }
            let is_low = (flags & FLAG_LOW_PRIORITY) != 0;
            let is_hidden = (flags & FLAG_HIDDEN) != 0;
            if !folder_filters.is_empty() {
                if !matches_any_folder(path, &folder_filters) {
                    return;
                }
            } else if is_low || is_hidden {
                return;
            }
            let is_doc = cfg.content_documents && doc_exts.contains(ext_lower);
            let is_txt = text_exts.contains(ext_lower);
            if !is_doc && !is_txt {
                return;
            }
            if !parsed.matches_file_filter(name, ext_lower) {
                return;
            }
            let max_sz = if is_doc {
                cfg.max_document_bytes
            } else {
                cfg.max_text_bytes
            };
            if size == 0 || size > max_sz {
                return;
            }
            extras.push(DocMeta {
                id: u32::MAX,
                path: path.to_string(),
                name: name.to_string(),
                ext_lower: ext_lower.to_string(),
                mtime,
                size,
                is_document: is_doc,
                low_priority: is_low,
                text_hash: String::new(),
                active: true,
            });
        });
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

    fn decode_gram_ids(&self, gram: u64, out: &mut Vec<u32>) {
        out.clear();
        for seg in &self.segments {
            seg.decode_gram(gram, out);
        }
        if let Some(mem) = self.mem_postings.get(&gram) {
            out.extend_from_slice(mem);
        }
        out.sort_unstable();
        out.dedup();
    }

    fn intersect_grams(&self, grams: &[u64]) -> Option<Vec<u32>> {
        if grams.is_empty() {
            return None;
        }
        // Estimate posting byte sizes via O(log N) binary search across mmap dicts first
        // so we early-exit on missing grams and decode the rarest gram first.
        let mut ranked: Vec<(usize, u64)> = Vec::with_capacity(grams.len());
        for &g in grams {
            let mut est = 0usize;
            for seg in &self.segments {
                if let Some((_, plen)) = seg.find_gram(g) {
                    est += plen as usize;
                }
            }
            if let Some(mem) = self.mem_postings.get(&g) {
                est += mem.len() * 2;
            }
            if est == 0 {
                return None;
            }
            ranked.push((est, g));
        }
        ranked.sort_unstable_by_key(|&(est, _)| est);

        let mut cur = Vec::new();
        self.decode_gram_ids(ranked[0].1, &mut cur);
        if cur.is_empty() {
            return None;
        }
        let mut next_buf = Vec::new();
        for &(_, g) in &ranked[1..] {
            self.decode_gram_ids(g, &mut next_buf);
            cur = intersect_sorted(&cur, &next_buf);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_missing_paths_deactivates_stale_docs_and_updates_stats() {
        let mut idx = ContentIndex::new();
        idx.upsert_extracted(
            "/w/keep.rs".into(),
            "keep.rs".into(),
            "rs".into(),
            100,
            50,
            false,
            false,
            String::new(),
            vec![1, 2],
        );
        idx.upsert_extracted(
            "/w/stale.pdf".into(),
            "stale.pdf".into(),
            "pdf".into(),
            100,
            500,
            true,
            false,
            "abc".into(),
            vec![2, 3],
        );
        idx.dirty = false;

        let mut eligible = HashSet::new();
        eligible.insert("/w/keep.rs".to_string());

        let pruned = idx.prune_missing_paths(&eligible);
        assert_eq!(pruned, 1);
        assert!(idx.dirty);
        assert_eq!(idx.stats.indexed_files.load(Ordering::Relaxed), 1);
        assert_eq!(idx.stats.indexed_documents.load(Ordering::Relaxed), 0);
        assert!(idx.path_to_doc.contains_key("/w/keep.rs"));
        assert!(!idx.path_to_doc.contains_key("/w/stale.pdf"));

        // Second prune with no changes does not re-dirty
        idx.dirty = false;
        assert_eq!(idx.prune_missing_paths(&eligible), 0);
        assert!(!idx.dirty);
    }

    #[test]
    fn index_single_path_skips_hidden_low_priority_and_unchanged() {
        let tmp = std::env::temp_dir().join(format!("linshun_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::create_dir_all(tmp.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(tmp.join(".git")).unwrap();

        let good = tmp.join("src/a.rs");
        let hidden = tmp.join(".hidden.rs");
        let nm = tmp.join("node_modules/pkg/b.js");
        let gitf = tmp.join(".git/config");
        fs::write(&good, "fn hello_linshun() {}").unwrap();
        fs::write(&hidden, "fn secret() {}").unwrap();
        fs::write(&nm, "console.log('hi');").unwrap();
        fs::write(&gitf, "[core]\n").unwrap();

        let mut cfg = Config::default();
        cfg.exclude_paths
            .retain(|p| !tmp.starts_with(p));
        let excluded_dir = tmp.join("excluded_sub");
        fs::create_dir_all(&excluded_dir).unwrap();
        let excluded_file = excluded_dir.join("skip.rs");
        fs::write(&excluded_file, "fn skip_me() {}").unwrap();
        cfg.exclude_paths.push(excluded_dir);

        let roots = vec![tmp.clone()];
        let c_lock = Arc::new(RwLock::new(ContentIndex::new()));
        let f_lock = Arc::new(RwLock::new(FileIndex::new()));

        ContentIndex::index_single_path(&c_lock, &f_lock, &hidden, &roots, &cfg);
        ContentIndex::index_single_path(&c_lock, &f_lock, &nm, &roots, &cfg);
        ContentIndex::index_single_path(&c_lock, &f_lock, &gitf, &roots, &cfg);
        ContentIndex::index_single_path(&c_lock, &f_lock, &excluded_file, &roots, &cfg);
        assert_eq!(c_lock.read().unwrap().stats.indexed_files.load(Ordering::Relaxed), 0);
        assert!(!c_lock.read().unwrap().dirty);

        ContentIndex::index_single_path(&c_lock, &f_lock, &good, &roots, &cfg);
        assert_eq!(c_lock.read().unwrap().stats.indexed_files.load(Ordering::Relaxed), 1);
        assert!(c_lock.read().unwrap().dirty);

        // Re-indexing unchanged file does not flip dirty back to true
        c_lock.write().unwrap().dirty = false;
        ContentIndex::index_single_path(&c_lock, &f_lock, &good, &roots, &cfg);
        assert!(!c_lock.read().unwrap().dirty);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn delta_varint_roundtrip() {
        let cases = [
            vec![],
            vec![0u32],
            vec![42u32],
            vec![0, 1, 2, 5, 133, 16384, 100_000, 1_000_000, u32::MAX - 1],
        ];
        for ids in cases {
            let mut buf = Vec::new();
            encode_delta_varints(&ids, &mut buf);
            let mut decoded = Vec::new();
            decode_delta_varints(&buf, &mut decoded);
            assert_eq!(ids, decoded);
        }
    }

    #[test]
    fn mmap_segments_query_compaction_and_reload() {
        let tmp = std::env::temp_dir().join(format!("linshun_seg_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let mut idx = ContentIndex::new_in_dir(tmp.clone());
        let g1 = extract_unique_grams("hello rust mmap segment");
        let g2 = extract_unique_grams("hello world delta varint");
        let g3 = extract_unique_grams("中文倒排测试 mmap");

        idx.upsert_extracted("/a.rs".into(), "a.rs".into(), "rs".into(), 10, 100, false, false, String::new(), g1);
        idx.flush_mem_to_segment().unwrap();
        assert_eq!(idx.segment_count(), 1);
        assert!(idx.mem_postings.is_empty());

        idx.upsert_extracted("/b.rs".into(), "b.rs".into(), "rs".into(), 11, 100, false, false, String::new(), g2);
        idx.flush_mem_to_segment().unwrap();
        assert_eq!(idx.segment_count(), 2);

        // Keep /c.md in mem_postings and test cross-segment + mem query
        idx.upsert_extracted("/c.md".into(), "c.md".into(), "md".into(), 12, 100, false, false, String::new(), g3);
        let q_mmap = extract_query_grams("mmap");
        let hits = idx.intersect_grams(&q_mmap).unwrap();
        assert_eq!(hits.len(), 2); // /a.rs (seg 1) and /c.md (mem)

        // Delete /a.rs, compact all segments + mem into 1 clean segment
        idx.remove_path("/a.rs");
        idx.compact_segments().unwrap();
        assert_eq!(idx.segment_count(), 1);
        assert_eq!(idx.docs.len(), 2); // /b.rs and /c.md densely remapped to 0, 1
        let hits_after = idx.intersect_grams(&q_mmap).unwrap();
        assert_eq!(hits_after.len(), 1);
        assert_eq!(idx.docs[hits_after[0] as usize].path, "/c.md");

        // Reload cleanly from disk metadata + mmap segment
        let mut reloaded = ContentIndex::new_in_dir(tmp.clone());
        assert!(reloaded.load_snapshot());
        assert_eq!(reloaded.segment_count(), 1);
        assert_eq!(reloaded.stats.indexed_files.load(Ordering::Relaxed), 2);
        let q_zh = extract_query_grams("倒排");
        let zh_hits = reloaded.intersect_grams(&q_zh).unwrap();
        assert_eq!(zh_hits.len(), 1);
        assert_eq!(reloaded.docs[zh_hits[0] as usize].path, "/c.md");

        let _ = fs::remove_dir_all(&tmp);
    }
}
