use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::Config;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountInfo {
    pub device: String,
    pub mount_point: PathBuf,
    pub fs_type: String,
    pub external: bool,
}

const REAL_FS_TYPES: &[&str] = &[
    "ext2", "ext3", "ext4", "btrfs", "xfs", "zfs", "f2fs", "jfs", "reiserfs", "bcachefs",
    "vfat", "fat", "msdos", "exfat", "ntfs", "ntfs3", "fuseblk", "fuse.ntfs", "fuse.exfat",
    "cifs", "smb3", "nfs", "nfs4", "fuse.sshfs", "fuse.rclone", "virtiofs", "9p",
];

fn unescape_mount_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &s[i + 1..i + 4];
            if let Ok(val) = u8::from_str_radix(oct, 8) {
                out.push(val as char);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

pub fn discover_mounts(cfg: &Config) -> Vec<MountInfo> {
    let raw = match fs::read_to_string("/proc/mounts") {
        Ok(s) => s,
        Err(_) => {
            return vec![MountInfo {
                device: "unknown".into(),
                mount_point: Config::home_dir(),
                fs_type: "unknown".into(),
                external: false,
            }]
        }
    };

    let mut seen_mounts: HashSet<PathBuf> = HashSet::new();
    let mut mounts = Vec::new();

    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let (Some(dev), Some(mp_raw), Some(fs_type)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if !REAL_FS_TYPES.contains(&fs_type) {
            continue;
        }
        let mp = PathBuf::from(unescape_mount_field(mp_raw));
        if mp == Path::new("/boot") || mp.starts_with("/boot/") {
            continue;
        }
        if cfg.is_excluded(&mp) {
            continue;
        }
        if !mp.is_dir() {
            continue;
        }
        if !seen_mounts.insert(mp.clone()) {
            continue;
        }
        let external = mp.starts_with("/run/media")
            || mp.starts_with("/media")
            || mp.starts_with("/mnt")
            || matches!(fs_type, "vfat" | "exfat" | "ntfs" | "ntfs3" | "fuseblk" | "cifs" | "smb3" | "nfs" | "nfs4");
        mounts.push(MountInfo {
            device: dev.to_string(),
            mount_point: mp,
            fs_type: fs_type.to_string(),
            external,
        });
    }

    // Sort shortest path first so parent mounts precede nested mounts.
    mounts.sort_by_key(|m| (m.mount_point.as_os_str().len(), m.mount_point.clone()));
    mounts
}

/// Effective top-level filename index roots (deduplicated so a child under an existing root is not walked twice).
pub fn effective_file_roots(cfg: &Config) -> (Vec<PathBuf>, Vec<MountInfo>) {
    let mounts = discover_mounts(cfg);
    let mut candidates: Vec<PathBuf> = Vec::new();

    if cfg.mode == "custom" && !cfg.roots.is_empty() {
        candidates.extend(cfg.roots.iter().cloned());
    } else {
        for m in &mounts {
            candidates.push(m.mount_point.clone());
        }
        for r in &cfg.roots {
            candidates.push(r.clone());
        }
        if candidates.is_empty() {
            candidates.push(Config::home_dir());
        }
    }

    let roots = deduplicate_roots(candidates);
    (roots, mounts)
}

/// Effective roots for full-text content indexing.
/// By default covers $HOME + external/data mounts (e.g. /mnt/*, /media/*, /run/media/*, /data*)
/// and any custom roots, avoiding bulk full-text indexing of OS system binaries/manpages under /usr or /var.
pub fn effective_content_roots(cfg: &Config, mounts: &[MountInfo]) -> Vec<PathBuf> {
    if !cfg.content_roots.is_empty() {
        return deduplicate_roots(cfg.content_roots.clone());
    }
    let mut candidates = Vec::new();
    let home = Config::home_dir();
    if home.is_dir() {
        candidates.push(home);
    }
    for m in mounts {
        let p = &m.mount_point;
        if p == Path::new("/") || p == Path::new("/home") {
            continue;
        }
        // Any non-system dedicated mount (e.g. /data, /mnt/..., /media/..., /run/media/..., /srv/...)
        let is_os_sys = cfg
            .low_priority_prefixes
            .iter()
            .any(|pref| p == pref || p.starts_with(pref));
        if !is_os_sys || m.external {
            candidates.push(p.clone());
        }
    }
    for r in &cfg.roots {
        if r != Path::new("/") {
            candidates.push(r.clone());
        }
    }
    deduplicate_roots(candidates)
}

pub fn deduplicate_roots(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.retain(|p| p.is_dir());
    paths.sort_by_key(|p| (p.as_os_str().len(), p.clone()));
    let mut result: Vec<PathBuf> = Vec::new();
    for p in paths {
        if result.iter().any(|existing| p == *existing || p.starts_with(existing)) {
            continue;
        }
        result.push(p);
    }
    result
}

pub fn read_inotify_max_watches() -> Option<usize> {
    fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
}
