use std::path::Path;

use serde::Serialize;

const SAFE_ENV_TEMPLATES: &[&str] = &[
    ".env.example",
    ".env.sample",
    ".env.template",
    ".env.dist",
    ".env.schema",
];

const SENSITIVE_FILENAMES: &[&str] = &[
    "mcp_oauth_tokens.json",
    "credentials.json",
    "service-account.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    ".npmrc",
    ".netrc",
    ".pypirc",
    "ntuser.dat",
    "secrets.json",
    "secrets.yaml",
    "secrets.yml",
    "secrets.toml",
];

const SENSITIVE_EXTENSIONS: &[&str] = &["pem", "key", "p12", "pfx", "jks", "keystore"];

const INLINE_TOKEN_PREFIXES: &[(&str, usize)] = &[
    ("sk-proj-", 20),
    ("sk-ant-", 20),
    ("sk-", 20),
    ("ghp_", 20),
    ("gho_", 20),
    ("github_pat_", 24),
    ("AIza", 24),
    ("AKIA", 16),
    ("xoxb-", 18),
    ("xoxp-", 18),
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrivacyCheckResult {
    pub path: String,
    pub sensitive: bool,
    pub reason: Option<String>,
}

/// Checks whether a file path contains credentials, keys, or private runtime secrets.
/// Safe template files like `.env.example` are explicitly permitted.
pub fn check_path_privacy(path: &Path) -> PrivacyCheckResult {
    let raw = path.to_string_lossy().to_string();
    let lower_full = raw.replace('\\', "/").to_ascii_lowercase();

    let file_name = lower_full
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string();

    if file_name == ".env"
        || (file_name.starts_with(".env.") && !SAFE_ENV_TEMPLATES.contains(&file_name.as_str()))
    {
        return PrivacyCheckResult {
            path: raw,
            sensitive: true,
            reason: Some("blocked_dotenv_secret".to_string()),
        };
    }

    if SENSITIVE_FILENAMES.contains(&file_name.as_str()) {
        return PrivacyCheckResult {
            path: raw,
            sensitive: true,
            reason: Some("blocked_sensitive_filename".to_string()),
        };
    }

    if let Some((_, ext)) = file_name.rsplit_once('.')
        && SENSITIVE_EXTENSIONS.contains(&ext)
    {
        return PrivacyCheckResult {
            path: raw,
            sensitive: true,
            reason: Some("blocked_private_key_extension".to_string()),
        };
    }

    if lower_full.contains("/.ssh/") || lower_full.contains("/.aws/credentials") {
        return PrivacyCheckResult {
            path: raw,
            sensitive: true,
            reason: Some("blocked_credential_directory".to_string()),
        };
    }

    PrivacyCheckResult {
        path: raw,
        sensitive: false,
        reason: None,
    }
}

pub fn is_sensitive_path(path: &Path) -> bool {
    check_path_privacy(path).sensitive
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
}

fn redact_inline_tokens(line: &str) -> String {
    let mut current = line.to_string();

    // Redact `Bearer <token>` headers inline without destroying surrounding log context
    let mut bearer_search = 0usize;
    while bearer_search < current.len() {
        let lower_slice = current[bearer_search..].to_ascii_lowercase();
        let Some(rel_pos) = lower_slice.find("bearer ") else {
            break;
        };
        let token_start = bearer_search + rel_pos + 7;
        let bytes = current.as_bytes();
        let mut token_end = token_start;
        while token_end < bytes.len() && is_token_byte(bytes[token_end]) {
            token_end += 1;
        }
        if token_end.saturating_sub(token_start) >= 12 {
            let mut replaced = String::with_capacity(current.len());
            replaced.push_str(&current[..token_start]);
            replaced.push_str("[REDACTED]");
            replaced.push_str(&current[token_end..]);
            current = replaced;
            bearer_search = token_start + "[REDACTED]".len();
        } else {
            let next_after_start = current
                .get(token_start..)
                .and_then(|s| s.chars().next())
                .map(|c| token_start + c.len_utf8())
                .unwrap_or(current.len());
            bearer_search = token_end.max(next_after_start).min(current.len());
        }
    }

    // Redact known high-entropy provider prefixes (OpenAI, Anthropic, GitHub, Google, AWS, Slack)
    for (prefix, min_len) in INLINE_TOKEN_PREFIXES {
        let mut search_from = 0usize;
        while let Some(rel_idx) = current[search_from..].find(prefix) {
            let start = search_from + rel_idx;
            let bytes = current.as_bytes();
            let mut end = start + prefix.len();
            // `task-runner-...` contains "sk-" but is an ordinary name.
            if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
                search_from = end;
                continue;
            }
            while end < bytes.len() && is_token_byte(bytes[end]) {
                end += 1;
            }
            let ordinary_words =
                *prefix == "sk-" && !bytes[start..end].iter().any(u8::is_ascii_digit);
            if end.saturating_sub(start) >= *min_len && !ordinary_words {
                let mut replaced = String::with_capacity(current.len());
                replaced.push_str(&current[..start]);
                replaced.push_str("[REDACTED]");
                replaced.push_str(&current[end..]);
                current = replaced;
                search_from = start + "[REDACTED]".len();
            } else {
                search_from = end;
            }
        }
    }

    current
}

/// Replaces secret values in text and code. Always `REDACTED_MARK`, so a reader can tell.
pub const REDACTED_MARK: &str = "[REDACTED]";

/// Names whose assigned value is a secret. Compared in lower case against the end of the name.
const SECRET_NAMES: &[&str] = &[
    "api_key",
    "apikey",
    "secret_key",
    "secretkey",
    "service_role_key",
    "secret_access_key",
    "private_key",
    "privatekey",
    "client_secret",
    "clientsecret",
    "access_token",
    "accesstoken",
    "auth_token",
    "password",
    "passwd",
];

/// Whether an unquoted value is plainly an expression that reads the secret from elsewhere.
/// Anything doubtful counts as a secret.
fn is_reference_expression(value: &str, rest: &str) -> bool {
    if matches!(
        value,
        "" | "None" | "null" | "nil" | "true" | "false" | "True" | "False" | "undefined"
    ) {
        return true;
    }
    if let Some(var) = value.strip_prefix('$') {
        return var.starts_with(['{', '('])
            || var.to_ascii_lowercase().starts_with("env:")
            || (!var.is_empty()
                && var
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'));
    }
    if (value.starts_with('<') && rest.contains('>'))
        || (value.starts_with('{') && rest.contains('}'))
        || (value.starts_with('%') && (value.len() == 2 || value.ends_with('%')))
    {
        return true;
    }
    let ident = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':'))
    };
    if let Some(open) = value.find(['(', '[']) {
        let close = if value.as_bytes()[open] == b'(' {
            ')'
        } else {
            ']'
        };
        return ident(&value[..open]) && rest[open..].contains(close);
    }
    ident(value)
        && [
            "self.",
            "this.",
            "process.",
            "os.",
            "env.",
            "settings.",
            "config.",
            "args.",
            "opts.",
        ]
        .iter()
        .any(|p| value.starts_with(p))
}

/// A quoted value written with spaces or a colon also appears in labels and translations, so it
/// must look like a credential.
fn looks_like_credential(value: &str) -> bool {
    value.len() >= 8
        && !value.contains(char::is_whitespace)
        && !value.contains("${")
        && !value.contains(REDACTED_MARK)
        && (value.len() >= 20 || value.bytes().any(|b| b.is_ascii_digit()))
}

/// Whether `name` is the name of a secret (`dbPassword`, `AI_API_KEY`).
fn is_secret_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SECRET_NAMES.iter().any(|n| lower.ends_with(n))
}

/// Byte range of the secret assigned right after a secret name that ends at `name_end`.
fn assigned_secret(line: &str, name_start: usize, name_end: usize) -> Option<(usize, usize)> {
    let bytes = line.as_bytes();
    let skip = |mut at: usize, set: &[u8]| {
        while at < bytes.len() && set.contains(&bytes[at]) {
            at += 1;
        }
        at
    };
    let after_name = skip(name_end, b"\\\"'");
    let sep = skip(after_name, b" \t");
    if !matches!(bytes.get(sep), Some(b'=' | b':')) {
        return None;
    }
    let mut after_sep = sep + 1;
    if bytes[sep] == b':' && bytes.get(after_sep) == Some(&b'=') {
        after_sep += 1;
    } else if bytes[sep] == b'=' && matches!(bytes.get(after_sep), Some(b'=' | b'>' | b'~')) {
        return None;
    }
    let start = skip(after_sep, b" \t");
    let compact = bytes[sep] == b'=' && sep == name_end && start == after_sep;

    let quote_at = skip(start, b"\\");
    if let Some(&quote) = bytes
        .get(quote_at)
        .filter(|b| matches!(b, b'"' | b'\'' | b'`'))
    {
        let open = quote_at + 1;
        // An escaped quote (`\"`) is closed by another one; a plain one is not closed by it.
        let escaped = quote_at > start;
        let mut end = open;
        while end < bytes.len() && bytes[end] != b'\n' {
            if bytes[end] == b'\\' {
                if escaped && bytes.get(end + 1) == Some(&quote) {
                    break;
                }
                end += 1;
            } else if bytes[end] == quote {
                break;
            }
            end += 1;
        }
        let mut end = end.min(bytes.len());
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        let value = line.get(open..end)?;
        let secret = if compact {
            !value.is_empty() && !value.starts_with(REDACTED_MARK)
        } else {
            looks_like_credential(value)
        };
        return secret.then_some((open, end));
    }
    if !compact {
        return None;
    }
    let rest = line[start..].trim_end();
    let head = &line[..name_start];
    let name_head = head.strip_prefix("export ").unwrap_or(head);
    let dotenv = name_head
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let value = if dotenv {
        // `KEY=value` on its own line: everything after the sign is the value.
        rest
    } else {
        let end = rest
            .find(|c: char| c.is_whitespace() || ",;&\"'`)\\|".contains(c))
            .unwrap_or(rest.len());
        &rest[..end]
    };
    let secret = !value.is_empty()
        && !value.starts_with(REDACTED_MARK)
        && !is_reference_expression(value, rest);
    secret.then_some((start, start + value.len()))
}

fn redact_assignments(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let mut out = String::with_capacity(line.len());
    let mut copied = 0usize;
    let mut from = 0usize;
    while let Some((at, name)) = SECRET_NAMES
        .iter()
        .filter_map(|n| lower[from..].find(n).map(|i| (from + i, *n)))
        .min_by_key(|(at, n)| (*at, std::cmp::Reverse(n.len())))
    {
        let end = at + name.len();
        from = end;
        if let Some((a, b)) = assigned_secret(line, at, end) {
            out.push_str(&line[copied..a]);
            out.push_str(REDACTED_MARK);
            copied = b;
            from = b.max(end);
        }
    }
    out.push_str(&line[copied..]);
    out
}

fn is_base64_line(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// Redacts common secret patterns from free-form text before logging or returning to an LLM.
/// Only the secret itself is replaced; the text around it is left untouched.
pub fn redact_secrets(input: &str) -> String {
    const PEM: &str = "PRIVATE KEY-----";
    let mut out = String::with_capacity(input.len());
    let mut in_key_block = false;
    for line in input.split_inclusive('\n') {
        if in_key_block {
            let body = line.trim();
            if is_base64_line(body) {
                out.push_str(&line.replace(body, REDACTED_MARK));
                continue;
            }
            in_key_block = false;
        }
        let mut clean = redact_inline_tokens(&redact_assignments(line));
        if let Some(at) = clean.find(PEM).filter(|_| clean.contains("-----BEGIN ")) {
            // The whole key may sit in one line, with escaped line breaks.
            let start = at + PEM.len();
            let body = clean[start..]
                .bytes()
                .take_while(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'\\')
                })
                .count();
            if body >= 40 {
                clean.replace_range(start..start + body, REDACTED_MARK);
            } else {
                in_key_block = clean[start..].trim().is_empty();
            }
        }
        out.push_str(&clean);
    }
    out
}

/// Redacts every text inside a JSON value. The structure cannot break, whatever the texts hold.
pub fn redact_json(value: &mut serde_json::Value) {
    use serde_json::Value;
    match value {
        Value::String(s) => *s = redact_secrets(s),
        Value::Array(items) => items.iter_mut().for_each(redact_json),
        Value::Object(map) => {
            if map.keys().any(|k| redact_secrets(k) != *k) {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(k, v)| (redact_secrets(&k), v))
                    .collect();
            }
            for (key, v) in map.iter_mut() {
                match v {
                    Value::String(s) if is_secret_name(key) && looks_like_credential(s) => {
                        *s = REDACTED_MARK.to_string();
                    }
                    _ => redact_json(v),
                }
            }
        }
        _ => {}
    }
}

/// First line of `original` that agents only ever see redacted and that `replacement` would write
/// back in that form, destroying the real value.
pub fn redacted_line_written_back(original: &str, replacement: &str) -> Option<usize> {
    if !replacement.contains(REDACTED_MARK) {
        return None;
    }
    let seen = redact_secrets(original);
    original
        .lines()
        .zip(seen.lines())
        .position(|(real, shown)| {
            real != shown
                && !original.contains(shown.trim())
                && replacement.lines().any(|l| l.contains(shown.trim()))
        })
        .map(|i| i + 1)
}

/// Truncates UTF-8 text cleanly within a byte budget to prevent LLM context overflow.
pub fn truncate_utf8_budget(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (format!("{}…[truncated]", &input[..end]), true)
}

/// Shortens text to about `max_bytes` by dropping its middle: a third of the room keeps the start
/// (what ran) and the rest keeps the end (where errors and totals are). The cut is marked in place.
pub fn elide_middle(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.to_string(), false);
    }
    let mut head = max_bytes / 3;
    while !input.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = input.len() - (max_bytes - max_bytes / 3);
    while !input.is_char_boundary(tail) {
        tail += 1;
    }
    (
        format!(
            "{}\n[... {} bytes omitted ...]\n{}",
            &input[..head],
            tail - head,
            &input[tail..]
        ),
        true,
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn elide_middle_keeps_both_ends_on_char_boundaries() {
        let text = format!("START{}END", "ñ€".repeat(500));
        for max in 8..60 {
            let (out, cut) = elide_middle(&text, max);
            assert!(cut && out.contains("bytes omitted"));
            assert!(out.ends_with("END"), "{out}");
        }
        assert_eq!(elide_middle("short", 5), ("short".to_string(), false));
    }

    use super::*;

    #[test]
    fn blocks_dotenv_but_allows_example() {
        assert!(is_sensitive_path(Path::new(r"C:\repo\.env")));
        assert!(is_sensitive_path(Path::new(r"C:\repo\.env.local")));
        assert!(is_sensitive_path(Path::new(r"C:\repo\.env.production")));
        assert!(!is_sensitive_path(Path::new(r"C:\repo\.env.example")));
        assert!(!is_sensitive_path(Path::new(r"C:\repo\src\main.rs")));
    }

    #[test]
    fn blocks_tokens_and_keys() {
        assert!(is_sensitive_path(Path::new(
            r"C:\Users\alice\.config\mcp_oauth_tokens.json"
        )));
        assert!(is_sensitive_path(Path::new(r"C:\keys\server.pem")));
        assert!(is_sensitive_path(Path::new(
            r"C:\Users\alice\.ssh\id_ed25519"
        )));
    }

    #[test]
    fn redacts_secret_lines_and_inline_tokens() {
        let fake_sk = format!("{}proj-1234567890abcdefghij1234", "sk-");
        let fake_ant = format!("{}ant-1234567890abcdefghij1234", "sk-");
        let fake_aws = format!("{}IOSFODNN7EXAMPLE", "AKIA");
        let fake_g = format!("{}SyDUMMY0123456789abcdefghijk", "AIza");
        let fake_gh = format!("{}1234567890abcdefghij123456", "ghp_");
        let fake_slack = format!("{}123456789012-abcdef", "xoxb-");
        let raw = format!(
            "SAFE=hello\nAI_TUTOR_API_KEY=supersecretvalue123\nAuthorization: Bearer eyJhbGciOiJIUzI1NiJ9.abcdef123456\ntoken={fake_gh}\nopenai={fake_sk} anthropic={fake_ant} aws={fake_aws} google={fake_g} slack={fake_slack}\n"
        );
        let clean = redact_secrets(&raw);
        assert!(!clean.contains("supersecretvalue123"));
        assert!(!clean.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!clean.contains(&fake_gh));
        assert!(!clean.contains(&fake_sk));
        assert!(!clean.contains(&fake_ant));
        assert!(!clean.contains(&fake_aws));
        assert!(!clean.contains(&fake_g));
        assert!(!clean.contains(&fake_slack));
        assert!(clean.contains("AI_TUTOR_API_KEY=[REDACTED]"));
        assert!(clean.contains("Authorization: Bearer [REDACTED]"));
        assert!(clean.contains("SAFE=hello"));
    }

    #[test]
    fn redacts_only_the_value_and_leaves_code_alone() {
        let cases = [
            ("PASSWORD=two words\n", "PASSWORD=[REDACTED]\n"),
            ("a=1 password=hunter2 b=2", "a=1 password=[REDACTED] b=2"),
            (
                "Server=x;Password=p1;Db=y",
                "Server=x;Password=[REDACTED];Db=y",
            ),
            (
                "connect(password=\"a b\", port=1)",
                "connect(password=\"[REDACTED]\", port=1)",
            ),
            (
                "{\"apiKey\": \"abcdef123456\"}",
                "{\"apiKey\": \"[REDACTED]\"}",
            ),
            (
                r#"\"password\":\"abcdef123456\",\"x\":1"#,
                r#"\"password\":\"[REDACTED]\",\"x\":1"#,
            ),
        ];
        for (raw, want) in cases {
            assert_eq!(redact_secrets(raw), want);
            assert_eq!(redact_secrets(want), want, "must be stable");
        }
        for code in [
            "if password == other { login(password=os.environ[\"PW\"]) }",
            "x = f(password=getenv(\"PW\"))",
            "run --password=$DB_PASS --user=x",
            "  password: \"Contraseña\",",
            "let password = read_line();",
            "pub password: String, // password",
            "task-runner-configuration-with-a-long-name-2",
            concat!("class=\"sk", "-chasing-dots-container\""),
            concat!(
                "const PEM: &str = \"-----BEGIN PRIVATE",
                " KEY-----\";\nnext_line\n"
            ),
        ] {
            assert_eq!(redact_secrets(code), code);
        }
    }

    #[test]
    fn redacts_private_key_blocks_in_both_forms() {
        let body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7";
        let marker = |edge: &str| format!("-----{edge} {} KEY-----", "PRIVATE");
        let (begin, end) = (marker("BEGIN"), marker("END"));
        for raw in [
            format!("{begin}\n{body}\n{body}\n{end}\nafter\n"),
            format!("k: \"{begin}\\n{body}\\n{end}\", after"),
        ] {
            let clean = redact_secrets(&raw);
            assert!(!clean.contains(body), "{clean}");
            assert!(clean.contains("after") && clean.contains(&end), "{clean}");
        }
    }

    #[test]
    fn detects_a_redacted_line_written_back() {
        let original = "host=a\nPASSWORD=hunter2\nport=1\n";
        let seen = redact_secrets(original);
        assert_eq!(redacted_line_written_back(original, &seen), Some(2));
        assert_eq!(redacted_line_written_back(original, "host=b\n"), None);
        // A file that already holds the literal text may keep using it.
        let literal = "let mark = \"[REDACTED]\";\n";
        assert_eq!(redacted_line_written_back(literal, literal), None);
    }

    #[test]
    fn truncates_utf8_safely() {
        let (out, truncated) = truncate_utf8_budget("áéíóú", 4);
        assert!(truncated);
        assert!(out.starts_with("áé"));
    }

    #[test]
    fn does_not_panic_on_utf8_after_bearer() {
        let samples = [
            "Header: Bearer áéíóú",
            "Auth: Bearer “token_con_comillas”",
            "Emoji: Bearer 🚀xyz",
            "Trailing: Bearer ",
            "Mixed: Bearer á then Authorization: Bearer eyJhbGciOiJIUzI1NiJ9",
        ];
        for s in samples {
            let clean = redact_secrets(s);
            assert!(!clean.contains("eyJhbGciOiJIUzI1NiJ9"));
        }
        assert!(
            redact_secrets("Mixed: Bearer á then Authorization: Bearer eyJhbGciOiJIUzI1NiJ9")
                .contains("Authorization: Bearer [REDACTED]")
        );
    }
}
