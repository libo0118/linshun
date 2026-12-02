use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// "auto_mounts" scans real local/external data mounts; "custom" uses `roots` only.
    pub mode: String,
    /// Additional or custom root directories to index for filenames.
    pub roots: Vec<PathBuf>,
    /// Directories to index for full-text content. Empty = auto ($HOME + external data mounts).
    pub content_roots: Vec<PathBuf>,
    /// Absolute path prefixes completely excluded from indexing.
    pub exclude_paths: Vec<PathBuf>,
    /// Directory names (or prefixes) marked as low-priority (skipped in default content/recent queries).
    pub low_priority_names: Vec<String>,
    /// Absolute path prefixes marked as low-priority.
    pub low_priority_prefixes: Vec<PathBuf>,
    /// Enable background content indexing.
    pub content_enabled: bool,
    /// Enable document extraction (PDF, DOCX, XLSX, PPTX).
    pub content_documents: bool,
    /// File extensions eligible for text/code content indexing (lowercase, without dot).
    pub text_extensions: Vec<String>,
    /// File extensions eligible for document extraction (lowercase, without dot).
    pub document_extensions: Vec<String>,
    /// Maximum plain-text file size in bytes to index (default 4 MiB).
    pub max_text_bytes: u64,
    /// Maximum document file size in bytes to extract (default 32 MiB).
    pub max_document_bytes: u64,
    /// Maximum extracted characters stored per file (default 2,000,000).
    pub max_extracted_chars: usize,
    /// Maximum inotify watched directories before degrading to periodic rescan.
    pub max_watch_dirs: usize,
    /// Periodic reconcile interval in seconds (default 900s = 15 min).
    pub reconcile_interval_secs: u64,
    /// Number of threads for background content indexing (0 = auto, 1/4 CPU cores).
    pub content_threads: usize,
}

impl Default for Config {
    fn default() -> Self {
        let text_exts = [
            "txt", "md", "markdown", "rst", "org", "log", "csv", "tsv", "json", "jsonl", "yaml",
            "yml", "toml", "ini", "cfg", "conf", "env", "xml", "html", "htm", "css", "scss",
            "less", "sql", "graphql", "proto", "dockerfile", "makefile", "cmake", "sh", "bash",
            "zsh", "fish", "ps1", "bat", "cmd", "rs", "py", "pyi", "js", "mjs", "cjs", "ts",
            "tsx", "jsx", "vue", "svelte", "go", "c", "h", "cc", "cpp", "cxx", "hpp", "hh", "java",
            "kt", "kts", "scala", "cs", "rb", "php", "swift", "m", "mm", "lua", "r", "pl", "pm",
            "ex", "exs", "erl", "hs", "ml", "zig", "nim", "dart", "tex", "bib", "diff", "patch",
            "service", "timer", "desktop", "nix", "tf", "hcl",
        ];
        let doc_exts = ["pdf", "docx", "xlsx", "pptx"];

        Self {
            mode: "auto_mounts".to_string(),
            roots: Vec::new(),
            content_roots: Vec::new(),
            exclude_paths: vec![
                PathBuf::from("/proc"),
                PathBuf::from("/sys"),
                PathBuf::from("/dev"),
                PathBuf::from("/tmp"),
                PathBuf::from("/var/tmp"),
                PathBuf::from("/var/cache"),
                PathBuf::from("/var/run"),
                PathBuf::from("/var/lock"),
                PathBuf::from("/var/lib/docker"),
                PathBuf::from("/var/lib/containers"),
                PathBuf::from("/var/lib/flatpak"),
                PathBuf::from("/var/lib/snapd"),
                PathBuf::from("/var/log/journal"),
                PathBuf::from("/lost+found"),
                PathBuf::from("/boot/efi"),
                PathBuf::from("/snap"),
            ],
            low_priority_names: vec![
                "node_modules",
                ".git",
                ".svn",
                ".hg",
                "target",
                "__pycache__",
                ".pytest_cache",
                ".mypy_cache",
                ".ruff_cache",
                ".cache",
                ".venv",
                "venv",
                ".tox",
                ".npm",
                ".pnpm-store",
                ".yarn",
                ".cargo",
                ".rustup",
                ".nuget",
                ".gradle",
                ".m2",
                "dist",
                "build",
                ".next",
                ".nuxt",
                ".turbo",
                "Trash",
                ".local/share/Trash",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            low_priority_prefixes: vec![
                PathBuf::from("/usr"),
                PathBuf::from("/lib"),
                PathBuf::from("/lib64"),
                PathBuf::from("/bin"),
                PathBuf::from("/sbin"),
                PathBuf::from("/etc"),
                PathBuf::from("/var"),
                PathBuf::from("/opt"),
                PathBuf::from("/boot"),
                PathBuf::from("/root"),
            ],
            content_enabled: true,
            content_documents: true,
            text_extensions: text_exts.into_iter().map(String::from).collect(),
            document_extensions: doc_exts.into_iter().map(String::from).collect(),
            max_text_bytes: 4 * 1024 * 1024,
            max_document_bytes: 32 * 1024 * 1024,
            max_extracted_chars: 2_000_000,
            max_watch_dirs: 100_000,
            reconcile_interval_secs: 900,
            content_threads: 0,
        }
    }
}

impl Config {
    pub fn home_dir() -> PathBuf {
        env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
    }

    pub fn config_dir() -> PathBuf {
        if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(xdg).join("linshun")
        } else {
            Self::home_dir().join(".config").join("linshun")
        }
    }

    pub fn data_dir() -> PathBuf {
        if let Some(custom) = env::var_os("LINSHUN_DATA_DIR").filter(|v| !v.is_empty()) {
            return PathBuf::from(custom);
        }
        if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(xdg).join("linshun")
        } else {
            Self::home_dir().join(".local").join("share").join("linshun")
        }
    }

    pub fn socket_path() -> PathBuf {
        if let Some(custom) = env::var_os("LINSHUN_SOCKET").filter(|v| !v.is_empty()) {
            return PathBuf::from(custom);
        }
        if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            let dir = PathBuf::from(runtime);
            if dir.is_dir() {
                return dir.join("linshun.sock");
            }
        }
        Self::data_dir().join("linshun.sock")
    }

    pub fn config_file() -> PathBuf {
        if let Some(custom) = env::var_os("LINSHUN_CONFIG").filter(|v| !v.is_empty()) {
            return PathBuf::from(custom);
        }
        Self::config_dir().join("config.toml")
    }

    pub fn load_or_default() -> Self {
        let path = Self::config_file();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(cfg) = toml::from_str::<Config>(&raw) {
                return cfg;
            }
        }
        Config::default()
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        fs::create_dir_all(Self::config_dir())?;
        fs::create_dir_all(Self::data_dir())?;
        fs::create_dir_all(Self::data_dir().join("texts"))?;
        Ok(())
    }

    pub fn write_default_if_missing(&self) -> std::io::Result<PathBuf> {
        let path = Self::config_file();
        if !path.exists() {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let content = toml::to_string_pretty(self).unwrap_or_default();
            fs::write(&path, content)?;
        }
        Ok(path)
    }

    pub fn is_excluded(&self, path: &Path) -> bool {
        // /run is excluded except /run/media (removable/external drives on Fedora/Arch/Debian)
        if path == Path::new("/run") {
            return false; // allow descending only into /run/media
        }
        if path.starts_with("/run") && !path.starts_with("/run/media") {
            return true;
        }
        for ex in &self.exclude_paths {
            if path == ex || path.starts_with(ex) {
                return true;
            }
        }
        false
    }

    pub fn is_low_priority_path(&self, path: &Path, name: &str, low_set: &HashSet<&str>) -> bool {
        if low_set.contains(name) {
            return true;
        }
        for pref in &self.low_priority_prefixes {
            if path == pref || path.starts_with(pref) {
                return true;
            }
        }
        false
    }

    pub fn text_ext_set(&self) -> HashSet<String> {
        self.text_extensions
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect()
    }

    pub fn doc_ext_set(&self) -> HashSet<String> {
        self.document_extensions
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect()
    }

    pub fn effective_content_threads(&self) -> usize {
        if self.content_threads > 0 {
            return self.content_threads;
        }
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        (cores / 4).max(1).min(4)
    }
}
