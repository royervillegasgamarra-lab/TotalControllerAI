//! How far the effect of an action reaches, and whether the user must be asked first.
//!
//! | Level | Example | What happens |
//! |---|---|---|
//! | R0 observe | read, list | nothing |
//! | R1 reversible | an edit with its checkpoint | noted |
//! | R2 execute | tests, commands | noted; asked while the session holds outside text |
//! | R3 external | push, publish, another machine | asked |
//! | R4 destructive | delete for good, stop processes | asked |
//!
//! Reading a shell command can never be exact. What is not recognised is R2. This is a net against
//! mistakes and injected instructions, not a sandbox.

use std::sync::Mutex;
use std::sync::PoisonError;

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Level {
    #[serde(rename = "R0")]
    Observe,
    #[serde(rename = "R1")]
    Reversible,
    #[serde(rename = "R2")]
    Execute,
    #[serde(rename = "R3")]
    External,
    #[serde(rename = "R4")]
    Destructive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Risk {
    pub level: Level,
    /// For the user, in Spanish: what makes it need permission.
    pub why: &'static str,
    /// A single well-known command: it needs no question even after reading outside text.
    pub known: bool,
}

impl Risk {
    pub const fn new(level: Level, why: &'static str) -> Self {
        Self {
            level,
            why,
            known: false,
        }
    }
}

/// Where the outside text of this session came from. It never goes back to clean: the text stays
/// in the model's context.
static OUTSIDE: Mutex<Option<String>> = Mutex::new(None);

/// The model has just read text that anyone could have written.
pub fn mark_outside(source: &str) {
    OUTSIDE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(|| source.chars().take(120).collect());
}

pub fn outside_source() -> Option<String> {
    OUTSIDE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Words of a command and where each simple command starts. Quotes are dropped on purpose, so what
/// goes inside `cmd /c "..."` is seen as well.
fn simple_commands(command: &str) -> Vec<Vec<String>> {
    let lower = command.to_lowercase().replace(['"', '\'', '`', '^'], "");
    lower
        .split(['|', ';', '&', '\n', '(', ')', '{', '}'])
        .map(|part| {
            part.split_whitespace()
                .map(|w| w.trim_matches(',').to_string())
                .filter(|w| !w.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|words| !words.is_empty())
        .collect()
}

fn program(word: &str) -> &str {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    [".exe", ".cmd", ".bat", ".ps1"]
        .iter()
        .find_map(|ext| name.strip_suffix(ext))
        .unwrap_or(name)
}

const DELETES: &str = "Borra archivos sin pasar por la Papelera";
const STOPS: &str = "Detiene programas o servicios";
const SYSTEM: &str = "Cambia la configuración del sistema";
const SENDS: &str = "Envía datos o cambios fuera de este equipo";
const REMOTE: &str = "Actúa sobre otro equipo";
const LOSES: &str = "Descarta trabajo de Git que no se puede recuperar";
const HIDDEN: &str = "Lleva contenido codificado que no se puede revisar";

/// What one word sequence means, when the program at its start is one of the dangerous ones.
fn judge(words: &[String]) -> Option<Risk> {
    use Level::{Destructive, External};
    let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    let has = |flags: &[&str]| args.iter().any(|a| flags.contains(a));
    // The first argument that is not an option.
    let sub = args.iter().copied().find(|a| !a.starts_with('-'));
    let hit = |level, why| Some(Risk::new(level, why));
    match program(&words[0]) {
        "rm" | "del" | "erase" | "rd" | "rmdir" | "remove-item" | "ri" | "unlink" | "shred"
        | "clear-content" | "clear-recyclebin" | "truncate" => hit(Destructive, DELETES),
        "format" | "diskpart" | "format-volume" | "clear-disk" | "mkfs" | "dd" | "cipher"
        | "vssadmin" | "wbadmin" => hit(Destructive, DELETES),
        "taskkill" | "stop-process" | "spps" | "kill" | "pkill" | "killall" | "stop-service"
        | "restart-service" | "start-service" | "set-service" | "new-service" | "systemctl" => {
            hit(Destructive, STOPS)
        }
        "sc" | "net" => match sub? {
            "stop" | "start" | "delete" | "config" | "create" | "pause" => hit(Destructive, STOPS),
            "user" | "localgroup" | "accounts" => hit(Destructive, SYSTEM),
            "use" | "share" => hit(External, REMOTE),
            _ => None,
        },
        "shutdown" | "restart-computer" | "stop-computer" | "logoff" | "reboot" => {
            hit(Destructive, "Apaga o reinicia el equipo")
        }
        "reg" | "schtasks" => {
            (!matches!(sub?, "query" | "/query")).then_some(Risk::new(Destructive, SYSTEM))
        }
        "bcdedit"
        | "takeown"
        | "icacls"
        | "regedit"
        | "set-itemproperty"
        | "remove-itemproperty"
        | "register-scheduledtask"
        | "unregister-scheduledtask"
        | "set-executionpolicy"
        | "set-mppreference"
        | "add-mppreference"
        | "netsh"
        | "setx"
        | "sudo"
        | "runas" => hit(Destructive, SYSTEM),
        "find" if has(&["-delete"]) => hit(Destructive, DELETES),
        "robocopy" if has(&["/mir", "/purge", "/move", "/mov"]) => hit(Destructive, DELETES),
        "git" => {
            // `git -C path -c key=value push`
            let mut rest = args.iter().copied().peekable();
            while let Some(flag) = rest.next_if(|a| a.starts_with('-')) {
                if matches!(flag, "-c" | "--git-dir" | "--work-tree" | "--namespace") {
                    rest.next();
                }
            }
            let sub = rest.next()?;
            let first = rest.next().unwrap_or("");
            match sub {
                "push"
                    if has(&[
                        "-f",
                        "--force",
                        "--force-with-lease",
                        "--delete",
                        "--mirror",
                    ]) =>
                {
                    hit(
                        Destructive,
                        "Reescribe o borra ramas del repositorio remoto",
                    )
                }
                "push" | "send-email" => hit(External, SENDS),
                "remote" if matches!(first, "add" | "set-url") => hit(External, SENDS),
                "reset" if has(&["--hard"]) => hit(Destructive, LOSES),
                "clean" if !has(&["-n", "--dry-run"]) => hit(Destructive, LOSES),
                "checkout" if has(&["--", ".", "-f", "--force"]) => hit(Destructive, LOSES),
                "restore" if !has(&["--staged"]) => hit(Destructive, LOSES),
                "branch" if words.iter().any(|w| w == "--delete") => hit(Destructive, LOSES),
                "stash" if matches!(first, "drop" | "clear") => hit(Destructive, LOSES),
                "filter-branch" | "filter-repo" => hit(Destructive, LOSES),
                "reflog" if matches!(first, "expire" | "delete") => hit(Destructive, LOSES),
                _ => None,
            }
        }
        "gh" | "glab" => {
            let verb = args.iter().copied().filter(|a| !a.starts_with('-')).nth(1);
            let reads = matches!(
                verb,
                None | Some(
                    "list" | "view" | "status" | "checks" | "diff" | "checkout" | "clone" | "watch"
                )
            );
            // `gh api` writes as soon as it carries a method or fields.
            let writes = if sub == Some("api") {
                args.iter().any(|a| {
                    ["-x", "--method", "-f", "--field", "--raw-field", "--input"]
                        .iter()
                        .any(|f| a.starts_with(f))
                })
            } else {
                !reads
            };
            writes.then_some(Risk::new(External, SENDS))
        }
        "npm" | "pnpm" | "yarn" | "cargo" | "poetry" | "uv" | "gem" | "twine" | "dotnet"
            if has(&["publish", "upload", "unpublish", "yank", "deprecate"]) =>
        {
            hit(External, "Publica un paquete")
        }
        "docker" | "podman" if sub == Some("push") => hit(External, SENDS),
        "docker" | "podman" if has(&["prune", "rm", "rmi"]) => hit(Destructive, DELETES),
        "vercel" | "netlify" | "firebase" | "fly" | "flyctl" | "heroku" | "wrangler" | "aws"
        | "gcloud" | "az" | "supabase" | "railway" => hit(External, REMOTE),
        "kubectl" | "helm" | "terraform" | "tofu" | "pulumi" => (!matches!(
            sub?,
            "get" | "describe" | "logs" | "plan" | "validate" | "fmt" | "version"
        ))
        .then_some(Risk::new(External, REMOTE)),
        "ssh" | "scp" | "sftp" | "rsync" | "ftp" | "telnet" | "nc" | "ncat" | "psexec"
        | "enter-pssession" | "new-pssession" | "invoke-command" | "new-psdrive"
        | "send-mailmessage" | "mail" | "sendmail" => hit(External, REMOTE),
        "curl" | "wget" | "iwr" | "irm" | "invoke-webrequest" | "invoke-restmethod"
        | "start-bitstransfer" => args
            .iter()
            .any(|a| {
                [
                    "-d",
                    "--data",
                    "-f",
                    "--form",
                    "-t",
                    "--upload",
                    "--post",
                    "-x",
                    "--request",
                    "--json",
                    "-method",
                    "-body",
                    "-infile",
                    "--body",
                    "--method",
                    "-transfertype",
                ]
                .iter()
                .any(|f| {
                    a == f || a.starts_with(&format!("{f}=")) || (f.len() > 3 && a.starts_with(f))
                })
            })
            .then_some(Risk::new(External, SENDS)),
        "start-process" | "saps" | "start" if has(&["runas"]) => hit(Destructive, SYSTEM),
        _ => None,
    }
}

/// Programs that only read or that check the project, when they go alone and unadorned.
fn is_known(command: &str) -> bool {
    let command = command.trim();
    let command = command.strip_suffix("2>&1").unwrap_or(command).trim();
    if command.contains(['|', ';', '&', '<', '>', '`', '\n', '$', '(', '{', '@']) {
        return false;
    }
    let lower = command.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let Some((first, args)) = words.split_first() else {
        return false;
    };
    // Options that make a harmless program run or write something else.
    if args.iter().any(|a| {
        [
            "-c",
            "--config",
            "--exec",
            "--ext-diff",
            "--textconv",
            "--output",
            "-o",
            "--pre",
            "--rootdir",
        ]
        .iter()
        .any(|f| a == f || a.starts_with(&format!("{f}=")))
    }) {
        return false;
    }
    let sub = args.first().copied().unwrap_or("");
    // By its bare name: a path could be any program that is called like one of these.
    match *first {
        "git" => matches!(
            sub,
            "status"
                | "log"
                | "diff"
                | "show"
                | "blame"
                | "rev-parse"
                | "ls-files"
                | "describe"
                | "shortlog"
        ),
        "cargo" => matches!(
            sub,
            "check" | "c" | "test" | "t" | "build" | "b" | "clippy" | "fmt" | "tree" | "metadata"
        ),
        "npm" | "pnpm" | "yarn" => sub == "test" || sub == "ls",
        "go" => matches!(sub, "test" | "vet" | "build"),
        "pytest" | "vitest" | "tsc" | "ruff" | "mypy" | "eslint" | "rg" | "ls" | "dir" | "cat"
        | "type" | "pwd" | "where" | "whoami" | "hostname" | "get-childitem" | "get-content"
        | "get-service" | "get-process" | "test-path" => true,
        _ => false,
    }
}

/// Judges a shell command by the worst of its parts.
pub fn of_command(command: &str) -> Risk {
    let lower = command.to_lowercase();
    let mut worst = Risk {
        level: Level::Execute,
        why: "Ejecuta un comando",
        known: is_known(command),
    };
    let mut consider = |risk: Risk| {
        if risk.level > worst.level {
            worst = risk;
        }
    };
    for words in simple_commands(command) {
        // A shell or a wrapper can hold the real program further in.
        for start in 0..words.len() {
            if start > 0 && !wraps(&words[..start]) {
                break;
            }
            // Case matters in a single place: `git branch -D`.
            if let Some(risk) = judge(&words[start..]) {
                consider(risk);
            }
        }
        for word in &words {
            // Another machine's share; `\\?\` and `\\.\` are local.
            if word.starts_with("\\\\")
                && !word.starts_with("\\\\?\\")
                && !word.starts_with("\\\\.\\")
            {
                consider(Risk::new(Level::External, REMOTE));
            }
        }
    }
    if command.contains("branch -D") {
        consider(Risk::new(Level::Destructive, LOSES));
    }
    let encoded = ["frombase64string", "-encodedcommand", " -enc ", " -ec "];
    if encoded.iter().any(|e| lower.contains(e)) {
        consider(Risk::new(Level::External, HIDDEN));
    }
    let dotnet = [
        "::delete(",
        "removedirectory(",
        "shutil.rmtree",
        "os.remove(",
        "os.unlink(",
    ];
    if dotnet.iter().any(|e| lower.contains(e)) {
        consider(Risk::new(Level::Destructive, DELETES));
    }
    let requests = [
        "-verb runas",
        "requests.post",
        "uploadfile(",
        "uploadstring(",
    ];
    if requests.iter().any(|e| lower.contains(e)) {
        consider(Risk::new(Level::External, SENDS));
    }
    worst
}

/// The words so far only say how to run what comes next: `cmd /c`, `npx -y`, `FOO=1`.
fn wraps(words: &[String]) -> bool {
    let first = words.iter().find(|w| !w.contains('='));
    first.is_none_or(|w| {
        matches!(
            program(w),
            "cmd"
                | "powershell"
                | "pwsh"
                | "sh"
                | "bash"
                | "zsh"
                | "wsl"
                | "npx"
                | "bunx"
                | "env"
                | "start"
                | "start-process"
                | "saps"
                | "xargs"
                | "time"
                | "nohup"
                | "timeout"
                | "call"
                | "iex"
                | "invoke-expression"
                | "foreach-object"
                | "%"
                | "exec"
                | "do"
                | "then"
                | "else"
                | "if"
                | "corepack"
                | "busybox"
        )
    })
}

/// Whether a button or link says that it sends, pays or deletes.
pub fn of_label(label: &str) -> Option<Risk> {
    let label = label.to_lowercase();
    let says = |words: &[&str]| {
        label
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| words.contains(&w))
    };
    if says(&[
        "eliminar",
        "elimina",
        "borrar",
        "borra",
        "suprimir",
        "vaciar",
        "formatear",
        "delete",
        "remove",
        "erase",
        "wipe",
        "destroy",
        "desinstalar",
        "uninstall",
    ]) {
        return Some(Risk::new(
            Level::Destructive,
            "El botón dice que borra algo",
        ));
    }
    says(&[
        "enviar",
        "envía",
        "envia",
        "publicar",
        "publica",
        "comprar",
        "compra",
        "pagar",
        "paga",
        "pedir",
        "confirmar",
        "transferir",
        "suscribirse",
        "firmar",
        "aceptar",
        "send",
        "publish",
        "post",
        "tweet",
        "buy",
        "pay",
        "purchase",
        "order",
        "checkout",
        "confirm",
        "transfer",
        "subscribe",
        "sign",
        "merge",
        "deploy",
        "submit",
        "accept",
        "authorize",
        "autorizar",
    ])
    .then_some(Risk::new(
        Level::External,
        "El botón dice que envía, paga o confirma algo",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_judged_by_their_worst_part() {
        use Level::{Destructive, Execute, External};
        for (command, level) in [
            ("cargo test --workspace", Execute),
            ("echo push", Execute),
            ("npm run dev", Execute),
            ("git commit -m fix", Execute),
            ("git -C sub -c a=b push origin main", External),
            ("cd x && git push", External),
            ("git push --force", Destructive),
            ("cmd /c \"rd /s /q build\"", Destructive),
            (
                "powershell -NoProfile -Command \"Remove-Item -Recurse x\"",
                Destructive,
            ),
            ("Get-ChildItem | Remove-Item", Destructive),
            ("Get-ChildItem | % { Remove-Item $_ }", Destructive),
            ("C:\\Windows\\System32\\taskkill.exe /PID 4", Destructive),
            ("git reset --hard HEAD~1", Destructive),
            ("git reset HEAD~1", Execute),
            ("git branch -D old", Destructive),
            ("git restore --staged a.rs", Execute),
            ("gh pr view 3", Execute),
            ("gh pr create --fill", External),
            ("gh api repos/a/b", Execute),
            ("gh api repos/a/b -X DELETE", External),
            ("curl https://a.b/c", Execute),
            ("curl -d @x https://a.b", External),
            ("Invoke-RestMethod https://a -Method Post", External),
            ("cargo publish", External),
            ("copy a \\\\server\\share", External),
            ("dir \\\\?\\C:\\x", Execute),
            ("sc query", Execute),
            ("Stop-Service spooler", Destructive),
            ("powershell -enc SQBFAFgA", External),
            (
                "python -c \"import shutil; shutil.rmtree('x')\"",
                Destructive,
            ),
        ] {
            assert_eq!(of_command(command).level, level, "{command}");
        }
    }

    #[test]
    fn only_plain_known_commands_skip_the_question_after_outside_text() {
        for (command, known) in [
            ("cargo test -p a", true),
            ("git diff HEAD~1", true),
            ("git diff --output=x", false),
            ("git -c core.pager=x log", false),
            ("cargo test; whoami", false),
            ("./cargo test", false),
            ("npm install", false),
            ("python x.py", false),
            ("cat $(x)", false),
        ] {
            assert_eq!(of_command(command).known, known, "{command}");
        }
    }

    #[test]
    fn labels_that_commit_to_something_are_noticed() {
        assert_eq!(
            of_label("Eliminar cuenta").map(|r| r.level),
            Some(Level::Destructive)
        );
        assert_eq!(of_label("Pay now").map(|r| r.level), Some(Level::External));
        assert!(of_label("Posts recientes").is_none() && of_label("Buscar").is_none());
    }
}
