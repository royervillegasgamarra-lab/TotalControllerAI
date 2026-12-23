//! The `apply_patch` format (`*** Begin Patch`), turned into edit operations so that it goes
//! through the same transaction as any other edit.

use exo_core::{ExoError, Result};

use crate::edit_tx::FileEditOp;

const UPDATE: &str = "*** Update File: ";
const ADD: &str = "*** Add File: ";
const DELETE: &str = "*** Delete File: ";
const MOVE: &str = "*** Move to: ";

fn bad(line: usize, why: &str) -> ExoError {
    ExoError::InvalidInput(format!("Patch line {}: {why}", line + 1))
}

#[derive(Default)]
struct Hunk {
    anchor: Option<String>,
    old: Vec<String>,
    new: Vec<String>,
}

impl Hunk {
    fn into_op(self, path: &str) -> Option<FileEditOp> {
        (self.old != self.new).then(|| FileEditOp {
            path: path.to_string(),
            old_text: self.old.join("\n"),
            new_text: self.new.join("\n"),
            after: self.anchor,
            whole_lines: true,
            ..FileEditOp::default()
        })
    }
}

pub fn parse_patch(text: &str) -> Result<Vec<FileEditOp>> {
    let lines: Vec<&str> = text
        .trim()
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    let inside = |line: &&str| !matches!(line.trim(), "*** Begin Patch" | "*** End Patch");
    let mut ops: Vec<FileEditOp> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let at = i;
        i += 1;
        if !inside(&line) || line.trim().is_empty() {
            continue;
        }
        if let Some(path) = line.strip_prefix(DELETE) {
            ops.push(FileEditOp {
                path: path.trim().to_string(),
                delete: true,
                ..FileEditOp::default()
            });
        } else if let Some(path) = line.strip_prefix(ADD) {
            let mut body = String::new();
            while let Some(text) = lines.get(i).and_then(|l| l.strip_prefix('+')) {
                body.push_str(text);
                body.push('\n');
                i += 1;
            }
            ops.push(FileEditOp {
                path: path.trim().to_string(),
                new_text: body,
                must_be_new: true,
                ..FileEditOp::default()
            });
        } else if let Some(path) = line.strip_prefix(UPDATE) {
            let path = path.trim();
            let target = lines.get(i).and_then(|l| l.strip_prefix(MOVE));
            i += usize::from(target.is_some());
            let mut hunk = Hunk::default();
            let before = ops.len();
            while let Some(line) = lines.get(i) {
                if line.starts_with("*** End of File") {
                    i += 1;
                    continue;
                }
                if line.starts_with("*** ") {
                    break;
                }
                if let Some(anchor) = line.strip_prefix("@@") {
                    ops.extend(std::mem::take(&mut hunk).into_op(path));
                    // `@@ -1,4 +1,5 @@ fn x` of a normal diff also works.
                    let anchor = match anchor.rsplit_once("@@") {
                        Some((numbers, rest)) if numbers.trim().starts_with('-') => rest,
                        _ => anchor,
                    };
                    let anchor = anchor.trim();
                    hunk.anchor = (!anchor.is_empty()).then(|| anchor.to_string());
                } else {
                    let (mark, rest) = line.split_at_checked(1).unwrap_or((" ", ""));
                    match mark {
                        " " => {
                            hunk.old.push(rest.to_string());
                            hunk.new.push(rest.to_string());
                        }
                        "-" => hunk.old.push(rest.to_string()),
                        "+" => hunk.new.push(rest.to_string()),
                        _ => {
                            return Err(bad(
                                i,
                                "each line of a change starts with ' ', '-' or '+'",
                            ));
                        }
                    }
                }
                i += 1;
            }
            ops.extend(hunk.into_op(path));
            if let Some(target) = target {
                ops.push(FileEditOp {
                    path: path.to_string(),
                    move_to: Some(target.trim().to_string()),
                    ..FileEditOp::default()
                });
            }
            if ops.len() == before {
                return Err(bad(at, "this file has no changes"));
            }
        } else {
            return Err(bad(
                at,
                "expected '*** Update File: ', '*** Add File: ' or '*** Delete File: '",
            ));
        }
    }
    if ops.is_empty() {
        return Err(ExoError::InvalidInput("The patch is empty".to_string()));
    }
    Ok(ops)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_of_change_becomes_an_operation() {
        let ops = parse_patch(
            "*** Begin Patch\n*** Update File: src/a.rs\n*** Move to: src/b.rs\n@@ fn one() {\n     let x = 1;\n-    x\n+    x + 1\n@@ -9,1 +9,2 @@\n+// end\n*** Add File: n.txt\n+hi\n+\n*** Delete File: old.txt\n*** End Patch\n",
        )
        .expect("valid patch");
        assert_eq!(ops.len(), 5);
        assert_eq!(ops[0].after.as_deref(), Some("fn one() {"));
        assert_eq!(ops[0].old_text, "    let x = 1;\n    x");
        assert_eq!(ops[0].new_text, "    let x = 1;\n    x + 1");
        assert_eq!(
            (ops[1].after.as_deref(), ops[1].old_text.as_str()),
            (None, "")
        );
        assert_eq!(ops[2].move_to.as_deref(), Some("src/b.rs"));
        assert_eq!(
            (ops[3].new_text.as_str(), ops[3].must_be_new),
            ("hi\n\n", true)
        );
        assert!(ops[4].delete);
        for broken in [
            "",
            "*** Update File: a\n",
            "hello",
            "*** Update File: a\nxyz",
        ] {
            assert!(parse_patch(broken).is_err(), "{broken}");
        }
    }
}
