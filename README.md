# LinShun

Cross-distro static Linux file & document indexing daemon + MCP server for Antigravity (inspired by [WinShun](https://github.com/LingCore/WinShun)).

Built as a **100% statically linked `x86_64-unknown-linux-musl` single binary** with zero runtime library dependencies—works identically on **Fedora 44**, **Debian 13 (Trixie)**, Ubuntu, Arch, headless servers, and containers.

## Features

- **Whole-machine mount discovery**: Reads `/proc/mounts` to index real local & external data mounts (`/`, `/home`, `/mnt/*`, `/media/*`, `/run/media/*`, `/data*`), automatically excluding virtual/temp filesystems (`/proc`, `/sys`, `/dev`, `/tmp`, `/var/cache`, Docker/Flatpak overlays, etc.).
- **Chinese Pinyin filename search**: Supports initials (`bg` → `报告`), full pinyin (`baogao`), mixed prefixes (`bgao`), and polyphonic Hanzi.
- **Persistent CJK 1–2 gram + ASCII 3-gram content index**: Sub-millisecond candidate filtering + parallel regex/phrase verification with exact location reporting:
  - Plain text & source code (UTF-8 / UTF-16 / GB18030): `line`
  - PDF (pure-Rust `lopdf` + automatic `pdftotext` fallback for CJK CID fonts): `[page N]`
  - Word (`.docx`): paragraph text
  - Excel (`.xlsx`): `[sheet Name]` + `[row N]`
  - PowerPoint (`.pptx`): `[slide N]`
- **Real-time `inotify` watcher + atomic LZ4 snapshots**: Instant restarts from `~/.local/share/linshun/index.bin` and `content.bin`, plus graceful watch-limit handling on Debian/Fedora.
- **7 WinShun-compatible MCP tools**: `search_files`, `search_content`, `read_file_text`, `recent_files`, `list_folder`, `get_file_info`, `index_status`.

## Install on Fedora 44 / Debian 13

```bash
chmod +x install.sh
./install.sh
```

Or copy the built bundle (`install.sh`, `plugin/`, and `bin/linshun`) directly to any Debian 13 `x86_64` machine and run `./install.sh`—no Rust, Node, Python, or system libraries required.

## Configuration

User configuration lives at `~/.config/linshun/config.toml` (auto-created on first run).

## CLI Usage

```bash
linshun status
linshun search "baogao ext:pdf,docx"
linshun content "关键指标 ext:xlsx;pdf"
linshun read /path/to/file.pdf --offset 0 --max-chars 8000
linshun reindex
linshun install-service
```
