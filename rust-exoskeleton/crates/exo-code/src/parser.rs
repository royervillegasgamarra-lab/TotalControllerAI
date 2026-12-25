use std::fs;
use std::path::{Path, PathBuf};

use exo_core::config::normalize_rel_path;
use exo_core::privacy::is_sensitive_path;
use exo_core::{ExoError, Result};
use ignore::WalkBuilder;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    ClassElement, Declaration, ExportDefaultDeclarationKind, Statement, TSSignature,
};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use serde::{Deserialize, Serialize};

pub const SKIP_DIR_NAMES: &[&str] = &[
    "node_modules",
    ".next",
    ".git",
    "target",
    "dist",
    "build",
    "coverage",
    "review-output",
    "__pycache__",
    ".venv",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".hypothesis",
    "checkpoints",
    "captures",
    ".turbo",
    ".vercel",
    ".nuxt",
    ".output",
    "out",
    "vendor",
    ".gradle",
    ".idea",
    ".vscode",
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyntaxValidation {
    pub valid: bool,
    pub error_count: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSymbol {
    pub kind: String,
    pub name: String,
    pub exported: bool,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

impl FileSymbol {
    /// `function parse 12-40 (raw: &str) -> Value`; `-` marks what is private.
    pub fn brief(&self) -> String {
        let private = if self.exported { "" } else { "-" };
        let signature = self.signature.as_deref().unwrap_or("");
        format!(
            "{private}{} {} {}-{} {signature}",
            self.kind, self.name, self.start_line, self.end_line
        )
        .trim_end()
        .to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSkeleton {
    pub file: String,
    pub total_lines: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directive: Option<String>,
    pub syntax_valid: bool,
    pub imports: Vec<String>,
    pub symbols: Vec<FileSymbol>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryFileSummary {
    pub file: String,
    pub lines: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directive: Option<String>,
    pub exports: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryMap {
    pub directory: String,
    pub file_count: usize,
    pub files: Vec<DirectoryFileSummary>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum MapOutput {
    File(FileSkeleton),
    Directory(DirectoryMap),
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeEntry {
    pub path: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryTreeReport {
    pub root: String,
    pub max_depth: usize,
    pub total_returned: usize,
    pub truncated: bool,
    pub entries: Vec<TreeEntry>,
}

struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    fn new(source: &str) -> Self {
        let mut starts = vec![0];
        for (idx, byte) in source.bytes().enumerate() {
            if byte == b'\n' {
                starts.push(idx + 1);
            }
        }
        Self { starts }
    }

    fn line_of(&self, offset: u32) -> usize {
        let pos = offset as usize;
        match self.starts.binary_search(&pos) {
            Ok(i) => i + 1,
            Err(i) => i.max(1),
        }
    }
}

fn compact_slice(source: &str, span: Span, max_len: usize) -> Option<String> {
    let start = span.start as usize;
    let end = span.end as usize;
    if start >= end || end > source.len() {
        return None;
    }
    if !source.is_char_boundary(start) || !source.is_char_boundary(end) {
        return None;
    }
    let slice = &source[start..end];
    let compact: String = slice.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return None;
    }
    if compact.len() <= max_len {
        Some(compact)
    } else {
        let mut cut = max_len.saturating_sub(1);
        while cut > 0 && !compact.is_char_boundary(cut) {
            cut -= 1;
        }
        Some(format!("{}…", &compact[..cut]))
    }
}

pub fn is_supported_js_ts(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs")
    )
}

pub fn is_supported_python(path: &Path) -> bool {
    matches!(path.extension().and_then(|e| e.to_str()), Some("py"))
}

pub fn is_supported_rust(path: &Path) -> bool {
    matches!(path.extension().and_then(|e| e.to_str()), Some("rs"))
}

pub fn is_supported_json(path: &Path) -> bool {
    matches!(path.extension().and_then(|e| e.to_str()), Some("json"))
}

pub fn is_supported_code_file(path: &Path) -> bool {
    is_supported_js_ts(path) || is_supported_python(path) || is_supported_rust(path)
}

pub fn validate_json_syntax(source: &str) -> SyntaxValidation {
    match serde_json::from_str::<serde_json::Value>(source) {
        Ok(_) => SyntaxValidation {
            valid: true,
            error_count: 0,
            errors: Vec::new(),
        },
        Err(err) => SyntaxValidation {
            valid: false,
            error_count: 1,
            errors: vec![format!("JSON syntax error: {err}")],
        },
    }
}

/// Rust syntax errors with their line. The lexical pass explains unbalanced delimiters better;
/// the parser finds the rest.
pub fn validate_rust_syntax(source: &str) -> SyntaxValidation {
    let lexical = validate_rust_delimiters(source);
    if !lexical.valid {
        return lexical;
    }
    let error = syn::parse_file(source).err().map(|e| {
        let at = e.span().start();
        format!("{e} at line {}:{}", at.line, at.column + 1)
    });
    // The parser keeps every text it has seen on this thread until told otherwise.
    proc_macro2::extra::invalidate_current_thread_spans();
    SyntaxValidation {
        valid: error.is_none(),
        error_count: usize::from(error.is_some()),
        errors: error.into_iter().collect(),
    }
}

/// Fast lexical Rust syntax validator (<1 ms): verifies string/raw-string/block-comment termination
/// and balanced `{}`, `()`, `[]` delimiters while ignoring comments, strings, and char literals.
fn validate_rust_delimiters(source: &str) -> SyntaxValidation {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut stack: Vec<(u8, usize)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut block_comment_depth = 0usize;

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }

        if block_comment_depth > 0 {
            if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                block_comment_depth += 1;
                i += 2;
            } else if b == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                block_comment_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        // Line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment start
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            block_comment_depth = 1;
            i += 2;
            continue;
        }

        // Raw string literal: r"...", r#"..."#, br#"..."#
        let raw_start = if b == b'r' {
            Some(i + 1)
        } else if b == b'b' && i + 1 < len && bytes[i + 1] == b'r' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_start {
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                let start_line = line;
                j += 1;
                let mut closed = false;
                while j < len {
                    if bytes[j] == b'\n' {
                        line += 1;
                    }
                    if bytes[j] == b'"' {
                        let mut h = 0usize;
                        while h < hashes && j + 1 + h < len && bytes[j + 1 + h] == b'#' {
                            h += 1;
                        }
                        if h == hashes {
                            j += 1 + hashes;
                            closed = true;
                            break;
                        }
                    }
                    j += 1;
                }
                if !closed {
                    errors.push(format!("Unclosed raw string starting at line {start_line}"));
                }
                i = j;
                continue;
            }
        }

        // Regular string literal `"..."`
        if b == b'"' {
            let start_line = line;
            i += 1;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'\n' {
                    line += 1;
                }
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                errors.push(format!(
                    "Unclosed string literal starting at line {start_line}"
                ));
            }
            continue;
        }

        // Char literal vs lifetime (`'a` vs `'x'` vs `'\n'` vs `'\x7f'` vs `'\u{1234}'`)
        if b == b'\'' {
            if i + 1 < len && bytes[i + 1] == b'\\' {
                let mut j = i + 2;
                while j < len && bytes[j] != b'\'' && bytes[j] != b'\n' && j - i <= 12 {
                    j += 1;
                }
                if j < len && bytes[j] == b'\'' {
                    i = j + 1;
                    continue;
                }
            } else if i + 2 < len && bytes[i + 2] == b'\'' && bytes[i + 1] != b'\n' {
                i += 3;
                continue;
            } else if i + 1 < len
                && bytes[i + 1] >= 0x80
                && let Some(ch) = source[i + 1..].chars().next()
            {
                let next_pos = i + 1 + ch.len_utf8();
                if next_pos < len && bytes[next_pos] == b'\'' {
                    i = next_pos + 1;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        match b {
            b'{' | b'(' | b'[' => stack.push((b, line)),
            b'}' | b')' | b']' => {
                let expected = match b {
                    b'}' => b'{',
                    b')' => b'(',
                    _ => b'[',
                };
                match stack.pop() {
                    Some((open, _)) if open == expected => {}
                    Some((open, open_line)) => {
                        errors.push(format!(
                            "Mismatched delimiter '{}' at line {line} (expected closing for '{}' from line {open_line})",
                            b as char, open as char
                        ));
                    }
                    None => {
                        errors.push(format!(
                            "Unexpected closing delimiter '{}' at line {line}",
                            b as char
                        ));
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }

    if block_comment_depth > 0 {
        errors.push("Unclosed block comment /* ... */".to_string());
    }
    for (open, open_line) in stack.into_iter().take(6) {
        errors.push(format!(
            "Unclosed delimiter '{}' opened at line {open_line}",
            open as char
        ));
    }

    let error_count = errors.len();
    SyntaxValidation {
        valid: error_count == 0,
        error_count,
        errors: errors.into_iter().take(12).collect(),
    }
}

fn resolve_source_type(path: &Path) -> SourceType {
    SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts())
}

pub fn validate_js_ts_syntax(path: &Path, source: &str) -> SyntaxValidation {
    if !is_supported_js_ts(path) {
        return SyntaxValidation {
            valid: true,
            error_count: 0,
            errors: Vec::new(),
        };
    }
    let allocator = Allocator::default();
    let source_type = resolve_source_type(path);
    let parsed = Parser::new(&allocator, source, source_type).parse();
    let errors: Vec<String> = parsed
        .diagnostics
        .iter()
        .take(12)
        .map(|d| d.to_string())
        .collect();
    SyntaxValidation {
        valid: parsed.diagnostics.is_empty(),
        error_count: parsed.diagnostics.len(),
        errors,
    }
}

fn extract_declaration_symbols(
    decl: &Declaration<'_>,
    exported: bool,
    source: &str,
    lines: &LineIndex,
    out: &mut Vec<FileSymbol>,
) {
    match decl {
        Declaration::FunctionDeclaration(func) => {
            let name = func
                .id
                .as_ref()
                .map(|id| id.name.as_str().to_string())
                .unwrap_or_else(|| "default".to_string());
            let params =
                compact_slice(source, func.params.span, 100).unwrap_or_else(|| "()".to_string());
            let ret = func
                .return_type
                .as_ref()
                .and_then(|r| compact_slice(source, r.span, 50))
                .unwrap_or_default();
            out.push(FileSymbol {
                kind: "function".to_string(),
                name,
                exported,
                start_line: lines.line_of(func.span.start),
                end_line: lines.line_of(func.span.end),
                signature: Some(format!("{params}{ret}")),
            });
        }
        Declaration::ClassDeclaration(cls) => {
            let name = cls
                .id
                .as_ref()
                .map(|id| id.name.as_str().to_string())
                .unwrap_or_else(|| "default".to_string());
            let methods: Vec<String> = cls
                .body
                .body
                .iter()
                .filter_map(|el| match el {
                    ClassElement::MethodDefinition(m) => {
                        m.key.static_name().map(|s| s.display().to_string())
                    }
                    _ => None,
                })
                .take(12)
                .collect();
            let sig = (!methods.is_empty()).then(|| format!("methods: [{}]", methods.join(", ")));
            out.push(FileSymbol {
                kind: "class".to_string(),
                name,
                exported,
                start_line: lines.line_of(cls.span.start),
                end_line: lines.line_of(cls.span.end),
                signature: sig,
            });
            out.extend(cls.body.body.iter().filter_map(|el| {
                let ClassElement::MethodDefinition(m) = el else {
                    return None;
                };
                let name = m.key.static_name()?.display().to_string();
                Some(FileSymbol {
                    kind: "method".to_string(),
                    exported: exported && !name.starts_with('#'),
                    name,
                    start_line: lines.line_of(m.span.start),
                    end_line: lines.line_of(m.span.end),
                    signature: None,
                })
            }));
        }
        Declaration::TSInterfaceDeclaration(iface) => {
            let fields: Vec<String> = iface
                .body
                .body
                .iter()
                .filter_map(|sig| match sig {
                    TSSignature::TSPropertySignature(p) => {
                        p.key.static_name().map(|s| s.display().to_string())
                    }
                    TSSignature::TSMethodSignature(m) => {
                        m.key.static_name().map(|s| s.display().to_string())
                    }
                    _ => None,
                })
                .take(14)
                .collect();
            let sig = (!fields.is_empty()).then(|| format!("{{ {} }}", fields.join(", ")));
            out.push(FileSymbol {
                kind: "interface".to_string(),
                name: iface.id.name.as_str().to_string(),
                exported,
                start_line: lines.line_of(iface.span.start),
                end_line: lines.line_of(iface.span.end),
                signature: sig,
            });
        }
        Declaration::TSTypeAliasDeclaration(alias) => {
            let sig = compact_slice(source, alias.type_annotation.span(), 90);
            out.push(FileSymbol {
                kind: "type".to_string(),
                name: alias.id.name.as_str().to_string(),
                exported,
                start_line: lines.line_of(alias.span.start),
                end_line: lines.line_of(alias.span.end),
                signature: sig,
            });
        }
        Declaration::TSEnumDeclaration(en) => {
            out.push(FileSymbol {
                kind: "enum".to_string(),
                name: en.id.name.as_str().to_string(),
                exported,
                start_line: lines.line_of(en.span.start),
                end_line: lines.line_of(en.span.end),
                signature: None,
            });
        }
        Declaration::VariableDeclaration(var) if exported => {
            for declarator in &var.declarations {
                let name = compact_slice(source, declarator.id.span(), 60)
                    .unwrap_or_else(|| "binding".to_string());
                let clean_name = name
                    .split(':')
                    .next()
                    .map(str::trim)
                    .unwrap_or("binding")
                    .to_string();
                let sig = declarator
                    .type_annotation
                    .as_ref()
                    .and_then(|t| compact_slice(source, t.span, 80));
                out.push(FileSymbol {
                    kind: var.kind.as_str().to_string(),
                    name: clean_name,
                    exported: true,
                    start_line: lines.line_of(var.span.start),
                    end_line: lines.line_of(var.span.end),
                    signature: sig,
                });
            }
        }
        _ => {}
    }
}

fn extract_python_skeleton(rel_file: String, source: &str) -> FileSkeleton {
    let lines_vec: Vec<&str> = source.lines().collect();
    let total_lines = lines_vec.len().max(1);
    let mut imports = Vec::new();
    let mut symbols: Vec<FileSymbol> = Vec::new();

    for (idx, raw) in lines_vec.iter().enumerate() {
        let trimmed = raw.trim();
        let indent = raw.len() - raw.trim_start().len();
        if let Some(rest) = trimmed.strip_prefix("from ") {
            if let Some((module, _)) = rest.split_once(" import ") {
                let m = module.trim();
                if !m.is_empty() {
                    imports.push(m.to_string());
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("import ") {
            for part in rest.split(',') {
                let m = part.split_whitespace().next().unwrap_or("").trim();
                if !m.is_empty() {
                    imports.push(m.to_string());
                }
            }
        } else {
            let (kind, rest) = if let Some(r) = trimmed.strip_prefix("async def ") {
                ("async-function", r)
            } else if let Some(r) = trimmed.strip_prefix("def ") {
                ("function", r)
            } else if let Some(r) = trimmed.strip_prefix("class ") {
                ("class", r)
            } else {
                continue;
            };
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if name.is_empty() {
                continue;
            }
            // Nested only as a member of a class: functions inside functions are details.
            let parent = symbols
                .iter()
                .filter(|s| s.start_line <= idx && idx < s.end_line)
                .max_by_key(|s| s.start_line);
            let exported = match parent {
                Some(p) if p.kind == "class" => p.exported && !name.starts_with('_'),
                None if indent == 0 => !name.starts_with('_'),
                _ => continue,
            };
            let sig_raw = rest.trim_end_matches(':');
            let sig: String = sig_raw[name.len()..].chars().take(100).collect();

            // The block goes on while the lines are deeper than its first one.
            let mut end_line = idx + 1;
            for (next_idx, next_raw) in lines_vec.iter().enumerate().skip(idx + 1) {
                let nt = next_raw.trim();
                if nt.is_empty() || nt.starts_with('#') {
                    continue;
                }
                let next_indent = next_raw.len() - next_raw.trim_start().len();
                if next_indent <= indent && !nt.starts_with(')') && !nt.starts_with(']') {
                    break;
                }
                end_line = next_idx + 1;
            }

            symbols.push(FileSymbol {
                kind: kind.to_string(),
                exported,
                name,
                start_line: idx + 1,
                end_line,
                signature: (!sig.trim().is_empty()).then(|| sig.trim().to_string()),
            });
        }
    }

    FileSkeleton {
        file: rel_file,
        total_lines,
        directive: None,
        syntax_valid: true,
        imports,
        symbols,
    }
}

/// Computes per-line `(open_braces, close_braces, has_top_level_semicolon)` for Rust code
/// while accurately ignoring comments, string literals, raw strings, and char literals.
fn scan_rust_line_braces(source: &str) -> Vec<(i32, i32, bool)> {
    let mut stats = Vec::new();
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut opens = 0i32;
    let mut closes = 0i32;
    let mut has_semi = false;
    let mut block_comment_depth = 0usize;

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            stats.push((opens, closes, has_semi));
            opens = 0;
            closes = 0;
            has_semi = false;
            i += 1;
            continue;
        }

        if block_comment_depth > 0 {
            if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                block_comment_depth += 1;
                i += 2;
            } else if b == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                block_comment_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            block_comment_depth = 1;
            i += 2;
            continue;
        }

        // Raw string literal
        let raw_start = if b == b'r' {
            Some(i + 1)
        } else if b == b'b' && i + 1 < len && bytes[i + 1] == b'r' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_start {
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                j += 1;
                while j < len {
                    if bytes[j] == b'\n' {
                        stats.push((opens, closes, has_semi));
                        opens = 0;
                        closes = 0;
                        has_semi = false;
                    }
                    if bytes[j] == b'"' {
                        let mut h = 0usize;
                        while h < hashes && j + 1 + h < len && bytes[j + 1 + h] == b'#' {
                            h += 1;
                        }
                        if h == hashes {
                            j += 1 + hashes;
                            break;
                        }
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
        }

        if b == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\n' {
                    stats.push((opens, closes, has_semi));
                    opens = 0;
                    closes = 0;
                    has_semi = false;
                }
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        if b == b'\'' {
            if i + 1 < len && bytes[i + 1] == b'\\' {
                let mut j = i + 2;
                while j < len && bytes[j] != b'\'' && bytes[j] != b'\n' && j - i <= 12 {
                    j += 1;
                }
                if j < len && bytes[j] == b'\'' {
                    i = j + 1;
                    continue;
                }
            } else if i + 2 < len && bytes[i + 2] == b'\'' && bytes[i + 1] != b'\n' {
                i += 3;
                continue;
            } else if i + 1 < len
                && bytes[i + 1] >= 0x80
                && let Some(ch) = source[i + 1..].chars().next()
            {
                let next_pos = i + 1 + ch.len_utf8();
                if next_pos < len && bytes[next_pos] == b'\'' {
                    i = next_pos + 1;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        match b {
            b'{' => opens += 1,
            b'}' => closes += 1,
            b';' => has_semi = true,
            _ => {}
        }
        i += 1;
    }
    stats.push((opens, closes, has_semi));
    stats
}

fn find_rust_item_end_line(start_idx: usize, brace_stats: &[(i32, i32, bool)]) -> usize {
    let mut depth = 0i32;
    let mut saw_open = false;
    for (idx, &(opens, closes, has_semi)) in brace_stats.iter().enumerate().skip(start_idx) {
        if opens > 0 {
            saw_open = true;
        }
        depth += opens - closes;
        if saw_open && depth <= 0 {
            return idx + 1;
        }
        if !saw_open && has_semi {
            return idx + 1;
        }
    }
    start_idx + 1
}

/// `a::{b, c::{d, e as f}}` as `a::b`, `a::c::d` and `a::c::e`.
fn expand_use(tree: &str, out: &mut Vec<String>) {
    let tree = tree.trim();
    let Some((prefix, rest)) = tree.split_once('{') else {
        let path = tree.split(" as ").next().unwrap_or_default().trim();
        if !path.is_empty() {
            out.push(path.to_string());
        }
        return;
    };
    let inside = rest.rfind('}').map_or(rest, |end| &rest[..end]);
    let (mut depth, mut from) = (0, 0);
    let parts = inside
        .char_indices()
        .chain([(inside.len(), ',')])
        .filter_map(|(at, c)| {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                ',' if depth == 0 => {
                    let part = inside[from..at].trim();
                    from = (at + 1).min(inside.len());
                    return Some(part);
                }
                _ => {}
            }
            None
        });
    for part in parts.filter(|p| !p.is_empty()) {
        expand_use(&format!("{}{part}", prefix.trim()), out);
    }
}

fn strip_rust_visibility(trimmed: &str) -> (bool, &str) {
    if let Some(rest) = trimmed.strip_prefix("pub(")
        && let Some((_, after)) = rest.split_once(')')
    {
        return (true, after.trim_start());
    }
    if let Some(rest) = trimmed.strip_prefix("pub ") {
        return (true, rest.trim_start());
    }
    (false, trimmed)
}

fn extract_rust_skeleton(rel_file: String, source: &str) -> FileSkeleton {
    let lines_vec: Vec<&str> = source.lines().collect();
    let total_lines = lines_vec.len().max(1);
    let brace_stats = scan_rust_line_braces(source);
    let syntax_valid = validate_rust_delimiters(source).valid;
    let mut imports = Vec::new();
    let mut symbols = Vec::new();

    for (idx, raw) in lines_vec.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        let (exported, body) = strip_rust_visibility(trimmed);

        if let Some(rest) = body.strip_prefix("use ") {
            // A long list goes on in the lines that follow.
            let mut whole = rest.to_string();
            for next in lines_vec.iter().skip(idx + 1).take(200) {
                if whole.contains(';') {
                    break;
                }
                whole.push_str(next.split("//").next().unwrap_or_default().trim());
            }
            let whole = whole.split(';').next().unwrap_or_default();
            expand_use(whole, &mut imports);
            continue;
        }
        if let Some(rest) = body.strip_prefix("mod ") {
            if rest.ends_with(';') {
                let m = rest.trim_end_matches(';').trim();
                if !m.is_empty() {
                    imports.push(format!("mod:{m}"));
                }
                continue;
            }
            // Inline `mod foo { ... }`
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                let end_line = find_rust_item_end_line(idx, &brace_stats);
                symbols.push(FileSymbol {
                    kind: "mod".to_string(),
                    name,
                    exported,
                    start_line: idx + 1,
                    end_line,
                    signature: None,
                });
            }
            continue;
        }

        let (kind, rest) = if let Some(r) = body
            .strip_prefix("async unsafe fn ")
            .or_else(|| body.strip_prefix("unsafe async fn "))
            .or_else(|| body.strip_prefix("const unsafe fn "))
            .or_else(|| body.strip_prefix("async fn "))
            .or_else(|| body.strip_prefix("unsafe fn "))
            .or_else(|| body.strip_prefix("const fn "))
            .or_else(|| body.strip_prefix("fn "))
        {
            ("function", r)
        } else if let Some(r) = body.strip_prefix("struct ") {
            ("struct", r)
        } else if let Some(r) = body.strip_prefix("enum ") {
            ("enum", r)
        } else if let Some(r) = body
            .strip_prefix("unsafe trait ")
            .or_else(|| body.strip_prefix("trait "))
        {
            ("trait", r)
        } else if let Some(r) = body.strip_prefix("type ") {
            ("type", r)
        } else if let Some(r) = body.strip_prefix("const ") {
            ("const", r)
        } else if let Some(r) = body.strip_prefix("static ") {
            ("static", r)
        } else if let Some(r) = body.strip_prefix("macro_rules! ") {
            ("macro", r)
        } else if let Some(r) = body
            .strip_prefix("unsafe impl")
            .or_else(|| body.strip_prefix("impl"))
            && r.starts_with(|c: char| c.is_whitespace() || c == '<')
        {
            let header = r.split('{').next().unwrap_or("").trim();
            let name = header
                .split_whitespace()
                .last()
                .unwrap_or("impl")
                .trim_end_matches('<')
                .to_string();
            let end_line = find_rust_item_end_line(idx, &brace_stats);
            let sig: String = header.chars().take(100).collect();
            symbols.push(FileSymbol {
                kind: "impl".to_string(),
                name,
                exported,
                start_line: idx + 1,
                end_line,
                signature: (!sig.is_empty()).then_some(sig),
            });
            continue;
        } else {
            continue;
        };

        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            continue;
        }
        let sig_part = rest[name.len()..].split('{').next().unwrap_or("").trim();
        let sig: String = sig_part.chars().take(100).collect();
        let end_line = find_rust_item_end_line(idx, &brace_stats);

        symbols.push(FileSymbol {
            kind: kind.to_string(),
            name,
            exported,
            start_line: idx + 1,
            end_line,
            signature: (!sig.is_empty()).then_some(sig),
        });
    }

    FileSkeleton {
        file: rel_file,
        total_lines,
        directive: None,
        syntax_valid,
        imports,
        symbols,
    }
}

/// Symbols called `name`. `Type::name` or `Type.name` only looks inside `Type`.
pub fn find_symbols<'a>(skeleton: &'a FileSkeleton, name: &str) -> Vec<&'a FileSymbol> {
    let name = name.trim();
    let (owner, member) = match name.rsplit_once("::").or_else(|| name.rsplit_once('.')) {
        Some((owner, member)) => (Some(owner), member),
        None => (None, name),
    };
    let base = |n: &'a str| n.split('<').next().unwrap_or(n).trim();
    let found: Vec<&FileSymbol> = skeleton
        .symbols
        .iter()
        .filter(|s| s.name == member)
        .filter(|s| {
            owner.is_none_or(|owner| {
                skeleton.symbols.iter().any(|o| {
                    base(&o.name) == owner
                        && o.start_line < s.start_line
                        && s.end_line <= o.end_line
                })
            })
        })
        .collect();
    // `Foo` means the type; its `impl` blocks only when nothing else has that name.
    if found.len() > 1 && found.iter().any(|s| s.kind != "impl") {
        return found.into_iter().filter(|s| s.kind != "impl").collect();
    }
    found
}

pub fn extract_file_skeleton_from_source(
    rel_file: String,
    path: &Path,
    source: &str,
) -> FileSkeleton {
    if is_supported_python(path) {
        return extract_python_skeleton(rel_file, source);
    }
    if is_supported_rust(path) {
        return extract_rust_skeleton(rel_file, source);
    }

    let total_lines = source.lines().count().max(1);
    let line_index = LineIndex::new(source);
    let allocator = Allocator::default();
    let source_type = resolve_source_type(path);
    let parsed = Parser::new(&allocator, source, source_type).parse();
    let syntax_valid = parsed.diagnostics.is_empty();

    let mut directive = parsed.program.directives.iter().find_map(|d| {
        let val = d.expression.value.as_str()?;
        if val == "use client" || val == "use server" {
            Some(val.to_string())
        } else {
            None
        }
    });

    let mut imports = Vec::new();
    let mut symbols = Vec::new();

    for stmt in &parsed.program.body {
        match stmt {
            Statement::ImportDeclaration(imp) => {
                if let Some(spec) = imp.source.value.as_str() {
                    if spec == "server-only" && directive.is_none() {
                        directive = Some("server-only".to_string());
                    }
                    imports.push(spec.to_string());
                }
            }
            Statement::ExportDeclaration(exp) => {
                extract_declaration_symbols(
                    &exp.declaration,
                    true,
                    source,
                    &line_index,
                    &mut symbols,
                );
            }
            Statement::ExportFromDeclaration(exp) => {
                if let Some(src) = exp.source.value.as_str() {
                    symbols.push(FileSymbol {
                        kind: "re-export".to_string(),
                        name: src.to_string(),
                        exported: true,
                        start_line: line_index.line_of(exp.span.start),
                        end_line: line_index.line_of(exp.span.end),
                        signature: None,
                    });
                }
            }
            Statement::ExportNamedDeclaration(exp) => {
                for spec in &exp.specifiers {
                    let name = spec.exported.name().as_str();
                    if !name.is_empty() {
                        symbols.push(FileSymbol {
                            kind: "named-export".to_string(),
                            name: name.to_string(),
                            exported: true,
                            start_line: line_index.line_of(exp.span.start),
                            end_line: line_index.line_of(exp.span.end),
                            signature: None,
                        });
                    }
                }
            }
            Statement::ExportAllDeclaration(exp) => {
                if let Some(src) = exp.source.value.as_str() {
                    symbols.push(FileSymbol {
                        kind: "re-export".to_string(),
                        name: src.to_string(),
                        exported: true,
                        start_line: line_index.line_of(exp.span.start),
                        end_line: line_index.line_of(exp.span.end),
                        signature: None,
                    });
                }
            }
            Statement::ExportDefaultDeclaration(exp) => match &exp.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(func) => {
                    let name = func
                        .id
                        .as_ref()
                        .map(|id| id.name.as_str().to_string())
                        .unwrap_or_else(|| "default".to_string());
                    symbols.push(FileSymbol {
                        kind: "default-function".to_string(),
                        name,
                        exported: true,
                        start_line: line_index.line_of(exp.span.start),
                        end_line: line_index.line_of(exp.span.end),
                        signature: None,
                    });
                }
                ExportDefaultDeclarationKind::ClassDeclaration(cls) => {
                    let name = cls
                        .id
                        .as_ref()
                        .map(|id| id.name.as_str().to_string())
                        .unwrap_or_else(|| "default".to_string());
                    symbols.push(FileSymbol {
                        kind: "default-class".to_string(),
                        name,
                        exported: true,
                        start_line: line_index.line_of(exp.span.start),
                        end_line: line_index.line_of(exp.span.end),
                        signature: None,
                    });
                }
                _ => {
                    symbols.push(FileSymbol {
                        kind: "default-export".to_string(),
                        name: "default".to_string(),
                        exported: true,
                        start_line: line_index.line_of(exp.span.start),
                        end_line: line_index.line_of(exp.span.end),
                        signature: None,
                    });
                }
            },
            Statement::FunctionDeclaration(_)
            | Statement::ClassDeclaration(_)
            | Statement::TSInterfaceDeclaration(_)
            | Statement::TSTypeAliasDeclaration(_)
            | Statement::TSEnumDeclaration(_)
            | Statement::VariableDeclaration(_) => {
                if let Some(decl) = stmt.as_declaration() {
                    extract_declaration_symbols(decl, false, source, &line_index, &mut symbols);
                }
            }
            _ => {}
        }
    }

    FileSkeleton {
        file: rel_file,
        total_lines,
        directive,
        syntax_valid,
        imports,
        symbols,
    }
}

pub fn extract_file_skeleton(repo: &Path, target: &str) -> Result<FileSkeleton> {
    let abs = resolve_target_path(repo, target);
    if is_sensitive_path(&abs) {
        return Err(ExoError::PrivacyBlocked(format!(
            "Refusing to parse sensitive file: {target}"
        )));
    }
    if !abs.is_file() {
        return Err(ExoError::NotFound(format!("File not found: {target}")));
    }
    let rel = abs
        .strip_prefix(repo)
        .map(normalize_rel_path)
        .unwrap_or_else(|_| normalize_rel_path(&abs));
    let source = fs::read_to_string(&abs)?;
    Ok(extract_file_skeleton_from_source(rel, &abs, &source))
}

pub fn walk_code_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return !SKIP_DIR_NAMES
                    .iter()
                    .any(|skip| name.eq_ignore_ascii_case(skip));
            }
            !is_sensitive_path(entry.path())
        })
        .build();

    for entry in walker.flatten() {
        let p = entry.path();
        if p.is_file() && is_supported_code_file(p) && !is_sensitive_path(p) {
            out.push(p.to_path_buf());
        }
    }
    out.sort();
    out
}

pub fn resolve_target_path(repo: &Path, target: &str) -> PathBuf {
    let p = Path::new(target);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        repo.join(p)
    }
}

pub fn map_target(repo: &Path, target: &str) -> Result<MapOutput> {
    let abs = resolve_target_path(repo, target);
    if is_sensitive_path(&abs) {
        return Err(ExoError::PrivacyBlocked(format!(
            "Refusing to map sensitive path: {target}"
        )));
    }
    if !abs.exists() {
        return Err(ExoError::NotFound(format!("Target not found: {target}")));
    }
    if abs.is_file() {
        return Ok(MapOutput::File(extract_file_skeleton(repo, target)?));
    }
    let dir_rel = abs
        .strip_prefix(repo)
        .map(normalize_rel_path)
        .unwrap_or_else(|_| normalize_rel_path(&abs));
    let files = walk_code_files(&abs);
    let mut summaries = Vec::with_capacity(files.len());
    for f in files {
        let rel = f
            .strip_prefix(repo)
            .map(normalize_rel_path)
            .unwrap_or_else(|_| normalize_rel_path(&f));
        let Ok(source) = fs::read_to_string(&f) else {
            continue;
        };
        let sk = extract_file_skeleton_from_source(rel, &f, &source);
        let exports = sk
            .symbols
            .into_iter()
            .filter(|s| s.exported)
            .map(|s| format!("{}:{}@{}-{}", s.kind, s.name, s.start_line, s.end_line))
            .collect();
        summaries.push(DirectoryFileSummary {
            file: sk.file,
            lines: sk.total_lines,
            directive: sk.directive,
            exports,
        });
    }
    Ok(MapOutput::Directory(DirectoryMap {
        directory: dir_rel,
        file_count: summaries.len(),
        files: summaries,
    }))
}

/// Lists ANY directory tree on the machine (relative to workspace OR absolute path) up to `max_depth`
/// (`1..=4`) and `max_entries` (`1..=200`), automatically skipping build caches and sensitive files.
pub fn list_directory_tree(
    repo: &Path,
    target: &str,
    max_depth: usize,
    max_entries: usize,
) -> Result<DirectoryTreeReport> {
    let abs = if target.trim().is_empty() || target.trim() == "." {
        repo.to_path_buf()
    } else {
        resolve_target_path(repo, target)
    };
    if is_sensitive_path(&abs) {
        return Err(ExoError::PrivacyBlocked(format!(
            "Refusing to list sensitive path: {target}"
        )));
    }
    if !abs.is_dir() {
        return Err(ExoError::NotFound(format!(
            "Directory not found: {}",
            abs.display()
        )));
    }

    let depth_cap = max_depth.clamp(1, 4);
    let entry_cap = max_entries.clamp(1, 200);
    let walker = WalkBuilder::new(&abs)
        .hidden(false)
        .max_depth(Some(depth_cap))
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return !SKIP_DIR_NAMES
                    .iter()
                    .any(|skip| name.eq_ignore_ascii_case(skip));
            }
            !is_sensitive_path(entry.path())
        })
        .build();

    let mut entries = Vec::new();
    let mut truncated = false;
    for item in walker.flatten() {
        let p = item.path();
        if p == abs {
            continue;
        }
        if entries.len() >= entry_cap {
            truncated = true;
            break;
        }
        let rel = p
            .strip_prefix(&abs)
            .map(normalize_rel_path)
            .unwrap_or_else(|_| normalize_rel_path(p));
        let is_dir = item.file_type().is_some_and(|ft| ft.is_dir());
        let bytes = if is_dir {
            None
        } else {
            item.metadata().ok().map(|m| m.len())
        };
        entries.push(TreeEntry {
            path: rel,
            kind: if is_dir { "dir" } else { "file" },
            bytes,
        });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));

    Ok(DirectoryTreeReport {
        root: normalize_rel_path(&abs),
        max_depth: depth_cap,
        total_returned: entries.len(),
        truncated,
        entries,
    })
}
