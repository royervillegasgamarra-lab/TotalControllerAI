//! Small shared files, such as the lessons and the settings of the sessions.
//!
//! Each session has a server, and all of them read, change and write the same files. Here a change is
//! made by one at a time and is seen whole or not at all. A file that cannot be read is put aside,
//! never deleted, so that it does not stop every tool that needs it.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::admission::FileLock;
use crate::{ExoError, Result};

/// Changes take less than a millisecond; one that takes this long is stuck.
const LIMIT: Duration = Duration::from_secs(5);
/// Windows refuses to replace a file in the instant that somebody opens it.
const TRIES: u32 = 40;

/// The right to change what is in a folder. Not to be asked for again while it is held.
pub fn hold(folder: &Path) -> Result<FileLock> {
    FileLock::take(&folder.join(".change.lock"), LIMIT, "The shared memory")
}

fn insist<T>(mut action: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut left = TRIES;
    loop {
        match action() {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && left > 0 => {
                left -= 1;
                std::thread::sleep(Duration::from_millis(5));
            }
            other => return other,
        }
    }
}

/// `None` when there is no file, or when it was unreadable and was put aside.
pub fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let raw = match insist(|| fs::read(path)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ExoError::Io(e)),
    };
    let clean = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw);
    if let Ok(found) = serde_json::from_slice(clean) {
        return Ok(Some(found));
    }
    let aside = beside(path, &format!("broken-{}", crate::place::now_ms()));
    // If another session was faster, the good one is already in its place.
    let _ = fs::rename(path, aside);
    Ok(None)
}

fn beside(path: &Path, ending: &str) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.{ending}"))
}

/// Replaces a file. Whoever reads it finds the old one or the new one, and nothing in between.
pub fn write_text(path: &Path, text: &str) -> Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let turn = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = beside(path, &format!("{}-{turn}.tmp", std::process::id()));
    if fs::write(&tmp, text).is_err() {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(&tmp, text)?;
    }
    insist(|| fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

pub fn write<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    write_text(path, &serde_json::to_string_pretty(value)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_that_change_the_same_file_lose_nothing_and_nobody_reads_half() {
        let dir = std::env::temp_dir().join(format!("tca_shelf_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("list.json");
        std::thread::scope(|s| {
            for who in 0..4 {
                let (dir, file) = (&dir, &file);
                s.spawn(move || {
                    for n in 0..25 {
                        let _own = hold(dir).expect("turn");
                        let mut list: Vec<u32> = read(file).expect("read").unwrap_or_default();
                        list.push(who * 100 + n);
                        write(file, &list).expect("write");
                    }
                });
            }
            // Without asking for a turn, as whoever only looks.
            s.spawn(|| {
                let mut most = 0;
                while most < 100 {
                    let now = read::<Vec<u32>>(&file)
                        .expect("read")
                        .map_or(0, |l| l.len());
                    assert!(now >= most, "{now} after {most}");
                    most = now;
                    // The other tests of this process measure times.
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        });
        assert_eq!(
            fs::read_dir(&dir).expect("dir").count(),
            2,
            "nothing left over"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_broken_file_is_put_aside_and_the_work_goes_on() {
        let dir = std::env::temp_dir().join(format!("tca_shelf_bad_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("list.json");
        write_text(&file, "[1, 2").expect("write");
        assert_eq!(read::<Vec<u32>>(&file).expect("read"), None);
        let kept = fs::read_dir(&dir)
            .expect("dir")
            .flatten()
            .next()
            .expect("kept");
        assert_eq!(fs::read_to_string(kept.path()).expect("text"), "[1, 2");
        write(&file, &[7]).expect("write");
        assert_eq!(read::<Vec<u32>>(&file).expect("read"), Some(vec![7]));
        let _ = fs::remove_dir_all(dir);
    }
}
