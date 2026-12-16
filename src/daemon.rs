use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::content_index::{
    ContentIndex, ReadFileTextRequest, SearchContentRequest,
};
use crate::file_index::{
    index_state_str, now_unix_secs, FileIndex, IndexState, ListFolderRequest, RecentFilesRequest,
    SearchFilesRequest, WatchStats,
};
use crate::mounts::{effective_content_roots, effective_file_roots, read_inotify_max_watches};
use crate::watcher::FsWatcher;

static SIGNAL_SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    SIGNAL_SHUTDOWN.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    SIGNAL_SHUTDOWN.store(false, Ordering::SeqCst);
    unsafe {
        libc::signal(
            libc::SIGTERM,
            handle_termination_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            handle_termination_signal as *const () as libc::sighandler_t,
        );
    }
}

#[inline]
fn is_shutting_down(shutdown: &AtomicBool) -> bool {
    shutdown.load(Ordering::Relaxed) || SIGNAL_SHUTDOWN.load(Ordering::Relaxed)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RpcRequest {
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RpcResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct DaemonCtx {
    cfg: Arc<Config>,
    file_index: Arc<RwLock<FileIndex>>,
    content_index: Arc<RwLock<ContentIndex>>,
    watch_stats: Arc<RwLock<Arc<WatchStats>>>,
    content_roots: Arc<RwLock<Vec<PathBuf>>>,
    reindex_tx: mpsc::Sender<()>,
    shutdown: Arc<AtomicBool>,
    last_rpc_at: Arc<AtomicU64>,
    started_at: Instant,
}

pub fn run_daemon() -> Result<(), String> {
    install_signal_handlers();
    let cfg = Arc::new(Config::load_or_default());
    cfg.ensure_dirs()
        .map_err(|e| format!("Failed to create linshun directories: {}", e))?;
    let _ = cfg.write_default_if_missing();

    let sock_path = Config::socket_path();
    // If another daemon is already healthy on this socket, exit quietly.
    if UnixStream::connect(&sock_path).is_ok() {
        return Ok(());
    }
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }
    if let Some(parent) = sock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("Failed to bind {}: {}", sock_path.display(), e))?;
    let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("Failed to set nonblocking socket: {}", e))?;

    let mut initial_file_idx = FileIndex::new();
    let had_file_snap = initial_file_idx.load_snapshot();
    let initial_file_fp = if had_file_snap {
        Some(initial_file_idx.content_fingerprint())
    } else {
        None
    };
    if !had_file_snap {
        initial_file_idx.state = IndexState::Building;
    }
    let (roots, mounts) = effective_file_roots(&cfg);
    let initial_content_roots = effective_content_roots(&cfg, &mounts);
    initial_file_idx.roots = roots;
    initial_file_idx.mounts = mounts;

    let mut initial_content_idx = ContentIndex::new();
    let _had_content_snap = initial_content_idx.load_snapshot();

    let file_index = Arc::new(RwLock::new(initial_file_idx));
    let content_index = Arc::new(RwLock::new(initial_content_idx));
    let watch_stats = Arc::new(RwLock::new(Arc::new(WatchStats::new(
        read_inotify_max_watches(),
    ))));
    let content_roots_lock = Arc::new(RwLock::new(initial_content_roots.clone()));
    let shutdown = Arc::new(AtomicBool::new(false));
    let last_rpc_at = Arc::new(AtomicU64::new(now_unix_secs() as u64));
    let (reindex_tx, reindex_rx) = mpsc::channel::<()>();
    let (dirty_tx, dirty_rx) = mpsc::channel::<PathBuf>();

    let ctx = Arc::new(DaemonCtx {
        cfg: Arc::clone(&cfg),
        file_index: Arc::clone(&file_index),
        content_index: Arc::clone(&content_index),
        watch_stats: Arc::clone(&watch_stats),
        content_roots: Arc::clone(&content_roots_lock),
        reindex_tx,
        shutdown: Arc::clone(&shutdown),
        last_rpc_at: Arc::clone(&last_rpc_at),
        started_at: Instant::now(),
    });

    // Background indexer & watcher thread
    let indexer_handle = {
        let cfg_bg = Arc::clone(&cfg);
        let f_bg = Arc::clone(&file_index);
        let c_bg = Arc::clone(&content_index);
        let w_bg = Arc::clone(&watch_stats);
        let cr_bg = Arc::clone(&content_roots_lock);
        let shut_bg = Arc::clone(&shutdown);
        let rpc_at_bg = Arc::clone(&last_rpc_at);
        let dirty_tx_bg = dirty_tx.clone();

        thread::Builder::new()
            .name("linshun-indexer".into())
            .spawn(move || {
                let mut last_saved_file_fp: Option<u64> = initial_file_fp;

                // Start watcher immediately on content roots (or home) so changes during initial scan aren't missed.
                let mut _active_watcher = Some(FsWatcher::start(
                    initial_content_roots.clone(),
                    Arc::clone(&cfg_bg),
                    Arc::clone(&f_bg),
                    dirty_tx_bg.clone(),
                ));
                if let Some(ref w) = _active_watcher {
                    if let Ok(mut ws) = w_bg.write() {
                        *ws = Arc::clone(&w.stats);
                    }
                }

                // Initial full scan (fast parallel walk)
                let mut built = FileIndex::build_full(&cfg_bg);
                let new_c_roots = effective_content_roots(&cfg_bg, &built.mounts);
                let built_fp = built.content_fingerprint();
                let file_changed = !had_file_snap || last_saved_file_fp != Some(built_fp);
                if file_changed {
                    // Save snapshot BEFORE acquiring write lock so readers are NEVER blocked by compression/disk I/O!
                    if built.save_snapshot().is_ok() {
                        last_saved_file_fp = Some(built_fp);
                    }
                } else {
                    built.dirty = false;
                }
                if let Ok(mut cr) = cr_bg.write() {
                    *cr = new_c_roots.clone();
                }
                if let Ok(mut guard) = f_bg.write() {
                    *guard = built;
                }

                // Initial content indexing & stale-doc pruning pass (saves only if dirty)
                ContentIndex::run_indexing_pass(&c_bg, &f_bg, &new_c_roots, &cfg_bg, true);

                // Periodic reconcile & dirty-file consumer loop
                let reconcile_every = Duration::from_secs(cfg_bg.reconcile_interval_secs.max(60));
                let flush_every = Duration::from_secs(cfg_bg.snapshot_flush_interval_secs.max(60));
                let mut last_reconcile = Instant::now();
                let mut last_snap_save = Instant::now();
                let mut last_cold_advise_rpc: u64 = 0;

                while !is_shutting_down(&shut_bg) {
                    // Drain dirty content events from inotify (debounced in small batches)
                    let mut dirty_batch: Vec<PathBuf> = Vec::new();
                    while let Ok(p) = dirty_rx.try_recv() {
                        if !dirty_batch.contains(&p) {
                            dirty_batch.push(p);
                        }
                        if dirty_batch.len() >= 128 {
                            break;
                        }
                    }
                    if !dirty_batch.is_empty() {
                        let cur_c_roots = cr_bg
                            .read()
                            .map(|g| g.clone())
                            .unwrap_or_default();
                        for p in dirty_batch {
                            ContentIndex::index_single_path(&c_bg, &f_bg, &p, &cur_c_roots, &cfg_bg);
                        }
                    }

                    // Periodic snapshot flush if dirty (serialize & compress completely OUTSIDE locks for FileIndex!)
                    if last_snap_save.elapsed() >= flush_every {
                        let f_snap = f_bg.read().ok().and_then(|f| {
                            if !f.dirty {
                                return None;
                            }
                            let cur_fp = f.content_fingerprint();
                            if last_saved_file_fp == Some(cur_fp) {
                                Some((cur_fp, None))
                            } else {
                                Some((cur_fp, Some(f.clone_snapshot_data())))
                            }
                        });
                        if let Some((cur_fp, maybe_payload)) = f_snap {
                            match maybe_payload {
                                Some(payload) => {
                                    if FileIndex::write_snapshot_payload(payload).is_ok() {
                                        last_saved_file_fp = Some(cur_fp);
                                        if let Ok(mut f) = f_bg.write() {
                                            f.dirty = false;
                                        }
                                    }
                                }
                                None => {
                                    // Net state matches last persisted snapshot; skip redundant write.
                                    if let Ok(mut f) = f_bg.write() {
                                        f.dirty = false;
                                    }
                                }
                            }
                        }
                        if let Ok(mut c) = c_bg.write() {
                            if c.dirty {
                                let _ = c.save_snapshot();
                            }
                        }
                        last_snap_save = Instant::now();
                    }

                    // Idle trim: drop clean mmap segment pages from RSS after 60s of RPC inactivity.
                    let rpc_ts = rpc_at_bg.load(Ordering::Relaxed);
                    let now_ts = now_unix_secs() as u64;
                    if rpc_ts != last_cold_advise_rpc && now_ts.saturating_sub(rpc_ts) >= 60 {
                        if let Ok(c) = c_bg.read() {
                            c.advise_cold();
                        }
                        last_cold_advise_rpc = rpc_ts;
                    }

                    // Check explicit reindex trigger or periodic reconcile
                    let manual = reindex_rx.try_recv().is_ok();
                    if manual || last_reconcile.elapsed() >= reconcile_every {
                        // Drain extra signals
                        while reindex_rx.try_recv().is_ok() {}
                        let mut rebuilt = FileIndex::build_full(&cfg_bg);
                        let c_roots = effective_content_roots(&cfg_bg, &rebuilt.mounts);
                        let rebuilt_fp = rebuilt.content_fingerprint();
                        let file_changed = last_saved_file_fp != Some(rebuilt_fp);
                        if manual && file_changed {
                            // Save snapshot BEFORE taking write lock
                            if rebuilt.save_snapshot().is_ok() {
                                last_saved_file_fp = Some(rebuilt_fp);
                            }
                        } else {
                            // Defer disk persistence to the snapshot_flush_interval_secs timer (or skip if unchanged).
                            rebuilt.dirty = file_changed;
                        }
                        if let Ok(mut cr) = cr_bg.write() {
                            *cr = c_roots.clone();
                        }
                        if let Ok(mut guard) = f_bg.write() {
                            *guard = rebuilt;
                        }
                        ContentIndex::run_indexing_pass(&c_bg, &f_bg, &c_roots, &cfg_bg, manual);
                        last_reconcile = Instant::now();
                        if manual {
                            last_snap_save = Instant::now();
                        }
                    }

                    thread::sleep(Duration::from_millis(250));
                }
            })
            .map_err(|e| format!("Failed to spawn indexer thread: {}", e))?
    };

    // Main socket accept loop
    while !is_shutting_down(&shutdown) {
        match listener.accept() {
            Ok((stream, _)) => {
                let ctx_conn = Arc::clone(&ctx);
                thread::Builder::new()
                    .name("linshun-rpc".into())
                    .spawn(move || handle_connection(stream, ctx_conn))
                    .ok();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    // Wait for background indexer to exit cleanly before final snapshot flush
    let _ = indexer_handle.join();

    // Graceful shutdown: persist dirty snapshots and remove socket
    if let Ok(mut f) = file_index.write() {
        if f.dirty {
            let _ = f.save_snapshot();
        }
    }
    if let Ok(mut c) = content_index.write() {
        if c.dirty {
            let _ = c.save_snapshot();
        }
    }
    let _ = fs::remove_file(&sock_path);
    Ok(())
}

fn handle_connection(stream: UnixStream, ctx: Arc<DaemonCtx>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(writer_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut writer = writer_stream;
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let resp = match serde_json::from_str::<RpcRequest>(trimmed) {
                    Ok(req) => dispatch_rpc(&ctx, req),
                    Err(e) => RpcResponse {
                        ok: false,
                        result: None,
                        error: Some(format!("Invalid RPC JSON: {}", e)),
                    },
                };
                if let Ok(mut out) = serde_json::to_string(&resp) {
                    out.push('\n');
                    if writer.write_all(out.as_bytes()).is_err() {
                        break;
                    }
                    let _ = writer.flush();
                }
            }
        }
    }
}

fn dispatch_rpc(ctx: &DaemonCtx, req: RpcRequest) -> RpcResponse {
    ctx.last_rpc_at
        .store(now_unix_secs() as u64, Ordering::Relaxed);
    match req.method.as_str() {
        "ping" => RpcResponse {
            ok: true,
            result: Some(json!({ "pong": true, "version": env!("CARGO_PKG_VERSION") })),
            error: None,
        },
        "shutdown" => {
            ctx.shutdown.store(true, Ordering::Relaxed);
            RpcResponse {
                ok: true,
                result: Some(json!({ "stopping": true })),
                error: None,
            }
        }
        "reindex" => {
            let _ = ctx.reindex_tx.send(());
            RpcResponse {
                ok: true,
                result: Some(json!({ "queued": true })),
                error: None,
            }
        }
        "index_status" => {
            let (state, items, roots, mounts, scan_ms) = {
                let f = ctx.file_index.read().unwrap();
                (
                    index_state_str(f.state),
                    f.active_count,
                    f.roots
                        .iter()
                        .map(|p| p.to_string_lossy().to_string())
                        .collect::<Vec<_>>(),
                    f.mounts.clone(),
                    f.last_scan_ms,
                )
            };
            let (c_stats, seg_count, seg_bytes) = {
                let c = ctx.content_index.read().unwrap();
                (
                    Arc::clone(&c.stats),
                    c.segment_count(),
                    c.total_segment_bytes(),
                )
            };
            let c_roots: Vec<String> = ctx
                .content_roots
                .read()
                .unwrap()
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect();
            let w_stats = Arc::clone(&ctx.watch_stats.read().unwrap());
            let capped = w_stats.capped.load(Ordering::Relaxed);
            let watched = w_stats.watched_dirs.load(Ordering::Relaxed);
            let kernel_lim = w_stats.kernel_limit.load(Ordering::Relaxed);
            let watch_hint = if capped {
                Some(format!(
                    "inotify watch budget reached ({} dirs, kernel max_user_watches={}); periodic reconcile remains active. Raise via: sudo sysctl -w fs.inotify.max_user_watches=524288",
                    watched, kernel_lim
                ))
            } else {
                None
            };
            let result = json!({
                "running": true,
                "connected": true,
                "version": env!("CARGO_PKG_VERSION"),
                "uptime_secs": ctx.started_at.elapsed().as_secs(),
                "index": {
                    "state": state,
                    "items": items,
                    "roots": roots,
                    "mounts": mounts,
                    "last_scan_ms": scan_ms,
                    "reconcile_interval_secs": ctx.cfg.reconcile_interval_secs.max(60),
                    "snapshot_flush_interval_secs": ctx.cfg.snapshot_flush_interval_secs.max(60),
                },
                "content_index": {
                    "enabled": ctx.cfg.content_enabled,
                    "documents_enabled": ctx.cfg.content_documents,
                    "files": c_stats.indexed_files.load(Ordering::Relaxed),
                    "documents": c_stats.indexed_documents.load(Ordering::Relaxed),
                    "pending": c_stats.pending.load(Ordering::Relaxed),
                    "reading": c_stats.reading.load(Ordering::Relaxed),
                    "segments": seg_count,
                    "segment_bytes": seg_bytes,
                    "roots": c_roots,
                },
                "watcher": {
                    "watched_dirs": watched,
                    "kernel_max_user_watches": kernel_lim,
                    "capped": capped,
                    "hint": watch_hint,
                }
            });
            RpcResponse {
                ok: true,
                result: Some(result),
                error: None,
            }
        }
        "search_files" => match serde_json::from_value::<SearchFilesRequest>(req.params) {
            Ok(parsed) => {
                let f = ctx.file_index.read().unwrap();
                let res = f.search_files(&parsed);
                RpcResponse {
                    ok: true,
                    result: serde_json::to_value(res).ok(),
                    error: None,
                }
            }
            Err(e) => RpcResponse {
                ok: false,
                result: None,
                error: Some(format!("Invalid search_files arguments: {}", e)),
            },
        },
        "recent_files" => match serde_json::from_value::<RecentFilesRequest>(req.params) {
            Ok(parsed) => {
                let f = ctx.file_index.read().unwrap();
                let res = f.recent_files(&parsed);
                RpcResponse {
                    ok: true,
                    result: serde_json::to_value(res).ok(),
                    error: None,
                }
            }
            Err(e) => RpcResponse {
                ok: false,
                result: None,
                error: Some(format!("Invalid recent_files arguments: {}", e)),
            },
        },
        "list_folder" => match serde_json::from_value::<ListFolderRequest>(req.params) {
            Ok(parsed) => {
                let f = ctx.file_index.read().unwrap();
                match f.list_folder(&parsed) {
                    Ok(res) => RpcResponse {
                        ok: true,
                        result: serde_json::to_value(res).ok(),
                        error: None,
                    },
                    Err(err) => RpcResponse {
                        ok: false,
                        result: None,
                        error: Some(err),
                    },
                }
            }
            Err(e) => RpcResponse {
                ok: false,
                result: None,
                error: Some(format!("Invalid list_folder arguments: {}", e)),
            },
        },
        "get_file_info" => {
            let Some(path) = req.params.get("path").and_then(|v| v.as_str()) else {
                return RpcResponse {
                    ok: false,
                    result: None,
                    error: Some("Missing required 'path' string argument".into()),
                };
            };
            let f = ctx.file_index.read().unwrap();
            let res = f.get_file_info(path);
            RpcResponse {
                ok: true,
                result: serde_json::to_value(res).ok(),
                error: None,
            }
        }
        "search_content" => match serde_json::from_value::<SearchContentRequest>(req.params) {
            Ok(parsed) => {
                let f = ctx.file_index.read().unwrap();
                let c = ctx.content_index.read().unwrap();
                match c.search_content(&parsed, &f, &ctx.cfg) {
                    Ok(res) => RpcResponse {
                        ok: true,
                        result: serde_json::to_value(res).ok(),
                        error: None,
                    },
                    Err(err) => RpcResponse {
                        ok: false,
                        result: None,
                        error: Some(err),
                    },
                }
            }
            Err(e) => RpcResponse {
                ok: false,
                result: None,
                error: Some(format!("Invalid search_content arguments: {}", e)),
            },
        },
        "read_file_text" => match serde_json::from_value::<ReadFileTextRequest>(req.params) {
            Ok(parsed) => {
                let c = ctx.content_index.read().unwrap();
                match c.read_file_text(&parsed, &ctx.cfg) {
                    Ok(res) => RpcResponse {
                        ok: true,
                        result: serde_json::to_value(res).ok(),
                        error: None,
                    },
                    Err(err) => RpcResponse {
                        ok: false,
                        result: None,
                        error: Some(err),
                    },
                }
            }
            Err(e) => RpcResponse {
                ok: false,
                result: None,
                error: Some(format!("Invalid read_file_text arguments: {}", e)),
            },
        },
        other => RpcResponse {
            ok: false,
            result: None,
            error: Some(format!("Unknown RPC method: {}", other)),
        },
    }
}

/// Connect to the running daemon socket; optionally auto-spawn detached `linshun daemon` if not running.
pub fn call_daemon(method: &str, params: Value, auto_spawn: bool) -> Result<Value, String> {
    let sock_path = Config::socket_path();
    let stream = match UnixStream::connect(&sock_path) {
        Ok(s) => s,
        Err(_) if auto_spawn => {
            spawn_daemon_detached()?;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(s) = UnixStream::connect(&sock_path) {
                    break s;
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "Timed out waiting for linshun daemon at {}",
                        sock_path.display()
                    ));
                }
                thread::sleep(Duration::from_millis(40));
            }
        }
        Err(e) => {
            return Err(format!(
                "linshun daemon is not running ({}): {}",
                sock_path.display(),
                e
            ));
        }
    };

    let _ = stream.set_read_timeout(Some(Duration::from_secs(35)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let mut writer = stream
        .try_clone()
        .map_err(|e| format!("Socket clone failed: {}", e))?;
    let mut reader = BufReader::new(stream);

    let req = RpcRequest {
        method: method.to_string(),
        params,
    };
    let mut payload =
        serde_json::to_string(&req).map_err(|e| format!("Serialize RPC failed: {}", e))?;
    payload.push('\n');
    writer
        .write_all(payload.as_bytes())
        .map_err(|e| format!("Write RPC failed: {}", e))?;
    let _ = writer.flush();

    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("Read RPC failed: {}", e))?;
    let resp: RpcResponse =
        serde_json::from_str(line.trim()).map_err(|e| format!("Invalid daemon reply: {}", e))?;
    if resp.ok {
        Ok(resp.result.unwrap_or(Value::Null))
    } else {
        Err(resp
            .error
            .unwrap_or_else(|| "Unknown daemon error".to_string()))
    }
}

fn spawn_daemon_detached() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("Cannot resolve current exe: {}", e))?;
    let mut cmd = Command::new(exe);
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()
        .map_err(|e| format!("Failed to spawn linshun daemon: {}", e))?;
    Ok(())
}
