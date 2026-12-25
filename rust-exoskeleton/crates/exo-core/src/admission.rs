//! Who may start something heavy (a build, a test run, a benchmark), among all the sessions.
//!
//! With memory to spare several go at once. When there is little, one at a time and in order: two
//! builds that do not fit push each other to disk and both take longer than one after the other.
//!
//! Everything rests on file locks that the system releases when a process ends, so that nobody
//! waits for a dead one.

use std::fs::{self, File, FileTimes, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::settings::Settings;
use crate::{ExoError, Result, task};

/// How often who waits says it again.
const SAY_AGAIN_SECS: u64 = 10;
const LOOK_EVERY: Duration = Duration::from_millis(40);
/// Something that has just started has not taken its memory yet: what is free now is a promise.
const SETTLING: Duration = Duration::from_secs(20);

/// Memory that can be given to programs now, in MB.
pub fn free_ram_mb() -> u64 {
    // A test about something else does not depend on what this computer is doing. The program
    // that people use does not have this: nothing makes it believe that there is memory.
    #[cfg(debug_assertions)]
    if let Some(told) = std::env::var("TOTALCONTROLLER_TEST_FREE_RAM_MB")
        .ok()
        .and_then(|mb| mb.parse().ok())
    {
        return told;
    }
    measured_ram_mb()
}

#[cfg(windows)]
fn measured_ram_mb() -> u64 {
    #[repr(C)]
    #[derive(Default)]
    struct MemoryStatus {
        length: u32,
        load: u32,
        total: u64,
        available: u64,
        others: [u64; 5],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(status: *mut MemoryStatus) -> i32;
    }
    let mut status = MemoryStatus {
        length: size_of::<MemoryStatus>() as u32,
        ..MemoryStatus::default()
    };
    // Without an answer, the careful one: as if there were none.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return 0;
    }
    status.available / (1024 * 1024)
}

#[cfg(not(windows))]
fn measured_ram_mb() -> u64 {
    fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            let line = text.lines().find(|l| l.starts_with("MemAvailable:"))?;
            line.split_whitespace().nth(1)?.parse::<u64>().ok()
        })
        .map_or(0, |kb| kb / 1024)
}

/// An exclusive lock on a file, let go when it is dropped or the process ends.
#[derive(Debug)]
pub struct FileLock(File);

impl FileLock {
    /// `None` when somebody else has it.
    pub fn try_take(path: &Path) -> Result<Option<Self>> {
        let open = || {
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)
        };
        let file = open().or_else(|e| {
            let Some(dir) = path
                .parent()
                .filter(|_| e.kind() == std::io::ErrorKind::NotFound)
            else {
                return Err(e);
            };
            fs::create_dir_all(dir)?;
            open()
        })?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(ExoError::Io(e)),
        }
    }

    /// Waits for it up to `limit`, or until the call is cancelled.
    pub fn take(path: &Path, limit: Duration, what: &str) -> Result<Self> {
        let started = Instant::now();
        // The first waits are short: most locks are held for less than a millisecond.
        let mut pause = Duration::from_micros(200);
        loop {
            if let Some(lock) = Self::try_take(path)? {
                return Ok(lock);
            }
            if started.elapsed() >= limit {
                return Err(ExoError::ResourceExhausted(format!(
                    "{what}: still in use after {} s",
                    limit.as_secs()
                )));
            }
            task::check()?;
            std::thread::sleep(pause);
            pause = (pause * 2).min(LOOK_EVERY);
        }
    }

    /// Whether somebody has it. Many can ask at once without being taken for its owner.
    pub fn is_held(path: &Path) -> bool {
        let Ok(file) = File::open(path) else {
            return false;
        };
        let is_held = matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock));
        if !is_held {
            // Closing would do it too, but Windows does not say when.
            let _ = file.unlock();
        }
        is_held
    }

    /// The sign that somebody is somewhere. Whoever asks for it has it in its hands for an
    /// instant, and that must not be taken for another owner.
    pub fn take_sign(path: &Path) -> Option<Self> {
        (0..25).find_map(|n| {
            if n > 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
            Self::try_take(path).ok().flatten()
        })
    }

    /// Leaves the present time on the file: others read it as a sign of life.
    pub fn touch(&self) {
        let _ = self
            .0
            .set_times(FileTimes::new().set_modified(SystemTime::now()));
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // Closing would do it too, but Windows does not say when.
        let _ = self.0.unlock();
    }
}

/// Time since a file was touched.
pub fn age_of(path: &Path) -> Option<Duration> {
    let touched = fs::metadata(path).ok()?.modified().ok()?;
    Some(
        SystemTime::now()
            .duration_since(touched)
            .unwrap_or_default(),
    )
}

#[derive(Debug, Clone, Copy)]
pub struct Rules {
    /// Below this, one at a time.
    pub queue_below_mb: u64,
    pub most: usize,
}

impl Rules {
    pub fn from_settings(settings: &Settings) -> Self {
        let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
        Self {
            queue_below_mb: settings.ram_queue_below_mb,
            most: settings
                .max_heavy_tasks
                .unwrap_or_else(|| (cpus / 2).clamp(1, 4))
                .clamp(1, 16),
        }
    }

    /// Whether another one fits beside `running`, of which `settling` have just started.
    fn fits(&self, running: usize, settling: usize, free_mb: u64) -> bool {
        // Alone it always goes on: with less memory than wanted it is slow, and never starting is
        // worse.
        running == 0
            || (running < self.most && free_mb >= self.queue_below_mb * (settling as u64 + 1))
    }
}

/// Why somebody waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Queued {
    pub waited: Duration,
    pub running: usize,
    pub free_mb: u64,
    /// There is a place, and what lacks is memory.
    pub for_ram: bool,
}

/// The right to do something heavy, for as long as it lives.
#[derive(Debug)]
pub struct Permit {
    _place: FileLock,
    pub waited: Duration,
    pub queued_for_ram: bool,
}

fn place(dir: &Path, level: usize, n: usize) -> PathBuf {
    dir.join(format!("heavy-{level}-{n}.lock"))
}

/// Held by the first of those that wait.
pub fn queue_file(dir: &Path, level: usize) -> PathBuf {
    dir.join(format!("heavy-{level}.queue"))
}

/// Takes a free place and tells how many are taken, and how many of those have just started.
fn look(dir: &Path, level: usize, most: usize) -> Result<(Option<FileLock>, usize, usize)> {
    let (mut free, mut running, mut settling) = (None, 0, 0);
    for n in 0..most {
        let path = place(dir, level, n);
        match FileLock::try_take(&path)? {
            Some(lock) if free.is_none() => free = Some(lock),
            Some(_) => {}
            None => {
                running += 1;
                settling += usize::from(age_of(&path).is_some_and(|age| age < SETTLING));
            }
        }
    }
    Ok((free, running, settling))
}

/// Waits for a turn. `level` tells apart what is started from inside a heavy work, which must not
/// wait for the one that started it. `waiting` hears why, each time that it changes.
pub fn admit(
    dir: &Path,
    level: usize,
    rules: Rules,
    limit: Duration,
    free_mb: impl Fn() -> u64,
    mut waiting: impl FnMut(Queued),
) -> Result<Permit> {
    let started = Instant::now();
    // Only the first of the queue looks for a place, so nobody is overtaken for ever and two never
    // count the same memory.
    let turnstile = queue_file(dir, level);
    let mut queued_for_ram = false;
    let mut told = None;
    let mut tell = |why: Queued| {
        // Said again now and then: a client that hears nothing for long gives up.
        let state = (
            why.running,
            why.for_ram,
            why.waited.as_secs() / SAY_AGAIN_SECS,
        );
        if told != Some(state) {
            told = Some(state);
            waiting(why);
        }
    };
    let timed_out = |started: Instant| {
        ExoError::ResourceExhausted(format!(
            "Waited {} s for another build or test run to end; nothing was run",
            started.elapsed().as_secs()
        ))
    };
    let first = loop {
        if let Some(lock) = FileLock::try_take(&turnstile)? {
            break lock;
        }
        let free = free_mb();
        tell(Queued {
            running: 1,
            free_mb: free,
            waited: started.elapsed(),
            for_ram: free < rules.queue_below_mb,
        });
        if started.elapsed() >= limit {
            return Err(timed_out(started));
        }
        task::check()?;
        std::thread::sleep(LOOK_EVERY);
    };
    loop {
        let (found, running, settling) = look(dir, level, rules.most)?;
        let free = free_mb();
        if let Some(own) = found.filter(|_| rules.fits(running, settling, free)) {
            own.touch();
            drop(first);
            return Ok(Permit {
                _place: own,
                waited: started.elapsed(),
                queued_for_ram,
            });
        }
        let for_ram = running < rules.most;
        queued_for_ram |= for_ram;
        tell(Queued {
            running,
            free_mb: free,
            waited: started.elapsed(),
            for_ram,
        });
        if started.elapsed() >= limit {
            return Err(timed_out(started));
        }
        task::check()?;
        std::thread::sleep(LOOK_EVERY);
    }
}

/// Whether nothing heavy is running at this level.
pub fn is_quiet(dir: &Path, level: usize, most: usize) -> bool {
    (0..most).all(|n| !FileLock::is_held(&place(dir, level, n)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tca_admit_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    const RULES: Rules = Rules {
        queue_below_mb: 1_500,
        most: 3,
    };

    #[test]
    fn with_little_memory_only_one_runs_at_a_time() {
        let dir = dir("low");
        let (now, most, queued) = (
            AtomicUsize::new(0),
            AtomicUsize::new(0),
            AtomicUsize::new(0),
        );
        std::thread::scope(|s| {
            for _ in 0..6 {
                s.spawn(|| {
                    let wait = |why: Queued| {
                        assert!(why.for_ram);
                        queued.fetch_add(1, Ordering::SeqCst);
                    };
                    let limit = Duration::from_secs(60);
                    let permit = admit(&dir, 0, RULES, limit, || 1_499, wait).expect("permit");
                    most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(15));
                    now.fetch_sub(1, Ordering::SeqCst);
                    drop(permit);
                });
            }
        });
        assert_eq!(most.load(Ordering::SeqCst), 1);
        assert!(queued.load(Ordering::SeqCst) >= 5);
        assert!(is_quiet(&dir, 0, 3));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn with_memory_several_run_and_each_new_one_counts_on_its_share() {
        let dir = dir("high");
        let go = |free: u64| admit(&dir, 0, RULES, Duration::ZERO, move || free, |_| {});
        let one = go(10).expect("alone it always runs");
        // The first has just started: its memory is not taken yet, so there has to be for two.
        assert!(go(2_900).is_err());
        let two = go(3_000).expect("room for two");
        assert!(go(4_400).is_err());
        let three = go(99_000).expect("three");
        assert!(go(99_000).is_err(), "no more places");
        assert!(!is_quiet(&dir, 0, 3));
        // What a heavy work starts does not wait for it.
        assert!(admit(&dir, 1, RULES, Duration::ZERO, || 10, |_| {}).is_ok());
        drop((one, two, three));
        assert!(go(10).is_ok());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_lock_is_seen_from_outside_and_ends_with_its_owner() {
        let dir = dir("lock");
        let path = dir.join("a.lock");
        assert!(!FileLock::is_held(&path));
        let own = FileLock::try_take(&path).expect("io").expect("free");
        own.touch();
        assert!(FileLock::is_held(&path));
        assert!(age_of(&path).expect("age") < Duration::from_secs(5));
        assert!(FileLock::take(&path, Duration::from_millis(5), "a").is_err());
        drop(own);
        assert!(!FileLock::is_held(&path));
        assert!(free_ram_mb() > 0);
        let _ = fs::remove_dir_all(dir);
    }
}
