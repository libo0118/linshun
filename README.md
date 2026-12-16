# LinShun

Cross-distro static Linux file & document indexing daemon + MCP server (inspired by [WinShun](https://github.com/LingCore/WinShun)).

Shipped as a **100% statically linked `x86_64-unknown-linux-musl` single binary (~4.4 MB)** with zero runtime library dependencies—works identically on **Fedora 44**, **Debian 13 (Trixie)**, Ubuntu, Arch, headless servers, and containers.

---

## 🤖 For AI Agents: Autonomous Install & Verification Guide

If a user asks you to install **LinShun** on a Linux `x86_64` machine, follow these exact non-interactive steps (no `sudo` required):

### 1. Pre-check
Confirm architecture is `x86_64` and `curl` + `tar` are available:
```bash
uname -m && command -v curl tar
```

### 2. Install (User-Space, Non-Interactive)
Run the official installer (downloads the latest static musl release from GitHub Releases, verifies `SHA256SUMS`, installs the Antigravity plugin, links `~/.local/bin/linshun`, validates & enables via `agy` if present, and sets up `systemd --user` when available):
```bash
curl -fsSL https://raw.githubusercontent.com/libo0118/linshun/main/install.sh | sh
```

Optional environment flags:
- In containers or non-systemd environments: `curl -fsSL https://raw.githubusercontent.com/libo0118/linshun/main/install.sh | LINSHUN_NO_SERVICE=1 sh` (the MCP server automatically spawns the background daemon on demand).
- Pin a specific release tag: `curl -fsSL https://raw.githubusercontent.com/libo0118/linshun/main/install.sh | LINSHUN_VERSION=v0.1.0 sh`.

### 3. Verify Installation
Run these checks to confirm the binary, Antigravity plugin, and live index daemon are healthy:
```bash
~/.local/bin/linshun --version
~/.local/bin/linshun status
~/.local/bin/linshun search "README" --limit 5
```
If **Antigravity (`agy`)** is installed, also verify plugin registration:
```bash
agy plugin validate --strict ~/.gemini/config/plugins/linshun
agy plugin list --json
```

### 4. Activate & Report Back
- **Antigravity**: Remind the user to **start a new session** so the 7 MCP tools (`search_files`, `search_content`, `read_file_text`, `recent_files`, `list_folder`, `get_file_info`, `index_status`) are loaded.
- **Other MCP Hosts (Claude Code / Cursor / Codex / Generic stdio MCP)**: Register the standalone binary directly:
  ```json
  {
    "mcpServers": {
      "linshun": {
        "command": "/home/<USER>/.local/bin/linshun",
        "args": ["mcp"]
      }
    }
  }
  ```
- **Optional System Enhancements** (only suggest to the user if needed—requires `sudo`):
  - Better CJK CID-font PDF extraction fallback: `sudo apt install poppler-utils` (Debian/Ubuntu) or `sudo dnf install poppler-utils` (Fedora).
  - If `linshun status` reports `"capped": true` under `watcher`: raise `inotify` watches via:
    ```bash
    echo 'fs.inotify.max_user_watches=524288' | sudo tee /etc/sysctl.d/99-linshun.conf && sudo sysctl --system
    ```

### 5. Installed File Map
- Antigravity plugin directory: `~/.gemini/config/plugins/linshun/` (`plugin.json`, `mcp_config.json`, `rules/AGENTS.md`, `assets/logo.svg`, `bin/linshun`)
- CLI symlink: `~/.local/bin/linshun`
- Config file (auto-created on first run): `~/.config/linshun/config.toml`
- Index snapshots & extracted document cache: `~/.local/share/linshun/` (`index.bin`, `content_meta.bin`, `segments/`, `texts/`)
- Unix Domain Socket: `$XDG_RUNTIME_DIR/linshun.sock` (fallback `~/.local/share/linshun/linshun.sock`)
- Optional systemd user unit: `~/.config/systemd/user/linshun.service`

---

## Features

- **Whole-machine mount discovery**: Reads `/proc/mounts` to index real local & external data mounts (`/`, `/home`, `/mnt/*`, `/media/*`, `/run/media/*`, `/data*`), automatically excluding virtual/temp filesystems (`/proc`, `/sys`, `/dev`, `/tmp`, `/var/cache`, Docker/Flatpak overlays, etc.).
- **Chinese Pinyin filename search**: Supports initials (`bg` → `报告`), full pinyin (`baogao`), mixed prefixes (`bgao`), and polyphonic Hanzi.
- **Persistent CJK 1–2 gram + ASCII 3-gram content index**: Sub-millisecond inverted candidate filtering + parallel regex/phrase verification with exact location reporting:
  - Plain text & source code (auto-detected via `chardetng`: UTF-8 / UTF-16 / GB18030 / Big5 / Shift-JIS / EUC-KR / Latin-1): `line`
  - PDF (pure-Rust `lopdf` + automatic `pdftotext` fallback for CJK CID fonts): `[page N]`
  - Word (`.docx`): paragraph text
  - Excel (`.xlsx`): `[sheet Name]` + `[row N]`
  - PowerPoint (`.pptx`): `[slide N]`
- **Ultra-low-memory compact index (~44 MiB RSS for 630k+ files)**: Deduplicated UTF-8 `NamePool` arena + 32 B/entry hot-cold columnar `FileIndex` with intrusive tree links and zero-persistent-RAM static-table Chinese Pinyin matching.
- **Disk-backed `mmap` segmented content index (`LNSEG001`)**: Delta+varint compressed postings in immutable read-only `mmap` segments with binary-searched 16 B dictionaries, incremental delta segment flushes, streaming K-way merge compaction, stale-doc pruning, and idle `madvise(MADV_DONTNEED)` page release.
- **SSD-friendly persistence & `inotify` watcher**: Configurable `snapshot_flush_interval_secs` (default 1800s), fingerprint-based no-op snapshot skip, `SIGTERM`/`SIGINT` graceful flush, and BFS directory watching skipping hidden/low-priority subdirs.

## MCP Tools

| Tool | Description |
| :--- | :--- |
| `search_files` | Millisecond filename/folder search across indexed mounts (Chinese pinyin, `"phrases"`, `!exclusions`, wildcards, `ext:`, `size:`, `\|` OR, `folders`, 8 sort modes). |
| `search_content` | Full-text & regex content search across text/code and PDF/DOCX/XLSX/PPTX returning exact `line` / `page` / `slide` / `sheet`+`row` location & snippet. |
| `read_file_text` | Unified reader with auto encoding detection, `[page N]`/`[slide N]`/`[sheet Name]` markers, char pagination (`offset`/`max_chars`), optional 1-based `line_numbers`, and line-range slicing (`start_line`/`max_lines`). |
| `recent_files` | Recently modified files/folders filtered by folder, extension, days, or size. |
| `list_folder` | Instant in-memory directory listing (zero disk I/O). |
| `get_file_info` | Live disk metadata + whether the path is indexed. |
| `index_status` | Daemon health, mounts, item counts, content indexing progress, and `inotify` watcher status. |

## CLI Usage

```bash
linshun status
linshun search "baogao ext:pdf,docx"
linshun content "关键指标 ext:xlsx;pdf"
linshun read /path/to/file.rs --line-numbers --start-line 1 --max-lines 80
linshun read /path/to/file.pdf --offset 0 --max-chars 8000
linshun reindex
linshun install-service
```

## Build from Source

```bash
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
./install.sh
```

## Uninstall

```bash
linshun shutdown || true
linshun uninstall-service || true
rm -rf ~/.gemini/config/plugins/linshun ~/.local/bin/linshun ~/.local/share/linshun ~/.config/linshun
```
