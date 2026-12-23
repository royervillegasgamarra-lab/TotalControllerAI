//! Bounded on-disk store for full outputs (`results/<id>.txt`).
//!
//! A reply may leave text out only when the whole of it can still be read: it is saved here,
//! without secrets, and the model gets an id to page or search through it.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::ControlPaths;
use crate::privacy::{elide_middle, redact_secrets};
use crate::{ExoError, Result};

const MAX_RESULT_BYTES: usize = 8 * 1024 * 1024;
const MAX_STORE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_RESULTS: usize = 64;
const RESULT_TTL: Duration = Duration::from_secs(24 * 3600);
/// Size of a page once escaped as JSON, so it always fits the reply budget.
const PAGE_BYTES: usize = 4_800;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultPage {
    pub result_id: String,
    pub total_bytes: usize,
    pub offset: usize,
    /// Where the next page starts; absent on the last one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    pub text: String,
}

/// Size of `text` inside a JSON string, quotes excluded.
pub fn json_len(text: &str) -> usize {
    text.chars().map(json_char_len).sum()
}

fn json_char_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

fn result_path(paths: &ControlPaths, id: &str) -> Result<PathBuf> {
    let hex = id.strip_prefix("r_").unwrap_or("");
    if hex.len() != 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ExoError::InvalidInput(format!("Invalid result id '{id}'")));
    }
    Ok(paths.results_dir().join(format!("{id}.txt")))
}

/// Saves `text` without secrets and returns its id.
pub fn store_result(paths: &ControlPaths, text: &str) -> Result<String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let (clean, _) = elide_middle(&redact_secrets(text), MAX_RESULT_BYTES);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut hash = Sha256::new();
    hash.update(clean.as_bytes());
    hash.update(now.to_le_bytes());
    hash.update(std::process::id().to_le_bytes());
    hash.update(SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let id = format!("r_{}", &format!("{:x}", hash.finalize())[..16]);
    fs::create_dir_all(paths.results_dir())?;
    let path = result_path(paths, &id)?;
    fs::write(&path, clean)?;
    prune(paths, &path);
    Ok(id)
}

/// The whole text of a stored result.
pub fn load_result(paths: &ControlPaths, id: &str) -> Result<String> {
    fs::read_to_string(result_path(paths, id.trim())?).map_err(|_| {
        ExoError::NotFound(format!(
            "'{id}' does not exist or has expired (24 h, last {MAX_RESULTS})"
        ))
    })
}

/// Drops expired results and the oldest ones beyond the caps, never the one just written.
fn prune(paths: &ControlPaths, newest: &PathBuf) {
    let Ok(dir) = fs::read_dir(paths.results_dir()) else {
        return;
    };
    let mut found: Vec<(SystemTime, u64, PathBuf)> = dir
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("r_") && e.path() != *newest)
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), e.path()))
        })
        .collect();
    found.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let mut bytes = fs::metadata(newest).map_or(0, |m| m.len());
    for (i, (modified, len, path)) in found.into_iter().enumerate() {
        bytes += len;
        let expired = modified.elapsed().is_ok_and(|age| age > RESULT_TTL);
        if expired || i + 1 >= MAX_RESULTS || bytes > MAX_STORE_BYTES {
            let _ = fs::remove_file(path);
        }
    }
}

/// Reads a stored result from byte `offset`. With `query`, only the lines that contain it
/// (ignoring case), each with its line number.
pub fn read_result(
    paths: &ControlPaths,
    id: &str,
    offset: usize,
    query: Option<&str>,
) -> Result<ResultPage> {
    let path = result_path(paths, id.trim())?;
    let all = fs::read_to_string(&path).map_err(|_| {
        ExoError::NotFound(format!(
            "Result '{id}' does not exist or has expired (24 h, last {MAX_RESULTS}); run the command again"
        ))
    })?;
    let mut start = offset.min(all.len());
    while !all.is_char_boundary(start) {
        start -= 1;
    }
    let mut page = ResultPage {
        result_id: id.trim().to_string(),
        total_bytes: all.len(),
        offset: start,
        next_offset: None,
        text: String::new(),
    };
    let query = query.map(str::trim).filter(|q| !q.is_empty());
    let mut size = 0;

    if let Some(needle) = query.map(str::to_lowercase) {
        let mut line_no = all[..start].matches('\n').count();
        let mut at = start;
        for line in all[start..].split_inclusive('\n') {
            line_no += 1;
            if line.to_lowercase().contains(&needle) {
                let shown = elide_middle(line.trim_end(), 1_000).0;
                let entry = format!("L{line_no}: {shown}\n");
                size += json_len(&entry);
                if size > PAGE_BYTES && !page.text.is_empty() {
                    page.next_offset = Some(at);
                    break;
                }
                page.text.push_str(&entry);
            }
            at += line.len();
        }
        return Ok(page);
    }

    let mut end = start;
    let mut last_line_end = None;
    for c in all[start..].chars() {
        size += json_char_len(c);
        if size > PAGE_BYTES {
            // Whole lines when possible, so no line is split between pages.
            end = last_line_end.unwrap_or(end);
            page.next_offset = Some(end);
            break;
        }
        end += c.len_utf8();
        if c == '\n' {
            last_line_end = Some(end);
        }
    }
    page.text = all[start..end].to_string();
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(tag: &str) -> ControlPaths {
        let root = std::env::temp_dir().join(format!("tca_res_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        ControlPaths::from_root(root)
    }

    #[test]
    fn pages_rebuild_the_whole_text_without_secrets() {
        let p = paths("pages");
        let long_line = "ñ\"\\".repeat(4_000);
        let text = format!(
            "{}\nDB_PASSWORD=hunter2hunter2\n{long_line}\nend",
            "línea \"x\"\t\n".repeat(900)
        );
        let id = store_result(&p, &text).expect("store");
        let (mut offset, mut joined) = (0, String::new());
        loop {
            let page = read_result(&p, &id, offset, None).expect("page");
            assert!(json_len(&page.text) <= PAGE_BYTES);
            joined.push_str(&page.text);
            match page.next_offset {
                Some(next) => {
                    assert!(next > offset);
                    offset = next;
                }
                None => break,
            }
        }
        assert_eq!(joined, text.replace("hunter2hunter2", "[REDACTED]"));
        let _ = fs::remove_dir_all(&p.control_root);
    }

    #[test]
    fn search_reports_every_match_across_pages() {
        let p = paths("search");
        let text: String = (1..=2_000)
            .map(|i| format!("row {i} {}\n", if i % 4 == 0 { "ERROR" } else { "fine" }))
            .collect();
        let id = store_result(&p, &text).expect("store");
        let (mut offset, mut hits) = (0, Vec::new());
        loop {
            let page = read_result(&p, &id, offset, Some("error")).expect("page");
            hits.extend(page.text.lines().map(ToString::to_string));
            match page.next_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(hits.len(), 500);
        assert_eq!(hits[0], "L4: row 4 ERROR");
        assert_eq!(hits[499], "L2000: row 2000 ERROR");
        let _ = fs::remove_dir_all(&p.control_root);
    }

    #[test]
    fn ids_cannot_leave_the_store_and_the_store_stays_bounded() {
        let p = paths("bounds");
        for bad in [
            "",
            "r_",
            "../x",
            "r_../../../../etc/pw",
            "r_0123456789abcdeg",
        ] {
            assert!(read_result(&p, bad, 0, None).is_err(), "{bad}");
        }
        let mut last = String::new();
        for i in 0..MAX_RESULTS + 10 {
            last = store_result(&p, &format!("n{i}")).expect("store");
        }
        let kept = fs::read_dir(p.results_dir()).expect("dir").count();
        assert_eq!(kept, MAX_RESULTS);
        assert!(read_result(&p, &last, 0, None).is_ok());
        let _ = fs::remove_dir_all(&p.control_root);
    }
}
