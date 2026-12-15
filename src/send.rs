//! Sending notices for the site's own pages: whenever a page is added, changed or deleted, every page
//! it links (and the post at the top of its conversation) hears about it (SPEC.md §4.2).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use url::Url;

use crate::app::App;
use crate::page;
use crate::util::{self, sha256};

/// Pages larger than this are skipped.
const MAX_PAGE: u64 = 2 * 1024 * 1024;
const MAX_FILES: usize = 20_000;

/// Looks at the pages folder now and then, and whenever asked to, forever.
pub async fn run(app: Arc<App>) {
    loop {
        if let Err(e) = scan(&app).await {
            crate::log::warn(&format!("Looking at the pages folder failed: {e}"));
        }
        let _ = tokio::time::timeout(app.opts.scan_every, app.outgoing.notified()).await;
    }
}

/// Compares the pages folder with what was seen last, and sends notices for what changed. The very
/// first look only records what is there, so old pages don't all send at once.
pub async fn scan(app: &App) -> anyhow::Result<()> {
    let (Some(site), Some(pages)) = (app.site(), app.pages()) else {
        return Ok(());
    };
    let first = app.store.get("scanned")?.is_none();
    let files = tokio::task::spawn_blocking({
        let pages = pages.clone();
        move || walk(&pages)
    })
    .await?;
    let mut seen = HashSet::new();
    for file in files {
        let Some(key) = file
            .strip_prefix(&pages)
            .ok()
            .and_then(|p| p.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        seen.insert(key.clone());
        let Ok(text) = tokio::fs::read_to_string(&file).await else {
            continue;
        };
        let hash = sha256(page::without_comments(&text).as_bytes());
        let old = app.store.page(&key)?;
        if old.as_ref().is_some_and(|(h, _)| *h == hash) {
            continue;
        }
        let Some(address) = util::address_for(&site, &pages, &file) else {
            continue;
        };
        let html = page::is_html(None, &address);
        let old_links = old.map(|(_, links)| links).unwrap_or_default();
        let links = if first {
            outward(&site, &text, &address, html)
        } else {
            send_page(app, &site, &address, &text, html, &old_links).await
        };
        app.store.set_page(&key, &hash, &links)?;
    }
    for key in app.store.page_paths()? {
        if seen.contains(&key) {
            continue;
        }
        if let Some((_, links)) = app.store.page(&key)?
            && let Some(address) = util::address_for(&site, &pages, &pages.join(&key))
        {
            crate::log::info(&format!(
                "{address} was deleted; telling the pages it linked"
            ));
            // Off the writer's own posts at once; other sites hear from their notifiers.
            for post in app.store.posts_of(address.as_str())? {
                if let Some(post) = util::normal(&post) {
                    app.change_comments(&post, &address, false).await;
                }
            }
            let targets: Vec<Url> = links.iter().filter_map(|t| util::normal(t)).collect();
            let mut told = Vec::new();
            for target in &targets {
                if let Some(endpoint) = send_one(app, &address, target).await {
                    told.push(endpoint);
                }
            }
            for target in &targets {
                tell_top(app, &site, &address, target, &told).await;
            }
        }
        app.store.remove_page(&key)?;
    }
    if first {
        app.store.set("scanned", "1")?;
    }
    Ok(())
}

/// Sends the notices for one page of the site now (the writing app's "send" call).
pub async fn send_now(app: &App, address: &Url) -> anyhow::Result<()> {
    let (Some(site), Some(pages)) = (app.site(), app.pages()) else {
        anyhow::bail!("the site or its pages folder isn't set");
    };
    let file = util::file_for(&site, &pages, address)
        .ok_or_else(|| anyhow::anyhow!("not a page of this site"))?;
    let key = file
        .strip_prefix(&pages)
        .ok()
        .and_then(|p| p.to_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("not in the pages folder"))?;
    let text = tokio::fs::read_to_string(&file).await?;
    let html = page::is_html(None, address);
    let old_links = app.store.page(&key)?.map(|(_, l)| l).unwrap_or_default();
    let links = send_page(app, &site, address, &text, html, &old_links).await;
    let hash = sha256(page::without_comments(&text).as_bytes());
    app.store.set_page(&key, &hash, &links)?;
    Ok(())
}

/// The pages a page links outside its own site.
fn outward(site: &Url, text: &str, address: &Url, html: bool) -> Vec<String> {
    page::links(text, address, html)
        .into_iter()
        .filter(|u| !util::under(site, u))
        .map(|u| u.to_string())
        .collect()
}

/// Sends a page's notices: to every page it links now or linked before (so those it stopped linking
/// can drop it), and to the post at the top of its conversation. Returns what it links now.
async fn send_page(
    app: &App,
    site: &Url,
    source: &Url,
    text: &str,
    html: bool,
    old_links: &[String],
) -> Vec<String> {
    let links = outward(site, text, source, html);
    let mut targets: Vec<String> = links.clone();
    for old in old_links {
        if !targets.contains(old) {
            targets.push(old.clone());
        }
    }
    let mut told: Vec<Url> = Vec::new();
    for target in targets.iter().filter_map(|t| util::normal(t)) {
        if let Some(endpoint) = send_one(app, source, &target).await {
            told.push(endpoint);
        }
    }
    let reply = if html {
        None
    } else {
        page::meta(text).in_reply_to
    };
    if let Some(parent) = reply
        .and_then(|r| source.join(&r).ok())
        .and_then(|u| util::normal(u.as_str()))
    {
        tell_top(app, site, source, &parent, &told).await;
    }
    links
}

/// A comment concerns the post at the top of its conversation too. When that post is the writer's
/// own, a comment of theirs goes under it at once (while the comment exists); else the post's
/// notifier is told, unless it already was.
async fn tell_top(app: &App, site: &Url, source: &Url, parent: &Url, told: &[Url]) {
    let Some(top) = app.top_of(parent).await else {
        return;
    };
    if util::under(site, &top) {
        let listed = app
            .store
            .posts_of(source.as_str())
            .unwrap_or_default()
            .contains(&top.to_string());
        let exists = app.read(source).await.is_some();
        if top != *source && exists && !listed {
            app.change_comments(&top, source, true).await;
            crate::log::info(&format!("Put your own {source} under {top}"));
        }
    } else if top != *parent
        && let Some(endpoint) = app.fetch.notifier_of(&top).await
        && !told.contains(&endpoint)
    {
        post(app, &endpoint, source, parent).await;
    }
}

/// Tells one page's notifier about a source. Returns the notifier, when the page names one.
async fn send_one(app: &App, source: &Url, target: &Url) -> Option<Url> {
    match app.fetch.notifier_of(target).await {
        Some(endpoint) => {
            post(app, &endpoint, source, target).await;
            Some(endpoint)
        }
        None => {
            let _ = app
                .store
                .log_sent(source.as_str(), target.as_str(), "", "no notifier");
            None
        }
    }
}

async fn post(app: &App, endpoint: &Url, source: &Url, target: &Url) {
    let status = match app.fetch.notify(endpoint, source, target).await {
        Ok(code) => code.to_string(),
        Err(e) => format!("failed: {e}"),
    };
    crate::log::info(&format!(
        "Told {endpoint} that {source} links {target}: {status}"
    ));
    let _ = app
        .store
        .log_sent(source.as_str(), target.as_str(), endpoint.as_str(), &status);
}

/// The Markdown and HTML files under a folder, skipping hidden ones.
fn walk(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file()
                && matches!(
                    path.extension()
                        .and_then(|e| e.to_str())
                        .map(str::to_ascii_lowercase)
                        .as_deref(),
                    Some("md" | "markdown" | "html" | "htm")
                )
                && entry
                    .metadata()
                    .map(|m| m.len() <= MAX_PAGE)
                    .unwrap_or(false)
            {
                found.push(path);
                if found.len() >= MAX_FILES {
                    return found;
                }
            }
        }
    }
    found.sort();
    found
}
