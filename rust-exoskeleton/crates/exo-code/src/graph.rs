use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use exo_core::config::{RAM_GRAPH_LRU_CAP, normalize_rel_path};
use exo_core::privacy::is_sensitive_path;
use exo_core::{ExoError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::parser::{
    FileSkeleton, FileSymbol, extract_file_skeleton_from_source, is_supported_python,
    is_supported_rust, resolve_target_path, walk_code_files,
};

const AST_DISK_CACHE_VERSION: u32 = 6;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LineSample {
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolFileHit {
    pub file: String,
    pub count: usize,
    pub sample: Vec<LineSample>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum ImpactOutput {
    #[serde(rename_all = "camelCase")]
    File {
        target: String,
        imports: Vec<String>,
        direct_callers: Vec<String>,
        direct_tests: Vec<String>,
        transitive_tests: Vec<String>,
        boundary_warnings: Vec<String>,
        cache_hits: usize,
        parsed_files: usize,
    },
    #[serde(rename_all = "camelCase")]
    Symbol {
        symbol: String,
        match_files: usize,
        source_hits: Vec<SymbolFileHit>,
        suggested_tests: Vec<String>,
        cache_hits: usize,
        parsed_files: usize,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoHub {
    pub file: String,
    pub rank: f64,
    pub in_degree: usize,
    pub out_degree: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageRankMap {
    pub scope: String,
    pub total_nodes: usize,
    pub cache_hits: usize,
    pub parsed_files: usize,
    pub top_hubs: Vec<RepoHub>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalizedDefinition {
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directive: Option<String>,
    pub symbol: FileSymbol,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EgoHopNode {
    pub file: String,
    pub hop: usize,
    pub relation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directive: Option<String>,
    pub key_exports: Vec<String>,
}

/// `RepoGraph` + `LocAgent` inspired $k$-hop Ego-Graph localization output.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalizeReport {
    pub query: String,
    pub hops: usize,
    pub seed_files: Vec<String>,
    pub definitions: Vec<LocalizedDefinition>,
    pub ego_nodes: Vec<EgoHopNode>,
    pub affected_tests: Vec<String>,
    pub boundary_warnings: Vec<String>,
    pub cache_hits: usize,
    pub parsed_files: usize,
}

impl LocalizeReport {
    /// What the question needs: the exact definitions or, without any, the similar ones; who
    /// uses them, and the tests.
    pub fn compact(&self, name: &str) -> Value {
        let member = name.rsplit([':', '.']).next().unwrap_or(name);
        let exact = self.definitions.iter().any(|d| d.symbol.name == member);
        let definitions: Vec<String> = self
            .definitions
            .iter()
            .filter(|d| !exact || d.symbol.name == member)
            .take(16)
            .map(|d| format!("{}: {}", d.file, d.symbol.brief()))
            .collect();
        let near = |relation: &str| -> Vec<String> {
            self.ego_nodes
                .iter()
                .filter(|n| n.relation == relation)
                .take(12)
                .map(|n| match n.hop {
                    1 => n.file.clone(),
                    hop => format!("{} (hop {hop})", n.file),
                })
                .collect()
        };
        let mut out = json!({ "definitions": definitions });
        if definitions.is_empty() {
            out["files"] = json!(self.seed_files);
        } else if !exact {
            out["note"] = json!("no exact name; these contain it");
        }
        for (key, list) in [
            ("importedBy", near("called-by")),
            ("imports", near("imports")),
            ("affectedTests", self.affected_tests.clone()),
            ("boundaryWarnings", self.boundary_warnings.clone()),
        ] {
            if !list.is_empty() {
                out[key] = json!(list);
            }
        }
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedSkeletonEntry {
    mtime_secs: u64,
    mtime_nanos: u32,
    byte_len: u64,
    skeleton: FileSkeleton,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct AstDiskCache {
    version: u32,
    entries: HashMap<String, CachedSkeletonEntry>,
}

#[derive(Debug, Clone)]
pub struct ImportGraph {
    pub files: Vec<PathBuf>,
    pub skeletons: HashMap<String, FileSkeleton>,
    pub edges: HashMap<String, BTreeSet<String>>,
    pub reverse: HashMap<String, BTreeSet<String>>,
    pub cache_hits: usize,
    pub parsed_files: usize,
}

struct RamCachedGraph {
    cached_at: Instant,
    stamps: HashMap<String, (u64, u32, u64)>,
    graph: Arc<ImportGraph>,
}

static RAM_GRAPH_CACHE: OnceLock<Mutex<HashMap<PathBuf, RamCachedGraph>>> = OnceLock::new();

fn ram_graph_store() -> &'static Mutex<HashMap<PathBuf, RamCachedGraph>> {
    RAM_GRAPH_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Default)]
struct TsPathAliases {
    base_url: PathBuf,
    // (prefix_before_star, target_dir_before_star)
    wildcard_rules: Vec<(String, PathBuf)>,
}

fn strip_jsonc_comments(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        let c = bytes[i];
        if in_str {
            out.push(c as char);
            if c == b'\\' && i + 1 < bytes.len() {
                out.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if c == b'"' {
                in_str = false;
            }
            i += 1;
        } else if c == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
        } else if c == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            out.push(c as char);
            i += 1;
        }
    }
    out
}

fn load_ts_aliases(repo: &Path) -> TsPathAliases {
    let mut aliases = TsPathAliases {
        base_url: repo.to_path_buf(),
        wildcard_rules: Vec::new(),
    };
    let tsconfig_path = repo.join("tsconfig.json");
    if let Ok(raw) = fs::read_to_string(&tsconfig_path) {
        let cleaned = strip_jsonc_comments(&raw);
        if let Ok(val) = serde_json::from_str::<Value>(&cleaned)
            && let Some(co) = val.get("compilerOptions")
        {
            if let Some(base) = co.get("baseUrl").and_then(Value::as_str) {
                aliases.base_url = normalize_lexical(&repo.join(base));
            }
            if let Some(paths_obj) = co.get("paths").and_then(Value::as_object) {
                for (pat, targets) in paths_obj {
                    let Some(prefix) = pat.strip_suffix('*') else {
                        continue;
                    };
                    let Some(first_target) = targets
                        .as_array()
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let target_clean = first_target.strip_suffix('*').unwrap_or(first_target);
                    let resolved_dir = normalize_lexical(&aliases.base_url.join(target_clean));
                    aliases
                        .wildcard_rules
                        .push((prefix.to_string(), resolved_dir));
                }
            }
        }
    }
    if !aliases.wildcard_rules.iter().any(|(p, _)| p == "@/") {
        aliases
            .wildcard_rules
            .push(("@/".to_string(), repo.join("src")));
    }
    aliases
}

pub fn is_test_rel(rel: &str) -> bool {
    rel.starts_with("tests/")
        || rel.contains("/tests/")
        || rel.contains("/__tests__/")
        || rel.contains(".test.")
        || rel.contains(".spec.")
        || rel.ends_with("_test.py")
        || rel.ends_with("_tests.rs")
        || rel.ends_with("/tests.rs")
        || (rel.ends_with(".py")
            && Path::new(rel)
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("test_")))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `src` of the package that a file belongs to, when `name` is that package: its tests, examples
/// and programs use its library like any other crate.
fn own_library(from: &Path, repo: &Path, name: &str) -> Option<PathBuf> {
    let package = from
        .ancestors()
        .skip(1)
        .take_while(|d| d.starts_with(repo))
        .find(|d| d.join("Cargo.toml").is_file())?;
    let manifest = fs::read_to_string(package.join("Cargo.toml")).ok()?;
    let is_own = manifest.lines().any(|line| {
        line.split_once('=').is_some_and(|(key, value)| {
            key.trim() == "name" && value.trim().trim_matches('"').replace('-', "_") == name
        })
    });
    let src = package.join("src");
    (is_own && src.join("lib.rs").is_file()).then_some(src)
}

fn resolve_import_to_rel(
    repo: &Path,
    from_abs: &Path,
    spec: &str,
    aliases: &TsPathAliases,
) -> Option<String> {
    // Python module resolution (e.g. `myapp.contracts.case` -> `src/myapp/contracts/case.py`)
    if is_supported_python(from_abs) {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return None;
        }
        let candidate_base = if let Some(rel_dots) = trimmed.strip_prefix('.') {
            let mut parent = from_abs.parent()?.to_path_buf();
            let mut rest = rel_dots;
            while let Some(more) = rest.strip_prefix('.') {
                parent = parent.parent()?.to_path_buf();
                rest = more;
            }
            if rest.is_empty() {
                parent
            } else {
                parent.join(rest.replace('.', "/"))
            }
        } else {
            let slash = trimmed.replace('.', "/");
            let in_src = repo.join("src").join(&slash);
            if in_src.with_extension("py").is_file() || in_src.join("__init__.py").is_file() {
                in_src
            } else {
                repo.join(slash)
            }
        };
        let py_cands = [
            candidate_base.with_extension("py"),
            candidate_base.join("__init__.py"),
        ];
        for cand in py_cands {
            if cand.is_file()
                && let Ok(rel) = cand.strip_prefix(repo)
            {
                return Some(normalize_rel_path(rel));
            }
        }
        return None;
    }

    // Rust sibling/crate/super/self/cross-crate workspace resolution
    if is_supported_rust(from_abs) {
        if let Some(mod_name) = spec.strip_prefix("mod:") {
            let dir = from_abs.parent()?;
            for cand in [
                dir.join(format!("{mod_name}.rs")),
                dir.join(mod_name).join("mod.rs"),
            ] {
                if cand.is_file()
                    && let Ok(rel) = cand.strip_prefix(repo)
                {
                    return Some(normalize_rel_path(rel));
                }
            }
        } else if let Some(rest) = spec.strip_prefix("crate::") {
            let seg = rest
                .split("::")
                .next()
                .map(|s| s.trim_matches(|c: char| c == '{' || c == '}' || c.is_whitespace()))
                .unwrap_or("");
            if !seg.is_empty() {
                let mut cur = from_abs.parent();
                while let Some(d) = cur {
                    if d.file_name().is_some_and(|n| n == "src") {
                        for cand in [d.join(format!("{seg}.rs")), d.join(seg).join("mod.rs")] {
                            if cand.is_file()
                                && let Ok(rel) = cand.strip_prefix(repo)
                            {
                                return Some(normalize_rel_path(rel));
                            }
                        }
                        break;
                    }
                    cur = d.parent();
                }
            }
        } else if let Some(mut rest) = spec.strip_prefix("super::") {
            let mut parent_dir = from_abs.parent()?;
            // If file is not `mod.rs`/`lib.rs`/`main.rs`, `super::` points to the same directory (its parent module),
            // whereas for `mod.rs`, `super::` steps up one directory.
            let is_mod_root = matches!(
                from_abs.file_name().and_then(|n| n.to_str()),
                Some("mod.rs" | "lib.rs" | "main.rs")
            );
            if is_mod_root {
                parent_dir = parent_dir.parent()?;
            }
            while let Some(more) = rest.strip_prefix("super::") {
                parent_dir = parent_dir.parent()?;
                rest = more;
            }
            let seg = rest
                .split("::")
                .next()
                .map(|s| s.trim_matches(|c: char| c == '{' || c == '}' || c.is_whitespace()))
                .unwrap_or("");
            let mut cands = Vec::new();
            if !seg.is_empty() && seg != "*" {
                cands.push(parent_dir.join(format!("{seg}.rs")));
                cands.push(parent_dir.join(seg).join("mod.rs"));
                if let Some(up) = parent_dir.parent() {
                    cands.push(up.join(format!("{seg}.rs")));
                    cands.push(up.join(seg).join("mod.rs"));
                }
            }
            cands.push(parent_dir.join("mod.rs"));
            cands.push(parent_dir.join("lib.rs"));
            if let Some(up) = parent_dir.parent() {
                cands.push(up.join("mod.rs"));
                cands.push(up.join("lib.rs"));
            }
            for cand in cands {
                if cand.is_file()
                    && cand != from_abs
                    && let Ok(rel) = cand.strip_prefix(repo)
                {
                    return Some(normalize_rel_path(rel));
                }
            }
        } else if let Some(rest) = spec.strip_prefix("self::") {
            let seg = rest
                .split("::")
                .next()
                .map(|s| s.trim_matches(|c: char| c == '{' || c == '}' || c.is_whitespace()))
                .unwrap_or("");
            let dir = from_abs.parent()?;
            for cand in [dir.join(format!("{seg}.rs")), dir.join(seg).join("mod.rs")] {
                if cand.is_file()
                    && let Ok(rel) = cand.strip_prefix(repo)
                {
                    return Some(normalize_rel_path(rel));
                }
            }
        } else {
            // Cross-crate workspace resolution (e.g. `exo_core::config::ControlPaths` -> `crates/exo-core/src/config.rs`)
            let mut parts = spec.split("::");
            let crate_ident = parts.next().unwrap_or("").trim();
            let sub_mod = parts
                .next()
                .map(|s| s.trim_matches(|c: char| c == '{' || c == '}' || c.is_whitespace()))
                .unwrap_or("");
            if !crate_ident.is_empty()
                && !matches!(
                    crate_ident,
                    "std" | "core" | "alloc" | "serde" | "serde_json"
                )
            {
                let kebab = crate_ident.replace('_', "-");
                let snake = crate_ident.replace('-', "_");
                if let Some(src) = own_library(from_abs, repo, &snake) {
                    let named = [
                        src.join(format!("{sub_mod}.rs")),
                        src.join(sub_mod).join("mod.rs"),
                        src.join("lib.rs"),
                    ];
                    let found = named.iter().find(|c| c.is_file() && *c != from_abs)?;
                    return Some(normalize_rel_path(found.strip_prefix(repo).ok()?));
                }
                let mut cur = from_abs.parent();
                while let Some(d) = cur {
                    let crates_dir = d.join("crates");
                    if crates_dir.is_dir() {
                        for dir_name in [&kebab, &snake, crate_ident] {
                            let src_dir = crates_dir.join(dir_name).join("src");
                            if src_dir.is_dir() {
                                let mut cands = Vec::new();
                                if !sub_mod.is_empty() && sub_mod != "*" && !sub_mod.contains(',') {
                                    cands.push(src_dir.join(format!("{sub_mod}.rs")));
                                    cands.push(src_dir.join(sub_mod).join("mod.rs"));
                                }
                                cands.push(src_dir.join("lib.rs"));
                                for cand in cands {
                                    if cand.is_file()
                                        && let Ok(rel) = cand.strip_prefix(repo)
                                    {
                                        return Some(normalize_rel_path(rel));
                                    }
                                }
                            }
                        }
                        break;
                    }
                    if d == repo {
                        break;
                    }
                    cur = d.parent();
                }
            }
        }
        return None;
    }

    // JS / TS / Next.js path alias & relative resolution
    let mut matched_base = None;
    for (prefix, target_dir) in &aliases.wildcard_rules {
        if let Some(rest) = spec.strip_prefix(prefix.as_str()) {
            matched_base = Some(target_dir.join(rest));
            break;
        }
    }
    let base = if let Some(b) = matched_base {
        b
    } else if spec.starts_with('.') {
        from_abs.parent()?.join(spec)
    } else {
        return None;
    };

    let clean_base = normalize_lexical(&base);
    let candidates = [
        clean_base.clone(),
        PathBuf::from(format!("{}.ts", clean_base.display())),
        PathBuf::from(format!("{}.tsx", clean_base.display())),
        PathBuf::from(format!("{}.mts", clean_base.display())),
        PathBuf::from(format!("{}.cts", clean_base.display())),
        PathBuf::from(format!("{}.mjs", clean_base.display())),
        PathBuf::from(format!("{}.js", clean_base.display())),
        PathBuf::from(format!("{}.jsx", clean_base.display())),
        clean_base.join("index.ts"),
        clean_base.join("index.tsx"),
        clean_base.join("index.js"),
    ];

    for cand in candidates {
        if cand.is_file()
            && let Ok(rel) = cand.strip_prefix(repo)
        {
            return Some(normalize_rel_path(rel));
        }
    }
    None
}

fn cache_file_for_repo(cache_dir: &Path, repo: &Path) -> PathBuf {
    let slug: String = repo
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = if slug.len() > 64 {
        &slug[slug.len() - 64..]
    } else {
        &slug
    };
    cache_dir.join(format!("ast_v{AST_DISK_CACHE_VERSION}_{trimmed}.json"))
}

fn file_stamp(path: &Path) -> Option<(u64, u32, u64)> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((modified.as_secs(), modified.subsec_nanos(), meta.len()))
}

fn fast_repo_key(repo: &Path) -> PathBuf {
    let raw = repo.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\")
        .unwrap_or(&raw)
        .trim_end_matches(['\\', '/']);
    #[cfg(windows)]
    {
        PathBuf::from(stripped.to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(stripped)
    }
}

/// Immediately evicts `repo` from the in-process RAM `Arc<ImportGraph>` cache
/// (invoked after transactional edits or AST rewrites so subsequent localizations see fresh spans).
pub fn invalidate_ram_graph_cache(repo: &Path) {
    let fast = fast_repo_key(repo);
    let canon = fs::canonicalize(repo)
        .map(|p| fast_repo_key(&p))
        .unwrap_or_else(|_| fast.clone());
    if let Ok(mut guard) = ram_graph_store().lock() {
        guard.remove(&fast);
        guard.remove(&canon);
    }
}

/// Builds or returns the zero-clone RAM-cached `Arc<ImportGraph>` for `repo`.
/// - Warm RAM hits return `Arc::clone(&entry.graph)` (< 0.1 ms, zero heap clone).
/// - Cold AST parses are parallelized with `std::thread::scope` across up to 4 threads (Zero-Tokio).
/// - RAM cache is bounded to `RAM_GRAPH_LRU_CAP` repos with true LRU eviction.
pub fn build_import_graph_cached(repo: &Path, cache_dir: Option<&Path>) -> Arc<ImportGraph> {
    let fast_key = fast_repo_key(repo);

    // Zero-syscall fast path on warm hot-burst RAM hits (< 0.01 ms, zero heap clone)
    if let Ok(guard) = ram_graph_store().lock()
        && let Some(entry) = guard.get(&fast_key)
        && entry.cached_at.elapsed() < Duration::from_millis(300)
    {
        return Arc::clone(&entry.graph);
    }

    let repo_key = fs::canonicalize(repo)
        .map(|p| fast_repo_key(&p))
        .unwrap_or(fast_key);

    // Ultra-fast zero-clone RAM cache path inside persistent MCP process (< 0.1 ms on warm hits)
    if let Ok(mut guard) = ram_graph_store().lock()
        && let Some(entry) = guard.get_mut(&repo_key)
    {
        let elapsed = entry.cached_at.elapsed();
        if elapsed < Duration::from_millis(300) {
            return Arc::clone(&entry.graph);
        }
        let fresh_window = elapsed < Duration::from_millis(1_500);
        let unchanged = if fresh_window {
            entry.graph.files.iter().all(|abs| {
                abs.strip_prefix(repo)
                    .ok()
                    .map(normalize_rel_path)
                    .is_some_and(|rel| entry.stamps.get(&rel).copied() == file_stamp(abs))
            })
        } else {
            let walked = walk_code_files(repo);
            walked.len() == entry.graph.files.len()
                && walked.iter().all(|abs| {
                    abs.strip_prefix(repo)
                        .ok()
                        .map(normalize_rel_path)
                        .is_some_and(|rel| entry.stamps.get(&rel).copied() == file_stamp(abs))
                })
        };
        if unchanged {
            entry.cached_at = Instant::now();
            return Arc::clone(&entry.graph);
        }
    }

    let files = walk_code_files(repo);
    let aliases = load_ts_aliases(repo);

    let cache_path = cache_dir.map(|d| cache_file_for_repo(d, repo));
    let mut disk_cache: AstDiskCache = cache_path
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str::<AstDiskCache>(&raw).ok())
        .filter(|c| c.version == AST_DISK_CACHE_VERSION)
        .unwrap_or_else(|| AstDiskCache {
            version: AST_DISK_CACHE_VERSION,
            entries: HashMap::new(),
        });

    type FileStamp = (u64, u32, u64);
    type ParseJob = (String, PathBuf, Option<FileStamp>);
    type ParsedItem = (String, PathBuf, Option<FileStamp>, FileSkeleton);

    let mut next_entries: HashMap<String, CachedSkeletonEntry> =
        HashMap::with_capacity(files.len());
    let mut current_stamps: HashMap<String, FileStamp> = HashMap::with_capacity(files.len());
    let mut cached_ready: Vec<(String, PathBuf, FileSkeleton)> = Vec::with_capacity(files.len());
    let mut to_parse: Vec<ParseJob> = Vec::new();
    let mut cache_hits = 0usize;

    for abs in &files {
        let Ok(rel_path) = abs.strip_prefix(repo) else {
            continue;
        };
        let rel = normalize_rel_path(rel_path);
        let stamp = file_stamp(abs);
        if let Some(st) = stamp {
            current_stamps.insert(rel.clone(), st);
        }

        if let Some((secs, nanos, len)) = stamp
            && let Some(cached) = disk_cache.entries.remove(&rel)
            && cached.mtime_secs == secs
            && cached.mtime_nanos == nanos
            && cached.byte_len == len
        {
            cache_hits += 1;
            next_entries.insert(rel.clone(), cached.clone());
            cached_ready.push((rel, abs.clone(), cached.skeleton));
        } else {
            to_parse.push((rel, abs.clone(), stamp));
        }
    }

    // Parallelize cold AST parsing with `std::thread::scope` (chunked across min(cores, 4), Zero-Tokio)
    let parsed_items: Vec<ParsedItem> = if to_parse.is_empty() {
        Vec::new()
    } else {
        let max_threads = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .clamp(1, 4)
            .min(to_parse.len());
        if max_threads <= 1 || to_parse.len() < 4 {
            to_parse
                .into_iter()
                .filter_map(|(rel, abs, stamp)| {
                    let source = fs::read_to_string(&abs).ok()?;
                    let sk = extract_file_skeleton_from_source(rel.clone(), &abs, &source);
                    Some((rel, abs, stamp, sk))
                })
                .collect()
        } else {
            let chunk_size = to_parse.len().div_ceil(max_threads);
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(max_threads);
                for chunk in to_parse.chunks(chunk_size) {
                    handles.push(s.spawn(move || {
                        let mut local = Vec::with_capacity(chunk.len());
                        for (rel, abs, stamp) in chunk {
                            if let Ok(source) = fs::read_to_string(abs) {
                                let sk =
                                    extract_file_skeleton_from_source(rel.clone(), abs, &source);
                                local.push((rel.clone(), abs.clone(), *stamp, sk));
                            }
                        }
                        local
                    }));
                }
                let mut merged = Vec::with_capacity(to_parse.len());
                for h in handles {
                    if let Ok(part) = h.join() {
                        merged.extend(part);
                    }
                }
                merged
            })
        }
    };

    let parsed_files = parsed_items.len();
    let mut cache_dirty = parsed_files > 0 || !disk_cache.entries.is_empty();

    let mut skeletons: HashMap<String, FileSkeleton> = HashMap::with_capacity(files.len());
    let mut edges: HashMap<String, BTreeSet<String>> = HashMap::with_capacity(files.len());
    let mut reverse: HashMap<String, BTreeSet<String>> = HashMap::with_capacity(files.len());

    let mut register_skeleton = |rel: String, abs: &Path, sk: FileSkeleton| {
        let mut outs = BTreeSet::new();
        for spec in &sk.imports {
            if let Some(target) = resolve_import_to_rel(repo, abs, spec, &aliases) {
                outs.insert(target.clone());
                reverse.entry(target).or_default().insert(rel.clone());
            }
        }
        for sym in &sk.symbols {
            if sym.kind == "re-export"
                && let Some(target) = resolve_import_to_rel(repo, abs, &sym.name, &aliases)
            {
                outs.insert(target.clone());
                reverse.entry(target).or_default().insert(rel.clone());
            }
        }
        edges.insert(rel.clone(), outs);
        skeletons.insert(rel, sk);
    };

    for (rel, abs, sk) in cached_ready {
        register_skeleton(rel, &abs, sk);
    }

    for (rel, abs, stamp, sk) in parsed_items {
        if let Some((secs, nanos, len)) = stamp {
            next_entries.insert(
                rel.clone(),
                CachedSkeletonEntry {
                    mtime_secs: secs,
                    mtime_nanos: nanos,
                    byte_len: len,
                    skeleton: sk.clone(),
                },
            );
            cache_dirty = true;
        }
        register_skeleton(rel, &abs, sk);
    }

    if cache_dirty
        && let Some(cp) = cache_path
        && let Some(parent) = cp.parent()
        && fs::create_dir_all(parent).is_ok()
    {
        let updated = AstDiskCache {
            version: AST_DISK_CACHE_VERSION,
            entries: next_entries,
        };
        if let Ok(serialized) = serde_json::to_string(&updated) {
            let _ = fs::write(cp, serialized);
        }
    }

    let total_files = files.len();
    let cold_graph = Arc::new(ImportGraph {
        files,
        skeletons,
        edges,
        reverse,
        cache_hits,
        parsed_files,
    });

    // Store a warm `Arc<ImportGraph>` (`cache_hits = files.len()`, `parsed_files = 0`) so all
    // subsequent warm RAM hits return `Arc::clone` with zero heap clones and accurate metrics.
    let cached_arc = if parsed_files == 0 && cache_hits == total_files {
        Arc::clone(&cold_graph)
    } else {
        let mut warm = (*cold_graph).clone();
        warm.cache_hits = warm.files.len();
        warm.parsed_files = 0;
        Arc::new(warm)
    };

    if let Ok(mut guard) = ram_graph_store().lock() {
        // True LRU eviction bounded to `RAM_GRAPH_LRU_CAP` distinct repositories
        if guard.len() >= RAM_GRAPH_LRU_CAP
            && !guard.contains_key(&repo_key)
            && let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.cached_at)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
        guard.insert(
            repo_key,
            RamCachedGraph {
                cached_at: Instant::now(),
                stamps: current_stamps,
                graph: cached_arc,
            },
        );
    }

    cold_graph
}

/// Checks `'use client'` -> `'server-only'` architectural boundary violations on an ImportGraph.
pub fn detect_boundary_violations(
    graph: &ImportGraph,
    filter_files: Option<&[String]>,
) -> Vec<String> {
    let mut violations = Vec::new();
    let check_set: Option<HashSet<&str>> =
        filter_files.map(|list| list.iter().map(String::as_str).collect());

    for (file, targets) in &graph.edges {
        if let Some(ref set) = check_set
            && !set.contains(file.as_str())
        {
            continue;
        }
        let Some(src_sk) = graph.skeletons.get(file) else {
            continue;
        };
        if src_sk.directive.as_deref() != Some("use client") {
            continue;
        }
        for target in targets {
            if let Some(dst_sk) = graph.skeletons.get(target)
                && dst_sk.directive.as_deref() == Some("server-only")
            {
                violations.push(format!(
                    "Client module '{file}' ('use client') imports server-only module '{target}'"
                ));
            }
        }
    }
    violations.sort();
    violations
}

pub fn collect_transitive_tests(graph: &ImportGraph, seed_rel: &str) -> (Vec<String>, Vec<String>) {
    let all_direct: Vec<String> = graph
        .reverse
        .get(seed_rel)
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();

    let direct_tests: Vec<String> = all_direct
        .iter()
        .filter(|c| is_test_rel(c))
        .cloned()
        .collect();

    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut transitive_tests: BTreeSet<String> = BTreeSet::new();

    visited.insert(seed_rel.to_string());
    for caller in &all_direct {
        queue.push_back(caller.clone());
    }

    while let Some(cur) = queue.pop_front() {
        if !visited.insert(cur.clone()) {
            continue;
        }
        if is_test_rel(&cur) {
            transitive_tests.insert(cur.clone());
        }
        if let Some(next_callers) = graph.reverse.get(&cur) {
            for next in next_callers {
                if !visited.contains(next) {
                    queue.push_back(next.clone());
                }
            }
        }
    }

    (direct_tests, transitive_tests.into_iter().collect())
}

fn contains_word(line: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut search_from = 0;
    while let Some(rel_idx) = line[search_from..].find(needle) {
        let start = search_from + rel_idx;
        let end = start + needle.len();
        let before_ok = line[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '$');
        let after_ok = line[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '$');
        if before_ok && after_ok {
            return true;
        }
        search_from = end;
    }
    false
}

pub fn analyze_impact_cached(
    repo: &Path,
    query: &str,
    cache_dir: Option<&Path>,
) -> Result<ImpactOutput> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(ExoError::InvalidInput(
            "analyze_impact requires a file path or symbol name".to_string(),
        ));
    }

    let maybe_abs = resolve_target_path(repo, trimmed);
    if is_sensitive_path(&maybe_abs) {
        return Err(ExoError::PrivacyBlocked(format!(
            "Refusing to analyze sensitive path: {trimmed}"
        )));
    }

    let graph = build_import_graph_cached(repo, cache_dir);

    if maybe_abs.is_file() {
        let rel = maybe_abs
            .strip_prefix(repo)
            .map(normalize_rel_path)
            .unwrap_or_else(|_| normalize_rel_path(&maybe_abs));

        let imports: Vec<String> = graph
            .edges
            .get(&rel)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();

        let direct_callers: Vec<String> = graph
            .reverse
            .get(&rel)
            .map(|s| s.iter().filter(|c| !is_test_rel(c)).cloned().collect())
            .unwrap_or_default();

        let (direct_tests, transitive_tests) = collect_transitive_tests(&graph, &rel);
        let boundary_warnings =
            detect_boundary_violations(&graph, Some(std::slice::from_ref(&rel)));

        return Ok(ImpactOutput::File {
            target: rel,
            imports,
            direct_callers,
            direct_tests,
            transitive_tests,
            boundary_warnings,
            cache_hits: graph.cache_hits,
            parsed_files: graph.parsed_files,
        });
    }

    // Fast path: check cached AST symbol definitions first, then lexical occurrences
    let mut source_hits = Vec::new();
    let mut suggested_tests = BTreeSet::new();
    let mut match_files = 0usize;

    for abs in &graph.files {
        let Ok(rel_path) = abs.strip_prefix(repo) else {
            continue;
        };
        let rel = normalize_rel_path(rel_path);
        let Ok(content) = fs::read_to_string(abs) else {
            continue;
        };
        let mut count = 0usize;
        let mut samples = Vec::new();

        for (idx, line) in content.lines().enumerate() {
            if contains_word(line, trimmed) {
                count += 1;
                if samples.len() < 4 {
                    let snippet: String = line.trim().chars().take(120).collect();
                    samples.push(LineSample {
                        line: idx + 1,
                        text: snippet,
                    });
                }
            }
        }

        if count > 0 {
            match_files += 1;
            if is_test_rel(&rel) {
                suggested_tests.insert(rel);
            } else {
                let (_, trans) = collect_transitive_tests(&graph, &rel);
                for t in trans {
                    suggested_tests.insert(t);
                }
                if source_hits.len() < 25 {
                    source_hits.push(SymbolFileHit {
                        file: rel,
                        count,
                        sample: samples,
                    });
                }
            }
        }
    }

    Ok(ImpactOutput::Symbol {
        symbol: trimmed.to_string(),
        match_files,
        source_hits,
        suggested_tests: suggested_tests.into_iter().collect(),
        cache_hits: graph.cache_hits,
        parsed_files: graph.parsed_files,
    })
}

pub fn analyze_impact(repo: &Path, query: &str) -> Result<ImpactOutput> {
    analyze_impact_cached(repo, query, None)
}

/// `tca_code_localize` ($k$-hop Ego-Graph localization inspired by `RepoGraph` + `LocAgent`).
/// Given a symbol name, partial file path, or identifier, returns exact AST symbol line spans,
/// $k$-hop upstream/downstream ego neighborhood, and affected test suites in milliseconds.
pub fn localize_code_ego_graph(
    repo: &Path,
    query: &str,
    hops: usize,
    cache_dir: Option<&Path>,
) -> Result<LocalizeReport> {
    let q = query.trim();
    if q.is_empty() {
        return Err(ExoError::InvalidInput(
            "tca_code_localize requires a non-empty symbol or file query".to_string(),
        ));
    }
    let k = hops.clamp(1, 3);
    let maybe_abs = resolve_target_path(repo, q);
    if is_sensitive_path(&maybe_abs) {
        return Err(ExoError::PrivacyBlocked(format!(
            "Refusing to localize sensitive path: {q}"
        )));
    }

    let graph = build_import_graph_cached(repo, cache_dir);
    let mut seed_set: BTreeSet<String> = BTreeSet::new();
    let mut definitions: Vec<LocalizedDefinition> = Vec::new();
    let q_lower = q.to_ascii_lowercase();

    let looks_like_path = q.contains('/') || q.contains('\\') || q.contains('.');
    if looks_like_path
        && maybe_abs.is_file()
        && let Ok(rel_p) = maybe_abs.strip_prefix(repo)
    {
        let rel = normalize_rel_path(rel_p);
        seed_set.insert(rel.clone());
        if let Some(sk) = graph.skeletons.get(&rel) {
            for sym in sk.symbols.iter().take(18) {
                definitions.push(LocalizedDefinition {
                    file: rel.clone(),
                    directive: sk.directive.clone(),
                    symbol: sym.clone(),
                });
            }
        }
    } else {
        // 1. Exact or substring AST symbol definitions from cached skeletons (0 disk reads!)
        for (rel, sk) in &graph.skeletons {
            if is_test_rel(rel) {
                continue;
            }
            let file_matches = rel.to_ascii_lowercase().contains(&q_lower);
            for sym in &sk.symbols {
                let exact = sym.name == q;
                let partial = sym.name.to_ascii_lowercase().contains(&q_lower);
                if exact || partial {
                    seed_set.insert(rel.clone());
                    if definitions.len() < 24 {
                        definitions.push(LocalizedDefinition {
                            file: rel.clone(),
                            directive: sk.directive.clone(),
                            symbol: sym.clone(),
                        });
                    }
                }
            }
            if file_matches && seed_set.len() < 12 {
                seed_set.insert(rel.clone());
            }
        }
        // Sort exact symbol matches first
        definitions.sort_by(|a, b| {
            let a_exact = a.symbol.name == q;
            let b_exact = b.symbol.name == q;
            b_exact
                .cmp(&a_exact)
                .then_with(|| b.symbol.exported.cmp(&a.symbol.exported))
                .then_with(|| a.file.cmp(&b.file))
        });
        definitions.truncate(16);
    }

    let seed_files: Vec<String> = seed_set.iter().take(8).cloned().collect();
    let mut visited: HashSet<String> = seed_files.iter().cloned().collect();
    let mut queue: VecDeque<(String, usize, &'static str)> = VecDeque::new();

    for seed in &seed_files {
        if let Some(outs) = graph.edges.get(seed) {
            for dep in outs {
                if !is_test_rel(dep) && visited.insert(dep.clone()) {
                    queue.push_back((dep.clone(), 1, "imports"));
                }
            }
        }
        if let Some(ins) = graph.reverse.get(seed) {
            for caller in ins {
                if !is_test_rel(caller) && visited.insert(caller.clone()) {
                    queue.push_back((caller.clone(), 1, "called-by"));
                }
            }
        }
    }

    let mut ego_nodes = Vec::new();
    while let Some((node, hop, rel_kind)) = queue.pop_front() {
        if ego_nodes.len() >= 24 {
            break;
        }
        let (directive, key_exports) = if let Some(sk) = graph.skeletons.get(&node) {
            let exps = sk
                .symbols
                .iter()
                .filter(|s| s.exported)
                .take(6)
                .map(|s| format!("{}:{}@{}-{}", s.kind, s.name, s.start_line, s.end_line))
                .collect();
            (sk.directive.clone(), exps)
        } else {
            (None, Vec::new())
        };

        ego_nodes.push(EgoHopNode {
            file: node.clone(),
            hop,
            relation: rel_kind,
            directive,
            key_exports,
        });

        if hop < k {
            if rel_kind == "imports"
                && let Some(outs) = graph.edges.get(&node)
            {
                for dep in outs {
                    if !is_test_rel(dep) && visited.insert(dep.clone()) {
                        queue.push_back((dep.clone(), hop + 1, "imports"));
                    }
                }
            } else if rel_kind == "called-by"
                && let Some(ins) = graph.reverse.get(&node)
            {
                for caller in ins {
                    if !is_test_rel(caller) && visited.insert(caller.clone()) {
                        queue.push_back((caller.clone(), hop + 1, "called-by"));
                    }
                }
            }
        }
    }

    let mut affected_tests = BTreeSet::new();
    for seed in &seed_files {
        let (_, trans) = collect_transitive_tests(&graph, seed);
        for t in trans {
            affected_tests.insert(t);
        }
    }

    let boundary_warnings = detect_boundary_violations(&graph, Some(&seed_files));

    Ok(LocalizeReport {
        query: q.to_string(),
        hops: k,
        seed_files,
        definitions,
        ego_nodes,
        affected_tests: affected_tests.into_iter().take(15).collect(),
        boundary_warnings,
        cache_hits: graph.cache_hits,
        parsed_files: graph.parsed_files,
    })
}

pub fn build_pagerank_repomap_cached(
    repo: &Path,
    scope_dir: &str,
    top_n: usize,
    cache_dir: Option<&Path>,
) -> PageRankMap {
    let graph = build_import_graph_cached(repo, cache_dir);
    let prefix = scope_dir
        .trim()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();

    let nodes: Vec<String> = graph
        .edges
        .keys()
        .filter(|f| (prefix.is_empty() || f.starts_with(&prefix)) && !is_test_rel(f))
        .cloned()
        .collect();

    let n = nodes.len().max(1);
    let init = 1.0 / (n as f64);
    let mut scores: HashMap<String, f64> = nodes.iter().map(|k| (k.clone(), init)).collect();
    let damping = 0.85_f64;

    for _ in 0..15 {
        let mut next: HashMap<String, f64> = HashMap::with_capacity(nodes.len());
        for node in &nodes {
            let mut sum = 0.0_f64;
            if let Some(callers) = graph.reverse.get(node) {
                for caller in callers {
                    let out_deg = graph.edges.get(caller).map(|s| s.len()).unwrap_or(1).max(1);
                    let caller_score = scores.get(caller).copied().unwrap_or(init);
                    sum += caller_score / (out_deg as f64);
                }
            }
            next.insert(node.clone(), (1.0 - damping) / (n as f64) + damping * sum);
        }
        scores = next;
    }

    let mut ranked: Vec<RepoHub> = nodes
        .into_iter()
        .map(|file| {
            let rank_raw = scores.get(&file).copied().unwrap_or(0.0) * 1000.0;
            let in_degree = graph.reverse.get(&file).map(|s| s.len()).unwrap_or(0);
            let out_degree = graph.edges.get(&file).map(|s| s.len()).unwrap_or(0);
            RepoHub {
                file,
                rank: (rank_raw * 100.0).round() / 100.0,
                in_degree,
                out_degree,
            }
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.rank
            .total_cmp(&a.rank)
            .then_with(|| b.in_degree.cmp(&a.in_degree))
            .then_with(|| a.file.cmp(&b.file))
    });
    ranked.truncate(top_n.clamp(1, 100));

    PageRankMap {
        scope: if prefix.is_empty() {
            ".".to_string()
        } else {
            prefix
        },
        total_nodes: scores.len(),
        cache_hits: graph.cache_hits,
        parsed_files: graph.parsed_files,
        top_hubs: ranked,
    }
}

pub fn build_pagerank_repomap(repo: &Path, scope_dir: &str, top_n: usize) -> PageRankMap {
    build_pagerank_repomap_cached(repo, scope_dir, top_n, None)
}
