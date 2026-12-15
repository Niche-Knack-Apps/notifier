//! Small helpers: escaping, random tokens, time, and mapping between a site's addresses and files.

use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rand::{Rng, RngExt};
use sha2::{Digest, Sha256};
use url::Url;

/// Escapes text for HTML element content and attribute values.
pub fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// `n` random bytes as lowercase hex.
pub fn token(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// A setup code people can type: three groups of four, without look-alike characters.
pub fn setup_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
    let mut rng = rand::rng();
    let groups: Vec<String> = (0..3)
        .map(|_| {
            (0..4)
                .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
                .collect()
        })
        .collect();
    groups.join("-")
}

/// SHA-256 as hex.
pub fn sha256(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// Seconds since the Unix epoch.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `2026-12-15T14:05:09Z`
pub fn rfc3339(seconds: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(seconds)
        .ok()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

/// A site address as the program keeps it: `http(s)`, no query or fragment, ending in `/`.
pub fn site_address(raw: &str) -> Option<Url> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    url.set_query(None);
    url.set_fragment(None);
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Some(url)
}

/// The notifier's own address for a site: `<site origin>/notifier`.
pub fn notifier_address(site: &Url) -> String {
    let mut origin = site.clone();
    origin.set_path("/notifier");
    origin.set_query(None);
    origin.set_fragment(None);
    origin.to_string()
}

/// An address as compared everywhere: parsed, without the fragment.
pub fn normal(raw: &str) -> Option<Url> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

/// Whether an address is a page of the site.
pub fn under(site: &Url, address: &Url) -> bool {
    address.scheme() == site.scheme()
        && address.host_str() == site.host_str()
        && address.port_or_known_default() == site.port_or_known_default()
        && address.path().starts_with(site.path())
}

/// The file in the pages folder that serves an address of the site: the path below the site's own,
/// `index.md` for a folder, and `<path>.md` for an address without an extension. Never leaves the
/// folder.
pub fn file_for(site: &Url, pages: &Path, address: &Url) -> Option<PathBuf> {
    if !under(site, address) {
        return None;
    }
    let rest = &address.path()[site.path().len()..];
    let decoded = percent_decode(rest)?;
    let mut path = pages.to_path_buf();
    for component in Path::new(&decoded).components() {
        match component {
            Component::Normal(part) => path.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if decoded.is_empty() || decoded.ends_with('/') {
        path.push("index.md");
        return Some(path);
    }
    if path.extension().is_none() {
        let with_md = path.with_extension("md");
        if with_md.is_file() {
            return Some(with_md);
        }
        let index = path.join("index.md");
        if index.is_file() {
            return Some(index);
        }
    }
    Some(path)
}

/// The address a file in the pages folder is served at.
pub fn address_for(site: &Url, pages: &Path, file: &Path) -> Option<Url> {
    let relative = file.strip_prefix(pages).ok()?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(percent_encode(part.to_str()?)),
            _ => return None,
        }
    }
    site.join(&parts.join("/")).ok()
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn percent_encode(part: &str) -> String {
    let mut out = String::new();
    for b in part.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_map_to_files_inside_the_pages_folder_and_back() {
        let site = site_address("https://ann.example").expect("site");
        assert_eq!(site.as_str(), "https://ann.example/");
        let pages = Path::new("/srv/site");
        let page = Url::parse("https://ann.example/2026/12/14/a%20b.md").expect("url");
        let file = file_for(&site, pages, &page).expect("file");
        assert_eq!(file, Path::new("/srv/site/2026/12/14/a b.md"));
        assert_eq!(address_for(&site, pages, &file).expect("address"), page);
        let folder = Url::parse("https://ann.example/blog/").expect("url");
        assert_eq!(
            file_for(&site, pages, &folder).expect("file"),
            Path::new("/srv/site/blog/index.md")
        );
        // The URL parser resolves dot segments itself, so this stays in the folder...
        let dots = Url::parse("https://ann.example/%2e%2e/etc/passwd").expect("url");
        assert_eq!(
            file_for(&site, pages, &dots).expect("file"),
            Path::new("/srv/site/etc/passwd")
        );
        // ...and encoded slashes, which it leaves alone, are refused.
        let escape = Url::parse("https://ann.example/a%2f..%2f..%2fetc/passwd").expect("url");
        assert_eq!(file_for(&site, pages, &escape), None);
        let other = Url::parse("https://ben.example/a.md").expect("url");
        assert_eq!(file_for(&site, pages, &other), None);
    }

    #[test]
    fn a_site_in_a_folder_only_owns_its_folder() {
        let site = site_address("https://host.example/ann").expect("site");
        assert_eq!(site.as_str(), "https://host.example/ann/");
        assert!(under(
            &site,
            &Url::parse("https://host.example/ann/a.md").expect("url")
        ));
        assert!(!under(
            &site,
            &Url::parse("https://host.example/bob/a.md").expect("url")
        ));
        assert_eq!(notifier_address(&site), "https://host.example/notifier");
    }

    #[test]
    fn setup_codes_are_three_groups_of_four() {
        let code = setup_code();
        assert_eq!(code.len(), 14);
        assert_eq!(code.matches('-').count(), 2);
    }
}
