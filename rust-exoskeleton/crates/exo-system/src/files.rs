//! Moving, copying and putting files in the Recycle Bin, with a journal to take it back.
//! Nothing here overwrites or deletes for good.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use exo_core::config::ControlPaths;
use exo_core::privacy::is_sensitive_path;
use exo_core::{ExoError, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileOp {
    Move,
    Copy,
    Trash,
    /// The journal entry it names was taken back.
    Undo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChange {
    pub undo_id: String,
    pub op: FileOp,
    pub from: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<PathBuf>,
}

fn journal(paths: &ControlPaths) -> PathBuf {
    paths.control_root.join("audit").join("files.jsonl")
}

fn note(paths: &ControlPaths, change: &FileChange) -> Result<()> {
    let path = journal(paths);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(format!("{}\n", serde_json::to_string(change)?).as_bytes())?;
    Ok(())
}

fn read_journal(paths: &ControlPaths) -> Vec<FileChange> {
    fs::read_to_string(journal(paths))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Changes that can still be taken back, newest first.
pub fn recent(paths: &ControlPaths, limit: usize) -> Vec<FileChange> {
    let all = read_journal(paths);
    let undone: Vec<&str> = all
        .iter()
        .filter(|c| c.op == FileOp::Undo)
        .map(|c| c.undo_id.as_str())
        .collect();
    all.iter()
        .rev()
        .filter(|c| c.op != FileOp::Undo && !undone.contains(&c.undo_id.as_str()))
        .take(limit)
        .cloned()
        .collect()
}

fn existing(path: &Path) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| ExoError::NotFound(format!("{} does not exist", path.display())))?;
    if is_sensitive_path(path) {
        return Err(ExoError::PrivacyBlocked(format!(
            "{} holds credentials and is not touched",
            path.display()
        )));
    }
    if path.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        return Err(ExoError::InvalidInput(
            "a whole drive is not a file".to_string(),
        ));
    }
    // A link is itself, not what it points to.
    if meta.is_symlink() {
        return Ok(std::path::absolute(path)?);
    }
    Ok(dunce(fs::canonicalize(path)?))
}

/// Without the `\\?\` that Windows adds and other programs reject.
fn dunce(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => path,
    }
}

/// A place where nothing is yet, in its one true spelling: short names, links and letter case
/// would hide that it is inside another folder.
fn free(path: &Path) -> Result<PathBuf> {
    if fs::symlink_metadata(path).is_ok() {
        return Err(ExoError::InvalidInput(format!(
            "{} already exists; nothing is overwritten",
            path.display()
        )));
    }
    let path = std::path::absolute(path)?;
    let there = path
        .ancestors()
        .find_map(|p| Some((p, fs::canonicalize(p).ok()?)));
    Ok(match there {
        Some((known, real)) => match path.strip_prefix(known) {
            Ok(rest) => dunce(real).join(rest),
            Err(_) => path,
        },
        None => path,
    })
}

fn make_parent(path: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if meta.is_symlink() {
        return Err(ExoError::InvalidInput(format!(
            "{} is a link; copy what it points to instead",
            from.display()
        )));
    }
    if !meta.is_dir() {
        fs::copy(from, to)?;
        return Ok(());
    }
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        exo_core::task::check()?;
        copy_tree(&entry.path(), &to.join(entry.file_name()))?;
    }
    Ok(())
}

/// Does one change and returns how to name it to take it back.
pub fn change(
    paths: &ControlPaths,
    op: FileOp,
    from: &Path,
    to: Option<&Path>,
) -> Result<FileChange> {
    let from = existing(from)?;
    let to = match (op, to) {
        (FileOp::Move | FileOp::Copy, Some(to)) => {
            // Into a folder that exists: with its own name.
            let to = match from.file_name() {
                Some(name) if to.is_dir() => to.join(name),
                _ => to.to_path_buf(),
            };
            let to = free(&to)?;
            if to.starts_with(&from) {
                return Err(ExoError::InvalidInput(
                    "a folder cannot go inside itself".to_string(),
                ));
            }
            make_parent(&to)?;
            Some(to)
        }
        (FileOp::Move | FileOp::Copy, None) => {
            return Err(ExoError::InvalidInput("this change needs 'to'".to_string()));
        }
        _ => None,
    };
    match (op, &to) {
        (FileOp::Move, Some(to)) => fs::rename(&from, to).map_err(|e| {
            if e.kind() == std::io::ErrorKind::CrossesDevices {
                ExoError::InvalidInput(
                    "the destination is on another drive: copy it, check it and send the original to the Recycle Bin".to_string(),
                )
            } else {
                e.into()
            }
        })?,
        (FileOp::Copy, Some(to)) => {
            if let Err(e) = copy_tree(&from, to) {
                // Half a copy is worse than none, and it is ours.
                let _ = if to.is_dir() { fs::remove_dir_all(to) } else { fs::remove_file(to) };
                return Err(e);
            }
        }
        (FileOp::Trash, _) => trash::send(&from)?,
        _ => return Err(ExoError::InvalidInput("unknown file change".to_string())),
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let done = FileChange {
        undo_id: format!("f{nanos:x}"),
        op,
        from,
        to,
    };
    note(paths, &done)?;
    Ok(done)
}

/// Takes back a change of the journal, or refuses if something else is in the way.
pub fn undo(paths: &ControlPaths, id: &str) -> Result<FileChange> {
    let found = recent(paths, usize::MAX)
        .into_iter()
        .find(|c| c.undo_id == id.trim())
        .ok_or_else(|| {
            ExoError::NotFound(format!("change '{id}' is not there or was already undone"))
        })?;
    match (found.op, &found.to) {
        (FileOp::Move, Some(to)) => {
            existing(to)?;
            let from = free(&found.from)?;
            make_parent(&from)?;
            fs::rename(to, from)?;
        }
        // The copy may have been worked on since: it goes where it can be found.
        (FileOp::Copy, Some(to)) => trash::send(&existing(to)?)?,
        (FileOp::Trash, _) => trash::restore(&found.from)?,
        _ => {}
    }
    note(
        paths,
        &FileChange {
            op: FileOp::Undo,
            ..found.clone()
        },
    )?;
    Ok(found)
}

#[cfg(not(windows))]
mod trash {
    use std::process::Command;
    use std::time::Duration;

    use exo_core::proc::output_with_deadline;

    use super::*;

    fn gio(args: &[&std::ffi::OsStr]) -> Result<String> {
        let out = output_with_deadline(
            Command::new("gio").arg("trash").args(args),
            Duration::from_secs(60),
        )?;
        if !out.success {
            return Err(ExoError::InvalidInput(format!(
                "the trash is not available: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub fn send(path: &Path) -> Result<()> {
        gio(&[path.as_os_str()]).map(|_| ())
    }

    pub fn restore(original: &Path) -> Result<()> {
        make_parent(&free(original)?)?;
        let listed = gio(&["--list".as_ref()])?;
        let wanted = original.to_string_lossy();
        let uri = listed
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .filter(|(_, from)| *from == wanted)
            .map(|(uri, _)| uri)
            .next_back()
            .ok_or_else(|| ExoError::NotFound(format!("{wanted} is no longer in the trash")))?;
        gio(&["--restore".as_ref(), uri.as_ref()]).map(|_| ())
    }
}

#[cfg(windows)]
mod trash {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW,
        SHFileOperationW, SHQUERYRBINFO, SHQueryRecycleBinW,
    };
    use windows::core::PCWSTR;

    use super::*;

    const DRIVE_FIXED: u32 = 3;
    /// Something bigger may not fit in the bin, and then Windows deletes it for good.
    const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

    fn root_of(path: &Path) -> PathBuf {
        path.ancestors().last().unwrap_or(path).to_path_buf()
    }

    fn size_of_tree(path: &Path, room: u64) -> Option<u64> {
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.is_dir() {
            return Some(meta.len()).filter(|n| *n <= room);
        }
        let mut total = 0;
        for entry in fs::read_dir(path).ok()? {
            total += size_of_tree(&entry.ok()?.path(), room - total)?;
        }
        Some(total)
    }

    pub fn send(path: &Path) -> Result<()> {
        let refuse = |why: &str| {
            Err(ExoError::InvalidInput(format!(
                "{} was not touched: {why}, so it could not be recovered",
                path.display()
            )))
        };
        let root: Vec<u16> = root_of(path).as_os_str().encode_wide().chain([0]).collect();
        let mut info = SHQUERYRBINFO {
            cbSize: size_of::<SHQUERYRBINFO>() as u32,
            ..Default::default()
        };
        let has_bin = unsafe {
            GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_FIXED
                && SHQueryRecycleBinW(PCWSTR(root.as_ptr()), &mut info).is_ok()
        };
        if !has_bin {
            return refuse("its drive has no Recycle Bin");
        }
        if size_of_tree(path, MAX_BYTES).is_none() {
            return refuse("it is bigger than 2 GB or cannot be read whole");
        }
        // A list that ends with two zeroes.
        let from: Vec<u16> = path.as_os_str().encode_wide().chain([0, 0]).collect();
        let mut op = SHFILEOPSTRUCTW {
            wFunc: FO_DELETE,
            pFrom: PCWSTR(from.as_ptr()),
            fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
            ..Default::default()
        };
        let code = unsafe { SHFileOperationW(&mut op) };
        if code != 0 || op.fAnyOperationsAborted.as_bool() || fs::symlink_metadata(path).is_ok() {
            return refuse(&format!(
                "Windows refused (code {code}); a program may have it open"
            ));
        }
        if find(path).is_none() {
            return Err(ExoError::IntegrityMismatch(format!(
                "{} left its place but is not in the Recycle Bin",
                path.display()
            )));
        }
        Ok(())
    }

    /// The bin keeps `$Ixxxx` with the original path and date next to `$Rxxxx` with the content.
    fn find(original: &Path) -> Option<(PathBuf, PathBuf)> {
        let wanted = original.to_string_lossy().to_lowercase();
        let bins = fs::read_dir(root_of(original).join("$Recycle.Bin")).ok()?;
        bins.filter_map(|user| fs::read_dir(user.ok()?.path()).ok())
            .flatten()
            .filter_map(|entry| {
                let info = entry.ok()?.path();
                let rest = info.file_name()?.to_str()?.strip_prefix("$I")?.to_string();
                let data = fs::read(&info).ok()?;
                let number =
                    |at: usize| Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?));
                // Version 2: version, size, date, length of the path, path.
                (number(0)? == 2).then_some(())?;
                let units: Vec<u16> = data
                    .get(28..)?
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .take_while(|u| *u != 0)
                    .collect();
                let content = info.with_file_name(format!("$R{rest}"));
                (String::from_utf16_lossy(&units).to_lowercase() == wanted
                    && fs::symlink_metadata(&content).is_ok())
                .then_some((number(16)?, info, content))
            })
            .max_by_key(|(date, ..)| *date)
            .map(|(_, info, content)| (info, content))
    }

    pub fn restore(original: &Path) -> Result<()> {
        let to = free(original)?;
        let (info, content) = find(original).ok_or_else(|| {
            ExoError::NotFound(format!(
                "{} is no longer in the Recycle Bin",
                original.display()
            ))
        })?;
        make_parent(&to)?;
        fs::rename(content, to)?;
        // Only the note about where it was; the file is back.
        let _ = fs::remove_file(info);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_change_can_be_taken_back() {
        let root = std::env::temp_dir().join(format!("tca_files_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("dir/sub")).expect("dirs");
        let paths = ControlPaths::from_root(root.join("control"));
        let (a, b, c) = (root.join("a.txt"), root.join("n/b.txt"), root.join("dir"));
        fs::write(&a, "first").expect("a");
        fs::write(c.join("sub/x"), "deep").expect("x");

        let moved = change(&paths, FileOp::Move, &a, Some(&b)).expect("move");
        assert!(!a.exists() && fs::read_to_string(&b).expect("b") == "first");
        fs::write(&a, "newer").expect("a");
        assert!(
            undo(&paths, &moved.undo_id).is_err(),
            "never over a newer file"
        );
        assert!(change(&paths, FileOp::Move, &b, Some(&a)).is_err());
        fs::remove_file(&a).expect("rm");
        undo(&paths, &moved.undo_id).expect("undo");
        assert_eq!(fs::read_to_string(&a).expect("a"), "first");
        assert!(undo(&paths, &moved.undo_id).is_err(), "only once");

        change(&paths, FileOp::Copy, &c, Some(&root.join("dir2"))).expect("copy");
        assert_eq!(
            fs::read_to_string(root.join("dir2/sub/x")).expect("x"),
            "deep"
        );
        assert!(change(&paths, FileOp::Copy, &c, Some(&c.join("in"))).is_err());

        if cfg!(windows) {
            let gone = change(&paths, FileOp::Trash, &c, None).expect("trash");
            assert!(!c.exists());
            assert_eq!(recent(&paths, 9).len(), 2);
            undo(&paths, &gone.undo_id).expect("untrash");
            assert_eq!(fs::read_to_string(c.join("sub/x")).expect("x"), "deep");
        }
        let _ = fs::remove_dir_all(root);
    }
}
