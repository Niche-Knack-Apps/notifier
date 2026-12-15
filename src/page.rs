//! Reading and editing Markdown pages: front matter, the `comments` list, links, and the words a
//! notice shows (SPEC.md §1-3).

use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use url::Url;

/// The most characters of a comment's words a notice carries.
pub const WORDS: usize = 700;

/// A page split into its front matter (without the `---` lines) and its body.
pub struct Split<'a> {
    pub front: Option<&'a str>,
    pub body: &'a str,
}

/// Splits a page into front matter and body. A page has front matter when its first line is `---`
/// and a later line is `---` (or `...`).
pub fn split(text: &str) -> Split<'_> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text
        .strip_prefix("---\r\n")
        .or_else(|| text.strip_prefix("---\n"))
    else {
        return Split {
            front: None,
            body: text,
        };
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\r', '\n']);
        if bare == "---" || bare == "..." {
            return Split {
                front: Some(&rest[..offset]),
                body: &rest[offset + line.len()..],
            };
        }
        offset += line.len();
    }
    Split {
        front: None,
        body: text,
    }
}

/// The front matter fields this program reads. Only plain scalars and lists of scalars are
/// understood; anything else is skipped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    pub title: Option<String>,
    pub author: Option<String>,
    pub in_reply_to: Option<String>,
    pub pub_date: Option<String>,
    pub notifier: Option<String>,
    pub webmention: Option<String>,
    pub reaction: Option<String>,
    pub comments: Vec<String>,
}

/// Reads the fields of [`Meta`] from a page's front matter.
pub fn meta(text: &str) -> Meta {
    let mut meta = Meta::default();
    let Some(front) = split(text).front else {
        return meta;
    };
    let mut lines = front.lines().peekable();
    while let Some(line) = lines.next() {
        if line.starts_with([' ', '\t', '-', '#']) || line.trim().is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key == "comments" {
            if value.is_empty() {
                while let Some(next) = lines.peek() {
                    let item = next.trim_start();
                    if let Some(entry) = item
                        .strip_prefix("- ")
                        .or(item.strip_prefix('-').filter(|r| r.is_empty()))
                    {
                        if let Some(v) = scalar(entry) {
                            meta.comments.push(v);
                        }
                        lines.next();
                    } else if next.trim().is_empty() || next.trim_start().starts_with('#') {
                        lines.next();
                    } else {
                        break;
                    }
                }
            } else {
                meta.comments = flow_list(value);
            }
            continue;
        }
        let Some(value) = scalar(value) else { continue };
        let slot = match key {
            "title" => &mut meta.title,
            "author" => &mut meta.author,
            "inReplyTo" => &mut meta.in_reply_to,
            "discussionFor" if meta.in_reply_to.is_none() => &mut meta.in_reply_to,
            "pubDate" => &mut meta.pub_date,
            "notifier" => &mut meta.notifier,
            "webmention" => &mut meta.webmention,
            "reaction" => &mut meta.reaction,
            _ => continue,
        };
        *slot = Some(value);
    }
    if meta.reaction.as_deref().is_some_and(|r| !is_reaction(r)) {
        meta.reaction = None;
    }
    meta
}

/// A YAML scalar written on one line: plain, `'single'` or `"double"` quoted. Returns `None` for
/// anything that isn't one (a nested map, a block scalar, an empty value).
fn scalar(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.starts_with(['|', '>', '[', '{', '&', '*', '!']) {
        return None;
    }
    if let Some(inner) = value.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(out),
                '\\' => match chars.next()? {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex: String = chars.by_ref().take(4).collect();
                        out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                    }
                    other => out.push(other),
                },
                c => out.push(c),
            }
        }
        return None;
    }
    if let Some(inner) = value.strip_prefix('\'') {
        let mut out = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    out.push('\'');
                } else {
                    return Some(out);
                }
            } else {
                out.push(c);
            }
        }
        return None;
    }
    let plain = match value.find(" #") {
        Some(at) => value[..at].trim_end(),
        None => value,
    };
    Some(plain.to_string())
}

/// `[a, "b", 'c']`
fn flow_list(value: &str) -> Vec<String> {
    let Some(inner) = value
        .strip_prefix('[')
        .and_then(|v| v.trim_end().strip_suffix(']'))
    else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for c in inner.chars() {
        match (quote, c) {
            (None, '"' | '\'') => {
                quote = Some(c);
                current.push(c);
            }
            (Some(q), c) if c == q => {
                quote = None;
                current.push(c);
            }
            (None, ',') => {
                items.extend(scalar(&current));
                current.clear();
            }
            _ => current.push(c),
        }
    }
    items.extend(scalar(&current));
    items
}

/// One emoji and nothing else (SPEC.md §1): at most 8 characters and 32 bytes, no letters, digits
/// or spaces.
pub fn is_reaction(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value.chars().count() <= 8
        && !value
            .chars()
            .any(|c| c.is_alphanumeric() || c.is_whitespace() || c.is_ascii_punctuation())
}

/// Adds `address` to the `comments` list in a page's front matter, or takes it out. Everything else
/// in the page stays as it was. Returns `None` when nothing needs to change.
pub fn edit_comments(text: &str, address: &str, add: bool) -> Option<String> {
    let current = meta(text).comments;
    let present = current.iter().any(|c| c == address);
    if present == add {
        return None;
    }
    let mut wanted = current;
    if add {
        wanted.push(address.to_string());
    } else {
        wanted.retain(|c| c != address);
    }
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let bom = if text.starts_with('\u{feff}') {
        "\u{feff}"
    } else {
        ""
    };
    let body_text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let block = comments_block(&wanted, newline);
    let parts = split(body_text);
    let Some(front) = parts.front else {
        return Some(format!("{bom}---{newline}{block}---{newline}{body_text}"));
    };
    // Rebuild the front matter: drop the old `comments` entry (and its items), then put the new one
    // where it was, or at the end.
    let mut out = String::new();
    let mut lines = front.split_inclusive('\n').peekable();
    let mut placed = false;
    while let Some(line) = lines.next() {
        let bare = line.trim_end_matches(['\r', '\n']);
        let is_key = !bare.starts_with([' ', '\t', '-', '#'])
            && bare
                .split_once(':')
                .is_some_and(|(k, _)| k.trim() == "comments");
        if is_key {
            while let Some(next) = lines.peek() {
                let next_bare = next.trim_end_matches(['\r', '\n']);
                if next_bare.starts_with([' ', '\t', '-']) || next_bare.is_empty() {
                    lines.next();
                } else {
                    break;
                }
            }
            out.push_str(&block);
            placed = true;
            continue;
        }
        out.push_str(line);
        if !line.ends_with('\n') {
            out.push_str(newline);
        }
    }
    if !placed {
        out.push_str(&block);
    }
    let front_start = body_text.find('\n').map(|n| n + 1).unwrap_or(0);
    let front_end = front_start + front.len();
    Some(format!(
        "{bom}{}{out}{}",
        &body_text[..front_start],
        &body_text[front_end..]
    ))
}

/// The page without its `comments` list, so that approving a comment doesn't count as changing the
/// page (and send its notices again).
pub fn without_comments(text: &str) -> String {
    let parts = split(text);
    let Some(front) = parts.front else {
        return text.to_string();
    };
    let mut kept = String::new();
    let mut skipping = false;
    for line in front.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\r', '\n']);
        let indented = bare.starts_with([' ', '\t', '-']) || bare.is_empty();
        if skipping && indented {
            continue;
        }
        skipping = !bare.starts_with([' ', '\t', '-', '#'])
            && bare
                .split_once(':')
                .is_some_and(|(k, _)| k.trim() == "comments");
        if !skipping {
            kept.push_str(line);
        }
    }
    format!("{kept}\u{0}{}", parts.body)
}

fn comments_block(items: &[String], newline: &str) -> String {
    if items.is_empty() {
        return format!("comments: []{newline}");
    }
    let mut block = format!("comments:{newline}");
    for item in items {
        block.push_str("  - ");
        block.push_str(&yaml_quote(item));
        block.push_str(newline);
    }
    block
}

/// A double-quoted YAML string.
pub fn yaml_quote(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Whether a page's text links `target`: a plain search for the address, as the Webmention spec asks
/// for documents that aren't HTML (SPEC.md §4.3). HTML pages may escape `&`.
pub fn links_to(text: &str, target: &Url, html: bool) -> bool {
    let named = target.as_str();
    text.contains(named)
        || (html && text.contains(&named.replace('&', "&amp;")))
        || named.strip_suffix('/').is_some_and(|bare| {
            text.contains(&format!("({bare})"))
                || text.contains(&format!("<{bare}>"))
                || text.contains(&format!("\"{bare}\""))
        })
}

/// Whether text fetched with this content type (or this address) is HTML.
pub fn is_html(content_type: Option<&str>, address: &Url) -> bool {
    match content_type {
        Some(t) => {
            let t = t.to_ascii_lowercase();
            t.starts_with("text/html") || t.starts_with("application/xhtml")
        }
        None => address.path().ends_with(".html") || address.path().ends_with(".htm"),
    }
}

/// The page's title: front matter `title`, else its first `# ` heading, else the HTML `<title>`.
pub fn title(text: &str, html: bool) -> Option<String> {
    if html {
        let lower = text.to_ascii_lowercase();
        let start = lower.find("<title")?;
        let open = lower[start..].find('>')? + start + 1;
        let close = lower[open..].find("</title")? + open;
        return one_line(&html_text(&text[open..close]), 200);
    }
    if let Some(t) = meta(text).title {
        return one_line(&t, 200);
    }
    split(text)
        .body
        .lines()
        .find_map(|l| l.strip_prefix("# "))
        .and_then(|t| one_line(t, 200))
}

fn one_line(text: &str, max: usize) -> Option<String> {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!joined.is_empty()).then(|| cut(&joined, max))
}

/// Cuts text to at most `max` characters, at a word, adding "…" when cut.
pub fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut end = text
        .char_indices()
        .nth(max)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    if let Some(space) = text[..end].rfind(char::is_whitespace)
        && space > end / 2
    {
        end = space;
    }
    format!("{}…", text[..end].trim_end())
}

/// The words a notice shows for a comment that answers the page: the body without the leading
/// "Replying to" line, as plain paragraphs.
pub fn comment_words(text: &str, html: bool) -> String {
    let body = if html {
        html_text(text)
    } else {
        split(text).body.to_string()
    };
    let paragraphs: Vec<String> = paragraphs(&body)
        .into_iter()
        .skip_while(|p| p.starts_with("Replying to ") || p.starts_with("# "))
        .map(|p| if html { p } else { plain(&p) })
        .filter(|p| !p.is_empty())
        .collect();
    cut(&paragraphs.join("\n\n"), WORDS)
}

/// The words a notice shows for a page that mentions `target` without answering it: the paragraph that
/// links it and what follows (dropping a paragraph that is only the link); when nothing follows, the
/// two paragraphs before it (SPEC.md §3, step 6).
pub fn mention_words(text: &str, target: &Url, html: bool) -> String {
    let body = if html {
        html_text(text)
    } else {
        split(text).body.to_string()
    };
    let list: Vec<String> = paragraphs(&body)
        .into_iter()
        .filter(|p| !p.starts_with("# "))
        .collect();
    let Some(at) = list.iter().position(|p| links_to(p, target, html)) else {
        return cut(&list.join("\n\n"), WORDS);
    };
    let only_link = strip_link_text(&list[at]).trim().is_empty();
    let from = if only_link { at + 1 } else { at };
    let picked: Vec<String> = if from < list.len() {
        list[from..].to_vec()
    } else {
        list[at.saturating_sub(2)..at].to_vec()
    };
    let picked: Vec<String> = picked
        .into_iter()
        .map(|p| if html { p } else { plain(&p) })
        .filter(|p| !p.is_empty())
        .collect();
    cut(&picked.join("\n\n"), WORDS)
}

/// Markdown as plain text, for emails and notices: the marks for links, emphasis and code are dropped
/// and their words kept.
fn plain(markdown: &str) -> String {
    let mut out = String::new();
    for event in Parser::new(markdown) {
        match event {
            Event::Text(t) | Event::Code(t) => out.push_str(&t),
            Event::SoftBreak => out.push(' '),
            Event::HardBreak
            | Event::End(TagEnd::Item | TagEnd::Heading(_) | TagEnd::CodeBlock) => out.push('\n'),
            _ => {}
        }
    }
    out.trim().to_string()
}

fn strip_link_text(paragraph: &str) -> String {
    let mut out = String::new();
    for event in Parser::new(paragraph) {
        if let Event::Text(t) = event
            && !t.starts_with("http://")
            && !t.starts_with("https://")
        {
            out.push_str(&t);
        }
    }
    out
}

fn paragraphs(body: &str) -> Vec<String> {
    body.replace("\r\n", "\n")
        .split("\n\n")
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Rough text of an HTML page: tags dropped, entities for `&<>"'` decoded, block ends as blank lines.
pub fn html_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let start = lower
        .find("<body")
        .and_then(|b| lower[b..].find('>').map(|e| b + e + 1))
        .unwrap_or(0);
    let mut out = String::new();
    let mut in_tag = false;
    let mut tag = String::new();
    let mut skip = false;
    for c in html[start..].chars() {
        if in_tag {
            if c == '>' {
                in_tag = false;
                let name = tag
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(name.as_str(), "script" | "style") {
                    skip = !tag.starts_with('/');
                }
                if matches!(
                    name.as_str(),
                    "p" | "div" | "br" | "li" | "h1" | "h2" | "h3" | "blockquote" | "article"
                ) {
                    out.push_str("\n\n");
                }
                tag.clear();
            } else {
                tag.push(c);
            }
        } else if c == '<' {
            in_tag = true;
        } else if !skip {
            out.push(c);
        }
    }
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

/// The addresses a page links: Markdown links and autolinks in the body, plus `inReplyTo`, resolved
/// against the page's own address, without fragments, `http(s)` only, each once.
pub fn links(text: &str, base: &Url, html: bool) -> Vec<Url> {
    let mut found: Vec<Url> = Vec::new();
    let mut push = |raw: &str| {
        if let Ok(mut u) = base.join(raw.trim()) {
            u.set_fragment(None);
            if matches!(u.scheme(), "http" | "https") && !found.contains(&u) {
                found.push(u);
            }
        }
    };
    if let Some(reply) = meta(text).in_reply_to {
        push(&reply);
    }
    if html {
        let lower = text.to_ascii_lowercase();
        let mut from = 0;
        while let Some(at) = lower[from..].find("href=") {
            let start = from + at + 5;
            let rest = &text[start..];
            let value = match rest.chars().next() {
                Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or(""),
                _ => rest
                    .split(|c: char| c.is_whitespace() || c == '>')
                    .next()
                    .unwrap_or(""),
            };
            push(&value.replace("&amp;", "&"));
            from = start;
        }
    } else {
        for event in Parser::new(split(text).body) {
            match event {
                Event::Start(Tag::Link { dest_url, .. }) => push(&dest_url),
                // A bare address in the text counts as a link too, as most Markdown viewers show it.
                Event::Text(t) => bare_addresses(&t).into_iter().for_each(&mut push),
                _ => {}
            }
        }
    }
    found
}

/// The `http://` and `https://` addresses written out in plain text, without the punctuation that
/// usually follows one in a sentence.
fn bare_addresses(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find("http") {
        let start = from + at;
        let rest = &text[start..];
        if !(rest.starts_with("http://") || rest.starts_with("https://")) {
            from = start + 4;
            continue;
        }
        let end = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`' | '(' | ')' | '[' | ']')
            })
            .unwrap_or(rest.len());
        let address = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '*', '_']);
        if address.len() > "https://".len() {
            found.push(address);
        }
        from = start + end.max(4);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const POST: &str = "---\ntitle: \"Webmentions are live\"\nnotifier: https://ann.example/notifier\n---\n\nHello.\n";

    #[test]
    fn bare_addresses_in_text_count_as_links_without_trailing_punctuation() {
        let base = Url::parse("https://ben.example/links.md").expect("url");
        let text = "Read https://ann.example/a.md, then (see https://ann.example/b.md). Not `https://code.example/x`.";
        let found: Vec<String> = links(text, &base, false)
            .iter()
            .map(|u| u.to_string())
            .collect();
        assert_eq!(
            found,
            ["https://ann.example/a.md", "https://ann.example/b.md"]
        );
    }

    #[test]
    fn front_matter_scalars_quoted_and_plain_are_read() {
        let page = "\u{feff}---\r\ntitle: 'It''s here'\r\nauthor: Ben Lee # a comment\r\ninReplyTo: \"https://ann.example/a.md\"\r\npubDate: Tue, 15 Dec 2026 14:05:00 GMT\r\nreaction: \"👍\"\r\n---\r\nBody";
        let m = meta(page);
        assert_eq!(m.title.as_deref(), Some("It's here"));
        assert_eq!(m.author.as_deref(), Some("Ben Lee"));
        assert_eq!(m.in_reply_to.as_deref(), Some("https://ann.example/a.md"));
        assert_eq!(m.pub_date.as_deref(), Some("Tue, 15 Dec 2026 14:05:00 GMT"));
        assert_eq!(m.reaction.as_deref(), Some("👍"));
        assert_eq!(split(page).body, "Body");
    }

    #[test]
    fn a_reaction_is_one_emoji_and_nothing_else() {
        assert!(is_reaction("👍"));
        assert!(is_reaction("❤️"));
        assert!(!is_reaction("ok"));
        assert!(!is_reaction("👍 yes"));
        assert!(!is_reaction(""));
        assert_eq!(meta("---\nreaction: yes\n---\n").reaction, None);
    }

    #[test]
    fn comments_are_read_as_a_block_or_a_flow_list() {
        let block = "---\ncomments:\n  - \"https://b.example/1.md\"\n  - https://c.example/2.md\ntitle: x\n---\n";
        assert_eq!(
            meta(block).comments,
            ["https://b.example/1.md", "https://c.example/2.md"]
        );
        let flow = "---\ncomments: [\"https://b.example/1.md\", 'https://c.example/2.md']\n---\n";
        assert_eq!(
            meta(flow).comments,
            ["https://b.example/1.md", "https://c.example/2.md"]
        );
        assert!(meta("---\ncomments: []\n---\n").comments.is_empty());
    }

    #[test]
    fn approving_adds_to_comments_and_leaves_the_rest_of_the_page_alone() {
        let once = edit_comments(POST, "https://ben.example/re.md", true).expect("changed");
        assert_eq!(
            once,
            "---\ntitle: \"Webmentions are live\"\nnotifier: https://ann.example/notifier\ncomments:\n  - \"https://ben.example/re.md\"\n---\n\nHello.\n"
        );
        assert_eq!(
            edit_comments(&once, "https://ben.example/re.md", true),
            None,
            "twice changes nothing"
        );
        let twice = edit_comments(&once, "https://cat.example/c.md", true).expect("changed");
        assert_eq!(
            meta(&twice).comments,
            ["https://ben.example/re.md", "https://cat.example/c.md"]
        );
        assert!(twice.ends_with("---\n\nHello.\n"));
        let removed = edit_comments(&twice, "https://ben.example/re.md", false).expect("changed");
        assert_eq!(meta(&removed).comments, ["https://cat.example/c.md"]);
        assert_eq!(
            meta(&removed).title.as_deref(),
            Some("Webmentions are live")
        );
    }

    #[test]
    fn a_page_without_front_matter_gets_some_and_crlf_and_bom_are_kept() {
        let bare =
            edit_comments("# Hi\n\nText\n", "https://b.example/x.md", true).expect("changed");
        assert_eq!(
            bare,
            "---\ncomments:\n  - \"https://b.example/x.md\"\n---\n# Hi\n\nText\n"
        );
        let windows =
            "\u{feff}---\r\ntitle: A\r\ncomments: [\"https://b.example/x.md\"]\r\n---\r\nBody\r\n";
        let edited = edit_comments(windows, "https://c.example/y.md", true).expect("changed");
        assert_eq!(
            edited,
            "\u{feff}---\r\ntitle: A\r\ncomments:\r\n  - \"https://b.example/x.md\"\r\n  - \"https://c.example/y.md\"\r\n---\r\nBody\r\n"
        );
    }

    #[test]
    fn approving_doesnt_change_what_the_page_counts_as() {
        let approved = edit_comments(POST, "https://ben.example/re.md", true).expect("changed");
        assert_eq!(without_comments(&approved), without_comments(POST));
        let listy = "---\ntitle: A\n---\n\n  - indented item\n";
        assert!(without_comments(listy).contains("  - indented item"));
        assert_ne!(
            without_comments(POST),
            without_comments("---\ntitle: \"Other\"\n---\n\nHello.\n")
        );
    }

    #[test]
    fn a_link_counts_in_markdown_text_and_in_escaped_html() {
        let target = Url::parse("https://ann.example/a.md?x=1&y=2").expect("url");
        assert!(links_to(
            "Replying to [A](https://ann.example/a.md?x=1&y=2)",
            &target,
            false
        ));
        assert!(links_to(
            "<a href=\"https://ann.example/a.md?x=1&amp;y=2\">A</a>",
            &target,
            true
        ));
        assert!(!links_to("https://ann.example/a.md", &target, false));
        let folder = Url::parse("https://ann.example/blog/").expect("url");
        assert!(links_to("see <https://ann.example/blog>", &folder, false));
    }

    #[test]
    fn comment_words_drop_the_replying_to_line() {
        let page = "---\ninReplyTo: \"https://ann.example/a.md\"\n---\n\nReplying to [A](https://ann.example/a.md)\n\nMe too!\n";
        assert_eq!(comment_words(page, false), "Me too!");
        let marked = "Replying to [A](https://ann.example/a.md)\n\nI **really** liked [this part](https://ann.example/a.md#two) and `code`.\n\n- one\n- two\n";
        assert_eq!(
            comment_words(marked, false),
            "I really liked this part and code.\n\none\ntwo"
        );
    }

    #[test]
    fn a_mention_shows_the_words_after_its_link_or_before_it_when_nothing_follows() {
        let target = Url::parse("https://ann.example/a.md").expect("url");
        let after = "# Post\n\nIntro.\n\n<https://ann.example/a.md>\n\nMe too!\n";
        assert_eq!(mention_words(after, &target, false), "Me too!");
        let before = "First thought.\n\nSecond thought.\n\n<https://ann.example/a.md>";
        assert_eq!(
            mention_words(before, &target, false),
            "First thought.\n\nSecond thought."
        );
        let long = format!("{} [it](https://ann.example/a.md)", "word ".repeat(400));
        let words = mention_words(&long, &target, false);
        assert!(words.ends_with('…') && words.chars().count() <= WORDS + 1);
    }

    #[test]
    fn links_come_from_the_body_and_in_reply_to_resolved_against_the_page() {
        let base = Url::parse("https://ben.example/notes/re.md").expect("url");
        let page = "---\ninReplyTo: \"https://ann.example/a.md\"\n---\nSee [b](../b.md#top), <https://cat.example/c.md> and [mail](mailto:x@y.z).\n";
        let found: Vec<String> = links(page, &base, false)
            .iter()
            .map(Url::to_string)
            .collect();
        assert_eq!(
            found,
            [
                "https://ann.example/a.md",
                "https://ben.example/b.md",
                "https://cat.example/c.md"
            ]
        );
        let html =
            "<p><a href=\"https://ann.example/a.md?x=1&amp;y=2\">a</a> <a href='/local'>l</a></p>";
        let found: Vec<String> = links(html, &base, true)
            .iter()
            .map(Url::to_string)
            .collect();
        assert_eq!(
            found,
            [
                "https://ann.example/a.md?x=1&y=2",
                "https://ben.example/local"
            ]
        );
    }

    #[test]
    fn titles_come_from_front_matter_then_heading_then_html() {
        assert_eq!(title(POST, false).as_deref(), Some("Webmentions are live"));
        assert_eq!(
            title("# A  heading\n\ntext", false).as_deref(),
            Some("A heading")
        );
        assert_eq!(
            title("<html><title>Page &amp; more</title></html>", true).as_deref(),
            Some("Page & more")
        );
    }
}
