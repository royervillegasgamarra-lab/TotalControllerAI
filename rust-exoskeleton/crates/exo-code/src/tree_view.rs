//! What git knows of a project, with the files as they are now, without writing anything in it.
//!
//! To compare the present files with a commit, git needs them as a tree. The tree, its files and
//! the index it is made with go to a folder of their own that is thrown away: whoever only looks
//! leaves the repository exactly as it was, also when it can only be read.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use exo_core::privacy::is_sensitive_path;
use exo_core::proc::{output_with_deadline, run_with_input};
use exo_core::{ExoError, Result, task};

const GIT_DEADLINE: Duration = Duration::from_secs(60);
/// A new file larger than this is data, not work to tell about, and only copying it is slow.
const MAX_NEW_FILE: u64 = 4 * 1024 * 1024;

fn bad(why: impl Into<String>) -> ExoError {
    ExoError::InvalidInput(why.into())
}

/// Where the tree of the present files is made.
struct Scratch {
    dir: PathBuf,
    /// The objects of the project, that the new ones are added to only in here.
    objects: PathBuf,
}

impl Scratch {
    fn index(&self) -> PathBuf {
        self.dir.join("index")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Git makes its objects read only, and Windows does not delete those.
        fn writable(dir: &Path) {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    writable(&path);
                } else if let Ok(meta) = entry.metadata() {
                    let mut may = meta.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    may.set_readonly(false);
                    let _ = fs::set_permissions(&path, may);
                }
            }
        }
        if cfg!(windows) {
            writable(&self.dir);
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A repository without the settings that would make it answer something else.
pub(crate) struct Git<'a> {
    at: &'a Path,
    scratch: Option<Scratch>,
}

impl<'a> Git<'a> {
    pub(crate) fn new(at: &'a Path) -> Self {
        Self { at, scratch: None }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        cmd.args(["-c", "core.quotepath=off", "-c", "core.longpaths=true"])
            .args(["-c", "core.safecrlf=false", "-c", "core.fsmonitor=false"])
            .args(args)
            .current_dir(self.at)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0");
        // As left by a hook that started this program.
        for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
            cmd.env_remove(key);
        }
        if let Some(scratch) = &self.scratch {
            cmd.env("GIT_INDEX_FILE", scratch.index())
                .env("GIT_OBJECT_DIRECTORY", scratch.dir.join("objects"))
                .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &scratch.objects);
        }
        cmd
    }

    fn raw(&self, args: &[&str], input: Option<&str>) -> Result<Vec<u8>> {
        let mut cmd = self.command(args);
        let out = match input {
            Some(text) => run_with_input(&mut cmd, text, GIT_DEADLINE)?,
            None => output_with_deadline(&mut cmd, GIT_DEADLINE)?,
        };
        task::check()?;
        if out.timed_out {
            return Err(ExoError::ResourceExhausted(format!(
                "git {} did not end",
                args[0]
            )));
        }
        if out.exit_code != Some(0) {
            let said = String::from_utf8_lossy(&out.stderr);
            return Err(bad(format!("git {}: {}", args[0], said.trim())));
        }
        Ok(out.stdout)
    }

    pub(crate) fn run(&self, args: &[&str]) -> Result<String> {
        let out = self.raw(args, None)?;
        Ok(String::from_utf8_lossy(&out).trim_end().to_string())
    }

    fn list(&self, args: &[&str]) -> Result<Vec<String>> {
        Ok(self
            .run(args)?
            .split('\0')
            .filter(|f| !f.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// The files as they are now, with what is not committed, as a tree that this value knows.
    /// Secrets, links and large new files stay out.
    pub(crate) fn look(&mut self) -> Result<String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let place = |name| {
            self.run(&["rev-parse", "--path-format=absolute", "--git-path", name])
                .map(PathBuf::from)
        };
        let (index, objects) = (place("index")?, place("objects")?);
        let scratch = Scratch {
            dir: std::env::temp_dir().join(format!(
                "tca_look_{}_{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )),
            objects,
        };
        fs::create_dir_all(scratch.dir.join("objects"))?;
        // It knows which files have not changed, so that they are not read again.
        if index.is_file() {
            fs::copy(index, scratch.index())?;
        }
        self.scratch = Some(scratch);

        let stays_out = |file: &str| {
            let path = self.at.join(file);
            is_sensitive_path(&path)
                || fs::symlink_metadata(&path)
                    .is_ok_and(|m| m.file_type().is_symlink() || m.len() > MAX_NEW_FILE)
        };
        let mut what = ".\0".to_string();
        for file in self.list(&["ls-files", "--others", "--exclude-standard", "-z"])? {
            if stays_out(&file) {
                what.push_str(&format!(
                    ":(exclude,literal){}\0",
                    file.trim_end_matches('/')
                ));
            }
        }
        // Through its input: there may be more names than fit in a command.
        let add = [
            "add",
            "--all",
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ];
        self.raw(&add, Some(&what))?;
        self.run(&["write-tree"])
    }

    pub(crate) fn head(&self) -> Result<String> {
        self.run(&["rev-parse", "--verify", "HEAD"])
    }

    /// The commit that a name written by an AI stands for.
    pub(crate) fn commit_of(&self, name: &str) -> Result<String> {
        let full = format!("{name}^{{commit}}");
        self.run(&["rev-parse", "--verify", "--end-of-options", &full])
            .map(|out| out.lines().last().unwrap_or_default().to_string())
            .map_err(|_| bad(format!("No commit '{name}'")))
    }

    /// Text of many files in one go, each one as `commit:path`. `None` when there is no such file,
    /// when it is not text or when it is larger than `max`.
    pub(crate) fn texts(&self, names: &[String], max: usize) -> Result<Vec<Option<String>>> {
        // A name with a line break would be read as two.
        let ask: String = names.iter().map(|n| n.replace('\n', "?") + "\n").collect();
        let out = self.raw(&["cat-file", "--batch"], Some(&ask))?;
        let mut rest = out.as_slice();
        let mut found = Vec::new();
        for _ in names {
            let end = rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
            let head = String::from_utf8_lossy(&rest[..end]).to_string();
            rest = rest.get(end + 1..).unwrap_or_default();
            let mut words = head.rsplit(' ');
            let size = words.next().and_then(|n| n.parse::<usize>().ok());
            let Some(size) = size.filter(|_| words.next() == Some("blob")) else {
                found.push(None);
                continue;
            };
            let body = rest.get(..size).unwrap_or_default();
            rest = rest.get(size + 1..).unwrap_or_default();
            let is_text = size <= max && !body.contains(&0);
            found.push(is_text.then(|| String::from_utf8_lossy(body).to_string()));
        }
        Ok(found)
    }

    /// Files of this folder that differ, named from the top of the repository.
    pub(crate) fn changed(&self, a: &str, b: &str) -> Result<Vec<String>> {
        self.list(&["diff", "--name-only", "--no-renames", "-z", a, b, "--", "."])
    }

    /// Where this folder is inside the repository, ending in `/`. Empty at the top.
    pub(crate) fn prefix(&self) -> Result<String> {
        self.run(&["rev-parse", "--show-prefix"])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything inside a folder, to see that nothing was written.
    fn contents(dir: &Path) -> Vec<(PathBuf, u64)> {
        let mut found = Vec::new();
        for entry in fs::read_dir(dir).expect("dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(contents(&path));
            } else {
                found.push((path, entry.metadata().expect("meta").len()));
            }
        }
        found.sort();
        found
    }

    #[test]
    fn looking_at_the_present_files_leaves_the_repository_as_it_was() {
        let repo = std::env::temp_dir().join(format!("tca_look_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&repo);
        fs::create_dir_all(repo.join("web/src")).expect("dir");
        let put = |file: &str, text: &str| fs::write(repo.join(file), text).expect("write");
        put("a.txt", "one\n");
        put("web/src/b.txt", "one\n");
        {
            let git = Git::new(&repo);
            git.run(&["init", "-q"]).expect("init");
            git.run(&["add", "--all"]).expect("add");
            let who = ["-c", "user.name=t", "-c", "user.email=t@localhost"];
            git.run(&[&who[..], &["commit", "-qm", "x"]].concat())
                .expect("commit");
        }
        put("a.txt", "two\n");
        put("web/src/b.txt", "two\n");
        put("web/new ñ.txt", "new\n");
        put(".env", "TOKEN=x\n");
        put("data.bin", &"x".repeat(MAX_NEW_FILE as usize + 1));

        let before = contents(&repo.join(".git"));
        let mut git = Git::new(&repo);
        let now = git.look().expect("look");
        let head = git.head().expect("head");
        assert_eq!(
            git.changed(&head, &now).expect("changed"),
            ["a.txt", "web/new ñ.txt", "web/src/b.txt"]
        );
        let names = ["a.txt", "web/new ñ.txt", "none"].map(|f| format!("{now}:{f}"));
        assert_eq!(
            git.texts(&names, 100).expect("texts"),
            [Some("two\n".to_string()), Some("new\n".to_string()), None]
        );
        let dir = git.scratch.as_ref().expect("scratch").dir.clone();
        assert!(dir.is_dir());
        drop(git);
        assert!(!dir.exists(), "nothing is left behind");
        assert_eq!(before, contents(&repo.join(".git")));

        // A folder of the repository has only its own.
        let web = repo.join("web");
        let mut git = Git::new(&web);
        let now = git.look().expect("look");
        assert_eq!(git.prefix().expect("prefix"), "web/");
        assert_eq!(
            git.changed(&head, &now).expect("changed"),
            ["web/new ñ.txt", "web/src/b.txt"]
        );
        drop(git);
        let _ = fs::remove_dir_all(repo);
    }
}
