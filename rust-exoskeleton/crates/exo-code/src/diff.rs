//! Line differences between two versions of a file, and the short hash that names a version.

use sha2::{Digest, Sha256};

/// Largest table for the exact comparison; past it the changed block is shown whole.
const MAX_CELLS: usize = 4_000_000;

/// Names a version of a file. Twelve hexadecimal digits are plenty to notice a change.
pub fn content_hash(raw: &str) -> String {
    format!("{:x}", Sha256::digest(raw.as_bytes()))[..12].to_string()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Same,
    Removed,
    Added,
}

/// Lines equal at the start and at the end.
fn common_ends(old: &[&str], new: &[&str]) -> (usize, usize) {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (head, tail)
}

/// First and last changed line of `new`, counted from 1. A pure deletion points at the line that
/// took its place.
pub fn changed_range(old: &str, new: &str) -> Option<(usize, usize)> {
    if old == new {
        return None;
    }
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let (head, tail) = common_ends(&a, &b);
    let first = (head + 1).min(b.len().max(1));
    Some((first, (b.len() - tail).max(first)))
}

fn line_ops<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<(Kind, &'a str)> {
    let (head, tail) = common_ends(old, new);
    let (a, b) = (&old[head..old.len() - tail], &new[head..new.len() - tail]);
    let mut out: Vec<(Kind, &str)> = old[..head].iter().map(|l| (Kind::Same, *l)).collect();
    let width = b.len() + 1;
    if (a.len() + 1) * width > MAX_CELLS {
        out.extend(a.iter().map(|l| (Kind::Removed, *l)));
        out.extend(b.iter().map(|l| (Kind::Added, *l)));
    } else {
        // Longest common subsequence, from the end so it can be walked forwards.
        let mut len = vec![0u32; (a.len() + 1) * width];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                len[i * width + j] = if a[i] == b[j] {
                    len[(i + 1) * width + j + 1] + 1
                } else {
                    len[(i + 1) * width + j].max(len[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < a.len() || j < b.len() {
            if i < a.len() && j < b.len() && a[i] == b[j] {
                out.push((Kind::Same, a[i]));
                (i, j) = (i + 1, j + 1);
            } else if j == b.len()
                || (i < a.len() && len[(i + 1) * width + j] >= len[i * width + j + 1])
            {
                out.push((Kind::Removed, a[i]));
                i += 1;
            } else {
                out.push((Kind::Added, b[j]));
                j += 1;
            }
        }
    }
    out.extend(old[old.len() - tail..].iter().map(|l| (Kind::Same, *l)));
    out
}

/// Unified diff without file headers. Empty when both are equal.
pub fn unified(old: &str, new: &str, context: usize) -> String {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let ops = line_ops(&a, &b);
    let changed: Vec<usize> = (0..ops.len()).filter(|&i| ops[i].0 != Kind::Same).collect();
    let mut out = String::new();
    let mut next = 0;
    while next < changed.len() {
        let from = changed[next].saturating_sub(context);
        let mut to = changed[next] + context;
        while next < changed.len() && changed[next] <= to + context {
            to = changed[next] + context;
            next += 1;
        }
        let to = (to + 1).min(ops.len());
        let count = |range: &[(Kind, &str)], skip: Kind| {
            range.iter().filter(|(kind, _)| *kind != skip).count()
        };
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            count(&ops[..from], Kind::Added) + 1,
            count(&ops[from..to], Kind::Added),
            count(&ops[..from], Kind::Removed) + 1,
            count(&ops[from..to], Kind::Removed),
        ));
        for (kind, line) in &ops[from..to] {
            out.push(match kind {
                Kind::Same => ' ',
                Kind::Removed => '-',
                Kind::Added => '+',
            });
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_only_what_changed_with_its_place() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
        let new = "a\nB\nc\nd\ne\nf\ng\nh\nx\ni\nj\n";
        assert_eq!(
            unified(old, new, 1),
            "@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n@@ -8,2 +8,3 @@\n h\n+x\n i\n"
        );
        assert_eq!(unified(old, old, 3), "");
        assert_eq!(changed_range(old, new), Some((2, 9)));
        assert_eq!(changed_range("a\nb\n", "a\n"), Some((1, 1)));
        assert_eq!(changed_range("a\n", "a\n"), None);
        assert_eq!(unified("", "x\n", 3), "@@ -1,0 +1,1 @@\n+x\n");
    }
}
