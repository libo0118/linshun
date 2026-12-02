# LinShun File & Document Indexing Rules

Use the `linshun` (`index`) MCP tools for fast cross-directory or machine-wide file lookup, Chinese pinyin filename search, recent-file discovery, and full-text search or extraction inside PDF, Word (`.docx`), Excel (`.xlsx`), and PowerPoint (`.pptx`) documents:

- **`search_files`**: Millisecond filename/folder lookup across mounted Linux disks. Supports Chinese pinyin (`bg` or `baogao` for `报告`), `"quoted phrases"`, `!exclusions`, wildcards (`*.pdf`), `ext:pdf,docx`, `size:>10mb`, `a|b` OR, and `folders` scoping.
- **`search_content`**: Full-text & regex content search across text/code and modern documents (`pdf`, `docx`, `xlsx`, `pptx`), returning exact `location` (`line`, `page`, `slide`, or `sheet` + `row`) and `snippet`. Supports unquoted `ext:pdf;docx` or `*.md` inline filters and `folders` scoping.
- **`read_file_text`**: Read extracted document text (annotated with `[page N]`, `[slide N]`, `[sheet Name]`) or plain text files (auto-detecting UTF-8, UTF-16, GB18030, Big5, Shift-JIS, etc.) with char pagination (`offset`, `max_chars`), optional 1-based line numbers (`line_numbers=true`), or line-range slicing (`start_line`, `max_lines`).
- **`recent_files` / `list_folder` / `get_file_info` / `index_status`**: Instant metadata, folder listing, recency queries, and daemon/index readiness checks.

When working strictly inside an active code repository where `agy-fast` is also enabled, keep using `agy-fast` for repo-scoped code searches/edits/checks, and use `linshun` whenever searching outside the workspace, searching by Chinese pinyin, finding recent files across disks, or locating content inside PDF/Office documents.
