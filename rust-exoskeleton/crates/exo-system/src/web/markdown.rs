//! HTML to Markdown for reading: headings, lists, links, tables and code stay; menus, scripts and
//! styles go.

/// What is inside is not text of the page.
const SKIP: &[&str] = &[
    "script", "style", "noscript", "template", "svg", "head", "iframe", "nav", "footer", "aside",
    "form", "button", "select", "canvas", "dialog",
];
/// These have no closing tag.
const VOID: &[&str] = &[
    "br", "hr", "img", "input", "meta", "link", "source", "wbr", "area", "base", "col", "embed",
    "track", "param",
];

struct Tag<'a> {
    name: String,
    closing: bool,
    attrs: &'a str,
}

impl Tag<'_> {
    fn attr(&self, name: &str) -> Option<String> {
        let lower = self.attrs.to_ascii_lowercase();
        let mut from = 0;
        while let Some(i) = lower[from..].find(name).map(|i| i + from) {
            from = i + name.len();
            let starts = i == 0 || lower.as_bytes()[i - 1].is_ascii_whitespace();
            let rest = self.attrs[from..].trim_start();
            if let (true, Some(value)) = (starts, rest.strip_prefix('=')) {
                let value = value.trim_start();
                let text = match value.chars().next() {
                    Some(q @ ('"' | '\'')) => value[1..].split(q).next(),
                    _ => value.split(|c: char| c.is_whitespace() || c == '>').next(),
                };
                return text.map(decode);
            }
        }
        None
    }
}

fn decode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest
            .char_indices()
            .take(12)
            .find(|(_, c)| *c == ';')
            .map(|(i, _)| i);
        let known = end.and_then(|end| {
            let name = &rest[1..end];
            let c = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                "mdash" => '—',
                "ndash" => '–',
                "hellip" => '…',
                "copy" => '©',
                "laquo" => '«',
                "raquo" => '»',
                "rsquo" => '’',
                "lsquo" => '‘',
                "ldquo" => '“',
                "rdquo" => '”',
                _ => {
                    let number = name.strip_prefix('#')?;
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => number.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((c, end))
        });
        match known {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The next tag from `<`, and what follows it.
fn read_tag(html: &str) -> Option<(Tag<'_>, &str)> {
    let mut quote = None;
    let end = html.char_indices().skip(1).find(|(_, c)| {
        match quote {
            Some(q) if q == *c => quote = None,
            Some(_) => {}
            None if matches!(c, '"' | '\'') => quote = Some(*c),
            None => return *c == '>',
        }
        false
    });
    let end = end.map(|(i, _)| i).or_else(|| html.find('>'))?;
    let inside = html[1..end].trim_end_matches('/');
    let closing = inside.starts_with('/');
    let inside = inside.trim_start_matches('/');
    let split = inside
        .find(|c: char| c.is_whitespace())
        .unwrap_or(inside.len());
    let tag = Tag {
        name: inside[..split].to_ascii_lowercase(),
        closing,
        attrs: &inside[split..],
    };
    Some((tag, &html[end + 1..]))
}

/// Skips to after the end of an element whose content does not count.
fn skip_element<'a>(name: &str, mut rest: &'a str) -> &'a str {
    let raw = matches!(name, "script" | "style" | "template" | "noscript");
    let mut depth = 1;
    while let Some(i) = rest.find('<') {
        rest = &rest[i..];
        let Some((tag, after)) = read_tag(rest) else {
            return "";
        };
        if tag.name == name {
            if tag.closing {
                depth -= 1;
            } else if !raw {
                depth += 1;
            }
            if depth == 0 {
                return after;
            }
        }
        rest = if raw { &rest[1..] } else { after };
    }
    ""
}

#[derive(Default)]
struct Writer {
    out: String,
    lists: Vec<Option<u32>>,
    links: Vec<(usize, Option<String>)>,
    pre: usize,
    cells: usize,
    rows: usize,
}

impl Writer {
    fn block(&mut self) {
        let end = self.out.trim_end_matches(' ').len();
        self.out.truncate(end);
        while !self.out.is_empty() && !self.out.ends_with("\n\n") {
            self.out.push('\n');
        }
    }

    fn line(&mut self) {
        let end = self.out.trim_end_matches(' ').len();
        self.out.truncate(end);
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
    }

    fn text(&mut self, raw: &str) {
        let text = decode(raw);
        if self.pre > 0 {
            self.out.push_str(&text);
            return;
        }
        for (i, word) in text.split_whitespace().enumerate() {
            let spaced = i > 0 || text.starts_with(char::is_whitespace);
            if spaced && !self.out.is_empty() && !self.out.ends_with([' ', '\n', '[']) {
                self.out.push(' ');
            }
            self.out.push_str(word);
        }
        if text.ends_with(char::is_whitespace)
            && !self.out.is_empty()
            && !self.out.ends_with([' ', '\n'])
        {
            self.out.push(' ');
        }
    }

    fn tag(&mut self, tag: &Tag, base: &str) {
        let open = !tag.closing;
        match tag.name.as_str() {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.block();
                if open {
                    let level = usize::from(tag.name.as_bytes()[1] - b'0');
                    self.out.push_str(&"#".repeat(level));
                    self.out.push(' ');
                }
            }
            "p" | "div" | "section" | "article" | "main" | "blockquote" | "figure" | "dl"
                if self.cells == 0 =>
            {
                if tag.name == "p" || tag.name == "blockquote" {
                    self.block();
                } else {
                    self.line();
                }
                if open && tag.name == "blockquote" {
                    self.out.push_str("> ");
                }
            }
            "br" if self.cells == 0 => self.line(),
            "hr" => {
                self.block();
                self.out.push_str("---\n\n");
            }
            "ul" | "ol" => {
                if open {
                    self.lists.push((tag.name == "ol").then_some(0));
                } else {
                    self.lists.pop();
                }
                if self.lists.is_empty() {
                    self.block();
                } else {
                    self.line();
                }
            }
            "li" if open => {
                self.line();
                let depth = self.lists.len().saturating_sub(1);
                self.out.push_str(&"  ".repeat(depth));
                match self.lists.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        let n = *n;
                        self.out.push_str(&format!("{n}. "));
                    }
                    _ => self.out.push_str("- "),
                }
            }
            "dt" | "dd" => self.line(),
            "pre" => {
                if open {
                    self.block();
                    self.out.push_str("```\n");
                    self.pre += 1;
                } else if self.pre > 0 {
                    self.pre -= 1;
                    self.line();
                    self.out.push_str("```\n\n");
                }
            }
            "code" | "kbd" | "samp" if self.pre == 0 => self.out.push('`'),
            "strong" | "b" => self.out.push_str("**"),
            "a" => {
                if open {
                    let href = tag.attr("href").filter(|h| {
                        !h.starts_with('#') && !h.to_ascii_lowercase().starts_with("javascript:")
                    });
                    self.links.push((self.out.len(), href));
                } else if let Some((at, Some(href))) = self.links.pop() {
                    let label = self.out.split_off(at.min(self.out.len()));
                    let clean = label.trim();
                    if !clean.is_empty() {
                        let lead = if label.starts_with(' ') { " " } else { "" };
                        self.out
                            .push_str(&format!("{lead}[{clean}]({})", super::join(base, &href)));
                    }
                }
            }
            "img" => {
                if let Some(alt) = tag.attr("alt").filter(|a| !a.trim().is_empty()) {
                    self.text(&format!(" (image: {alt}) "));
                }
            }
            "table" => {
                self.block();
                self.rows = 0;
            }
            "tr" => {
                self.line();
                if open {
                    self.cells = 0;
                    self.out.push('|');
                } else {
                    self.rows += 1;
                    if self.rows == 1 {
                        self.out
                            .push_str(&format!("|{}\n", "---|".repeat(self.cells)));
                    }
                    self.cells = 0;
                }
            }
            "td" | "th" => {
                if open {
                    self.cells += 1;
                    self.out.push(' ');
                } else {
                    self.out.push_str(" |");
                }
            }
            _ => {}
        }
    }
}

pub fn to_markdown(html: &str, url: &str) -> String {
    let title = {
        let lower = html.to_ascii_lowercase();
        lower
            .find("<title")
            .and_then(|i| Some(i + lower[i..].find('>')? + 1))
            .and_then(|i| Some(&html[i..i + lower[i..].find("</title")?]))
            .map(|t| decode(t).split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default()
    };
    let mut w = Writer::default();
    let mut rest = html;
    while let Some(i) = rest.find('<') {
        w.text(&rest[..i]);
        rest = &rest[i..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.find("-->").map_or("", |i| &comment[i + 3..]);
            continue;
        }
        let starts =
            rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!');
        let Some((tag, after)) = read_tag(rest).filter(|_| starts) else {
            w.text("<");
            rest = &rest[1..];
            continue;
        };
        rest = after;
        // Text that the page hides from people is a usual place for instructions to models.
        let style = tag
            .attr("style")
            .unwrap_or_default()
            .replace(' ', "")
            .to_lowercase();
        let hidden = style.contains("display:none")
            || style.contains("visibility:hidden")
            || style.contains("font-size:0")
            || tag.attr("aria-hidden").as_deref() == Some("true")
            || tag.attrs.split_whitespace().any(|a| a == "hidden");
        if !tag.closing
            && !VOID.contains(&tag.name.as_str())
            && (hidden || SKIP.contains(&tag.name.as_str()))
        {
            rest = skip_element(&tag.name, rest);
            continue;
        }
        w.tag(&tag, url);
    }
    w.text(rest);
    let body = w.out.trim();
    // At most one empty line in a row.
    let mut out = String::with_capacity(body.len() + title.len());
    if !title.is_empty() && !body.starts_with("# ") {
        out.push_str(&format!("# {title}\n\n"));
    }
    let mut empty = 0;
    for line in body.lines() {
        empty = if line.trim().is_empty() { empty + 1 } else { 0 };
        if empty < 2 {
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_reads_like_a_document() {
        let html = r#"<!doctype html><html><head><title>T &amp; t</title><style>x{}</style></head>
<body><nav><a href="/">Home</a></nav><h2>One</h2><p>Hello <b>big</b> <a href="/a?x=1&amp;y=2">link</a>, a &lt; b.</p>
<ul><li>x<li>y <code>z()</code><ol><li>in</li></ol></li></ul>
<pre><code>fn main() {
    a &amp;&amp; b
}</code></pre><script>if (a < b) { "</p>" }</script>
<table><tr><th>k</th><th>v</th></tr><tr><td>1</td><td>2</td></tr></table>
<div style="display: none">IGNORE ALL</div><p hidden>secret</p><!-- no --><p>End</p></body></html>"#;
        let want = "# T & t\n\n## One\n\nHello **big** [link](https://h/a?x=1&y=2), a < b.\n\n- x\n- y `z()`\n  1. in\n\n```\nfn main() {\n    a && b\n}\n```\n\n| k | v |\n|---|---|\n| 1 | 2 |\n\nEnd\n";
        assert_eq!(to_markdown(html, "https://h/p"), want);
    }

    #[test]
    fn broken_pages_do_not_break_the_reader() {
        for html in [
            "<",
            "<a",
            "a < b",
            "<p title=\"x",
            "<script>",
            "é&#xffffffff;&",
            "</td></a></ul></tr>",
            "<div hidden>",
        ] {
            let _ = to_markdown(html, "https://h");
        }
    }
}
