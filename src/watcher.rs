use notify::{Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;

use crate::config::Config;
use crate::file_index::{FileIndex, WatchStats};
use crate::mounts::read_inotify_max_watches;

pub struct FsWatcher {
    _watcher: Option<Arc<Mutex<RecommendedWatcher>>>,
    pub stats: Arc<WatchStats>,
}

impl FsWatcher {
    pub fn start(
        roots: Vec<PathBuf>,
        cfg: Arc<Config>,
        file_index: Arc<RwLock<FileIndex>>,
        dirty_content_tx: Sender<PathBuf>,
    ) -> Self {
        let kernel_limit = read_inotify_max_watches();
        let stats = Arc::new(WatchStats::new(kernel_limit));
        let budget = match kernel_limit {
            Some(lim) => cfg.max_watch_dirs.min(lim / 2).max(256),
            None => cfg.max_watch_dirs,
        };

        let (ev_tx, ev_rx) = mpsc::channel::<notify::Result<Event>>();
        let watcher = match RecommendedWatcher::new(
            move |res| {
                let _ = ev_tx.send(res);
            },
            NotifyConfig::default(),
        ) {
            Ok(w) => Arc::new(Mutex::new(w)),
            Err(_) => {
                stats.capped.store(true, Ordering::Relaxed);
                return Self {
                    _watcher: None,
                    stats,
                };
            }
        };

        // Populate watches asynchronously using BFS so shallow user directories are ALWAYS watched first
        // and startup never blocks.
        {
            let w_init = Arc::clone(&watcher);
            let cfg_init = Arc::clone(&cfg);
            let stats_init = Arc::clone(&stats);
            thread::Builder::new()
                .name("linshun-watch-init".into())
                .spawn(move || {
                    let low_names: HashSet<&str> = cfg_init
                        .low_priority_names
                        .iter()
                        .map(|s| s.as_str())
                        .collect();
                    let mut visited: HashSet<(u64, u64)> = HashSet::new();
                    let mut queue: VecDeque<(PathBuf, usize)> =
                        roots.into_iter().map(|r| (r, 0)).collect();

                    while let Some((dir, depth)) = queue.pop_front() {
                        let cur = stats_init.watched_dirs.load(Ordering::Relaxed) as usize;
                        if cur >= budget {
                            stats_init.capped.store(true, Ordering::Relaxed);
                            break;
                        }
                        if cfg_init.is_excluded(&dir) {
                            continue;
                        }
                        let meta = match fs::symlink_metadata(&dir) {
                            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => m,
                            _ => continue,
                        };
                        if !visited.insert((meta.dev(), meta.ino())) {
                            continue;
                        }
                        let name = dir
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        if (depth > 0 && name.starts_with('.') && name.len() > 1)
                            || cfg_init.is_low_priority_path(&dir, &name, &low_names)
                        {
                            continue;
                        }
                        let watch_res = w_init
                            .lock()
                            .ok()
                            .map(|mut w| w.watch(&dir, RecursiveMode::NonRecursive));
                        match watch_res {
                            Some(Ok(())) => {
                                stats_init.watched_dirs.fetch_add(1, Ordering::Relaxed);
                            }
                            Some(Err(err)) => {
                                let msg = err.to_string();
                                if msg.contains("No space left") || msg.contains("Too many open files") {
                                    stats_init.capped.store(true, Ordering::Relaxed);
                                    break;
                                }
                                continue;
                            }
                            None => break,
                        }

                        if let Ok(rd) = fs::read_dir(&dir) {
                            for ent in rd.flatten() {
                                if queue.len() >= budget * 2 {
                                    break;
                                }
                                let p = ent.path();
                                if let Ok(ft) = ent.file_type() {
                                    if ft.is_dir() && !ft.is_symlink() {
                                        queue.push_back((p, depth + 1));
                                    }
                                }
                            }
                        }
                    }
                })
                .ok();
        }

        // Event handler: dynamically watches newly created subdirectories & indexes their children immediately.
        let cfg_bg = Arc::clone(&cfg);
        let w_bg = Arc::clone(&watcher);
        let stats_bg = Arc::clone(&stats);
        thread::Builder::new()
            .name("linshun-watch".into())
            .spawn(move || {
                let low_names: HashSet<&str> = cfg_bg
                    .low_priority_names
                    .iter()
                    .map(|s| s.as_str())
                    .collect();

                while let Ok(res) = ev_rx.recv() {
                    let Ok(event) = res else { continue };
                    for path in event.paths {
                        if cfg_bg.is_excluded(&path) {
                            continue;
                        }
                        match event.kind {
                            EventKind::Remove(_) => {
                                if let Ok(mut idx) = file_index.write() {
                                    idx.remove_path_tree(&path);
                                }
                                let _ = dirty_content_tx.send(path);
                            }
                            EventKind::Create(_) | EventKind::Modify(_) => {
                                if let Ok(mut idx) = file_index.write() {
                                    idx.upsert_path(&path, &cfg_bg);
                                }
                                if path.is_dir() {
                                    watch_and_ingest_new_dir(
                                        &path,
                                        &cfg_bg,
                                        &low_names,
                                        &w_bg,
                                        &stats_bg,
                                        budget,
                                        &file_index,
                                        &dirty_content_tx,
                                    );
                                } else if path.is_file() {
                                    let _ = dirty_content_tx.send(path);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            })
            .ok();

        Self {
            _watcher: Some(watcher),
            stats,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn watch_and_ingest_new_dir(
    root: &Path,
    cfg: &Config,
    low_names: &HashSet<&str>,
    watcher: &Arc<Mutex<RecommendedWatcher>>,
    stats: &Arc<WatchStats>,
    budget: usize,
    file_index: &Arc<RwLock<FileIndex>>,
    dirty_content_tx: &Sender<PathBuf>,
) {
    let mut queue = VecDeque::new();
    queue.push_back(root.to_path_buf());
    let mut processed = 0usize;

    while let Some(dir) = queue.pop_front() {
        if processed >= 512 {
            break;
        }
        processed += 1;
        if cfg.is_excluded(&dir) {
            continue;
        }
        let name = dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if (name.starts_with('.') && name.len() > 1)
            || cfg.is_low_priority_path(&dir, &name, low_names)
        {
            continue;
        }
        if (stats.watched_dirs.load(Ordering::Relaxed) as usize) < budget {
            if let Ok(mut w) = watcher.lock() {
                if w.watch(&dir, RecursiveMode::NonRecursive).is_ok() {
                    stats.watched_dirs.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if cfg.is_excluded(&p) {
                    continue;
                }
                if let Ok(mut idx) = file_index.write() {
                    idx.upsert_path(&p, cfg);
                }
                if let Ok(ft) = ent.file_type() {
                    if ft.is_dir() && !ft.is_symlink() {
                        queue.push_back(p);
                    } else if ft.is_file() {
                        let _ = dirty_content_tx.send(p);
                    }
                }
            }
        }
    }
}
