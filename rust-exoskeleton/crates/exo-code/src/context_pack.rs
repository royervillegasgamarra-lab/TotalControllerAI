//! What is needed to go on with a work, after a pause or in a new session, in one reply of a fixed
//! size: the smallest difference, the symbols it touches, the tests that see them and what was
//! learned.
//!
//! The size is a promise. What does not fit is counted and can be asked for; it is never cut
//! without saying so.

use std::path::Path;

use exo_core::config::ControlPaths;
use exo_core::memory::{Lesson, search_lessons};
use exo_core::place::is_lockfile;
use exo_core::privacy::{is_sensitive_path, redact_secrets};
use exo_core::workspaces::{main_folder, resolve_workspace};
use exo_core::{ExoError, Result};

use crate::diff::{content_hash, unified};
use crate::episodes;
use crate::graph::{build_import_graph_cached, collect_transitive_tests, is_test_rel};
use crate::parser::{FileSymbol, extract_file_skeleton_from_source};
use crate::tree_view::Git;

pub const DEFAULT_BYTES: usize = 1_800;
const MIN_BYTES: usize = 600;
const MAX_BYTES: usize = 24_000;
/// What goes around the text in the reply of the tool.
pub const ENVELOPE: usize = 200;
/// Files whose text is read. The names of the rest are counted.
const MAX_FILES: usize = 60;
const MAX_FILE: usize = 512 * 1024;
const MAX_SYMBOLS: usize = 8;

#[derive(Debug, Clone, Default)]
pub struct Request {
    /// Commit to tell the changes from. Without it, the last one.
    pub since: Option<String>,
    /// Files that matter even if nothing changed in them.
    pub files: Vec<String>,
    /// What comes next, to choose among what was learned.
    pub about: String,
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Default)]
pub struct Pack {
    pub text: String,
    /// The whole difference, when it does not fit in the text.
    pub rest: Option<String>,
    pub changed: usize,
    pub learned: usize,
}

struct Changed {
    file: String,
    old: Option<String>,
    new: Option<String>,
    symbols: Vec<String>,
    plus: usize,
    minus: usize,
    diff: String,
}

/// First and last line of each change, as the new file has them.
fn places(diff: &str) -> Vec<(usize, usize)> {
    diff.lines()
        .filter_map(|l| {
            let new = l.strip_prefix("@@ ")?.split_whitespace().nth(1)?;
            let (at, len) = new.trim_start_matches('+').split_once(',')?;
            let (at, len): (usize, usize) = (at.parse().ok()?, len.parse().ok()?);
            Some((at, at + len.max(1) - 1))
        })
        .collect()
}

fn clip(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.len() <= max {
        return flat;
    }
    let end = flat.floor_char_boundary(max.saturating_sub(3));
    format!("{}…", &flat[..end])
}

/// `name` when its body changed, `name(…)` when what others see of it did, `+name`, `-name`.
fn touched(file: &str, old: &str, new: &str, places: &[(usize, usize)]) -> Vec<String> {
    let symbols = |text: &str| -> Vec<FileSymbol> {
        extract_file_skeleton_from_source(file.to_string(), Path::new(file), text).symbols
    };
    let (before, now) = (symbols(old), symbols(new));
    let mut out = Vec::new();
    for s in &now {
        let is_in = |&(from, to): &(usize, usize)| from <= s.end_line && to >= s.start_line;
        let was = before.iter().find(|b| b.name == s.name && b.kind == s.kind);
        // A change in a method is told by the method and not by its class as well.
        let is_told_inside = |place: &(usize, usize)| {
            now.iter().any(|i| {
                i.start_line >= s.start_line
                    && i.end_line <= s.end_line
                    && i.end_line - i.start_line < s.end_line - s.start_line
                    && place.0 >= i.start_line
                    && place.1 <= i.end_line
            })
        };
        let signature = s.signature.as_deref().unwrap_or("");
        match was {
            None => out.push(format!("+{} {}", s.name, clip(signature, 60))),
            Some(b) if b.signature != s.signature => {
                out.push(format!("{} now {}", s.name, clip(signature, 60)));
            }
            Some(_) if places.iter().any(|p| is_in(p) && !is_told_inside(p)) => {
                out.push(s.name.clone());
            }
            Some(_) => {}
        }
    }
    let gone = |b: &&FileSymbol| !now.iter().any(|s| s.name == b.name && s.kind == b.kind);
    out.extend(before.iter().filter(gone).map(|b| format!("-{}", b.name)));
    out.iter_mut().for_each(|s| s.truncate(s.trim_end().len()));
    let more = out.len().saturating_sub(MAX_SYMBOLS);
    if more > 0 {
        out.truncate(MAX_SYMBOLS);
        out.push(format!("and {more} more"));
    }
    out
}

/// Between two commits or trees, without what may hold secrets. The names are from `prefix`, the
/// place of the project in its repository.
fn changes(git: &Git, prefix: &str, from: &str, to: &str) -> Result<(Vec<Changed>, usize)> {
    let mut names: Vec<String> = git
        .changed(from, to)?
        .iter()
        .filter_map(|f| f.strip_prefix(prefix).map(str::to_string))
        .filter(|f| !is_sensitive_path(Path::new(f)))
        .collect();
    // What the others depend on goes first, and what the tools write goes last.
    names.sort_by_key(|f| {
        let place = if is_lockfile(f) {
            3
        } else if crate::parser::is_supported_code_file(Path::new(f)) {
            usize::from(is_test_rel(f))
        } else {
            2
        };
        (place, f.clone())
    });
    let total = names.len();
    names.truncate(MAX_FILES);
    let wanted: Vec<String> = names
        .iter()
        .flat_map(|f| [from, to].map(|t| format!("{t}:{prefix}{f}")))
        .collect();
    let mut texts = git.texts(&wanted, MAX_FILE)?.into_iter();
    let mut out = Vec::new();
    for file in names {
        let mut next = || texts.next().flatten().map(|t| redact_secrets(&t));
        let (old, new) = (next(), next());
        let (a, b) = (
            old.as_deref().unwrap_or_default(),
            new.as_deref().unwrap_or_default(),
        );
        let diff = if is_lockfile(&file) {
            String::new()
        } else {
            unified(a, b, 1)
        };
        let count = |mark: char| diff.lines().filter(|l| l.starts_with(mark)).count();
        out.push(Changed {
            symbols: touched(&file, a, b, &places(&unified(a, b, 0))),
            plus: count('+'),
            minus: count('-'),
            diff,
            old,
            new,
            file,
        });
    }
    Ok((out, total))
}

/// Joins until the budget is over, and says how many were left out.
fn some(items: &[String], max: usize) -> String {
    let mut out = String::new();
    for (at, item) in items.iter().enumerate() {
        let sep = if at == 0 { "" } else { ", " };
        let left = items.len() - at;
        // Room for the count, unless this is the last one.
        let tail = if left > 1 { 14 } else { 0 };
        if out.len() + sep.len() + item.len() + tail > max {
            out.push_str(&format!("{sep}and {left} more"));
            break;
        }
        out.push_str(sep);
        out.push_str(item);
    }
    out
}

/// Whole changes of a file up to `max`, and how many lines were left out.
fn fit(diff: &str, max: usize) -> (String, usize) {
    if diff.len() <= max {
        return (diff.to_string(), 0);
    }
    let mut out = String::new();
    let mut lines = diff.lines();
    let mut left = 0;
    for line in lines.by_ref() {
        // One line is never cut: half of it would read as other code.
        if out.len() + line.len() + 1 > max {
            left = 1;
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    left += lines.count();
    // A header with nothing below says nothing.
    if let Some(at) = out.trim_end().rfind('\n').map(|i| i + 1).or(Some(0))
        && out[at..].starts_with("@@")
    {
        out.truncate(at);
        left += 1;
    }
    (out, left)
}

fn lessons(paths: &ControlPaths, id: &str, words: &str) -> Vec<Lesson> {
    // Of this project or of all, and written by somebody: those of the engine are in its help.
    search_lessons(paths, Some(id), words)
        .unwrap_or_default()
        .into_iter()
        .filter(|l| l.updated_at.is_some())
        .take(2)
        .collect()
}

pub fn build(paths: &ControlPaths, folder: &Path, request: &Request) -> Result<Pack> {
    let max = request
        .max_bytes
        .unwrap_or(DEFAULT_BYTES)
        .clamp(MIN_BYTES, MAX_BYTES)
        - ENVELOPE;
    let mut git = Git::new(folder);
    let mut title = String::new();
    let (mut changed, mut total) = (Vec::new(), 0);
    match git.head() {
        Ok(head) => {
            let now = git.look()?;
            let prefix = git.prefix()?;
            let mut from = match request.since.as_deref().map(str::trim) {
                Some(since) if !since.is_empty() => git.commit_of(since)?,
                _ => head.clone(),
            };
            let mut found = changes(&git, &prefix, &from, &now)?;
            title = format!("since {}", &from[..from.len().min(8)]);
            if found.1 == 0
                && request.since.is_none()
                && request.files.is_empty()
                && let Ok(before) = git.commit_of("HEAD~1")
            {
                // Nothing is half done, so what matters is what was done last.
                from = before;
                found = changes(&git, &prefix, &from, &now)?;
                title = "in the last commit".to_string();
            }
            (changed, total) = found;
        }
        Err(_) if request.files.is_empty() => {
            return Err(ExoError::InvalidInput(
                "This folder has no git history to tell changes from. Pass 'files' to get their symbols, tests and what was learned about them".to_string(),
            ));
        }
        Err(_) => {}
    }

    let mut extra: Vec<String> = Vec::new();
    for file in &request.files {
        let file = file.split('#').next().unwrap_or(file).replace('\\', "/");
        if !extra.contains(&file) && !changed.iter().any(|c| c.file == file) {
            extra.push(file);
        }
    }
    let graph = build_import_graph_cached(folder, Some(&paths.ast_cache_dir));
    let mut tests: Vec<String> = Vec::new();
    for file in changed.iter().map(|c| &c.file).chain(&extra) {
        let (direct, further) = collect_transitive_tests(&graph, file);
        let own = is_test_rel(file).then(|| file.clone());
        for test in own.into_iter().chain(direct).chain(further) {
            if !tests.contains(&test) {
                tests.push(test);
            }
        }
    }

    let (plus, minus) = changed
        .iter()
        .fold((0, 0), |(p, m), c| (p + c.plus, m + c.minus));
    let mut text = if total == 0 {
        "No changes".to_string()
    } else {
        format!("{total} files +{plus} -{minus}")
    };
    if !title.is_empty() {
        text.push_str(&format!(" {title}"));
    }
    text.push('\n');

    // Up to a third for the files, and what each part leaves is for the next one.
    let mut listed = 0;
    let limit = max / 3;
    for c in &changed {
        let hash = match (&c.old, &c.new) {
            (_, Some(new)) => format!("#{}", content_hash(new)),
            (Some(_), None) => "deleted".to_string(),
            _ => "not text".to_string(),
        };
        let symbols = some(&c.symbols, 180);
        let dot = if symbols.is_empty() { "" } else { " · " };
        let line = format!("{} {hash} +{} -{}{dot}{symbols}\n", c.file, c.plus, c.minus);
        if text.len() + line.len() > limit && listed > 0 {
            break;
        }
        text.push_str(&line);
        listed += 1;
    }
    if total > listed {
        text.push_str(&format!("and {} files more\n", total - listed));
    }
    for file in &extra {
        let Some(skeleton) = graph.skeletons.get(file) else {
            continue;
        };
        let names: Vec<String> = skeleton.symbols.iter().map(FileSymbol::brief).collect();
        let line = format!("{file} · {}\n", some(&names, 220));
        if text.len() + line.len() > max / 2 {
            break;
        }
        text.push_str(&line);
    }
    if !tests.is_empty() {
        text.push_str(&format!("tests: {}\n", some(&tests, max / 8)));
    }

    let mut words = request.about.clone();
    for c in &changed {
        words.push_str(&format!(" {} {}", c.file, c.symbols.join(" ")));
    }
    words.push_str(&extra.join(" "));
    let files: Vec<String> = changed
        .iter()
        .map(|c| c.file.clone())
        .chain(extra.iter().cloned())
        .collect();
    let mut learned = 0;
    let limit = text.len() + max / 4;
    let known = episodes::load(paths);
    let fixes = episodes::about(&known, folder, &files, &request.about)
        .into_iter()
        .take(2)
        .map(|e| {
            format!(
                "fixed before ({}): {} → {}\n",
                e.id,
                clip(&e.error.message, 90),
                clip(&e.fix, 170)
            )
        });
    let id = resolve_workspace(paths, Some(&main_folder(folder).to_string_lossy()))?.id;
    let rules = lessons(paths, &id, &words)
        .into_iter()
        .map(|l| format!("rule: {}\n", clip(&l.rule, 200)));
    for line in fixes.chain(rules) {
        if text.len() + line.len() <= limit {
            text.push_str(&redact_secrets(&line));
            learned += 1;
        }
    }

    let mut whole = String::new();
    let with_text: Vec<&Changed> = changed.iter().filter(|c| !c.diff.is_empty()).collect();
    let mut is_cut = total > changed.len();
    let mut skipped = 0;
    for (at, c) in with_text.iter().enumerate() {
        let head = format!("--- {}\n", c.file);
        whole.push_str(&head);
        whole.push_str(&c.diff);
        // An equal part for each one; what the small ones leave is for those that follow.
        let room = max.saturating_sub(text.len() + 60) / (with_text.len() - at);
        let (part, left) = fit(&c.diff, room.saturating_sub(head.len() + 24));
        is_cut |= left > 0;
        if part.is_empty() {
            skipped += 1;
            continue;
        }
        text.push_str(&head);
        text.push_str(&part);
        if left > 0 {
            text.push_str(&format!("… {left} lines more\n"));
        }
    }
    if skipped > 0 {
        text.push_str(&format!("(no room for the diff of {skipped} files)\n"));
    }
    Ok(Pack {
        text,
        rest: is_cut.then_some(whole),
        changed: total,
        learned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use exo_core::memory::add_lesson;
    use std::fs;
    use std::path::PathBuf;

    fn project(name: &str) -> (PathBuf, PathBuf, ControlPaths) {
        let root = std::env::temp_dir().join(format!("tca_pack_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("shop");
        fs::create_dir_all(repo.join("src")).expect("src");
        fs::create_dir_all(repo.join("tests")).expect("tests");
        (
            root.clone(),
            repo,
            ControlPaths::from_root(root.join("ctrl")),
        )
    }

    fn put(repo: &Path, file: &str, text: &str) {
        fs::write(repo.join(file), text).expect("write");
    }

    fn commit(repo: &Path) {
        let git = Git::new(repo);
        if !repo.join(".git").exists() {
            git.run(&["init", "-q"]).expect("init");
        }
        git.run(&["add", "--all"]).expect("add");
        let who = ["-c", "user.name=t", "-c", "user.email=t@localhost"];
        git.run(&[&who[..], &["commit", "-qm", "x"]].concat())
            .expect("commit");
    }

    #[test]
    fn one_reply_tells_the_change_who_sees_it_and_what_was_learned() {
        let (root, repo, paths) = project("one");
        let cart = "export function total(items: number[]): number {\n  return items.reduce((a, b) => a + b, 0);\n}\nexport function clear(): void {}\nexport function old(): void {}\n";
        put(&repo, "src/cart.ts", cart);
        put(
            &repo,
            "src/tax.ts",
            "import { total } from './cart';\nexport const tax = (n: number[]) => total(n) * 0.18;\n",
        );
        put(
            &repo,
            "tests/cart.test.ts",
            "import { total } from '../src/cart';\n",
        );
        put(
            &repo,
            "tests/tax.test.ts",
            "import { tax } from '../src/tax';\n",
        );
        commit(&repo);
        let secret = format!("sk-proj-{}", "a1B2".repeat(12));
        let now = cart
            .replace("items: number[]):", "items: number[], round = true):")
            .replace(
                "export function old(): void {}\n",
                &format!("const key = '{secret}';\n"),
            );
        put(&repo, "src/cart.ts", &now);
        put(&repo, ".env", "TOKEN=abcdef123456\n");
        add_lesson(
            &paths,
            "iva",
            "shop",
            "rule",
            "The total of the cart is rounded to cents",
            "user",
        )
        .expect("rule");
        add_lesson(
            &paths,
            "other",
            "bank",
            "rule",
            "The total of the cart is a secret of the bank",
            "user",
        )
        .expect("rule");

        let pack = build(&paths, &repo, &Request::default()).expect("pack");
        let text = &pack.text;
        assert!(text.len() + ENVELOPE <= DEFAULT_BYTES, "{}", text.len());
        assert!(text.starts_with("1 files +2 -2 since "), "{text}");
        assert!(
            text.contains("total now (items: number[], round = true)"),
            "{text}"
        );
        assert!(text.contains("-old") && !text.contains("clear,"), "{text}");
        assert!(
            text.contains("tests: tests/cart.test.ts, tests/tax.test.ts"),
            "{text}"
        );
        assert!(
            text.contains("rounded to cents") && !text.contains("bank"),
            "{text}"
        );
        assert!(text.contains("+export function total(items: number[], round = true)"));
        assert!(
            !text.contains("a1B2a1B2") && !text.contains("TOKEN"),
            "{text}"
        );
        assert!(pack.rest.is_none() && pack.learned == 1);

        // With nothing half done, the last commit; and files that did not change, by name.
        fs::remove_file(repo.join(".env")).expect("rm");
        commit(&repo);
        let pack = build(&paths, &repo, &Request::default()).expect("pack");
        assert!(pack.text.contains("in the last commit") && pack.changed == 1);
        let ask = Request {
            files: vec!["src/tax.ts".to_string()],
            ..Request::default()
        };
        let pack = build(&paths, &repo, &ask).expect("pack");
        assert!(pack.text.starts_with("No changes") && pack.text.contains("src/tax.ts · "));
        assert!(pack.text.contains("tests/tax.test.ts"), "{}", pack.text);
        for since in ["--output=x", "nothing"] {
            let ask = Request {
                since: Some(since.to_string()),
                ..Request::default()
            };
            assert!(build(&paths, &repo, &ask).is_err(), "{since}");
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_large_change_keeps_the_size_and_says_what_is_missing() {
        let (root, repo, paths) = project("large");
        let file = |n: usize, v: usize| {
            (0..80)
                .map(|l| format!("export function f{n}_{l}() {{\n  return {};\n}}\n", v * l))
                .collect::<String>()
        };
        for n in 0..20 {
            put(&repo, &format!("src/m{n}.ts"), &file(n, 1));
        }
        commit(&repo);
        for n in 0..20 {
            put(&repo, &format!("src/m{n}.ts"), &file(n, 3));
        }
        put(
            &repo,
            "src/ñandú.ts",
            &"export const ñ = 'áéíóú';\n".repeat(300),
        );
        for max in [600, 1_800, 6_000] {
            let ask = Request {
                max_bytes: Some(max),
                ..Request::default()
            };
            let pack = build(&paths, &repo, &ask).expect("pack");
            assert!(
                pack.text.len() + ENVELOPE <= max,
                "{} of {max}",
                pack.text.len()
            );
            assert!(pack.text.contains("files more"), "{}", pack.text);
            let rest = pack.rest.expect("the rest can be asked for");
            assert!(rest.contains("--- src/m19.ts") && rest.len() > 20_000);
        }
        let _ = fs::remove_dir_all(root);
    }
}
