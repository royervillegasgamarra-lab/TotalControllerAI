//! One set of language servers for all the sessions of the user.
//!
//! rust-analyzer takes gigabytes for a large project, and two sessions would have one each. Here the
//! first session that needs one keeps it, and the others ask that session through a local
//! connection. When it closes, the next question makes another session take its place. There is
//! no program more to install, to start or to forget running.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use exo_core::admission::FileLock;
use exo_core::{Result, shelf, task};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::lsp::{LspQueryOptions, try_external_lsp_query};

const MAX_ANSWER: u64 = 8 * 1024 * 1024;
const MAX_QUESTION: u64 = 64 * 1024;
const CONNECT: Duration = Duration::from_millis(500);

#[derive(Serialize, Deserialize)]
struct Place {
    port: u16,
    /// Only who can read the state of the user can ask.
    key: String,
}

#[derive(Serialize, Deserialize)]
struct Question {
    key: String,
    repo: PathBuf,
    file: PathBuf,
    ext: String,
    ask: LspQueryOptions,
    deadline_ms: u64,
}

#[derive(Serialize, Deserialize)]
enum Answer {
    Found(String, Value),
    Not(String),
}

type Found = std::result::Result<(String, Value), String>;

static FOLDER: OnceLock<PathBuf> = OnceLock::new();
/// Held while this session is the one that has the servers.
static KEEPER: Mutex<Option<FileLock>> = Mutex::new(None);

/// From now on this process shares its language servers with the other sessions.
pub fn share(state: &Path) {
    let _ = FOLDER.set(state.join("lsp"));
}

fn secret() -> String {
    use std::hash::{BuildHasher, Hasher};
    // Each one takes new random keys from the system.
    let part = || {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    };
    format!("{:016x}{:016x}", part(), part())
}

/// Whether this session has the servers, taking them if nobody does.
fn is_keeper(folder: &Path) -> Result<bool> {
    let mut keeper = KEEPER.lock().unwrap_or_else(PoisonError::into_inner);
    if keeper.is_some() {
        return Ok(true);
    }
    let Some(lock) = FileLock::try_take(&folder.join("keeper.lock"))? else {
        return Ok(false);
    };
    let door = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let place = Place {
        port: door.local_addr()?.port(),
        key: secret(),
    };
    shelf::write(&folder.join("keeper.json"), &place)?;
    thread::Builder::new()
        .name("tca-lsp-door".to_string())
        .spawn(move || {
            for call in door.incoming().flatten() {
                let key = place.key.clone();
                thread::spawn(move || {
                    let _ = attend(call, &key);
                });
            }
        })?;
    *keeper = Some(lock);
    Ok(true)
}

fn attend(mut call: TcpStream, key: &str) -> std::io::Result<()> {
    call.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut line = String::new();
    BufReader::new(call.try_clone()?.take(MAX_QUESTION)).read_line(&mut line)?;
    let Ok(q) = serde_json::from_str::<Question>(&line) else {
        return Ok(());
    };
    if q.key != key {
        return Ok(());
    }
    let deadline = Duration::from_millis(q.deadline_ms);
    let found = try_external_lsp_query(&q.repo, &q.file, &q.ext, &q.ask, deadline);
    let answer = match found {
        Ok((engine, value)) => Answer::Found(engine, value),
        Err(why) => Answer::Not(why),
    };
    call.write_all(&serde_json::to_vec(&answer)?)?;
    call.write_all(b"\n")
}

/// `None` when nobody answers there.
fn call(folder: &Path, question: &mut Question, limit: Duration) -> Option<Answer> {
    let place: Place = shelf::read(&folder.join("keeper.json")).ok()??;
    let address = (Ipv4Addr::LOCALHOST, place.port).into();
    let mut line = TcpStream::connect_timeout(&address, CONNECT).ok()?;
    question.key = place.key;
    line.write_all(&serde_json::to_vec(question).ok()?).ok()?;
    line.write_all(b"\n").ok()?;
    // In short waits, so that a cancelled call does not stay here.
    line.set_read_timeout(Some(Duration::from_millis(200)))
        .ok()?;
    let started = Instant::now();
    let mut reader = BufReader::new(line.take(MAX_ANSWER));
    let mut text = Vec::new();
    loop {
        match reader.read_until(b'\n', &mut text) {
            Ok(0) => return None,
            Ok(_) if text.ends_with(b"\n") => return serde_json::from_slice(&text).ok(),
            Ok(_) => {}
            Err(e) if is_wait(&e) && started.elapsed() < limit && !task::is_cancelled() => {}
            Err(e) if is_wait(&e) => {
                return Some(Answer::Not("the language server is taking too long".into()));
            }
            Err(_) => return None,
        }
    }
}

fn is_wait(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
    matches!(e.kind(), TimedOut | WouldBlock | Interrupted)
}

/// Asks the servers of whoever has them. What cannot be shared is asked to one of its own: the
/// answer matters more than the memory.
pub fn ask(
    repo: &Path,
    file: &Path,
    ext: &str,
    opts: &LspQueryOptions,
    deadline: Duration,
) -> Found {
    let own = || try_external_lsp_query(repo, file, ext, opts, deadline);
    let Some(folder) = FOLDER.get() else {
        return own();
    };
    let mut question = Question {
        key: String::new(),
        repo: repo.to_path_buf(),
        file: file.to_path_buf(),
        ext: ext.to_string(),
        ask: opts.clone(),
        deadline_ms: deadline.as_millis() as u64,
    };
    // Whoever had them may close in the middle: then it is this session's turn.
    for _ in 0..3 {
        if is_keeper(folder).unwrap_or(false) {
            return own();
        }
        // Its turn, a start and an answer.
        match call(folder, &mut question, deadline * 8 + Duration::from_secs(5)) {
            Some(Answer::Found(engine, value)) => return Ok((format!("{engine}:shared"), value)),
            Some(Answer::Not(why)) => return Err(why),
            None => thread::sleep(Duration::from_millis(100)),
        }
    }
    own()
}
