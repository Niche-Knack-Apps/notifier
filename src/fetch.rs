//! Reading other sites' pages and posting notices to them, without ever reaching private or loopback
//! addresses (SPEC.md §4.3), and finding a page's notifier (§4.1).

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT, CONTENT_TYPE, LINK};
use reqwest::redirect;
use url::Url;

use crate::page;

/// The most of a page this program reads.
pub const MAX_BYTES: usize = 512 * 1024;
const MAX_REDIRECTS: usize = 5;
const USER_AGENT: &str = concat!(
    "notifier/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/Niche-Knack-Apps/notifier)"
);

/// A page as read.
#[derive(Debug)]
pub struct Fetched {
    /// Where it ended up, after redirects.
    pub url: Url,
    pub status: u16,
    pub content_type: Option<String>,
    /// Every `Link` header value.
    pub links: Vec<String>,
    /// At most [`MAX_BYTES`], decoded as UTF-8 (lossy).
    pub text: String,
}

impl Fetched {
    pub fn is_html(&self) -> bool {
        page::is_html(self.content_type.as_deref(), &self.url)
    }

    pub fn gone(&self) -> bool {
        matches!(self.status, 404 | 410)
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// An HTTP client that refuses private addresses unless told otherwise (for tests on one machine).
#[derive(Clone)]
pub struct Fetcher {
    client: reqwest::Client,
    allow_private: bool,
}

impl Fetcher {
    pub fn new(allow_private: bool) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .dns_resolver(Guard { allow_private })
            .redirect(redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= MAX_REDIRECTS {
                    return attempt.error("too many redirects");
                }
                let url = attempt.url();
                if !matches!(url.scheme(), "http" | "https") {
                    return attempt.stop();
                }
                if !allow_private && !host_allowed(url) {
                    return attempt.error("redirected to a private address");
                }
                attempt.follow()
            }))
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            client,
            allow_private,
        })
    }

    /// Reads a page, preferring Markdown.
    pub async fn get(&self, url: &Url) -> anyhow::Result<Fetched> {
        self.check(url)?;
        let mut response = self
            .client
            .get(url.clone())
            .header(
                ACCEPT,
                "text/markdown, text/plain;q=0.9, text/html;q=0.8, */*;q=0.5",
            )
            .send()
            .await?;
        let final_url = response.url().clone();
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let links = response
            .headers()
            .get_all(LINK)
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            let room = MAX_BYTES - body.len();
            if chunk.len() >= room {
                body.extend_from_slice(&chunk[..room]);
                break;
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Fetched {
            url: final_url,
            status,
            content_type,
            links,
            text: String::from_utf8_lossy(&body).into_owned(),
        })
    }

    /// Sends one Webmention. Returns the status the notifier answered.
    pub async fn notify(&self, endpoint: &Url, source: &Url, target: &Url) -> anyhow::Result<u16> {
        self.check(endpoint)?;
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("source", source.as_str())
            .append_pair("target", target.as_str())
            .finish();
        let response = self
            .client
            .post(endpoint.clone())
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await?;
        Ok(response.status().as_u16())
    }

    /// Reads a page only to find where its notices go.
    pub async fn notifier_of(&self, page: &Url) -> Option<Url> {
        let fetched = self.get(page).await.ok()?;
        fetched.ok().then(|| endpoint(&fetched)).flatten()
    }

    fn check(&self, url: &Url) -> anyhow::Result<()> {
        if !matches!(url.scheme(), "http" | "https") {
            anyhow::bail!("only http and https addresses are read");
        }
        if !self.allow_private && !host_allowed(url) {
            anyhow::bail!("private addresses are never read");
        }
        Ok(())
    }
}

/// An address written as an IP must be a public one; names are checked when they are looked up.
fn host_allowed(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => is_public(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => is_public(IpAddr::V6(ip)),
        Some(url::Host::Domain(name)) => {
            !name.eq_ignore_ascii_case("localhost") && !name.ends_with(".localhost")
        }
        None => false,
    }
}

/// Whether an address is on the public internet.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || a == 0
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (18..20).contains(&b))
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || (first == 0x2001 && v6.segments()[1] == 0x0db8))
        }
    }
}

struct Guard {
    allow_private: bool,
}

impl Resolve for Guard {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let allow = self.allow_private;
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|a| allow || is_public(a.ip()))
                .collect();
            if found.is_empty() {
                return Err(format!("{host} has no public address").into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

/// Where a page's notices go (SPEC.md §4.1): the `Link` header, then `notifier` or `webmention` in
/// Markdown front matter, then an HTML `<link>` or `<a>` with `rel="webmention"`.
pub fn endpoint(page: &Fetched) -> Option<Url> {
    let from_header = page
        .links
        .iter()
        .find_map(|value| link_header_webmention(value));
    if let Some(raw) = from_header {
        return page.url.join(&raw).ok();
    }
    if !page.is_html() {
        let meta = page::meta(&page.text);
        if let Some(raw) = meta.notifier.or(meta.webmention) {
            return page.url.join(&raw).ok();
        }
        return None;
    }
    html_webmention(&page.text).and_then(|raw| page.url.join(&raw).ok())
}

/// The first `rel="webmention"` target in one `Link` header value.
fn link_header_webmention(value: &str) -> Option<String> {
    for part in split_link_values(value) {
        let Some(rest) = part.trim().strip_prefix('<') else {
            continue;
        };
        let Some(close) = rest.find('>') else {
            continue;
        };
        let (target, params) = (&rest[..close], &rest[close + 1..]);
        let is_webmention = params.split(';').any(|param| {
            param.split_once('=').is_some_and(|(key, val)| {
                key.trim().eq_ignore_ascii_case("rel")
                    && val
                        .trim()
                        .trim_matches('"')
                        .split_whitespace()
                        .any(|r| r.eq_ignore_ascii_case("webmention"))
            })
        });
        if is_webmention {
            return Some(target.to_string());
        }
    }
    None
}

/// Splits a `Link` header at the commas between link values (not those inside `<...>` or quotes).
fn split_link_values(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut start, mut angle, mut quote) = (0, false, false);
    for (i, c) in value.char_indices() {
        match c {
            '<' if !quote => angle = true,
            '>' if !quote => angle = false,
            '"' if !angle => quote = !quote,
            ',' if !angle && !quote => {
                parts.push(&value[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&value[start..]);
    parts
}

/// The first `<link>` or `<a>` with `rel` containing `webmention`, in an HTML page.
fn html_webmention(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let mut from = 0;
    while let Some(at) = lower[from..].find('<') {
        let start = from + at;
        let end = lower[start..].find('>').map(|e| start + e)?;
        let tag = &html[start + 1..end];
        let tag_lower = &lower[start + 1..end];
        from = end;
        if !(tag_lower.starts_with("link ") || tag_lower.starts_with("a ")) {
            continue;
        }
        let rel = attribute(tag, tag_lower, "rel").unwrap_or_default();
        if rel
            .split_whitespace()
            .any(|r| r.eq_ignore_ascii_case("webmention"))
            && let Some(href) = attribute(tag, tag_lower, "href")
        {
            return Some(href.replace("&amp;", "&"));
        }
    }
    None
}

fn attribute(tag: &str, tag_lower: &str, name: &str) -> Option<String> {
    let mut from = 0;
    while let Some(at) = tag_lower[from..].find(name) {
        let start = from + at;
        from = start + name.len();
        let before_ok = start == 0 || tag_lower.as_bytes()[start - 1].is_ascii_whitespace();
        let rest = tag[from..].trim_start();
        if !before_ok || !rest.starts_with('=') {
            continue;
        }
        let value = rest[1..].trim_start();
        return Some(match value.chars().next() {
            Some(q @ ('"' | '\'')) => value[1..].split(q).next().unwrap_or("").to_string(),
            _ => value
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or("")
                .to_string(),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(url: &str, content_type: &str, links: &[&str], text: &str) -> Fetched {
        Fetched {
            url: Url::parse(url).expect("url"),
            status: 200,
            content_type: Some(content_type.into()),
            links: links.iter().map(|l| l.to_string()).collect(),
            text: text.into(),
        }
    }

    #[test]
    fn the_link_header_comes_first_and_may_be_relative() {
        let p = page(
            "https://ann.example/a.md",
            "text/markdown",
            &["<https://ann.example/feed.xml>; rel=\"alternate\", </notifier>; rel=\"webmention\""],
            "---\nnotifier: https://elsewhere.example/n\n---\n",
        );
        assert_eq!(
            endpoint(&p).expect("found").as_str(),
            "https://ann.example/notifier"
        );
        let p = page(
            "https://ann.example/a.md",
            "text/markdown",
            &["<https://x.example/wm>; rel=webmention"],
            "",
        );
        assert_eq!(
            endpoint(&p).expect("found").as_str(),
            "https://x.example/wm"
        );
    }

    #[test]
    fn markdown_front_matter_names_the_notifier_when_no_header_does() {
        let p = page(
            "https://ann.example/a.md",
            "text/markdown",
            &[],
            "---\nnotifier: \"/notifier\"\n---\nHi",
        );
        assert_eq!(
            endpoint(&p).expect("found").as_str(),
            "https://ann.example/notifier"
        );
        let p = page(
            "https://ann.example/a.md",
            "text/markdown",
            &[],
            "---\nwebmention: https://i.example/wm\n---\n",
        );
        assert_eq!(
            endpoint(&p).expect("found").as_str(),
            "https://i.example/wm"
        );
        let p = page("https://ann.example/a.md", "text/markdown", &[], "Hi");
        assert_eq!(endpoint(&p), None);
    }

    #[test]
    fn html_pages_name_it_with_link_or_a() {
        let p = page(
            "https://ann.example/a.html",
            "text/html; charset=utf-8",
            &[],
            "<html><head><LINK href=\"/wm?x=1&amp;y=2\" REL=\"webmention\"></head></html>",
        );
        assert_eq!(
            endpoint(&p).expect("found").as_str(),
            "https://ann.example/wm?x=1&y=2"
        );
    }

    #[test]
    fn private_and_loopback_addresses_are_not_public() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(!is_public(ip.parse().expect("ip")), "{ip}");
        }
        for ip in ["1.1.1.1", "93.184.216.34", "2606:4700::1111"] {
            assert!(is_public(ip.parse().expect("ip")), "{ip}");
        }
        assert!(!host_allowed(
            &Url::parse("http://localhost:8080/").expect("url")
        ));
        assert!(!host_allowed(&Url::parse("http://[::1]/").expect("url")));
    }
}
