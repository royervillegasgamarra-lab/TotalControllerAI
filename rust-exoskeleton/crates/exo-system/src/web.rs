//! Reading a public page as Markdown, without opening a browser. `curl`, which comes with Windows,
//! does the transfer; the address is checked here first and pinned, also after each redirection,
//! so a page cannot lead to this computer or its network.

use std::net::{IpAddr, ToSocketAddrs};
use std::process::Command;
use std::time::{Duration, Instant};

use exo_core::proc::output_with_deadline;
use exo_core::{ExoError, Result};
use serde::Serialize;

mod markdown;
pub use markdown::to_markdown;

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_HOPS: usize = 6;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebPage {
    pub url: String,
    pub status: u16,
    pub content_type: String,
    pub elapsed_ms: u64,
    #[serde(skip)]
    pub text: String,
}

fn refuse(why: impl Into<String>) -> ExoError {
    ExoError::ConstitutionalBlocked(why.into())
}

/// Only addresses of the public Internet.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_broadcast()
                || ip.is_documentation()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b & 0xfe) == 18))
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4() {
                return is_public(IpAddr::V4(v4)) && ip.to_ipv4_mapped().is_some();
            }
            // Global unicast, without the ranges that carry another address inside.
            let s = ip.segments();
            (s[0] & 0xe000) == 0x2000
                && s[0] != 0x2002
                && !(s[0] == 0x2001 && s[1] < 0x200)
                && !(s[0] == 0x2001 && s[1] == 0xdb8)
        }
    }
}

struct Target {
    scheme: String,
    host: String,
    port: u16,
}

fn split(url: &str) -> Result<Target> {
    let bad = || ExoError::InvalidInput(format!("'{url}' is not a web address"));
    let (scheme, rest) = url.split_once("://").ok_or_else(bad)?;
    let scheme = scheme.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => return Err(refuse("only http and https addresses are read")),
    };
    if url
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err(bad());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err(refuse("addresses with a user name are not read"));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') || host.ends_with(']') => {
            (host, port.parse().map_err(|_| bad())?)
        }
        _ => (authority, default),
    };
    if host.is_empty() {
        return Err(bad());
    }
    Ok(Target {
        scheme,
        host: host.to_ascii_lowercase(),
        port,
    })
}

/// The address to connect to. Every one that the name has must be public.
fn resolve(target: &Target) -> Result<IpAddr> {
    let name = target.host.trim_matches(['[', ']']);
    let all: Vec<IpAddr> = (name, target.port)
        .to_socket_addrs()
        .map_err(|e| ExoError::NotFound(format!("{name} was not found: {e}")))?
        .map(|a| a.ip())
        .collect();
    if let Some(ip) = all.iter().find(|ip| !is_public(**ip)) {
        return Err(refuse(format!(
            "{name} is {ip}, on this computer or its network; only public pages are read"
        )));
    }
    all.iter()
        .find(|ip| ip.is_ipv4())
        .or(all.first())
        .copied()
        .ok_or_else(|| ExoError::NotFound(format!("{name} has no address")))
}

fn join(base: &str, location: &str) -> String {
    let joined = join_raw(base, location);
    if !joined.contains("/./") && !joined.contains("/../") {
        return joined;
    }
    let start = joined.find("://").map_or(0, |i| i + 3);
    let path = joined[start..]
        .find('/')
        .map_or(joined.len(), |i| start + i);
    let end = joined[path..]
        .find(['?', '#'])
        .map_or(joined.len(), |i| path + i);
    let mut parts: Vec<&str> = Vec::new();
    for part in joined[path..end].split('/').skip(1) {
        match part {
            "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    format!("{}/{}{}", &joined[..path], parts.join("/"), &joined[end..])
}

fn join_raw(base: &str, location: &str) -> String {
    let scheme = base.split("://").next().unwrap_or("https");
    let after = base.find("://").map_or(0, |i| i + 3);
    let origin = base[after..]
        .find(['/', '?', '#'])
        .map_or(base, |i| &base[..after + i]);
    if location.contains("://") {
        location.to_string()
    } else if let Some(rest) = location.strip_prefix("//") {
        format!("{scheme}://{rest}")
    } else if location.starts_with('/') {
        format!("{origin}{location}")
    } else {
        let path = base.split(['?', '#']).next().unwrap_or(base);
        match path[origin.len()..].rfind('/') {
            Some(i) => format!("{}{location}", &path[..=origin.len() + i]),
            None => format!("{origin}/{location}"),
        }
    }
}

fn curl() -> std::path::PathBuf {
    std::env::var_os("SystemRoot")
        .map(|r| std::path::Path::new(&r).join("System32").join("curl.exe"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| "curl".into())
}

/// Reads one public page. Never sends cookies, credentials or a body.
pub fn read(url: &str, timeout: Duration) -> Result<WebPage> {
    let started = Instant::now();
    let mut url = url.trim().to_string();
    if !url.contains("://") {
        url = format!("https://{url}");
    }
    for _ in 0..MAX_HOPS {
        let target = split(&url)?;
        let ip = resolve(&target)?;
        let left = timeout.saturating_sub(started.elapsed());
        let pinned = match ip {
            IpAddr::V6(ip) => format!("[{ip}]"),
            IpAddr::V4(ip) => ip.to_string(),
        };
        // What the server says goes before the body, after a mark that no page can guess the
        // place of: it is written last by curl itself.
        let out = output_with_deadline(
            Command::new(curl())
                .args([
                    "-q",
                    "--silent",
                    "--show-error",
                    "--compressed",
                    "--globoff",
                ])
                .args(["--proto", "=http,https", "--noproxy", "*"])
                .args([
                    "--max-redirs",
                    "0",
                    "--user-agent",
                    "Mozilla/5.0 (compatible; reader)",
                ])
                .args([
                    "--header",
                    "Accept: text/markdown, text/html;q=0.9, text/*;q=0.8, application/json;q=0.8",
                ])
                .arg("--max-filesize")
                .arg(MAX_BYTES.to_string())
                .arg("--resolve")
                .arg(format!(
                    "{}:{}:{pinned}",
                    target.host.trim_matches(['[', ']']),
                    target.port
                ))
                .arg("--write-out")
                .arg("\n%{http_code}\n%{content_type}\n%{redirect_url}\n%{remote_ip}")
                .arg("--url")
                .arg(&url),
            left,
        )?;
        if out.timed_out {
            exo_core::task::check()?;
            return Err(ExoError::NotFound(format!(
                "{} did not answer in time",
                target.host
            )));
        }
        if !out.success {
            return Err(ExoError::NotFound(format!(
                "the page could not be read: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let mut parts = out.stdout.rsplitn(5, |b| *b == b'\n');
        let mut next = || {
            parts
                .next()
                .map(|p| String::from_utf8_lossy(p).trim().to_string())
                .unwrap_or_default()
        };
        let (remote, location, content_type, status) = (next(), next(), next(), next());
        let body = parts.next().unwrap_or_default();
        if remote.parse::<IpAddr>().is_ok_and(|r| !is_public(r)) {
            return Err(refuse("the connection ended on a private address"));
        }
        let status: u16 = status.parse().unwrap_or(0);
        if (300..400).contains(&status) && !location.is_empty() {
            let next = join(&url, &location);
            if target.scheme == "https" && next.starts_with("http://") {
                return Err(refuse(format!(
                    "{next} is not encrypted, unlike the page that leads to it"
                )));
            }
            url = next;
            continue;
        }
        let kind = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let textual = kind.is_empty()
            || kind.starts_with("text/")
            || ["json", "xml", "javascript", "yaml", "toml"]
                .iter()
                .any(|t| kind.contains(t));
        if !textual {
            return Err(ExoError::InvalidInput(format!(
                "{url} is {kind}, not text ({} bytes)",
                body.len()
            )));
        }
        let raw = String::from_utf8_lossy(body);
        let text = if kind.contains("html") {
            to_markdown(&raw, &url)
        } else {
            raw.into_owned()
        };
        return Ok(WebPage {
            url,
            status,
            content_type,
            elapsed_ms: started.elapsed().as_millis() as u64,
            text,
        });
    }
    Err(ExoError::InvalidInput("too many redirections".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_leads_to_this_computer_or_its_network() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.1",
            "172.20.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "::7f00:1",
            "2002:7f00:1::",
            "64:ff9b::a00:1",
            "224.0.0.1",
        ] {
            assert!(!is_public(ip.parse().expect("ip")), "{ip}");
        }
        for ip in ["1.1.1.1", "2606:4700:4700::1111", "::ffff:8.8.8.8"] {
            assert!(is_public(ip.parse().expect("ip")), "{ip}");
        }
        for url in [
            "http://localhost:8080/x",
            "http://127.1/",
            "http://[::1]/",
            "file:///c:/x",
            "https://a@b.com/",
            "http://2130706433/",
        ] {
            assert!(read(url, Duration::from_secs(3)).is_err(), "{url}");
        }
    }

    #[test]
    fn redirections_are_joined_like_a_browser_does() {
        let base = "https://a.b/c/d?q=/z";
        for (to, want) in [
            ("/x", "https://a.b/x"),
            ("x", "https://a.b/c/x"),
            ("//h/x", "https://h/x"),
            ("http://h", "http://h"),
            ("../../x/./y?a=/../b", "https://a.b/x/y?a=/../b"),
        ] {
            assert_eq!(join(base, to), want);
        }
        assert_eq!(join("https://a.b", "x"), "https://a.b/x");
    }
}
