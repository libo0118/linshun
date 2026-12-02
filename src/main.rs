mod config;
mod content_index;
mod daemon;
mod extract;
mod file_index;
mod mcp;
mod mounts;
mod pinyin_match;
mod watcher;

use serde_json::json;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use crate::config::Config;
use crate::daemon::{call_daemon, run_daemon};
use crate::mcp::run_mcp_stdio;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("help");

    let res: Result<(), String> = match cmd {
        "daemon" => run_daemon(),
        "mcp" => run_mcp_stdio(),
        "status" => call_daemon("index_status", json!({}), true).map(print_json),
        "reindex" => call_daemon("reindex", json!({}), true).map(print_json),
        "shutdown" | "stop" => call_daemon("shutdown", json!({}), false).map(print_json),
        "search" => cli_search(&args[2..]),
        "content" => cli_content(&args[2..]),
        "read" => cli_read(&args[2..]),
        "install-service" => install_systemd_user_service(),
        "uninstall-service" => uninstall_systemd_user_service(),
        "-v" | "--version" | "version" => {
            println!("linshun {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "-h" | "--help" | "help" => {
            print_help();
            Ok(())
        }
        other => Err(format!("Unknown command '{}'. Run 'linshun --help' for usage.", other)),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {}", e);
            ExitCode::FAILURE
        }
    }
}

fn print_json(v: serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())
    );
}

fn cli_search(args: &[String]) -> Result<(), String> {
    let mut query_parts = Vec::new();
    let mut limit = 30usize;
    let mut sort = "relevance".to_string();
    let mut kind = "all".to_string();
    let mut folders = Vec::new();
    let mut size: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--limit" | "-n" if i + 1 < args.len() => {
                limit = args[i + 1].parse().unwrap_or(30);
                i += 2;
            }
            "--sort" if i + 1 < args.len() => {
                sort = args[i + 1].clone();
                i += 2;
            }
            "--kind" if i + 1 < args.len() => {
                kind = args[i + 1].clone();
                i += 2;
            }
            "--folder" | "-f" if i + 1 < args.len() => {
                folders.push(args[i + 1].clone());
                i += 2;
            }
            "--size" if i + 1 < args.len() => {
                size = Some(args[i + 1].clone());
                i += 2;
            }
            other => {
                query_parts.push(other.to_string());
                i += 1;
            }
        }
    }
    if query_parts.is_empty() {
        return Err("Usage: linshun search <query> [--limit N] [--sort MODE] [--folder DIR]".into());
    }
    let val = call_daemon(
        "search_files",
        json!({
            "query": query_parts.join(" "),
            "limit": limit,
            "sort": sort,
            "kind": kind,
            "folders": folders,
            "size": size
        }),
        true,
    )?;
    print_json(val);
    Ok(())
}

fn cli_content(args: &[String]) -> Result<(), String> {
    let mut query_parts = Vec::new();
    let mut regex = false;
    let mut limit = 20usize;
    let mut timeout_ms = 5000u64;
    let mut include_system = false;
    let mut folders = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--regex" | "-r" => {
                regex = true;
                i += 1;
            }
            "--include-system" => {
                include_system = true;
                i += 1;
            }
            "--limit" | "-n" if i + 1 < args.len() => {
                limit = args[i + 1].parse().unwrap_or(20);
                i += 2;
            }
            "--timeout-ms" if i + 1 < args.len() => {
                timeout_ms = args[i + 1].parse().unwrap_or(5000);
                i += 2;
            }
            "--folder" | "-f" if i + 1 < args.len() => {
                folders.push(args[i + 1].clone());
                i += 2;
            }
            other => {
                query_parts.push(other.to_string());
                i += 1;
            }
        }
    }
    if query_parts.is_empty() {
        return Err("Usage: linshun content <query> [--regex] [--limit N] [--folder DIR]".into());
    }
    let val = call_daemon(
        "search_content",
        json!({
            "query": query_parts.join(" "),
            "regex": regex,
            "limit": limit,
            "timeout_ms": timeout_ms,
            "include_system": include_system,
            "folders": folders
        }),
        true,
    )?;
    print_json(val);
    Ok(())
}

fn cli_read(args: &[String]) -> Result<(), String> {
    let mut path = String::new();
    let mut offset = 0usize;
    let mut max_chars = 20_000usize;
    let mut line_numbers = false;
    let mut start_line: Option<usize> = None;
    let mut max_lines: Option<usize> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--offset" if i + 1 < args.len() => {
                offset = args[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--max-chars" if i + 1 < args.len() => {
                max_chars = args[i + 1].parse().unwrap_or(20_000);
                i += 2;
            }
            "--line-numbers" | "-n" => {
                line_numbers = true;
                i += 1;
            }
            "--start-line" if i + 1 < args.len() => {
                start_line = args[i + 1].parse().ok();
                i += 2;
            }
            "--max-lines" if i + 1 < args.len() => {
                max_lines = args[i + 1].parse().ok();
                i += 2;
            }
            other if path.is_empty() => {
                path = other.to_string();
                i += 1;
            }
            _ => i += 1,
        }
    }
    if path.is_empty() {
        return Err("Usage: linshun read <path> [--offset N] [--max-chars N] [--line-numbers] [--start-line N] [--max-lines N]".into());
    }
    let val = call_daemon(
        "read_file_text",
        json!({
            "path": path,
            "offset": offset,
            "max_chars": max_chars,
            "line_numbers": line_numbers,
            "start_line": start_line,
            "max_lines": max_lines
        }),
        true,
    )?;
    print_json(val);
    Ok(())
}

fn systemd_unit_path() -> PathBuf {
    Config::home_dir()
        .join(".config")
        .join("systemd")
        .join("user")
        .join("linshun.service")
}

fn install_systemd_user_service() -> Result<(), String> {
    let exe = env::current_exe().map_err(|e| format!("Cannot resolve executable path: {}", e))?;
    let unit_path = systemd_unit_path();
    if let Some(parent) = unit_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let unit = format!(
        "[Unit]\n\
Description=LinShun Fast File and Document Index Daemon\n\
After=default.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={} daemon\n\
Restart=on-failure\n\
RestartSec=3\n\
Nice=5\n\
IOSchedulingClass=idle\n\
\n\
[Install]\n\
WantedBy=default.target\n",
        exe.display()
    );
    fs::write(&unit_path, unit).map_err(|e| format!("Write unit failed: {}", e))?;

    let reload = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    let enable = Command::new("systemctl")
        .args(["--user", "enable", "--now", "linshun.service"])
        .status();

    match (reload, enable) {
        (Ok(r), Ok(e)) if r.success() && e.success() => {
            println!("Installed and started systemd user service: {}", unit_path.display());
            Ok(())
        }
        _ => {
            println!(
                "Wrote unit file to {}, but systemctl --user is unavailable in this session (MCP will still auto-spawn daemon on demand).",
                unit_path.display()
            );
            Ok(())
        }
    }
}

fn uninstall_systemd_user_service() -> Result<(), String> {
    let _ = Command::new("systemctl")
        .args(["--user", "disable", "--now", "linshun.service"])
        .status();
    let unit_path = systemd_unit_path();
    if unit_path.exists() {
        fs::remove_file(&unit_path).map_err(|e| e.to_string())?;
    }
    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    println!("Uninstalled systemd user service.");
    Ok(())
}

fn print_help() {
    println!(
        "linshun {} - Cross-distro static Linux file/document index & MCP server\n\n\
Usage:\n\
  linshun daemon              Run background indexing daemon\n\
  linshun mcp                 Run MCP stdio server (auto-starts daemon if needed)\n\
  linshun status              Show index, content, and inotify status\n\
  linshun search <query>      Search file/folder names (supports Chinese pinyin)\n\
  linshun content <query>     Search inside text, code, PDF, DOCX, XLSX, PPTX\n\
  linshun read <path>         Read file or extracted document text\n\
  linshun reindex             Trigger background rescan and content reindex\n\
  linshun shutdown            Stop running daemon gracefully\n\
  linshun install-service     Install & enable systemd --user service\n\
  linshun uninstall-service   Remove systemd --user service\n",
        env!("CARGO_PKG_VERSION")
    );
}
