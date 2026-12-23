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
            while end < bytes.len() && is_token_byte(bytes[end]) {
                end += 1;
            }
            if end.saturating_sub(start) >= *min_len {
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

/// Redacts common secret patterns from free-form text before logging or returning to an LLM.
pub fn redact_secrets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.split_inclusive('\n') {
        let lower = line.to_ascii_lowercase();
        let has_secret_assignment = (lower.contains("api_key=")
            || lower.contains("secret_key=")
            || lower.contains("service_role_key=")
            || lower.contains("password=")
            || lower.contains("access_token=")
            || lower.contains("private_key="))
            && !lower.contains("[redacted]");

        if has_secret_assignment {
            if let Some(idx) = line.find('=') {
                out.push_str(&line[..=idx]);
                out.push_str("[REDACTED]");
                if line.ends_with('\n') {
                    out.push('\n');
                }
            } else {
                out.push_str("[REDACTED_SECRET_LINE]");
                if line.ends_with('\n') {
                    out.push('\n');
                }
            }
        } else {
            out.push_str(&redact_inline_tokens(line));
        }
    }
    out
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
