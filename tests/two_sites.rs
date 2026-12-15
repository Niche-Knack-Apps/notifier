//! Two sites on this machine, each with its own notifier, commenting on each other: setup in the
//! browser pages, email through a fake mail server, approving, answering, denying and deleting.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use notifier::app::{App, Options};
use notifier::db::Writes;
use notifier::mail::{Mail, Security, Smtp};
use notifier::page;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// A site: its pages folder served over HTTP, with its notifier at /notifier on the same address.
struct Site {
    app: Arc<App>,
    pages: PathBuf,
    address: String,
    _dir: tempfile::TempDir,
}

impl Site {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let pages = dir.path().join("pages");
        std::fs::create_dir_all(&pages).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let address = format!("http://127.0.0.1:{port}/");
        let app = App::open(Options {
            data: dir.path().join("data"),
            listen: listener.local_addr().unwrap(),
            allow_private: true,
            scan_every: Duration::from_secs(3600),
        })
        .unwrap();
        let notifier = format!("http://127.0.0.1:{port}/notifier");
        let folder = pages.clone();
        let router = notifier::web::routes(app.clone())
            .fallback(move |uri: Uri| file(folder.clone(), notifier.clone(), uri))
            .into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, router).await });
        Self {
            app,
            pages,
            address,
            _dir: dir,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.address)
    }

    fn write(&self, path: &str, text: &str) {
        std::fs::write(self.pages.join(path), text).unwrap();
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.pages.join(path)).unwrap()
    }

    async fn scan(&self) {
        notifier::send::scan(&self.app).await.unwrap();
    }

    /// Checks every notice that came in.
    async fn check_incoming(&self) {
        while let Some((id, source, target, _)) = self.app.store.next_incoming().unwrap() {
            self.app.check(&source, &target).await;
            self.app.store.incoming_done(id).unwrap();
        }
    }
}

/// Serves a file of the pages folder the way a web server set up per the settings page would.
async fn file(pages: PathBuf, notifier: String, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    match tokio::fs::read(pages.join(path)).await {
        Ok(bytes) if !path.is_empty() && !path.contains("..") => {
            let mut response = bytes.into_response();
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/markdown; charset=utf-8"),
            );
            headers.insert(
                header::LINK,
                HeaderValue::from_str(&format!("<{notifier}>; rel=\"webmention\"")).unwrap(),
            );
            response
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A mail server that accepts everything and keeps what it was sent.
async fn fake_smtp() -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let inbox = Arc::new(Mutex::new(Vec::new()));
    let kept = inbox.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let kept = kept.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                write.write_all(b"220 fake ESMTP\r\n").await.unwrap();
                let mut data: Option<String> = None;
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(message) = data.as_mut() {
                        if line == "." {
                            kept.lock().unwrap().push(data.take().unwrap());
                            write.write_all(b"250 kept\r\n").await.unwrap();
                        } else {
                            message.push_str(&line);
                            message.push('\n');
                        }
                        continue;
                    }
                    let verb = line.get(..4).unwrap_or("").to_ascii_uppercase();
                    let reply: &[u8] = match verb.as_str() {
                        "EHLO" | "HELO" => b"250 fake\r\n",
                        "DATA" => {
                            data = Some(String::new());
                            b"354 go on\r\n"
                        }
                        "QUIT" => {
                            write.write_all(b"221 bye\r\n").await.unwrap();
                            break;
                        }
                        _ => b"250 ok\r\n",
                    };
                    write.write_all(reply).await.unwrap();
                }
            });
        }
    });
    (port, inbox)
}

/// Undoes quoted-printable line folding and `=3D`, enough to find addresses in a message.
fn unfold(message: &str) -> String {
    message.replace("=\n", "").replace("=3D", "=")
}

fn csrf(html: &str) -> String {
    let start = html.find("name=\"csrf\" value=\"").unwrap() + "name=\"csrf\" value=\"".len();
    html[start..start + html[start..].find('"').unwrap()].to_string()
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

fn comments(text: &str) -> Vec<String> {
    page::meta(text).comments
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_sites_comment_on_each_other() {
    notifier::init_tls();
    let (smtp_port, inbox) = fake_smtp().await;
    let ann = Site::start().await;
    let ben = Site::start().await;
    let client = http();
    let ann_notifier = ann.url("notifier");

    // Ann sets up her notifier in the browser: the setup code, then a password.
    let code = ann
        .app
        .settings()
        .setup_code
        .expect("a setup code at first start");
    let setup = client
        .get(format!("{ann_notifier}/setup"))
        .send()
        .await
        .unwrap();
    assert_eq!(setup.status(), 200);
    let wrong = client
        .post(format!("{ann_notifier}/setup"))
        .form(&[
            ("code", "AAAA-BBBB-CCCC"),
            ("site", &ann.address),
            ("password", "a long password"),
            ("again", "a long password"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 403);
    let done = client
        .post(format!("{ann_notifier}/setup"))
        .form(&[
            ("code", code.to_lowercase().replace('-', " ").as_str()),
            ("site", &ann.address),
            ("password", "a long password"),
            ("again", "a long password"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(done.status(), 303);
    let cookie = done.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    assert!(ann.app.settings().password.is_some() && ann.app.settings().setup_code.is_none());

    // Her settings: the pages folder, and email through her mail server.
    let page = client
        .get(format!("{ann_notifier}/settings"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(page.status(), 200);
    let token = csrf(&page.text().await.unwrap());
    let forged = client
        .post(format!("{ann_notifier}/settings"))
        .header(header::COOKIE, &cookie)
        .form(&[
            ("csrf", "wrong"),
            ("section", "site"),
            ("site", &ann.address),
            ("pages", "/"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), 403);
    let saved = client
        .post(format!("{ann_notifier}/settings"))
        .header(header::COOKIE, &cookie)
        .form(&[
            ("csrf", token.as_str()),
            ("section", "site"),
            ("site", &ann.address),
            ("pages", ann.pages.to_str().unwrap()),
            ("writes", "server"),
        ])
        .send()
        .await
        .unwrap();
    assert!(saved.text().await.unwrap().contains("Saved."));
    let port = smtp_port.to_string();
    let saved = client
        .post(format!("{ann_notifier}/settings"))
        .header(header::COOKIE, &cookie)
        .form(&[
            ("csrf", token.as_str()),
            ("section", "email"),
            ("email", "ann@ann.test"),
            ("how", "smtp"),
            ("smtp_host", "127.0.0.1"),
            ("smtp_port", port.as_str()),
            ("smtp_security", "plain"),
            ("test", "1"),
        ])
        .send()
        .await
        .unwrap();
    assert!(
        saved
            .text()
            .await
            .unwrap()
            .contains("sent a test email to ann@ann.test")
    );
    assert_eq!(inbox.lock().unwrap().len(), 1);
    assert_eq!(ann.app.settings().pages.as_deref(), ann.pages.to_str());

    // Ben's notifier is set up the quick way.
    let mut settings = ben.app.settings();
    settings.site = Some(ben.address.clone());
    settings.pages = Some(ben.pages.to_string_lossy().into_owned());
    settings.writes = Writes::Server;
    settings.email = Some("ben@ben.test".into());
    settings.mail = Mail::Smtp(Smtp {
        host: "127.0.0.1".into(),
        port: smtp_port,
        security: Security::Plain,
        ..Smtp::default()
    });
    ben.app.store.save_settings(&settings).unwrap();

    // Both sites have pages already; the first look only records them.
    ann.write(
        "post.md",
        "---\ntitle: \"Ann's post\"\nauthor: Ann\n---\n\nHello from Ann.\n",
    );
    ben.write("about.md", "# About Ben\n");
    ann.scan().await;
    ben.scan().await;
    assert!(ann.app.store.recent_sent(10).unwrap().is_empty());

    // Ben comments on Ann's post.
    let post = ann.url("post.md");
    let comment = ben.url("re-ann.md");
    ben.write(
        "re-ann.md",
        &format!(
            "---\ntitle: \"Re: Ann's post\"\nauthor: Ben\ninReplyTo: {post}\nnotifier: {}\npubDate: 2026-12-15T10:00:00Z\n---\n\nReplying to [Ann's post]({post})\n\nNice post, Ann.\n",
            ben.url("notifier")
        ),
    );
    ben.scan().await;
    let sent = ben.app.store.recent_sent(10).unwrap();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        (sent[0].target.as_str(), sent[0].status.as_str()),
        (post.as_str(), "202")
    );

    // Ann's notifier checks it, keeps it for her decision and emails her.
    ann.check_incoming().await;
    let pending = ann.app.store.pending().unwrap();
    assert_eq!(pending.len(), 1);
    let notice = pending[0].clone();
    assert_eq!(
        (notice.kind.as_str(), notice.post.as_deref()),
        ("comment", Some(post.as_str()))
    );
    assert_eq!(
        (notice.author.as_str(), notice.words.as_str()),
        ("Ben", "Nice post, Ann.")
    );
    let email = unfold(&inbox.lock().unwrap()[1]);
    assert!(email.contains("To: ann@ann.test"), "{email}");
    let decide = format!("{ann_notifier}/decide/{}", notice.token);
    assert!(
        email.contains(&format!("{decide}?choice=approve")),
        "{email}"
    );
    assert!(
        comments(&ann.read("post.md")).is_empty(),
        "nothing shows before she approves"
    );

    // The writing app sees it too, with the key, and only with the key.
    let key = ann.app.settings().key;
    let unauthorized = client
        .get(format!("{ann_notifier}/api/notices"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);
    let listed: serde_json::Value = client
        .get(format!("{ann_notifier}/api/notices"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed["notices"][0]["id"], notice.id.as_str());
    assert_eq!(listed["notices"][0]["source"], comment.as_str());

    // Opening the email's link only shows the choice (mail scanners open links); approving is a POST.
    let shown = client
        .get(format!("{decide}?choice=approve"))
        .send()
        .await
        .unwrap();
    assert_eq!(shown.status(), 200);
    assert_eq!(ann.app.store.pending().unwrap().len(), 1);
    let approved = client
        .post(&decide)
        .form(&[("decision", "approve")])
        .send()
        .await
        .unwrap();
    assert!(approved.text().await.unwrap().contains("Approved"));
    assert_eq!(
        comments(&ann.read("post.md")),
        std::slice::from_ref(&comment)
    );
    assert!(ann.read("post.md").contains("Hello from Ann."));
    let feed: serde_json::Value = client
        .get(format!("{ann_notifier}/api/approved?since=0"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(feed["items"][0]["action"], "add");
    assert_eq!(feed["items"][0]["comment"], comment.as_str());
    // Approving changed the post's file, but not the post: nothing is sent again.
    ann.scan().await;
    assert!(ann.app.store.recent_sent(10).unwrap().is_empty());

    // Ann answers Ben. Ben hears about it (nothing to approve: it's his comment under her post), and her
    // answer goes under her own post by itself.
    let answer = ann.url("re-ben.md");
    ann.write(
        "re-ben.md",
        &format!("---\ntitle: \"Re: Re: Ann's post\"\nauthor: Ann\ninReplyTo: {comment}\n---\n\nThanks, Ben!\n"),
    );
    ann.scan().await;
    assert_eq!(
        comments(&ann.read("post.md")),
        [comment.clone(), answer.clone()]
    );
    ben.check_incoming().await;
    let ben_pending = ben.app.store.pending().unwrap();
    assert_eq!(ben_pending.len(), 1);
    assert_eq!(
        (ben_pending[0].kind.as_str(), ben_pending[0].post.as_deref()),
        ("answer", None)
    );
    let ben_email = unfold(inbox.lock().unwrap().last().unwrap());
    assert!(
        ben_email.contains("To: ben@ben.test") && ben_email.contains("Dismiss"),
        "{ben_email}"
    );
    let dismissed = client
        .post(ben.url("notifier/api/decide"))
        .bearer_auth(ben.app.settings().key)
        .json(&serde_json::json!({ "id": ben_pending[0].id, "decision": "dismiss" }))
        .send()
        .await
        .unwrap();
    assert_eq!(dismissed.status(), 200);
    assert!(ben.app.store.pending().unwrap().is_empty());

    // Ben mentions Ann's post in a page of his own. Ann denies it; sending it again changes nothing.
    let mention = ben.url("links.md");
    ben.write(
        "links.md",
        &format!("# Links\n\nGood reading: {post} about hello.\n"),
    );
    ben.scan().await;
    ann.check_incoming().await;
    let pending = ann.app.store.pending().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        (pending[0].kind.as_str(), pending[0].source.as_str()),
        ("mention", mention.as_str())
    );
    let emails = inbox.lock().unwrap().len();
    let denied = client
        .post(format!("{ann_notifier}/api/decide"))
        .bearer_auth(&key)
        .json(&serde_json::json!({ "id": pending[0].id, "decision": "deny" }))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 200);
    ann.app.accept(&mention, &post).unwrap();
    ann.check_incoming().await;
    assert!(ann.app.store.pending().unwrap().is_empty());
    assert_eq!(inbox.lock().unwrap().len(), emails);
    assert_eq!(comments(&ann.read("post.md")).len(), 2);

    // Ben deletes his comment: Ann's post lets it go.
    std::fs::remove_file(ben.pages.join("re-ann.md")).unwrap();
    ben.scan().await;
    ann.check_incoming().await;
    assert_eq!(
        comments(&ann.read("post.md")),
        std::slice::from_ref(&answer)
    );
    let feed: serde_json::Value = client
        .get(format!("{ann_notifier}/api/approved?since=0"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let actions: Vec<_> = feed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["action"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["add", "add", "remove"]);

    // Ann deletes her answer: it comes off her own post at once.
    std::fs::remove_file(ann.pages.join("re-ben.md")).unwrap();
    ann.scan().await;
    assert!(comments(&ann.read("post.md")).is_empty());

    // Notices for pages that aren't Ann's are refused at once.
    let refused = client
        .post(&ann_notifier)
        .form(&[
            ("source", mention.as_str()),
            ("target", "https://elsewhere.example/a.md"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 400);
    assert!(Path::new(&ann.pages).join("post.md").is_file());
}
