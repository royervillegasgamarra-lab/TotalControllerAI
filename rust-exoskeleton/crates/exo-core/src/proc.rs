//! Child processes with a hard deadline, shared by every crate that launches external tools.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use crate::{Result, task};

/// Grace given to the output pipes once the child is gone. A grandchild may keep them open.
const PIPE_GRACE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Default)]
pub struct DeadlineOutput {
    pub timed_out: bool,
    pub success: bool,
    /// Absent when the child was killed.
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Settings for every command that is run for the model: nothing that spends money, no colours.
pub const ZERO_COST_ENV: &[(&str, &str)] = &[
    ("AI_GENERATION_ENABLED", "false"),
    ("AI_KILL_SWITCH", "true"),
    ("SCIENTIFIC_SOURCES_ENABLED", "false"),
    ("PDF_WORKER_ENABLED", "false"),
    ("COREPACK_ENABLE_NETWORK", "0"),
    ("npm_config_offline", "true"),
    ("PYTHONDONTWRITEBYTECODE", "1"),
    ("NO_COLOR", "1"),
];

/// Never handed to a command.
pub const STRIPPED_SECRET_ENV_KEYS: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "SUPABASE_SERVICE_ROLE_KEY",
    "DATABASE_URL",
    "AWS_SECRET_ACCESS_KEY",
    "GITHUB_TOKEN",
];

/// Variables to set and to remove for a command run for the model.
pub fn env_changes() -> (Vec<(String, String)>, &'static [&'static str]) {
    let mut set: Vec<(String, String)> = ZERO_COST_ENV
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    if let (Ok(home), Ok(path)) = (std::env::var("USERPROFILE"), std::env::var("PATH")) {
        let cargo_bin = Path::new(&home).join(".cargo").join("bin");
        if cargo_bin.is_dir() {
            set.push((
                "PATH".to_string(),
                format!("{};{path}", cargo_bin.display()),
            ));
        }
    }
    (set, STRIPPED_SECRET_ENV_KEYS)
}

pub fn clean_env(cmd: &mut Command) {
    let (set, remove) = env_changes();
    cmd.envs(set);
    for key in remove {
        cmd.env_remove(key);
    }
}

/// Program, arguments and name of the shell that runs `command`.
pub fn shell_invocation(command: &str, shell: Option<&str>) -> (PathBuf, Vec<String>, String) {
    let asked = |name: &str| shell.is_some_and(|s| s.trim().eq_ignore_ascii_case(name));
    let (program, args, name): (&str, Vec<&str>, &str) = if cfg!(windows) {
        if asked("cmd") {
            ("cmd.exe", vec!["/C", command], "cmd")
        } else {
            // PowerShell 5.1 turns redirected stderr into errors and exits with 1 even when the
            // program succeeded. Both streams are captured anyway.
            let script = command.strip_suffix("2>&1").unwrap_or(command);
            (
                "powershell.exe",
                vec!["-NoProfile", "-NonInteractive", "-Command", script],
                "powershell",
            )
        }
    } else if asked("bash") {
        ("bash", vec!["-lc", command], "bash")
    } else {
        ("sh", vec!["-c", command], "sh")
    };
    (
        PathBuf::from(program),
        args.into_iter().map(str::to_string).collect(),
        name.to_string(),
    )
}

/// Terminates a child process AND its entire descendant process tree so shells
/// (`powershell.exe`, `cmd.exe`, `sh`) never leave orphan `cargo`/`node`/`python` processes.
pub fn terminate_process_tree(child: &mut Child) {
    let pid = child.id();
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("pkill")
            .args(["-KILL", "-P", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Plain text of what a program wrote for a console.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            if c != '\r' && c != '\u{7}' {
                out.push(c);
            }
            continue;
        }
        match chars.next() {
            // Colours and cursor: up to a letter.
            Some('[') => {
                let _ = chars.find(|n| ('@'..='~').contains(n));
            }
            // Window title and links: up to a bell or `ESC \`.
            Some(']') => {
                while let Some(n) = chars.next() {
                    if n == '\u{7}' || (n == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            Some('(' | ')') => {
                chars.next();
            }
            _ => {}
        }
    }
    out
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> Receiver<Vec<u8>> {
    let (tx, rx) = channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    rx
}

/// Runs `cmd` to completion or kills it at the deadline. Only the direct child is killed, so a
/// browser it launched on purpose stays open.
pub fn output_with_deadline(cmd: &mut Command, deadline: Duration) -> Result<DeadlineOutput> {
    run(cmd, None, deadline)
}

/// The same, for a program that reads what it needs from its standard input.
pub fn run_with_input(
    cmd: &mut Command,
    input: &str,
    deadline: Duration,
) -> Result<DeadlineOutput> {
    run(cmd, Some(input.as_bytes().to_vec()), deadline)
}

fn run(cmd: &mut Command, input: Option<Vec<u8>>, deadline: Duration) -> Result<DeadlineOutput> {
    let started = Instant::now();
    let mut child = cmd
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        // In its own thread: the program may start answering before reading everything.
        thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let out_rx = drain(child.stdout.take());
    let err_rx = drain(child.stderr.take());

    let mut result = DeadlineOutput::default();
    loop {
        if let Some(status) = child.try_wait()? {
            result.success = status.success();
            result.exit_code = status.code();
            break;
        }
        if task::is_cancelled() || started.elapsed() >= deadline {
            result.timed_out = true;
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    result.stdout = out_rx.recv_timeout(PIPE_GRACE).unwrap_or_default();
    result.stderr = err_rx.recv_timeout(PIPE_GRACE).unwrap_or_default();
    Ok(result)
}

/// Reads a millisecond setting from the environment, falling back to `default` and clamping it.
pub fn env_deadline(var: &str, default_ms: u64) -> Duration {
    let ms = std::env::var(var)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default_ms)
        .clamp(100, 600_000);
    Duration::from_millis(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let (bin, flag) = if cfg!(windows) {
            ("cmd", "/C")
        } else {
            ("sh", "-c")
        };
        let mut c = Command::new(bin);
        c.args([flag, script]);
        c
    }

    #[test]
    fn deadline_kills_a_hung_child_and_keeps_output_of_a_quick_one() {
        let quick = output_with_deadline(&mut shell("echo hi"), Duration::from_secs(20))
            .expect("quick child");
        assert!(quick.success && !quick.timed_out);
        assert_eq!(String::from_utf8_lossy(&quick.stdout).trim(), "hi");

        let hang = if cfg!(windows) {
            "ping -n 20 127.0.0.1 >nul"
        } else {
            "sleep 20"
        };
        let started = Instant::now();
        let hung =
            output_with_deadline(&mut shell(hang), Duration::from_millis(300)).expect("hung child");
        assert!(hung.timed_out && !hung.success);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
