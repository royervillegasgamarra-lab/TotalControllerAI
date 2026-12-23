//! Turns compiler, linter and test-runner output into located failures.
//!
//! Raw output puts what matters at the end or in the middle, so cutting it to a prefix loses the
//! error itself. Each parser keeps the complete message block (types, diffs, notes) of a failure.

use exo_core::privacy::elide_middle;
use exo_core::proc::strip_ansi;
use serde::Serialize;

/// Longest single message kept; beyond this its middle is elided with an explicit marker.
const MAX_MESSAGE_BYTES: usize = 4_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnostic {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    pub message: String,
}

impl Diagnostic {
    pub fn new(message: &str) -> Self {
        Self {
            message: elide_middle(message.trim(), MAX_MESSAGE_BYTES).0,
            ..Self::default()
        }
    }

    fn at(mut self, loc: Option<Location>) -> Self {
        if let Some((file, line, col)) = loc {
            self.file = Some(file);
            self.line = Some(line);
            self.col = col;
        }
        self
    }

    fn with_code(mut self, code: &str) -> Self {
        let code = code.trim();
        self.code = (!code.is_empty()).then(|| code.to_string());
        self
    }

    fn for_test(mut self, name: &str) -> Self {
        self.test = Some(name.trim().to_string());
        self
    }

    /// One-line form for places that can only carry a short reason.
    pub fn brief(&self) -> String {
        let mut out = String::new();
        if let Some(test) = &self.test {
            out.push_str(test);
            out.push(' ');
        }
        if let (Some(file), Some(line)) = (&self.file, self.line) {
            out.push_str(&format!("{file}:{line} "));
        }
        let flat = self.message.split_whitespace().collect::<Vec<_>>();
        out.push_str(&elide_middle(&flat.join(" "), 240).0);
        out
    }
}

type Location = (String, usize, Option<usize>);

/// Parses `path:line` or `path:line:col`, tolerating a trailing colon and Windows drive letters.
fn parse_location(raw: &str) -> Option<Location> {
    let s = raw.trim().trim_end_matches(':');
    let (head, last) = s.rsplit_once(':')?;
    let last: usize = last.parse().ok()?;
    let (path, line, col) = match head.rsplit_once(':') {
        Some((path, mid)) if !path.is_empty() && mid.parse::<usize>().is_ok() => {
            (path, mid.parse().ok()?, Some(last))
        }
        _ => (head, last, None),
    };
    (!path.is_empty()).then(|| (path.replace('\\', "/"), line, col))
}

fn push_unique(out: &mut Vec<Diagnostic>, diag: Diagnostic) {
    if !out.contains(&diag) {
        out.push(diag);
    }
}

/// `error[E0308]: ...` blocks from rustc, clippy and cargo itself.
pub fn parse_rustc(raw: &str) -> Vec<Diagnostic> {
    let text = strip_ansi(raw);
    let mut out = Vec::new();
    let mut block: Option<Vec<&str>> = None;
    for line in text.lines().chain(["warning: end"]) {
        let is_error = line.starts_with("error: ") || line.starts_with("error[");
        if is_error || line.starts_with("warning: ") || line.starts_with("warning[") {
            if let Some(done) = block.take() {
                flush_rustc_block(&done, &mut out);
            }
            block = is_error.then(|| vec![line]);
        } else if let Some(lines) = block.as_mut() {
            // A located block ends at its first blank line; `Caused by:` chains have no location.
            let located = lines.iter().any(|l| l.trim_start().starts_with("--> "));
            if line.trim().is_empty() && located {
                flush_rustc_block(lines, &mut out);
                block = None;
            } else {
                lines.push(line);
            }
        }
    }
    out
}

fn flush_rustc_block(lines: &[&str], out: &mut Vec<Diagnostic>) {
    let head = lines[0];
    let summary = [
        "could not compile",
        "aborting due to",
        "target failed",
        "targets failed",
    ];
    if summary.iter().any(|s| head.contains(s)) {
        return;
    }
    let text = lines.join("\n");
    // Announces a failing test binary: only informative when the process itself died.
    if (head.contains("test failed, to rerun") || head.contains("doctest failed"))
        && !text.contains("Caused by:")
    {
        return;
    }
    let code = head
        .strip_prefix("error[")
        .and_then(|r| r.split_once(']'))
        .map_or("", |(c, _)| c);
    let loc = lines
        .iter()
        .find_map(|l| l.trim_start().strip_prefix("--> "))
        .and_then(parse_location);
    push_unique(out, Diagnostic::new(&text).at(loc).with_code(code));
}

fn libtest_header(line: &str) -> Option<&str> {
    line.strip_prefix("---- ")?
        .strip_suffix(" ----")?
        .rsplit_once(' ')
        .filter(|(_, stream)| matches!(*stream, "stdout" | "stderr"))
        .map(|(name, _)| name)
}

/// Failing tests from libtest (`cargo test`) standard output.
pub fn parse_libtest(raw: &str) -> Vec<Diagnostic> {
    let text = strip_ansi(raw);
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<Diagnostic> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some(name) = libtest_header(lines[i]) else {
            i += 1;
            continue;
        };
        let start = i + 1;
        i = start;
        while i < lines.len()
            && libtest_header(lines[i]).is_none()
            && !lines[i].starts_with("test result: ")
            && !(lines[i] == "failures:" && lines.get(i + 1).is_some_and(|n| n.starts_with("    ")))
        {
            i += 1;
        }
        let body: Vec<&str> = lines[start..i]
            .iter()
            .filter(|l| !l.starts_with("note: run with `RUST_BACKTRACE"))
            .copied()
            .collect();
        let own_thread = format!("thread '{name}'");
        let panic_line = body
            .iter()
            .find(|l| l.starts_with(&own_thread) && l.contains("panicked at "))
            .or_else(|| body.iter().find(|l| l.contains("panicked at ")));
        let loc = panic_line
            .and_then(|l| l.split_once("panicked at "))
            // Before Rust 1.73 the message came first: `'msg', src/lib.rs:1:2`.
            .and_then(|(_, rest)| parse_location(rest.rsplit("', ").next().unwrap_or(rest)))
            .or_else(|| {
                body.iter()
                    .find_map(|l| l.split_once("did not panic as expected at "))
                    .and_then(|(_, rest)| parse_location(rest))
            })
            .or_else(|| doctest_location(name));
        out.push(Diagnostic::new(&body.join("\n")).at(loc).for_test(name));
    }
    // Names reported as failed without a captured block (e.g. `--nocapture`).
    for line in &lines {
        if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|r| r.strip_suffix(" ... FAILED"))
        {
            let name = name.trim_end_matches(" - should panic");
            if !out.iter().any(|d| d.test.as_deref() == Some(name)) {
                out.push(Diagnostic::new("failed without captured output").for_test(name));
            }
        }
    }
    out
}

/// Doctests are named `src/lib.rs - add (line 3)`.
fn doctest_location(name: &str) -> Option<Location> {
    let (file, rest) = name.split_once(" - ")?;
    let (_, line) = rest.rsplit_once("(line ")?;
    let line = line.trim_end_matches(')').parse().ok()?;
    Some((file.replace('\\', "/"), line, None))
}

fn pytest_title(line: &str) -> Option<&str> {
    let inner = line.strip_prefix('_')?.strip_suffix('_')?;
    let title = inner.trim_matches('_');
    (title.starts_with(' ') && title.ends_with(' ')).then(|| title.trim())
}

fn is_foreign_frame(path: &str) -> bool {
    path.starts_with("..")
        || path.starts_with('/')
        || path.contains(":/")
        || path.contains("site-packages")
        || path.contains("node_modules")
}

/// Failures and errors from `pytest --tb=short -rfE`.
pub fn parse_pytest(raw: &str) -> Vec<Diagnostic> {
    let text = strip_ansi(raw);
    let mut sections: Vec<(bool, &str, Vec<&str>)> = Vec::new(); // (is_error, title, body)
    let mut summary: Vec<(bool, &str)> = Vec::new();
    let mut in_errors = false;
    let mut in_body = false;
    let mut in_summary = false;
    for line in text.lines() {
        if line.starts_with("===") && line.ends_with("===") {
            in_summary = line.contains(" short test summary info ");
            in_errors = line.contains(" ERRORS ");
            in_body = in_errors || line.contains(" FAILURES ");
        } else if in_summary {
            if let Some(rest) = line.strip_prefix("FAILED ") {
                summary.push((false, rest));
            } else if let Some(rest) = line.strip_prefix("ERROR ") {
                summary.push((true, rest));
            }
        } else if in_body {
            if let Some(title) = pytest_title(line) {
                sections.push((in_errors, title, Vec::new()));
            } else if let Some((_, _, body)) = sections.last_mut() {
                body.push(line);
            }
        }
    }

    let mut out = Vec::new();
    for is_error in [false, true] {
        let titled: Vec<_> = sections.iter().filter(|s| s.0 == is_error).collect();
        let named: Vec<_> = summary.iter().filter(|s| s.0 == is_error).collect();
        // Both lists come in the same order, so equal lengths give each section its node id.
        let aligned = titled.len() == named.len();
        for (i, (_, title, body)) in titled.iter().enumerate() {
            let name = if aligned {
                named[i].1.split(" - ").next().unwrap_or(title)
            } else {
                title
            };
            let frames: Vec<Location> = body
                .iter()
                .filter(|l| !l.starts_with([' ', 'E']))
                .filter_map(|l| {
                    let head = l.split_once(": in ").map_or_else(
                        || l.rsplit_once(": ").map_or(*l, |(head, _)| head),
                        |(head, _)| head,
                    );
                    parse_location(head)
                })
                .collect();
            let loc = frames
                .iter()
                .rev()
                .find(|(path, ..)| !is_foreign_frame(path))
                .or_else(|| frames.last())
                .cloned();
            out.push(Diagnostic::new(&body.join("\n")).at(loc).for_test(name));
        }
        if titled.is_empty() {
            for (_, entry) in named {
                let (id, msg) = entry.split_once(" - ").unwrap_or((entry, "failed"));
                let mut diag = Diagnostic::new(msg).for_test(id);
                diag.file = id.split("::").next().map(ToString::to_string);
                out.push(diag);
            }
        }
    }
    out
}

/// Failing suites and tests from Vitest's default reporter (standard output plus standard error).
pub fn parse_vitest(raw: &str) -> Vec<Diagnostic> {
    let text = strip_ansi(raw);
    let mut out = Vec::new();
    let mut headers: Vec<&str> = Vec::new();
    let mut body: Vec<&str> = Vec::new();
    for line in text.lines().chain(["⎯⎯"]) {
        let header = line.trim_start().strip_prefix("FAIL  ");
        let is_rule = line.starts_with("⎯⎯");
        if is_rule || (header.is_some() && !body.is_empty()) {
            let loc = body
                .iter()
                .filter_map(|l| l.trim_start().strip_prefix("❯ "))
                .filter_map(|l| parse_location(l.rsplit(' ').next().unwrap_or(l)))
                .find(|(path, ..)| !is_foreign_frame(path));
            // Tests that failed identically share one body under several headers.
            for name in headers.drain(..) {
                let mut diag = Diagnostic::new(&body.join("\n")).at(loc.clone());
                if diag.file.is_none() {
                    let id = name.rsplit("| ").next().unwrap_or(name);
                    let file = id.split(" > ").next().unwrap_or(id);
                    diag.file = file.split(" [ ").next().map(|f| f.trim().to_string());
                }
                out.push(diag.for_test(name));
            }
            body.clear();
        }
        if let Some(name) = header {
            headers.push(name);
        } else if !is_rule && !headers.is_empty() {
            body.push(line);
        }
    }
    out
}

/// Failing tests from `node --test --test-reporter=tap`.
pub fn parse_node_tap(raw: &str) -> Vec<Diagnostic> {
    let text = strip_ansi(raw);
    let mut out = Vec::new();
    // What the file itself printed when it could not even start.
    let mut printed: Vec<&str> = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        if let Some(said) = line.strip_prefix("# ") {
            if !said.starts_with("Subtest: ") {
                printed.push(said);
            }
            continue;
        }
        let Some((_, name)) = trimmed
            .strip_prefix("not ok ")
            .and_then(|rest| rest.split_once(" - "))
        else {
            if trimmed.starts_with("ok ") {
                printed.clear();
            }
            continue;
        };
        let (mut place, mut container) = (None, false);
        let mut message = String::new();
        // `key: value`, or `key: |-` and the text below it with more indentation.
        let mut in_error = None;
        while let Some(field) = lines.next_if(|l| l.trim() != "...") {
            let depth = field.len() - field.trim_start().len();
            let body = field.trim();
            if let Some(at) = in_error {
                if depth > at || body.is_empty() {
                    message.push_str(body);
                    message.push('\n');
                    continue;
                }
                in_error = None;
            }
            let Some((key, value)) = body.split_once(": ") else {
                continue;
            };
            let value = value.trim_matches('\'').replace("\\\\", "/");
            match key {
                "location" => place = parse_location(&value),
                "failureType" => container = value == "subtestsFailed",
                "error" if value.starts_with(['|', '>']) => in_error = Some(depth),
                "error" => message = format!("{value}\n"),
                "expected" | "actual" => message.push_str(&format!("{key}: {value}\n")),
                _ => {}
            }
        }
        if container {
            continue;
        }
        if message.trim() == "test failed" && !printed.is_empty() {
            message = printed.join("\n");
        }
        printed.clear();
        out.push(Diagnostic::new(&message).at(place).for_test(name));
    }
    out
}

/// `src/a.ts(3,5): error TS2322: ...`, with the indented lines that explain the types.
pub fn parse_tsc(raw: &str) -> Vec<Diagnostic> {
    let text = strip_ansi(raw);
    let mut found: Vec<(Option<Location>, String, String)> = Vec::new();
    for line in text.lines() {
        if let Some((head, rest)) = line.split_once("): error ")
            && let Some((file, pos)) = head.rsplit_once('(')
            && let Some((l, c)) = pos.split_once(',')
            && let (Ok(l), Ok(c)) = (l.parse(), c.parse())
            && let Some((code, msg)) = rest.split_once(": ")
        {
            let loc = (file.trim().replace('\\', "/"), l, Some(c));
            found.push((Some(loc), code.to_string(), msg.to_string()));
        } else if let Some((code, msg)) =
            line.strip_prefix("error ").and_then(|r| r.split_once(": "))
        {
            found.push((None, code.to_string(), msg.to_string()));
        } else if line.starts_with("  ")
            && let Some((_, _, msg)) = found.last_mut()
        {
            msg.push('\n');
            msg.push_str(line);
        }
    }
    found
        .into_iter()
        .map(|(loc, code, msg)| Diagnostic::new(&msg).at(loc).with_code(&code))
        .collect()
}

/// `src/a.py:3: error: ...  [code]`, folding `note:` lines into the error they explain.
pub fn parse_mypy(raw: &str) -> Vec<Diagnostic> {
    let text = strip_ansi(raw);
    let mut found: Vec<(Option<Location>, String)> = Vec::new();
    for line in text.lines() {
        if let Some((head, msg)) = line.split_once(": error: ") {
            found.push((parse_location(head), msg.to_string()));
        } else if let Some((_, note)) = line.split_once(": note: ")
            && let Some((_, msg)) = found.last_mut()
        {
            msg.push_str("\nnote: ");
            msg.push_str(note);
        }
    }
    found
        .into_iter()
        .map(|(loc, msg)| {
            let code = msg
                .lines()
                .next()
                .and_then(|l| l.strip_suffix(']'))
                .and_then(|l| l.rsplit_once("  ["))
                .map_or(String::new(), |(_, c)| c.to_string());
            Diagnostic::new(&msg).at(loc).with_code(&code)
        })
        .collect()
}

/// Ruff in both its one-line (`a.py:1:8: F401 ...`) and its framed (` --> a.py:1:8`) formats.
pub fn parse_ruff(raw: &str) -> Vec<Diagnostic> {
    let text = strip_ansi(raw);
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let (loc, msg) = if let Some(path) = line.trim_start().strip_prefix("--> ")
            && i > 0
        {
            (parse_location(path), lines[i - 1])
        } else if let Some((head, msg)) = line.split_once(": ") {
            (parse_location(head).filter(|l| l.2.is_some()), msg)
        } else {
            continue;
        };
        if loc.is_some() {
            let code = msg.split([' ', ':']).next().unwrap_or("");
            out.push(Diagnostic::new(msg).at(loc).with_code(code));
        }
    }
    out
}

/// ESLint's default reporter: a path line followed by indented `line:col  severity  message  rule`.
pub fn parse_eslint(raw: &str) -> Vec<Diagnostic> {
    let text = strip_ansi(raw);
    let mut out = Vec::new();
    let mut file = "";
    for line in text.lines() {
        if !line.starts_with(' ') {
            file = line.trim();
            continue;
        }
        let Some((pos, rest)) = line.trim().split_once("  ") else {
            continue;
        };
        let Some((l, c)) = pos.trim().split_once(':') else {
            continue;
        };
        if let (Ok(l), Ok(c)) = (l.parse(), c.parse()) {
            let rest = rest.trim();
            let code = rest.rsplit_once("  ").map_or("", |(_, rule)| rule);
            let loc = (file.replace('\\', "/"), l, Some(c));
            out.push(Diagnostic::new(rest).at(Some(loc)).with_code(code));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(d: &Diagnostic) -> (&str, usize) {
        (d.file.as_deref().unwrap_or("-"), d.line.unwrap_or(0))
    }

    fn names(diags: &[Diagnostic]) -> Vec<&str> {
        diags.iter().filter_map(|d| d.test.as_deref()).collect()
    }

    #[test]
    fn rustc_blocks_keep_types_and_skip_summaries() {
        let raw = "   Compiling x v0.1.0\nwarning: unused\n --> src\\w.rs:1:1\n\nerror[E0308]: mismatched types\n --> src\\lib.rs:2:5\n  |\n1 | fn a() -> u32 {\n  |           --- expected `u32`\n2 |     \"x\"\n  |     ^^^ expected `u32`, found `&str`\n\nerror[E0308]: mismatched types\n --> src\\lib.rs:2:5\n  |\n1 | fn a() -> u32 {\n  |           --- expected `u32`\n2 |     \"x\"\n  |     ^^^ expected `u32`, found `&str`\n\nFor more information about this error, try `rustc --explain E0308`.\nerror: could not compile `x` (lib) due to 1 previous error\n";
        let d = parse_rustc(raw);
        assert_eq!(d.len(), 1, "the lib and lib-test copies are merged: {d:?}");
        assert_eq!(at(&d[0]), ("src/lib.rs", 2));
        assert_eq!(d[0].code.as_deref(), Some("E0308"));
        assert!(d[0].message.contains("found `&str`"));
    }

    #[test]
    fn cargo_errors_without_location_keep_their_cause() {
        let d = parse_rustc(
            "error: failed to parse manifest at `C:\\x\\Cargo.toml`\n\nCaused by:\n  missing field `name`\n",
        );
        assert_eq!(d.len(), 1);
        assert!(d[0].message.contains("missing field `name`"));

        let d = parse_rustc(
            "error: test failed, to rerun pass `--lib`\n\nCaused by:\n  process didn't exit successfully (exit code: 0xc00000fd, STATUS_STACK_OVERFLOW)\n",
        );
        assert!(d[0].message.contains("STATUS_STACK_OVERFLOW"));
        assert!(parse_rustc("error: test failed, to rerun pass `--lib`\n").is_empty());
    }

    #[test]
    fn libtest_covers_panics_results_should_panic_and_doctests() {
        let raw = "test tests::a ... FAILED\ntest tests::silent ... FAILED\n\nfailures:\n\n---- tests::a stdout ----\nfailures:\nnot a header\n\nthread 'tests::a' (12) panicked at crates\\x\\src\\lib.rs:10:9:\nassertion `left == right` failed: NEEDLE\n  left: 1\n right: 2\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n---- tests::old stdout ----\nthread 'tests::old' panicked at 'boom, then', src/old.rs:3:4\n\n---- tests::res stdout ----\nError: \"plain\"\n\n---- tests::sp stdout ----\nnote: test did not panic as expected at src/lib.rs:40:8\n\n---- src\\lib.rs - add (line 7) stdout ----\nerror[E0425]: cannot find value\n\n\nfailures:\n    tests::a\n    tests::old\n\ntest result: FAILED. 0 passed; 5 failed\n";
        let d = parse_libtest(raw);
        assert_eq!(
            names(&d),
            [
                "tests::a",
                "tests::old",
                "tests::res",
                "tests::sp",
                "src\\lib.rs - add (line 7)",
                "tests::silent"
            ]
        );
        assert_eq!(at(&d[0]), ("crates/x/src/lib.rs", 10));
        assert!(d[0].message.contains("NEEDLE") && d[0].message.contains("right: 2"));
        assert_eq!(at(&d[1]), ("src/old.rs", 3));
        assert!(d[2].message.contains("plain"));
        assert_eq!(at(&d[3]), ("src/lib.rs", 40));
        assert_eq!(at(&d[4]), ("src/lib.rs", 7));
    }

    #[test]
    fn pytest_failures_fixture_errors_and_collection_errors() {
        let d = parse_pytest(include_str!("../tests/fixtures/pytest_fail.txt"));
        assert_eq!(
            names(&d),
            [
                "tests/test_a.py::TestThing::test_param[2]",
                "tests/test_a.py::test_deep",
                "tests/test_a.py::test_setup"
            ]
        );
        assert_eq!(at(&d[0]), ("tests/test_a.py", 5));
        assert!(d[0].message.contains("{'a': 2} != {'a': 1}"));
        assert_eq!(at(&d[1]), ("tests/test_a.py", 7));
        assert!(d[1].message.contains("NEEDLE_DEEP boom"));
        assert!(d[2].message.contains("NEEDLE_FIXTURE"));

        let d = parse_pytest(include_str!("../tests/fixtures/pytest_collect.txt"));
        assert_eq!(names(&d), ["tests/test_b.py"]);
        assert_eq!(at(&d[0]), ("tests/test_b.py", 1));
        assert!(d[0].message.contains("No module named 'nope_missing'"));
    }

    #[test]
    fn vitest_failures_shared_bodies_and_broken_suites() {
        let d = parse_vitest(include_str!("../tests/fixtures/vitest_fail.txt"));
        assert_eq!(
            names(&d),
            [
                "src/b.test.ts [ src/b.test.ts ]",
                "src/a.test.ts > suite one > adds > things",
                "src/a.test.ts > suite one > throws",
                "src/a.test.ts > suite one > object",
                "src/a.test.ts > suite one > same 1",
                "src/a.test.ts > suite one > same 2"
            ]
        );
        assert_eq!(at(&d[0]), ("src/b.test.ts", 1));
        assert!(d[0].message.contains("Cannot find module './missing'"));
        assert_eq!(at(&d[1]), ("src/a.test.ts", 4));
        assert_eq!(at(&d[2]), ("src/sum.ts", 2));
        assert!(d[3].message.contains("+   \"b\": 2,"));
        assert_eq!(at(&d[4]), at(&d[5]));
    }

    #[test]
    fn typescript_python_and_eslint_checkers() {
        let d = parse_tsc(
            "src/a.ts(3,5): error TS2322: Type 'X' is not assignable to type 'Y'.\n  Types of property 'k' are incompatible.\n    Type 'string' is not assignable to type 'number'.\nerror TS5023: Unknown compiler option 'zz'.\n",
        );
        assert_eq!(at(&d[0]), ("src/a.ts", 3));
        assert!(d[0].message.contains("Type 'string' is not assignable"));
        assert_eq!(d[1].code.as_deref(), Some("TS5023"));

        let d = parse_mypy(
            "src\\m.py:3: error: Incompatible return value type (got \"int\", expected \"str\")  [return-value]\nsrc\\m.py:3: note: hint\nFound 1 error in 1 file\n",
        );
        assert_eq!(at(&d[0]), ("src/m.py", 3));
        assert_eq!(d[0].code.as_deref(), Some("return-value"));
        assert!(d[0].message.contains("note: hint"));

        let framed = parse_ruff(
            "F401 [*] `os` imported but unused\n --> src\\m.py:1:8\n  |\n1 | import os\nhelp: Remove unused import: `os`\n",
        );
        let concise =
            parse_ruff("src\\m.py:1:8: F401 [*] `os` imported but unused\nFound 1 error.\n");
        assert_eq!(framed, concise);
        assert_eq!(framed[0].code.as_deref(), Some("F401"));

        let d = parse_eslint(
            "\nC:\\p\\a.js\n  3:5  error  'x' is not defined  no-undef\n\n✖ 1 problem\n",
        );
        assert_eq!(at(&d[0]), ("C:/p/a.js", 3));
        assert_eq!(d[0].code.as_deref(), Some("no-undef"));
    }

    #[test]
    fn node_tap_gives_the_innermost_failure_with_its_values() {
        let raw = "TAP version 13\n# Subtest: g\n    # Subtest: inner\n    not ok 1 - inner\n      ---\n      location: 'C:\\\\r\\\\a.test.mjs:4:3'\n      failureType: 'testCodeFailure'\n      error: |-\n        Expected values to be strictly equal:\n        \n        3 !== 8\n        \n      code: 'ERR_ASSERTION'\n      expected: 8\n      actual: 3\n      ...\n    1..1\nnot ok 1 - g\n  ---\n  failureType: 'subtestsFailed'\n  error: '1 subtest failed'\n  ...\n# SyntaxError: bad\nnot ok 2 - b.mjs\n  ---\n  failureType: 'testCodeFailure'\n  error: 'test failed'\n  ...\n";
        let found = parse_node_tap(raw);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].file.as_deref(), Some("C:/r/a.test.mjs"));
        assert_eq!(found[0].line, Some(4));
        assert!(found[0].message.contains("3 !== 8") && found[0].message.contains("expected: 8"));
        assert!(found[1].message.contains("SyntaxError"));
    }
}
