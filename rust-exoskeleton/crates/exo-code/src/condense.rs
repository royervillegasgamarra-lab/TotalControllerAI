//! Shorter command output that never hides a problem.
//!
//! Two independent steps. [`condense`] knows a few commands and removes what only says "all good"
//! (passing tests, progress lines). [`fit`] cuts what is still too long, keeping both ends and
//! every line that looks like a problem. The caller stores the full text before using either.

use exo_core::privacy::elide_middle;
use exo_core::results::json_len;

use crate::diagnostics::{
    Diagnostic, parse_eslint, parse_libtest, parse_mypy, parse_pytest, parse_ruff, parse_rustc,
    parse_tsc, parse_vitest,
};

/// Below this size a reply is sent as it is: hiding a few lines would cost more than it saves.
const MIN_RAW_BYTES: usize = 800;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandKind {
    CargoTest,
    CargoBuild,
    Pytest,
    Vitest,
    Tsc,
    Mypy,
    Ruff,
    Eslint,
    GitStatus,
    GitLog,
    GitTransfer,
    PathList,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condensed {
    pub stdout: String,
    pub stderr: String,
    /// What was left out, for the reader.
    pub note: String,
}

/// Recognises a command only when it is a single one, so its whole output has a known shape.
pub fn classify(command: &str) -> Option<CommandKind> {
    let command = command.trim();
    let command = command.strip_suffix("2>&1").unwrap_or(command).trim();
    if command.contains(['|', ';', '&', '<', '>', '`', '\n', '$', '(', '{']) {
        return None;
    }
    let words: Vec<String> = command
        .split_whitespace()
        .map(|w| w.trim_matches(['"', '\'']).to_string())
        .collect();
    let mut words: Vec<&str> = words.iter().map(String::as_str).collect();
    let base = |w: &str| {
        let name = w.rsplit(['/', '\\']).next().unwrap_or(w);
        let name = name.to_ascii_lowercase();
        name.trim_end_matches(".exe")
            .trim_end_matches(".cmd")
            .to_string()
    };
    match words.as_slice() {
        [py, "-m", ..] if matches!(base(py).as_str(), "python" | "python3" | "py") => {
            words.drain(..2);
        }
        ["npx" | "pnpm" | "yarn" | "bunx", "exec", ..] => {
            words.drain(..2);
        }
        ["npx" | "pnpm" | "yarn" | "bunx", ..] => {
            words.remove(0);
        }
        _ => {}
    }
    let (program, args) = words.split_first()?;
    let has = |flags: &[&str]| {
        args.iter()
            .any(|a| flags.contains(&a.split('=').next().unwrap_or(a)))
    };
    match base(program).as_str() {
        "cargo" => {
            if has(&["--message-format", "--help", "--list", "--version"]) {
                return None;
            }
            match *args.iter().find(|a| !a.starts_with('+'))? {
                "test" | "t" => Some(CommandKind::CargoTest),
                "check" | "c" | "clippy" | "build" | "b" => Some(CommandKind::CargoBuild),
                _ => None,
            }
        }
        "pytest" => (!has(&["--collect-only", "--co", "--help", "--fixtures"]))
            .then_some(CommandKind::Pytest),
        "vitest" => (!has(&["--reporter", "list", "--help"])).then_some(CommandKind::Vitest),
        "tsc" => (!has(&["--listFiles", "--showConfig", "--help", "--explainFiles"]))
            .then_some(CommandKind::Tsc),
        "mypy" => Some(CommandKind::Mypy),
        "ruff" => (args.first() == Some(&"check") && !has(&["--output-format"]))
            .then_some(CommandKind::Ruff),
        "eslint" => (!has(&["--format", "-f", "--print-config"])).then_some(CommandKind::Eslint),
        "git" => {
            let mut rest = args.iter();
            let sub = loop {
                match *rest.next()? {
                    "-C" | "-c" => {
                        rest.next();
                    }
                    flag if flag.starts_with('-') => {}
                    sub => break sub,
                }
            };
            match sub {
                "status" => (!has(&["--porcelain", "-s", "--short", "-sb", "-z", "-v", "-vv"]))
                    .then_some(CommandKind::GitStatus),
                "log" => (!args.iter().any(|a| {
                    a.starts_with("-L")
                        || a.starts_with("-U")
                        || a.starts_with("-S")
                        || a.starts_with("-G")
                }) && !has(&[
                    "-p",
                    "-u",
                    "--patch",
                    "--format",
                    "--pretty",
                    "--oneline",
                    "--graph",
                    "-z",
                    "--cc",
                    "-c",
                    "--raw",
                ]))
                .then_some(CommandKind::GitLog),
                "push" | "pull" | "fetch" | "clone" => Some(CommandKind::GitTransfer),
                "ls-files" => (args.len() == 1).then_some(CommandKind::PathList),
                _ => None,
            }
        }
        "rg" => has(&["--files"]).then_some(CommandKind::PathList),
        "fd" => Some(CommandKind::PathList),
        _ => None,
    }
}

/// Failures of a recognised command, located by its parser.
pub fn diagnose(kind: CommandKind, stdout: &str, stderr: &str) -> Vec<Diagnostic> {
    match kind {
        CommandKind::CargoTest | CommandKind::CargoBuild => {
            // `2>&1` moves the compiler messages to stdout.
            let mut found = parse_libtest(stdout);
            found.extend(parse_rustc(stderr));
            found.extend(parse_rustc(stdout));
            found
        }
        CommandKind::Pytest => parse_pytest(stdout),
        CommandKind::Vitest => parse_vitest(&format!("{stdout}\n{stderr}")),
        CommandKind::Tsc => parse_tsc(stdout),
        CommandKind::Mypy => parse_mypy(stdout),
        CommandKind::Ruff => parse_ruff(stdout),
        CommandKind::Eslint => parse_eslint(stdout),
        CommandKind::GitStatus
        | CommandKind::GitLog
        | CommandKind::GitTransfer
        | CommandKind::PathList => Vec::new(),
    }
}

/// Removes the lines that only report success. `None` when nothing gets shorter.
pub fn condense(kind: CommandKind, stdout: &str, stderr: &str) -> Option<Condensed> {
    let raw = stdout.len() + stderr.len();
    if raw < MIN_RAW_BYTES {
        return None;
    }
    let mut hidden = Hidden::default();
    let mut shorten = |text: &str| match kind {
        CommandKind::CargoTest | CommandKind::CargoBuild => cargo(text, &mut hidden),
        CommandKind::Pytest => filter(text, &mut hidden, pytest_noise),
        CommandKind::Vitest => filter(text, &mut hidden, vitest_noise),
        CommandKind::GitTransfer => filter(text, &mut hidden, transfer_noise),
        CommandKind::GitStatus => git_status(text, &mut hidden),
        CommandKind::GitLog => git_log(text, &mut hidden),
        CommandKind::PathList => group_paths(text, &mut hidden),
        CommandKind::Tsc | CommandKind::Mypy | CommandKind::Ruff | CommandKind::Eslint => {
            text.to_string()
        }
    };
    let (stdout, stderr) = (shorten(stdout), shorten(stderr));
    if stdout.len() + stderr.len() >= raw {
        return None;
    }
    Some(Condensed {
        stdout,
        stderr,
        note: hidden.describe(),
    })
}

#[derive(Default)]
struct Hidden {
    passed: usize,
    progress: usize,
    reformatted: bool,
}

impl Hidden {
    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.passed > 0 {
            parts.push(format!("{} passing lines hidden", self.passed));
        }
        if self.progress > 0 {
            parts.push(format!("{} progress or hint lines hidden", self.progress));
        }
        if self.reformatted {
            parts.push("regrouped, nothing dropped but decoration".to_string());
        }
        parts.join("; ")
    }
}

enum Noise {
    Passed,
    Progress,
    Keep,
}

fn filter(text: &str, hidden: &mut Hidden, judge: fn(&str) -> Noise) -> String {
    let mut out = String::new();
    let mut blank = false;
    for line in text.lines() {
        // A terminal only shows what follows the last carriage return.
        let line = line.trim_end().rsplit('\r').next().unwrap_or("");
        match judge(line) {
            Noise::Passed => hidden.passed += 1,
            Noise::Progress => hidden.progress += 1,
            Noise::Keep => {
                if line.is_empty() {
                    blank = !out.is_empty();
                    continue;
                }
                if std::mem::take(&mut blank) {
                    out.push('\n');
                }
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// Cargo right-aligns its progress verbs to twelve columns.
fn is_cargo_progress(line: &str) -> bool {
    let Some((verb, rest)) = line.trim_start().split_once(' ') else {
        return false;
    };
    let width = line.len() - rest.len() - 1;
    width == 12
        && matches!(
            verb,
            "Compiling"
                | "Checking"
                | "Fresh"
                | "Downloading"
                | "Downloaded"
                | "Updating"
                | "Locking"
                | "Adding"
                | "Running"
                | "Blocking"
                | "Dirty"
        )
}

const LIBTEST_COUNTS: [&str; 5] = ["passed", "failed", "ignored", "measured", "filtered out"];

/// Reads `test result: ok. 3 passed; 0 failed; ...` into its five counts.
fn libtest_summary(line: &str) -> Option<[usize; 5]> {
    let body = line.strip_prefix("test result: ok. ")?;
    let mut counts = [0; 5];
    for (slot, name) in counts.iter_mut().zip(LIBTEST_COUNTS) {
        *slot = body
            .split("; ")
            .find_map(|part| part.strip_suffix(name)?.trim().parse().ok())?;
    }
    Some(counts)
}

fn cargo(text: &str, hidden: &mut Hidden) -> String {
    // Successful suites are added up; the total shows when a filter matched nothing.
    let suites: Vec<[usize; 5]> = text.lines().filter_map(libtest_summary).collect();
    let mut out = filter(text, hidden, |line| {
        if line.starts_with("test ") && line.ends_with(" ... ok") {
            Noise::Passed
        } else if is_cargo_progress(line)
            || line.trim_start().starts_with("Doc-tests ")
            || libtest_summary(line).is_some()
            || (line.starts_with("running ")
                && (line.ends_with(" tests") || line.ends_with(" test")))
        {
            Noise::Progress
        } else {
            Noise::Keep
        }
    });
    if !suites.is_empty() {
        let total: Vec<String> = LIBTEST_COUNTS
            .iter()
            .enumerate()
            .map(|(i, name)| format!("{} {name}", suites.iter().map(|s| s[i]).sum::<usize>()))
            .collect();
        out.push_str(&format!(
            "test result: ok in {} suites. {}\n",
            suites.len(),
            total.join("; ")
        ));
    }
    out
}

fn pytest_noise(line: &str) -> Noise {
    let without_percent = line
        .strip_suffix("%]")
        .and_then(|l| l.rsplit_once('['))
        .map(|(l, _)| l.trim_end());
    match without_percent {
        Some(l) if l.contains("::") && l.ends_with(" PASSED") => Noise::Passed,
        Some(l)
            if l.rsplit(' ')
                .next()
                .is_some_and(|dots| !dots.is_empty() && dots.bytes().all(|b| b == b'.')) =>
        {
            Noise::Passed
        }
        _ => Noise::Keep,
    }
}

fn vitest_noise(line: &str) -> Noise {
    let line = line.trim_start();
    if line.starts_with("✓ ") || line.starts_with("√ ") {
        Noise::Passed
    } else {
        Noise::Keep
    }
}

fn transfer_noise(line: &str) -> Noise {
    let line = line.strip_prefix("remote: ").unwrap_or(line);
    let progress = [
        "Enumerating objects:",
        "Counting objects:",
        "Compressing objects:",
        "Writing objects:",
        "Receiving objects:",
        "Resolving deltas:",
        "Unpacking objects:",
        "Updating files:",
        "Delta compression using",
        "Total ",
    ];
    if progress.iter().any(|p| line.starts_with(p)) {
        Noise::Progress
    } else {
        Noise::Keep
    }
}

/// Lists paths under their folder: `src/ (2): a.rs b.rs`.
fn grouped(paths: &[&str]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < paths.len() {
        let split = |p: &str| p.rfind(['/', '\\']).map_or(0, |at| at + 1);
        let dir = &paths[i][..split(paths[i])];
        let run = paths[i..]
            .iter()
            .take_while(|p| p[..split(p)] == *dir && !p[split(p)..].contains(' '))
            .count();
        if run < 2 {
            out.push_str(paths[i]);
            out.push('\n');
            i += 1;
            continue;
        }
        let names: Vec<&str> = paths[i..i + run].iter().map(|p| &p[dir.len()..]).collect();
        let shown = if dir.is_empty() { "./" } else { dir };
        out.push_str(&format!("{shown} ({run}): {}\n", names.join(" ")));
        i += run;
    }
    out
}

fn group_paths(text: &str, hidden: &mut Hidden) -> String {
    hidden.reformatted = true;
    let lines: Vec<&str> = text.lines().collect();
    grouped(&lines)
}

fn git_status(text: &str, hidden: &mut Hidden) -> String {
    let mut out = String::new();
    let mut kind = "";
    let mut paths: Vec<&str> = Vec::new();
    let flush = |out: &mut String, kind: &str, paths: &mut Vec<&str>| {
        if !paths.is_empty() {
            if !kind.is_empty() {
                out.push_str(&format!("{kind}:\n"));
            }
            out.push_str(&grouped(paths));
            paths.clear();
        }
    };
    for line in text.lines() {
        if let Some(entry) = line.strip_prefix('\t') {
            let (entry_kind, path) = entry.split_once(":   ").unwrap_or(("", entry));
            if entry_kind != kind {
                flush(&mut out, kind, &mut paths);
                kind = entry_kind;
            }
            paths.push(path.trim_start());
            continue;
        }
        flush(&mut out, kind, &mut paths);
        kind = "";
        if line.starts_with("  (use \"git ") {
            hidden.progress += 1;
        } else if !line.trim().is_empty() {
            out.push_str(line);
            out.push('\n');
        }
    }
    flush(&mut out, kind, &mut paths);
    out
}

fn git_log(text: &str, hidden: &mut Hidden) -> String {
    hidden.reformatted = true;
    let mut out = String::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("commit ") {
            // Twelve digits still name the commit; what follows are branches and tags.
            let (hash, refs) = rest.split_at_checked(40).unwrap_or((rest, ""));
            let short = hash.get(..12).unwrap_or(hash);
            out.push_str(&format!("commit {short}{refs}\n"));
        } else if let Some(name) = line.strip_prefix("Author: ") {
            let name = name.split(" <").next().unwrap_or(name);
            out.push_str(&format!("{name}\n"));
        } else if let Some(date) = line.strip_prefix("Date:   ") {
            out.push_str(&format!("{date}\n"));
        } else if let Some(body) = line.strip_prefix("    ") {
            if !body.trim().is_empty() {
                out.push_str(&format!(" {body}\n"));
            }
        } else if let Some((path, bar)) = line.rsplit_once(" | ") {
            let count = bar.trim_end().trim_end_matches(['+', '-']).trim();
            out.push_str(&format!("{} | {count}\n", path.trim()));
        } else if !line.trim().is_empty() {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn looks_like_problem(line: &str) -> bool {
    let lower = line.to_lowercase();
    [
        "error",
        "fail",
        "panic",
        "warn",
        "exception",
        "fatal",
        "traceback",
        "assert",
        "denied",
        "not found",
        "cannot",
        "unable",
        "undefined",
        "unresolved",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

/// Cuts `text` to `max_json` bytes (measured as JSON): start, end and, from the part in between,
/// the lines that look like a problem. Returns whether anything was cut.
pub fn fit(text: &str, max_json: usize) -> (String, bool) {
    if json_len(text) <= max_json {
        return (text.to_string(), false);
    }
    let mut share = max_json;
    loop {
        let out = cut(text, share);
        if json_len(&out) <= max_json || share < 200 {
            return (out, true);
        }
        share = share * 4 / 5;
    }
}

fn cut(text: &str, max: usize) -> String {
    let floor = |mut at: usize| {
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        at
    };
    // Whole lines, unless a single line fills the space.
    let mut head = floor((max / 4).min(text.len()));
    if let Some(nl) = text[..head].rfind('\n') {
        head = nl + 1;
    }
    let mut tail = floor(text.len().saturating_sub(max * 2 / 5)).max(head);
    if let Some(nl) = text[tail..].find('\n').filter(|nl| *nl < max / 5) {
        tail += nl + 1;
    }
    let middle = &text[head..tail];
    let first_line = text[..head].matches('\n').count() + 1;
    let room = max / 4;
    let (mut problems, mut used, mut found) = (String::new(), 0, 0);
    for (i, line) in middle.lines().enumerate() {
        if !looks_like_problem(line) {
            continue;
        }
        found += 1;
        let entry = format!(
            "L{}: {}\n",
            first_line + i,
            elide_middle(line.trim_end(), 300).0
        );
        if used + entry.len() <= room {
            used += entry.len();
            problems.push_str(&entry);
        }
    }
    let shown = problems.lines().filter(|l| l.starts_with('L')).count();
    let mut mark = format!("[... {} bytes omitted", middle.len());
    if found > 0 {
        mark.push_str(&format!(
            "; {found} lines mention a problem, {} shown:]\n{problems}[...]\n",
            shown.min(found)
        ));
    } else {
        mark.push_str(" ...]\n");
    }
    let sep = if head > 0 && !text[..head].ends_with('\n') {
        "\n"
    } else {
        ""
    };
    format!("{}{sep}{mark}{}", &text[..head], &text[tail..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_single_known_commands_are_recognised() {
        use CommandKind::*;
        for (cmd, want) in [
            ("cargo test --workspace 2>&1", Some(CargoTest)),
            ("cargo +nightly clippy", Some(CargoBuild)),
            ("python -m pytest -v", Some(Pytest)),
            ("pnpm exec vitest run", Some(Vitest)),
            ("npx tsc --noEmit", Some(Tsc)),
            ("git -C sub status", Some(GitStatus)),
            ("git log -5 --stat", Some(GitLog)),
            ("git ls-files", Some(PathList)),
            ("cargo test; echo done", None),
            ("cd x && cargo test", None),
            ("git status | Select-String a", None),
            ("git status --porcelain", None),
            ("git log -p", None),
            ("git log --format=%H", None),
            ("git diff", None),
            ("git show HEAD", None),
            ("cargo test --message-format=json", None),
            ("cargo run", None),
            ("pnpm test", None),
            ("", None),
        ] {
            assert_eq!(classify(cmd), want, "{cmd}");
        }
    }

    fn cargo_run(result: &str, extra: &str) -> (String, String) {
        let mut out = String::from("\nrunning 62 tests\n");
        for i in 0..60 {
            out.push_str(&format!("test module::tests::passing_case_{i} ... ok\n"));
        }
        out.push_str("test module::tests::later ... ignored, needs network\n");
        out.push_str(extra);
        out.push_str(result);
        let err = "   Compiling demo v0.1.0 (C:\\demo)\nwarning: unused variable: `x`\n --> src\\lib.rs:3:9\n  |\n3 |     let x = 1;\n  |         ^\n\nwarning: `demo` (lib) generated 1 warning\n    Finished `test` profile\n     Running unittests src\\lib.rs (target\\debug\\demo.exe)\n";
        (out, err.to_string())
    }

    #[test]
    fn passing_cargo_tests_shrink_but_warnings_and_ignored_tests_stay() {
        let ok = "\ntest result: ok. 60 passed; 0 failed; 1 ignored; 0 measured; 7 filtered out; finished in 0.01s\n\n";
        let (out, err) = cargo_run(ok, "Compiling is what this test prints\n");
        let c = condense(CommandKind::CargoTest, &out, &err).expect("condensed");
        assert!((c.stdout.len() + c.stderr.len()) * 2 < out.len() + err.len());
        for kept in [
            "later ... ignored, needs network",
            "Compiling is what this test prints",
            "ok in 1 suites. 60 passed; 0 failed; 1 ignored; 0 measured; 7 filtered out",
        ] {
            assert!(c.stdout.contains(kept), "{kept}\n{}", c.stdout);
        }
        for kept in [
            "unused variable: `x`",
            "src\\lib.rs:3:9",
            "Finished",
            "1 warning",
        ] {
            assert!(c.stderr.contains(kept), "{kept}\n{}", c.stderr);
        }
        assert_eq!(
            c.note,
            "60 passing lines hidden; 4 progress or hint lines hidden"
        );
    }

    #[test]
    fn failing_cargo_tests_lose_only_the_passing_lines() {
        let fail = "test module::tests::broken ... FAILED\n\nfailures:\n\n---- module::tests::broken stdout ----\n\nthread 'module::tests::broken' panicked at src\\lib.rs:9:5:\nassertion failed: ok\n\ntest result: FAILED. 60 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";
        let (out, err) = cargo_run("", fail);
        let c = condense(CommandKind::CargoTest, &out, &err).expect("condensed");
        assert!(c.stdout.contains(fail), "{}", c.stdout);
        assert_eq!(
            diagnose(CommandKind::CargoTest, &c.stdout, &c.stderr)
                .iter()
                .filter(|d| d.test.is_some())
                .count(),
            1
        );
    }

    #[test]
    fn pytest_keeps_skips_warnings_and_failures() {
        let mut out = String::from("collected 42 items\n\n");
        for i in 0..40 {
            out.push_str(&format!(
                "tests/test_a.py::test_{i} PASSED      [ {i:2}%]\n"
            ));
        }
        out.push_str("tests/test_a.py::test_s SKIPPED (no net) [ 97%]\ntests/test_b.py ..s.  [ 98%]\ntests/test_c.py ....  [100%]\n=== 45 passed, 2 skipped, 1 warning in 0.1s ===\n");
        let c = condense(CommandKind::Pytest, &out, "").expect("condensed");
        assert!(c.stdout.contains("test_s SKIPPED (no net)"));
        assert!(c.stdout.contains("test_b.py ..s."));
        assert!(!c.stdout.contains("PASSED") && !c.stdout.contains("test_c.py"));
        assert!(c.stdout.contains("45 passed, 2 skipped, 1 warning"));
    }

    #[test]
    fn git_status_names_every_file() {
        let mut out = String::from(
            "On branch main\nChanges not staged for commit:\n  (use \"git add <file>...\" to update what will be committed)\n",
        );
        for i in 0..30 {
            out.push_str(&format!("\tmodified:   crates/exo-code/src/file{i}.rs\n"));
        }
        out.push_str("\tdeleted:    old.rs\n\nUntracked files:\n  (use \"git add <file>...\" to include in what will be committed)\n\tnotes/my plan.md\n");
        let c = condense(CommandKind::GitStatus, &out, "").expect("condensed");
        assert!(c.stdout.len() * 2 < out.len(), "{}", c.stdout);
        assert!(
            c.stdout
                .contains("crates/exo-code/src/ (30): file0.rs file1.rs")
        );
        for kept in [
            "file29.rs",
            "deleted:\nold.rs",
            "Untracked files:\nnotes/my plan.md",
        ] {
            assert!(c.stdout.contains(kept), "{kept}\n{}", c.stdout);
        }
    }

    #[test]
    fn a_cut_keeps_both_ends_and_the_problems_in_between() {
        let mut text = String::from("FIRST\n");
        for i in 0..3_000 {
            text.push_str(&format!("line \"{i}\" C:\\path\\filler\n"));
            if i == 1_500 {
                text.push_str("src/x.rs:4: error: NEEDLE\n");
            }
        }
        text.push_str("LAST");
        for max in [600, 2_000, 5_000] {
            let (out, was_cut) = fit(&text, max);
            assert!(
                was_cut && json_len(&out) <= max,
                "{max}: {}",
                json_len(&out)
            );
            assert!(out.starts_with("FIRST") && out.ends_with("LAST"), "{out}");
            assert!(out.contains("L1503: src/x.rs:4: error: NEEDLE"), "{out}");
            assert!(out.contains("bytes omitted; 1 lines mention a problem, 1 shown"));
        }
        assert_eq!(fit("short", 100), ("short".to_string(), false));
        let (one_line, _) = fit(&"é\"".repeat(9_000), 1_000);
        assert!(json_len(&one_line) <= 1_000);
    }
}
