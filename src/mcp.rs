use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

use crate::daemon::call_daemon;

const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const SERVER_NAME: &str = "linshun";

const SERVER_INSTRUCTIONS: &str = "LinShun is a fast local Linux file and document search engine (inspired by WinShun). \
search_files finds files and folders across mounted disks in milliseconds (supports Chinese pinyin like 'bg' or 'baogao' for 报告, \"quoted phrases\", !exclusions, wildcards *.pdf, ext:pdf,docx, size:>10mb, and path fragments). \
search_content searches inside plain text, code, PDF, Word (docx), Excel (xlsx), and PowerPoint (pptx) files with exact line, page, slide, or sheet row locations and snippets. \
read_file_text reads a file's full text or extracted document text (with [page N], [slide N], [sheet Name] markers) in paginated chunks. \
recent_files lists recently modified files; list_folder lists an indexed directory without disk I/O; get_file_info inspects metadata; index_status checks index readiness.";

pub fn run_mcp_stdio() -> Result<(), String> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {}", e) }
                });
                write_json_line(&mut out, &err)?;
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = msg
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications have no id and require no reply.
        if id.is_none() {
            continue;
        }
        let req_id = id.unwrap();

        let reply = match method {
            "initialize" => {
                let requested = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or(PROTOCOL_VERSIONS[0]);
                let negotiated = if PROTOCOL_VERSIONS.contains(&requested) {
                    requested
                } else {
                    PROTOCOL_VERSIONS[0]
                };
                // Proactively ensure daemon is warm in background on initialize
                let _ = call_daemon("ping", json!({}), true);
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": negotiated,
                        "capabilities": {
                            "tools": { "listChanged": false }
                        },
                        "serverInfo": {
                            "name": SERVER_NAME,
                            "title": "LinShun Fast File & Document Index",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "instructions": SERVER_INSTRUCTIONS
                    }
                })
            }
            "ping" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {}
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "tools": tool_definitions()
                }
            }),
            "tools/call" => handle_tool_call(req_id, &params),
            _ => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32601,
                    "message": format!("Method not found: {}", method)
                }
            }),
        };

        write_json_line(&mut out, &reply)?;
    }

    Ok(())
}

fn handle_tool_call(req_id: Value, params: &Value) -> Value {
    let name = params
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let valid = matches!(
        name,
        "search_files"
            | "search_content"
            | "read_file_text"
            | "recent_files"
            | "list_folder"
            | "get_file_info"
            | "index_status"
    );
    if !valid {
        return json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": { "code": -32602, "message": format!("Unknown tool: {}", name) }
        });
    }

    match call_daemon(name, args, true) {
        Ok(structured) => {
            let text = serde_json::to_string(&structured).unwrap_or_else(|_| "{}".to_string());
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": structured,
                    "isError": false
                }
            })
        }
        Err(err_msg) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{ "type": "text", "text": err_msg }],
                "isError": true
            }
        }),
    }
}

fn write_json_line<W: Write>(w: &mut W, val: &Value) -> Result<(), String> {
    let mut s = serde_json::to_string(val).map_err(|e| e.to_string())?;
    s.push('\n');
    w.write_all(s.as_bytes()).map_err(|e| e.to_string())?;
    w.flush().map_err(|e| e.to_string())
}

fn read_only_annotations() -> Value {
    json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "search_files",
            "title": "Search file and folder names",
            "description": "Find files and folders across indexed Linux mounts by name in milliseconds. Supports Chinese pinyin (bg or baogao for 报告), \"quoted phrases\", !exclusions, wildcards (*.pdf), ext:pdf,docx, size:>10mb, a|b OR branches, and path fragments (/home/user/docs).",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query (supports pinyin, wildcards, ext:, size:, !exclude, | OR)" },
                    "kind": { "type": "string", "enum": ["all", "files", "folders"], "default": "all", "description": "Filter by files, folders, or both" },
                    "sort": { "type": "string", "enum": ["relevance", "modified", "oldest", "name", "folder", "type", "largest", "smallest"], "default": "relevance", "description": "Sort order" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50, "description": "Maximum results to return" },
                    "folders": { "type": "array", "items": { "type": "string" }, "description": "Restrict results to these absolute folder paths" },
                    "size": { "type": "string", "description": "Optional size filter, e.g. >10mb, <100kb, 1mb..50mb" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "search_content",
            "title": "Search text inside files and documents",
            "description": "Search inside plain text, source code, PDF, Word (.docx), Excel (.xlsx), and PowerPoint (.pptx) files using a persistent CJK 1-2 gram + ASCII 3-gram inverted index with exact regex/phrase verification. Returns exact line, page, slide, or sheet row location and snippet. Supports \"quoted phrases\", a|b OR, regex:EXPR (or regex=true), and unquoted ext:pdf;docx or *.md filters.",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Words (AND), \"quoted phrase\", a|b OR, regex:EXPR; optional ext:py;md or *.rs filter" },
                    "regex": { "type": "boolean", "default": false, "description": "Treat every query token as a regular expression" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 25, "description": "Maximum matching files to return" },
                    "timeout_ms": { "type": "integer", "minimum": 200, "maximum": 30000, "default": 5000, "description": "Deadline in milliseconds before returning partial results (complete=false)" },
                    "include_system": { "type": "boolean", "default": false, "description": "Also search low-priority/system directories (node_modules, .git, /usr...)" },
                    "folders": { "type": "array", "items": { "type": "string" }, "description": "Only search under these absolute folder paths" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "read_file_text",
            "title": "Read text of a file or document",
            "description": "Read the text of a plain text/code file (with automatic encoding detection for UTF-8, UTF-16, GB18030, Big5, Shift-JIS, etc.) or an office/PDF document (docx, xlsx, pptx, pdf) with [page N], [slide N], and [sheet Name] markers. Supports char pagination (offset/max_chars), optional 1-based line numbers (line_numbers=true), and line-range slicing (start_line/max_lines).",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path to the file" },
                    "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Start character offset (ignored when start_line/max_lines is set)" },
                    "max_chars": { "type": "integer", "minimum": 200, "maximum": 100000, "default": 20000, "description": "Maximum characters to return" },
                    "line_numbers": { "type": "boolean", "default": false, "description": "Prefix each line with 1-based line number and tab" },
                    "start_line": { "type": "integer", "minimum": 1, "description": "Optional 1-based start line for line-range slicing" },
                    "max_lines": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "Optional maximum number of lines to return (default 200 when start_line is set)" }
                },
                "required": ["path"]
            }
        },
        {
            "name": "recent_files",
            "title": "Recently modified files",
            "description": "List the most recently modified files or folders, newest first, optionally filtered by folder, extensions, days, or size.",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "folder": { "type": "string", "description": "Only under this absolute folder path" },
                    "extensions": { "type": "array", "items": { "type": "string" }, "description": "Filter by extensions without dot, e.g. [\"pdf\", \"docx\"]" },
                    "days": { "type": "integer", "minimum": 0, "maximum": 36500, "default": 0, "description": "Only modified within last N days (0 = any time)" },
                    "kind": { "type": "string", "enum": ["files", "folders", "all"], "default": "files" },
                    "include_system": { "type": "boolean", "default": false },
                    "include_hidden": { "type": "boolean", "default": false },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50 },
                    "size": { "type": "string", "description": "Optional size filter, e.g. >1mb" }
                }
            }
        },
        {
            "name": "list_folder",
            "title": "List an indexed folder",
            "description": "List direct children of a folder instantaneously from the in-memory index (folders first, then files, sorted by name).",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute folder path" },
                    "kind": { "type": "string", "enum": ["all", "files", "folders"], "default": "all" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 200 },
                    "size": { "type": "string", "description": "Optional file size filter" }
                },
                "required": ["path"]
            }
        },
        {
            "name": "get_file_info",
            "title": "File or folder metadata",
            "description": "Inspect live disk metadata (size, timestamps, permissions, hidden/read-only) and whether the path is present in the index.",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path to inspect" }
                },
                "required": ["path"]
            }
        },
        {
            "name": "index_status",
            "title": "LinShun index status",
            "description": "Check daemon status, indexed mounts and item counts, content indexing progress, and inotify watcher health.",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }
    ])
}
