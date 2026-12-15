//! The notifier's state, and what happens to a notice: checked, placed under a post, emailed,
//! approved, denied (SPEC.md §4).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use url::Url;

use crate::db::{Notice, Settings, Store, Writes};
use crate::fetch::Fetcher;
use crate::mail::{self, Mail};
use crate::page;
use crate::util::{self, now, token};

/// How a conversation is followed upward, at most (SPEC.md §4.2).
pub const MAX_DEPTH: usize = 8;

/// Start-up options from the command line.
#[derive(Clone, Debug)]
pub struct Options {
    pub data: PathBuf,
    pub listen: SocketAddr,
    /// Read and post to private addresses: only for trying it out on one machine.
    pub allow_private: bool,
    /// How often the pages folder is looked at.
    pub scan_every: Duration,
}

pub struct App {
    pub store: Store,
    pub fetch: Fetcher,
    pub opts: Options,
    /// Notices per sending host in the current hour.
    limits: Mutex<HashMap<String, (i64, u32)>>,
    /// Failed sign-ins per address in the current quarter hour.
    pub sign_ins: Mutex<HashMap<String, (i64, u32)>>,
    /// Wakes the checker when a notice arrives.
    pub incoming: Notify,
    /// Wakes the sender when asked to send now.
    pub outgoing: Notify,
}

/// Where a notice's target sits in this writer's conversations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// Approving adds the source to this post's `comments`.
    Post(Url),
    /// The target is the writer's comment under someone else's post: tell them, nothing to approve.
    Answer,
    /// Not this writer's page or conversation.
    NotOurs,
}

/// What became of one queued notice.
pub enum Checked {
    Done,
    /// Try again later.
    Retry,
}

impl App {
    pub fn open(opts: Options) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&opts.data)?;
        restrict(&opts.data, 0o700);
        let db = opts.data.join("notifier.db");
        let store = Store::open(&db)?;
        restrict(&db, 0o600);
        let mut settings = store.settings()?;
        if settings.key.is_empty() {
            settings.key = token(24);
        }
        if settings.password.is_none() && settings.setup_code.is_none() {
            settings.setup_code = Some(util::setup_code());
        }
        store.save_settings(&settings)?;
        let app = Arc::new(Self {
            store,
            fetch: Fetcher::new(opts.allow_private)?,
            opts,
            limits: Mutex::new(HashMap::new()),
            sign_ins: Mutex::new(HashMap::new()),
            incoming: Notify::new(),
            outgoing: Notify::new(),
        });
        app.announce_setup()?;
        Ok(app)
    }

    /// While no password is chosen, says how to finish setting up, and keeps the code in a file too.
    pub fn announce_setup(&self) -> anyhow::Result<()> {
        let settings = self.store.settings()?;
        let Some(code) = settings.setup_code.filter(|_| settings.password.is_none()) else {
            let _ = std::fs::remove_file(self.opts.data.join("setup-code.txt"));
            return Ok(());
        };
        let path = self.opts.data.join("setup-code.txt");
        std::fs::write(&path, format!("{code}\n"))?;
        restrict(&path, 0o600);
        crate::log::info(&format!(
            "Finish setting up: open https://<your site>/notifier/setup (or http://{}/notifier/setup on this machine) and enter the setup code {code}",
            self.opts.listen
        ));
        Ok(())
    }

    pub fn settings(&self) -> Settings {
        self.store.settings().unwrap_or_default()
    }

    pub fn site(&self) -> Option<Url> {
        self.settings().site.as_deref().and_then(util::site_address)
    }

    pub fn pages(&self) -> Option<PathBuf> {
        self.settings()
            .pages
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
    }

    /// `https://<site>/notifier`, once the site is set.
    pub fn notifier(&self) -> Option<String> {
        self.site().map(|s| util::notifier_address(&s))
    }

    // Taking notices in.

    /// Takes a Webmention: checks what can be checked at once and queues the rest (SPEC.md §4.3).
    pub fn accept(&self, source: &str, target: &str) -> Result<(), (u16, &'static str)> {
        let Some(site) = self.site() else {
            return Err((503, "This notifier isn't set up yet."));
        };
        if source.len() > 2048 || target.len() > 2048 {
            return Err((400, "Addresses are at most 2048 characters."));
        }
        let (Some(source), Some(target)) = (util::normal(source), util::normal(target)) else {
            return Err((400, "source and target must be http or https addresses."));
        };
        if source == target {
            return Err((400, "source and target must differ."));
        }
        let ours = util::under(&site, &target)
            || self
                .store
                .posts_of(target.as_str())
                .map(|p| !p.is_empty())
                .unwrap_or(false);
        if !ours {
            return Err((
                400,
                "target is not a page of this site or one of its conversations.",
            ));
        }
        let host = source.host_str().unwrap_or("").to_ascii_lowercase();
        if !self.within_limit(&host) {
            return Err((429, "Too many notices from this site. Try again later."));
        }
        match self.store.enqueue(source.as_str(), target.as_str()) {
            Ok(true) => {
                self.incoming.notify_one();
                Ok(())
            }
            Ok(false) => Err((429, "Too many notices are waiting. Try again later.")),
            Err(_) => Err((500, "The notice couldn't be kept.")),
        }
    }

    fn within_limit(&self, host: &str) -> bool {
        let hour = now() / 3600;
        let mut limits = self.limits.lock().expect("limits mutex poisoned");
        limits.retain(|_, (h, _)| *h == hour);
        let total: u32 = limits.values().map(|(_, n)| n).sum();
        let entry = limits.entry(host.to_string()).or_insert((hour, 0));
        if entry.1 >= 30 || total >= 300 {
            return false;
        }
        entry.1 += 1;
        true
    }

    /// Checks queued notices, one at a time, forever.
    pub async fn run_checks(self: Arc<Self>) {
        loop {
            match self.store.next_incoming() {
                Ok(Some((id, source, target, tries))) => {
                    let outcome = self.check(&source, &target).await;
                    let result = match outcome {
                        Checked::Retry if tries < 3 => {
                            self.store.incoming_retry(id, 300 * (tries + 1))
                        }
                        _ => self.store.incoming_done(id),
                    };
                    if let Err(e) = result {
                        crate::log::warn(&format!("Keeping the notice queue failed: {e}"));
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
                Ok(None) => {
                    let _ = tokio::time::timeout(Duration::from_secs(30), self.incoming.notified())
                        .await;
                }
                Err(e) => {
                    crate::log::warn(&format!("Reading the notice queue failed: {e}"));
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            }
        }
    }

    /// Checks one notice: reads the source, and keeps, updates or forgets what it says.
    pub async fn check(&self, source: &str, target: &str) -> Checked {
        let (Some(site), Some(source), Some(target)) =
            (self.site(), util::normal(source), util::normal(target))
        else {
            return Checked::Done;
        };
        let fetched = match self.fetch.get(&source).await {
            Ok(f) => f,
            Err(e) => {
                crate::log::info(&format!("Couldn't read {source}: {e}"));
                return Checked::Retry;
            }
        };
        if fetched.gone() {
            self.forget(&source, &target, true).await;
            return Checked::Done;
        }
        if fetched.status >= 500 {
            return Checked::Retry;
        }
        if !fetched.ok() {
            return Checked::Done;
        }
        let html = fetched.is_html();
        if !page::links_to(&fetched.text, &target, html) {
            self.forget(&source, &target, false).await;
            return Checked::Done;
        }
        let place = self.place(&site, &target).await;
        let post = match &place {
            Place::Post(post) => Some(post.clone()),
            Place::Answer => None,
            Place::NotOurs => return Checked::Done,
        };
        if let Some(post) = &post {
            if self
                .store
                .posts_of(source.as_str())
                .unwrap_or_default()
                .contains(&post.to_string())
            {
                return Checked::Done; // already approved: an edit changes nothing here
            }
            if util::under(&site, &source) {
                self.approve_into(post, &source).await;
                return Checked::Done; // the writer's own page
            }
        }
        if self
            .store
            .is_denied(source.as_str(), target.as_str())
            .unwrap_or(false)
        {
            return Checked::Done;
        }
        let meta = if html {
            page::Meta::default()
        } else {
            page::meta(&fetched.text)
        };
        let answers = meta
            .in_reply_to
            .as_deref()
            .and_then(|r| fetched.url.join(r).ok())
            .map(|mut u| {
                u.set_fragment(None);
                u
            })
            .is_some_and(|u| u == target);
        let kind = match (&post, answers, meta.reaction.is_some()) {
            (None, _, _) => "answer",
            (Some(_), true, true) => "reaction",
            (Some(_), true, false) => "comment",
            (Some(_), false, _) => "mention",
        };
        let words = if kind == "reaction" {
            String::new() // the emoji says it all
        } else if answers {
            page::comment_words(&fetched.text, html)
        } else {
            page::mention_words(&fetched.text, &target, html)
        };
        let notice = Notice {
            id: token(8),
            kind: kind.into(),
            source: source.to_string(),
            target: target.to_string(),
            post: post.map(|p| p.to_string()),
            title: page::title(&fetched.text, html).unwrap_or_default(),
            author: meta
                .author
                .map(|a| page::cut(a.trim(), 120))
                .unwrap_or_default(),
            words,
            reaction: if answers { meta.reaction } else { None },
            published: meta.pub_date.map(|d| page::cut(&d, 64)),
            received: now(),
            token: token(16),
        };
        match self.store.put_notice(notice) {
            Ok((notice, true)) => {
                crate::log::info(&format!(
                    "New {}: {} on {}",
                    notice.kind, notice.source, notice.target
                ));
                self.email_notice(&notice).await;
            }
            Ok((_, false)) => {}
            Err(e) => {
                crate::log::warn(&format!("Keeping a notice failed: {e}"));
                return Checked::Retry;
            }
        }
        Checked::Done
    }

    /// Forgets a source: its waiting notice, and (when it is gone, or no longer links its target) its
    /// place in posts' `comments`.
    async fn forget(&self, source: &Url, target: &Url, gone: bool) {
        if let Ok(Some(notice)) = self.store.notice_for(source.as_str(), target.as_str()) {
            let _ = self.store.delete_notice(&notice.id);
        }
        let posts = self.store.posts_of(source.as_str()).unwrap_or_default();
        for post in posts {
            let Some(post) = util::normal(&post) else {
                continue;
            };
            if !gone {
                let Some(site) = self.site() else { continue };
                if self.place(&site, target).await != Place::Post(post.clone()) {
                    continue;
                }
            }
            self.change_comments(&post, source, false).await;
            crate::log::info(&format!("Took {source} out of {post}"));
        }
    }

    /// Where a target sits: one of the writer's posts, the writer's comment under someone else's post, a
    /// comment approved under one of the writer's posts, or none of these.
    pub async fn place(&self, site: &Url, target: &Url) -> Place {
        if util::under(site, target) {
            let Some((text, html, url)) = self.read(target).await else {
                return Place::NotOurs;
            };
            let reply = if html {
                None
            } else {
                page::meta(&text).in_reply_to
            };
            return match reply.and_then(|r| url.join(&r).ok()) {
                None => Place::Post(target.clone()),
                Some(parent) => match self.top_of(&parent).await {
                    Some(top) if util::under(site, &top) => Place::Post(top),
                    _ => Place::Answer,
                },
            };
        }
        match self.store.posts_of(target.as_str()) {
            Ok(posts) if !posts.is_empty() => posts
                .first()
                .and_then(|p| util::normal(p))
                .map(Place::Post)
                .unwrap_or(Place::NotOurs),
            _ => Place::NotOurs,
        }
    }

    /// The post at the top of a conversation: follows `inReplyTo` upward from a page.
    pub async fn top_of(&self, start: &Url) -> Option<Url> {
        let mut current = start.clone();
        current.set_fragment(None);
        for _ in 0..MAX_DEPTH {
            let (text, html, url) = self.read(&current).await?;
            let parent = if html {
                None
            } else {
                page::meta(&text).in_reply_to
            };
            match parent.and_then(|p| url.join(&p).ok()) {
                Some(mut next) => {
                    next.set_fragment(None);
                    if next == current {
                        return None;
                    }
                    current = next;
                }
                None => return Some(current),
            }
        }
        None
    }

    /// A page's text: from the pages folder when it is one of the site's, else from the web.
    pub async fn read(&self, address: &Url) -> Option<(String, bool, Url)> {
        if let (Some(site), Some(pages)) = (self.site(), self.pages())
            && let Some(file) = util::file_for(&site, &pages, address)
            && let Ok(text) = tokio::fs::read_to_string(&file).await
        {
            let html = page::is_html(None, address);
            return Some((text, html, address.clone()));
        }
        let fetched = self.fetch.get(address).await.ok()?;
        if !fetched.ok() {
            return None;
        }
        let html = fetched.is_html();
        Some((fetched.text, html, fetched.url))
    }

    async fn email_notice(&self, notice: &Notice) {
        let settings = self.settings();
        let (Some(to), Some(notifier), Some(site)) =
            (settings.email.clone(), self.notifier(), self.site())
        else {
            return;
        };
        if settings.mail == Mail::Off {
            return;
        }
        let email = mail::notice_email(&to, notice, &notifier);
        if let Err(e) = mail::send(
            &settings.mail,
            site.host_str().unwrap_or("localhost"),
            &email,
        )
        .await
        {
            crate::log::warn(&format!(
                "Emailing the notice about {} failed: {e}",
                notice.source
            ));
        }
    }

    // Decisions.

    /// Approves a notice: its source joins the post's `comments`. An answer is only dismissed.
    pub async fn approve(&self, notice: &Notice) -> anyhow::Result<()> {
        if let Some(post) = notice.post.as_deref().and_then(util::normal) {
            let source =
                util::normal(&notice.source).ok_or_else(|| anyhow::anyhow!("bad source"))?;
            self.approve_into(&post, &source).await;
        }
        self.store.delete_notice(&notice.id)?;
        Ok(())
    }

    async fn approve_into(&self, post: &Url, comment: &Url) {
        self.change_comments(post, comment, true).await;
        crate::log::info(&format!("Approved {comment} under {post}"));
    }

    /// Denies a notice: it is forgotten, and only a hash is kept so it isn't emailed again.
    pub fn deny(&self, notice: &Notice) -> anyhow::Result<()> {
        self.store.deny(&notice.source, &notice.target)?;
        self.store.delete_notice(&notice.id)?;
        Ok(())
    }

    pub fn dismiss(&self, notice: &Notice) -> anyhow::Result<()> {
        self.store.delete_notice(&notice.id)?;
        Ok(())
    }

    /// Records a change to a post's `comments`, and writes it into the post's file when the notifier
    /// writes them.
    pub(crate) async fn change_comments(&self, post: &Url, comment: &Url, add: bool) {
        match self
            .store
            .change_member(post.as_str(), comment.as_str(), add)
        {
            Ok(_) => {}
            Err(e) => {
                crate::log::warn(&format!("Recording the change to {post} failed: {e}"));
                return;
            }
        }
        if self.settings().writes != Writes::Server {
            return;
        }
        if let Err(e) = self.write_comments(post, comment, add) {
            crate::log::warn(&format!("Writing the comments of {post} failed: {e}"));
        }
    }

    fn write_comments(&self, post: &Url, comment: &Url, add: bool) -> anyhow::Result<()> {
        let (Some(site), Some(pages)) = (self.site(), self.pages()) else {
            anyhow::bail!("the site or its pages folder isn't set");
        };
        let file = util::file_for(&site, &pages, post)
            .ok_or_else(|| anyhow::anyhow!("{post} isn't a page of the site"))?;
        let text = std::fs::read_to_string(&file)?;
        let Some(edited) = page::edit_comments(&text, comment.as_str(), add) else {
            return Ok(());
        };
        replace_file(&file, &edited)
    }
}

/// Writes a file in place of another, keeping its permissions; a reader never sees half of it.
fn replace_file(file: &Path, text: &str) -> anyhow::Result<()> {
    let dir = file.parent().ok_or_else(|| anyhow::anyhow!("no folder"))?;
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("page");
    let temp = dir.join(format!(".{name}.notifier-{}", token(4)));
    std::fs::write(&temp, text)?;
    if let Ok(meta) = std::fs::metadata(file) {
        let _ = std::fs::set_permissions(&temp, meta.permissions());
    }
    if let Err(e) = std::fs::rename(&temp, file) {
        let _ = std::fs::remove_file(&temp);
        return Err(e.into());
    }
    Ok(())
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) {}
