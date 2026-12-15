//! The notifier's web side: the Webmention endpoint, the owner's pages (setup, sign-in, settings,
//! notices, decisions from email) and the API for writing apps (SPEC.md §5-6).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, Form, Json, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;
use url::Url;

use crate::app::App;
use crate::db::{Notice, Writes};
use crate::mail::{self, Mail, PROVIDERS, Security, Smtp};
use crate::service;
use crate::util::{self, esc, now};

type Shared = State<Arc<App>>;
type Fields = Form<HashMap<String, String>>;

/// The notifier's routes, answering 404 to everything else.
pub fn router(app: Arc<App>) -> Router {
    routes(app).fallback(not_found)
}

/// The notifier's routes alone, for serving next to something else (as the tests do with a site).
pub fn routes(app: Arc<App>) -> Router {
    Router::new()
        .route("/notifier", get(home).post(webmention))
        .route("/notifier/", get(home).post(webmention))
        .route("/notifier/style.css", get(style))
        .route("/notifier/setup", get(setup_page).post(setup_submit))
        .route("/notifier/login", get(login_page).post(login_submit))
        .route("/notifier/logout", post(logout))
        .route(
            "/notifier/settings",
            get(settings_page).post(settings_submit),
        )
        .route("/notifier/notices", get(notices_page).post(notices_submit))
        .route(
            "/notifier/decide/{token}",
            get(decide_page).post(decide_submit),
        )
        .route("/notifier/api/status", get(api_status))
        .route("/notifier/api/notices", get(api_notices))
        .route("/notifier/api/decide", post(api_decide))
        .route("/notifier/api/approved", get(api_approved))
        .route("/notifier/api/send", post(api_send))
        .with_state(app)
}

// Responses.

const CSP: &str = "default-src 'none'; style-src 'self'; img-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

fn html(status: StatusCode, title: &str, body: &str, signed_in: bool) -> Response {
    let nav = if signed_in {
        "<nav><a href=\"/notifier/notices\">Notices</a> <a href=\"/notifier/settings\">Settings</a></nav>"
    } else {
        ""
    };
    let page = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"robots\" content=\"noindex\"><title>{t} · Notifier</title><link rel=\"stylesheet\" href=\"/notifier/style.css\"></head>\
         <body><header><a class=\"brand\" href=\"/notifier\">Notifier</a>{nav}</header><main><h1>{t}</h1>{body}</main>\
         <footer>Notifier {v} · <a href=\"https://github.com/Niche-Knack-Apps/notifier\">Source</a> · Made by <a href=\"https://nk.tools\">Niche-Knack</a></footer></body></html>",
        t = esc(title),
        v = env!("CARGO_PKG_VERSION"),
    );
    let mut response = (status, page).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn text(status: StatusCode, body: &str) -> Response {
    let mut response = (status, format!("{body}\n")).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn redirect(to: &str) -> Response {
    let mut response = StatusCode::SEE_OTHER.into_response();
    if let Ok(value) = HeaderValue::from_str(to) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

async fn not_found() -> Response {
    text(StatusCode::NOT_FOUND, "Not found.")
}

async fn style() -> Response {
    let mut response = STYLE.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/css; charset=utf-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=3600"),
    );
    response
}

// Who is asking.

/// The address of whoever asked: the proxy's `X-Forwarded-For` when the connection comes from this
/// machine, else the connection's own.
fn client(headers: &HeaderMap, peer: SocketAddr) -> String {
    if peer.ip().is_loopback()
        && let Some(forwarded) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
        && let Some(first) = forwarded.split(',').next()
    {
        return first.trim().to_string();
    }
    peer.ip().to_string()
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| {
            let (k, v) = pair.trim().split_once('=')?;
            (k == name).then(|| v.to_string())
        })
}

/// The session token and its CSRF token, when signed in.
fn session(app: &App, headers: &HeaderMap) -> Option<(String, String)> {
    let token = cookie(headers, "notifier_session")?;
    let csrf = app.store.session(&token).ok()??;
    Some((token, csrf))
}

fn secure(headers: &HeaderMap, app: &App) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|p| p.eq_ignore_ascii_case("https"))
        .unwrap_or_else(|| app.site().is_some_and(|s| s.scheme() == "https"))
}

fn sign_in(app: &App, headers: &HeaderMap, to: &str) -> Response {
    let Ok((token, _)) = app.store.new_session() else {
        return text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Couldn't start a session.",
        );
    };
    let mut response = redirect(to);
    let flags = if secure(headers, app) { "; Secure" } else { "" };
    let value = format!(
        "notifier_session={token}; Path=/notifier; HttpOnly; SameSite=Strict; Max-Age=2592000{flags}"
    );
    if let Ok(v) = HeaderValue::from_str(&value) {
        response.headers_mut().insert(header::SET_COOKIE, v);
    }
    response
}

/// Allows at most 10 failed attempts per address per quarter hour.
fn attempts_left(app: &App, who: &str) -> bool {
    let window = now() / 900;
    let mut map = app.sign_ins.lock().expect("sign-in mutex poisoned");
    map.retain(|_, (w, _)| *w == window);
    map.get(who).is_none_or(|(_, n)| *n < 10)
}

fn failed_attempt(app: &App, who: &str) {
    let window = now() / 900;
    let mut map = app.sign_ins.lock().expect("sign-in mutex poisoned");
    let entry = map.entry(who.to_string()).or_insert((window, 0));
    entry.1 += 1;
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

// Passwords: Argon2id, a random salt, kept as `salt$hash` in hex.

fn hash_password(password: &str) -> anyhow::Result<String> {
    let salt = util::token(16);
    let mut out = [0u8; 32];
    argon2::Argon2::default()
        .hash_password_into(password.as_bytes(), salt.as_bytes(), &mut out)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(format!("{salt}${}", hex::encode(out)))
}

fn check_password(password: &str, stored: &str) -> bool {
    let Some((salt, hash)) = stored.split_once('$') else {
        return false;
    };
    let mut out = [0u8; 32];
    if argon2::Argon2::default()
        .hash_password_into(password.as_bytes(), salt.as_bytes(), &mut out)
        .is_err()
    {
        return false;
    }
    same(&hex::encode(out), hash)
}

fn field<'a>(form: &'a HashMap<String, String>, name: &str) -> &'a str {
    form.get(name).map(|s| s.trim()).unwrap_or("")
}

// The Webmention endpoint and the public page.

async fn webmention(State(app): Shared, Form(form): Fields) -> Response {
    match app.accept(field(&form, "source"), field(&form, "target")) {
        Ok(()) => text(
            StatusCode::ACCEPTED,
            "Accepted. It will be checked shortly.",
        ),
        Err((code, message)) => text(
            StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST),
            message,
        ),
    }
}

async fn home(State(app): Shared, headers: HeaderMap) -> Response {
    let signed_in = session(&app, &headers).is_some();
    let whose = match app.site() {
        Some(site) => format!(
            "<p>This is the notifier for <a href=\"{s}\">{s}</a>.</p>",
            s = esc(site.as_str())
        ),
        None => "<p>This notifier isn't set up yet.</p>".into(),
    };
    let body = format!(
        "{whose}<p>It takes <a href=\"https://www.w3.org/TR/webmention/\">Webmentions</a> here: send a POST with \
         <code>source</code> and <code>target</code>. The writer decides which comments appear with their posts.</p>\
         <p><a href=\"/notifier/settings\">Settings</a></p>"
    );
    html(StatusCode::OK, "Notifier", &body, signed_in)
}

// First-time setup.

async fn setup_page(State(app): Shared, headers: HeaderMap) -> Response {
    if app.settings().password.is_some() {
        return redirect("/notifier/login");
    }
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("https");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let guess = app.settings().site.unwrap_or_else(|| {
        if host.is_empty() {
            String::new()
        } else {
            format!("{proto}://{host}/")
        }
    });
    html(
        StatusCode::OK,
        "Set up your notifier",
        &setup_form(&guess, ""),
        false,
    )
}

fn setup_form(site: &str, problem: &str) -> String {
    let problem = if problem.is_empty() {
        String::new()
    } else {
        format!("<p class=\"problem\">{}</p>", esc(problem))
    };
    format!(
        "{problem}<p>When the notifier started, it printed a setup code (it is also in <code>setup-code.txt</code> in its data folder). \
         Enter it here and choose a password.</p>\
         <form method=\"post\" action=\"/notifier/setup\">\
         <label>Setup code<input name=\"code\" autocomplete=\"off\" required></label>\
         <label>Your site's address<input name=\"site\" type=\"url\" value=\"{s}\" placeholder=\"https://example.com/\" required></label>\
         <label>Choose a password (at least 10 characters)<input name=\"password\" type=\"password\" autocomplete=\"new-password\" minlength=\"10\" required></label>\
         <label>The same password again<input name=\"again\" type=\"password\" autocomplete=\"new-password\" required></label>\
         <button>Finish setting up</button></form>",
        s = esc(site)
    )
}

async fn setup_submit(
    State(app): Shared,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Fields,
) -> Response {
    let mut settings = app.settings();
    if settings.password.is_some() {
        return redirect("/notifier/login");
    }
    let who = client(&headers, peer);
    let site_raw = field(&form, "site");
    if !attempts_left(&app, &who) {
        return html(
            StatusCode::TOO_MANY_REQUESTS,
            "Set up your notifier",
            &setup_form(site_raw, "Too many tries. Wait a quarter of an hour."),
            false,
        );
    }
    let bare = |code: &str| code.to_ascii_uppercase().replace([' ', '-'], "");
    let typed = bare(field(&form, "code"));
    let expected = bare(settings.setup_code.as_deref().unwrap_or(""));
    if expected.is_empty() || !same(&typed, &expected) {
        failed_attempt(&app, &who);
        return html(
            StatusCode::FORBIDDEN,
            "Set up your notifier",
            &setup_form(site_raw, "That setup code isn't right."),
            false,
        );
    }
    let password = form.get("password").map(String::as_str).unwrap_or("");
    if password.chars().count() < 10 {
        return html(
            StatusCode::BAD_REQUEST,
            "Set up your notifier",
            &setup_form(site_raw, "The password needs at least 10 characters."),
            false,
        );
    }
    if password != form.get("again").map(String::as_str).unwrap_or("") {
        return html(
            StatusCode::BAD_REQUEST,
            "Set up your notifier",
            &setup_form(site_raw, "The two passwords are different."),
            false,
        );
    }
    let Some(site) = util::site_address(site_raw) else {
        return html(
            StatusCode::BAD_REQUEST,
            "Set up your notifier",
            &setup_form(
                site_raw,
                "The site's address should look like https://example.com/.",
            ),
            false,
        );
    };
    let Ok(hash) = hash_password(password) else {
        return text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Couldn't keep the password.",
        );
    };
    settings.password = Some(hash);
    settings.setup_code = None;
    settings.site = Some(site.to_string());
    if app.store.save_settings(&settings).is_err() {
        return text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Couldn't save the settings.",
        );
    }
    let _ = app.announce_setup();
    crate::log::info(&format!("Set up for {site}"));
    sign_in(&app, &headers, "/notifier/settings?welcome=1")
}

// Signing in and out.

async fn login_page(State(app): Shared, headers: HeaderMap) -> Response {
    if app.settings().password.is_none() {
        return redirect("/notifier/setup");
    }
    if session(&app, &headers).is_some() {
        return redirect("/notifier/notices");
    }
    html(StatusCode::OK, "Sign in", &login_form(""), false)
}

fn login_form(problem: &str) -> String {
    let problem = if problem.is_empty() {
        String::new()
    } else {
        format!("<p class=\"problem\">{}</p>", esc(problem))
    };
    format!(
        "{problem}<form method=\"post\" action=\"/notifier/login\">\
         <label>Password<input name=\"password\" type=\"password\" autocomplete=\"current-password\" required autofocus></label>\
         <button>Sign in</button></form>\
         <p class=\"fine\">Forgot it? On the server, run <code>notifier reset-password</code> and set up again with the new code.</p>"
    )
}

async fn login_submit(
    State(app): Shared,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Form(form): Fields,
) -> Response {
    let who = client(&headers, peer);
    if !attempts_left(&app, &who) {
        return html(
            StatusCode::TOO_MANY_REQUESTS,
            "Sign in",
            &login_form("Too many tries. Wait a quarter of an hour."),
            false,
        );
    }
    let stored = app.settings().password.unwrap_or_default();
    if !check_password(
        form.get("password").map(String::as_str).unwrap_or(""),
        &stored,
    ) {
        failed_attempt(&app, &who);
        return html(
            StatusCode::FORBIDDEN,
            "Sign in",
            &login_form("That password isn't right."),
            false,
        );
    }
    sign_in(&app, &headers, "/notifier/notices")
}

async fn logout(State(app): Shared, headers: HeaderMap, Form(form): Fields) -> Response {
    if let Some((token, csrf)) = session(&app, &headers)
        && same(field(&form, "csrf"), &csrf)
    {
        let _ = app.store.end_session(&token);
    }
    let mut response = redirect("/notifier/login");
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "notifier_session=; Path=/notifier; HttpOnly; SameSite=Strict; Max-Age=0",
        ),
    );
    response
}

// Settings.

async fn settings_page(
    State(app): Shared,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some((_, csrf)) = session(&app, &headers) else {
        return redirect("/notifier/login");
    };
    let note = if query.contains_key("welcome") {
        "You're set up. Fill in your pages folder and email below, then add the web server lines."
    } else {
        ""
    };
    settings_view(&app, &csrf, note, "")
}

fn settings_view(app: &App, csrf: &str, note: &str, problem: &str) -> Response {
    let s = app.settings();
    let site = s.site.clone().unwrap_or_default();
    let pages = s.pages.clone().unwrap_or_default();
    let notifier = app
        .notifier()
        .unwrap_or_else(|| "https://example.com/notifier".into());
    let hidden = format!(
        "<input type=\"hidden\" name=\"csrf\" value=\"{}\">",
        esc(csrf)
    );
    let mut body = String::new();
    if !note.is_empty() {
        body.push_str(&format!("<p class=\"note\">{}</p>", esc(note)));
    }
    if !problem.is_empty() {
        body.push_str(&format!("<p class=\"problem\">{}</p>", esc(problem)));
    }

    // Your site.
    let folder_state = if pages.is_empty() {
        String::new()
    } else if !std::path::Path::new(&pages).is_dir() {
        "<span class=\"bad\">This folder isn't there.</span>".into()
    } else if s.writes == Writes::Server && !writable(&pages) {
        "<span class=\"bad\">The notifier can't write in this folder, so it can't add approved comments.</span>".into()
    } else {
        "<span class=\"good\">Found.</span>".into()
    };
    let checked = |w: Writes| if s.writes == w { " checked" } else { "" };
    body.push_str(&format!(
        "<section><h2>Your site</h2><form method=\"post\" action=\"/notifier/settings\">{hidden}<input type=\"hidden\" name=\"section\" value=\"site\">\
         <label>Site address<input name=\"site\" type=\"url\" value=\"{site}\" required></label>\
         <label>The folder your pages are served from<input name=\"pages\" value=\"{pages}\" placeholder=\"/srv/site\"></label> {folder_state}\
         <fieldset><legend>Where do you write your pages?</legend>\
         <label class=\"choice\"><input type=\"radio\" name=\"writes\" value=\"server\"{ws}> On this server, or anywhere else: the notifier adds approved comments to the files.</label>\
         <label class=\"choice\"><input type=\"radio\" name=\"writes\" value=\"obsidian\"{wo}> In Obsidian: the Notifier plugin adds them to your notes, and your next publish brings them here.</label>\
         </fieldset><button>Save</button></form></section>",
        site = esc(&site),
        pages = esc(&pages),
        ws = checked(Writes::Server),
        wo = checked(Writes::Obsidian),
    ));

    // Email.
    let (how, smtp) = match &s.mail {
        Mail::Off => ("off", Smtp::default()),
        Mail::Direct => ("direct", Smtp::default()),
        Mail::Smtp(smtp) if !smtp.provider.is_empty() => ("provider", smtp.clone()),
        Mail::Smtp(smtp) => ("smtp", smtp.clone()),
    };
    let pick = |h: &str| if how == h { " checked" } else { "" };
    let providers: String = PROVIDERS
        .iter()
        .map(|p| {
            format!(
                "<option value=\"{id}\"{sel}>{name}</option>",
                id = p.id,
                name = esc(p.name),
                sel = if smtp.provider == p.id {
                    " selected"
                } else {
                    ""
                }
            )
        })
        .collect();
    let help: String = PROVIDERS
        .iter()
        .map(|p| format!("<a href=\"{}\">{}</a>", esc(p.help), esc(p.name)))
        .collect::<Vec<_>>()
        .join(", ");
    let security = |v: Security| if smtp.security == v { " selected" } else { "" };
    let custom = if how == "smtp" {
        smtp.clone()
    } else {
        Smtp {
            port: 587,
            ..Smtp::default()
        }
    };
    body.push_str(&format!(
        "<section><h2>Email</h2><form method=\"post\" action=\"/notifier/settings\">{hidden}<input type=\"hidden\" name=\"section\" value=\"email\">\
         <label>Send notices to<input name=\"email\" type=\"email\" value=\"{email}\" placeholder=\"you@example.com\"></label>\
         <fieldset><legend>How should the notifier send them?</legend>\
         <label class=\"choice\"><input type=\"radio\" name=\"how\" value=\"provider\"{hp}> With an app password from your email provider (easiest)</label>\
         <div class=\"sub\"><label>Provider<select name=\"provider\">{providers}</select></label>\
         <label>Your email address with them<input name=\"provider_user\" type=\"email\" value=\"{pu}\"></label>\
         <label>App password<input name=\"provider_password\" type=\"password\" autocomplete=\"off\" placeholder=\"{pp}\"></label>\
         <p class=\"fine\">An app password is a separate password just for this. Make one here: {help}.</p></div>\
         <label class=\"choice\"><input type=\"radio\" name=\"how\" value=\"smtp\"{hs}> Through a mail server (SMTP)</label>\
         <div class=\"sub\"><label>Server<input name=\"smtp_host\" value=\"{sh}\" placeholder=\"smtp.example.com\"></label>\
         <label>Port<input name=\"smtp_port\" type=\"number\" value=\"{sport}\"></label>\
         <label>Security<select name=\"smtp_security\"><option value=\"starttls\"{s1}>STARTTLS (usually port 587)</option>\
         <option value=\"tls\"{s2}>TLS (usually port 465)</option><option value=\"plain\"{s3}>None (only a server on this machine)</option></select></label>\
         <label>Username<input name=\"smtp_user\" value=\"{su}\" autocomplete=\"off\"></label>\
         <label>Password<input name=\"smtp_password\" type=\"password\" autocomplete=\"off\" placeholder=\"{sp}\"></label>\
         <label>From address (if different from the username)<input name=\"smtp_from\" value=\"{sf}\"></label></div>\
         <label class=\"choice\"><input type=\"radio\" name=\"how\" value=\"direct\"{hd}> Built-in sender (last resort)</label>\
         <p class=\"sub warn\">This sends straight from this machine to your email provider. Most providers mark these messages as spam or refuse them, \
         and many hosting companies block it entirely. Use it only if the choices above aren't possible, and check your spam folder.</p>\
         <label class=\"choice\"><input type=\"radio\" name=\"how\" value=\"off\"{ho}> Don't email me: notices wait on the Notices page and in Obsidian.</label>\
         </fieldset><p class=\"fine\">Leave a password empty to keep the one saved.</p>\
         <button>Save</button> <button name=\"test\" value=\"1\">Save and send a test email</button></form></section>",
        email = esc(s.email.as_deref().unwrap_or("")),
        hp = pick("provider"),
        pu = esc(if how == "provider" { &smtp.username } else { "" }),
        pp = if how == "provider" && !smtp.password.is_empty() { "saved" } else { "" },
        hs = pick("smtp"),
        sh = esc(&custom.host),
        sport = if custom.port == 0 { 587 } else { custom.port },
        s1 = security(Security::Starttls),
        s2 = security(Security::Tls),
        s3 = security(Security::Plain),
        su = esc(&custom.username),
        sp = if how == "smtp" && !smtp.password.is_empty() { "saved" } else { "" },
        sf = esc(&custom.from),
        hd = pick("direct"),
        ho = pick("off"),
    ));

    // The web server.
    let host = util::site_address(&site)
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "example.com".into());
    let listen = app.opts.listen;
    body.push_str(&format!(
        "<section><h2>Your web server</h2><p>Your web server tells other sites where your notifier is, and passes <code>/notifier</code> to it. \
         Add these lines to its settings, then reload it.</p>\
         <h3>Caddy</h3><pre>{host} {{\n\theader +Link `&lt;{notifier}&gt;; rel=\"webmention\"`\n\t@md path *.md\n\theader @md &gt;Content-Type \"text/markdown; charset=utf-8\"\n\thandle /notifier* {{\n\t\treverse_proxy {listen}\n\t}}\n\t# ...your existing lines (root, file_server)\n}}</pre>\
         <h3>nginx</h3><pre>location ~* \\.md$ {{\n    types {{ }}\n    default_type text/markdown;\n    add_header Link '&lt;{notifier}&gt;; rel=\"webmention\"' always;\n}}\nlocation /notifier {{\n    proxy_pass http://{listen};\n    proxy_set_header Host $host;\n    proxy_set_header X-Forwarded-For $remote_addr;\n    proxy_set_header X-Forwarded-Proto $scheme;\n}}</pre>\
         <p class=\"fine\">In nginx, an <code>add_header</code> inside a <code>location</code> replaces all those from the <code>server</code> block: copy any you rely on into it.</p>\
         <form method=\"post\" action=\"/notifier/settings\">{hidden}<input type=\"hidden\" name=\"section\" value=\"check\"><button>Check my site</button></form></section>",
        host = esc(&host),
        notifier = esc(&notifier),
        listen = listen,
    ));

    // Starting automatically.
    let st = service::status();
    let state = if st.running_as_service {
        "<span class=\"good\">It's running as a service, so it starts with this machine.</span>"
            .to_string()
    } else if st.user_enabled {
        format!(
            "<span class=\"good\">It will start by itself when this machine starts{}.</span>",
            if st.lingering { "" } else { " and you sign in" }
        )
    } else if st.system_installed {
        "<span class=\"good\">A system service is installed for it.</span>".into()
    } else if !st.systemd {
        "<span class=\"bad\">This machine doesn't use systemd, so set it up to start with your system's own tools.</span>".into()
    } else {
        "It doesn't start by itself yet.".into()
    };
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "notifier".into());
    let buttons = if st.systemd && !st.system_installed {
        if st.user_enabled {
            format!(
                "<form method=\"post\" action=\"/notifier/settings\">{hidden}<input type=\"hidden\" name=\"section\" value=\"autostop\"><button>Stop starting automatically</button></form>"
            )
        } else {
            format!(
                "<form method=\"post\" action=\"/notifier/settings\">{hidden}<input type=\"hidden\" name=\"section\" value=\"autostart\"><button>Start automatically when this machine starts</button></form>"
            )
        }
    } else {
        String::new()
    };
    body.push_str(&format!(
        "<section><h2>Start automatically</h2><p>{state}</p>{buttons}\
         <p class=\"fine\">Or, as an administrator: <code>sudo {exe} install-service --user {user} --data {data}</code></p></section>",
        exe = esc(&exe),
        user = esc(&st.user),
        data = esc(&app.opts.data.display().to_string()),
    ));

    // Obsidian.
    body.push_str(&format!(
        "<section><h2>Obsidian</h2><p>In Obsidian, install the <a href=\"https://github.com/Niche-Knack-Apps/obsidian-notifier\">Notifier plugin</a> \
         and paste these into its settings.</p>\
         <label>Notifier address<input readonly value=\"{notifier}\"></label>\
         <label>Key<input readonly value=\"{key}\"></label>\
         <form method=\"post\" action=\"/notifier/settings\">{hidden}<input type=\"hidden\" name=\"section\" value=\"key\">\
         <button>Make a new key</button> <span class=\"fine\">The old one stops working.</span></form></section>",
        notifier = esc(&notifier),
        key = esc(&s.key),
    ));

    // Password and signing out.
    body.push_str(&format!(
        "<section><h2>Password</h2><form method=\"post\" action=\"/notifier/settings\">{hidden}<input type=\"hidden\" name=\"section\" value=\"password\">\
         <label>Current password<input name=\"current\" type=\"password\" autocomplete=\"current-password\"></label>\
         <label>New password (at least 10 characters)<input name=\"password\" type=\"password\" autocomplete=\"new-password\" minlength=\"10\"></label>\
         <label>The same again<input name=\"again\" type=\"password\" autocomplete=\"new-password\"></label>\
         <button>Change password</button></form>\
         <form method=\"post\" action=\"/notifier/logout\">{hidden}<button class=\"quiet\">Sign out</button></form></section>"
    ));
    html(StatusCode::OK, "Settings", &body, true)
}

fn writable(folder: &str) -> bool {
    let probe = std::path::Path::new(folder).join(format!(".notifier-probe-{}", util::token(4)));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

async fn settings_submit(State(app): Shared, headers: HeaderMap, Form(form): Fields) -> Response {
    let Some((_, csrf)) = session(&app, &headers) else {
        return redirect("/notifier/login");
    };
    if !same(field(&form, "csrf"), &csrf) {
        return text(
            StatusCode::FORBIDDEN,
            "This form expired. Go back and reload the page.",
        );
    }
    let mut s = app.settings();
    match field(&form, "section") {
        "site" => {
            let Some(site) = util::site_address(field(&form, "site")) else {
                return settings_view(
                    &app,
                    &csrf,
                    "",
                    "The site's address should look like https://example.com/.",
                );
            };
            let pages = field(&form, "pages");
            s.site = Some(site.to_string());
            let pages = if pages.len() > 1 {
                pages.trim_end_matches('/')
            } else {
                pages
            };
            s.pages = (!pages.is_empty()).then(|| pages.to_string());
            s.writes = if field(&form, "writes") == "obsidian" {
                Writes::Obsidian
            } else {
                Writes::Server
            };
            if app.store.save_settings(&s).is_err() {
                return settings_view(&app, &csrf, "", "Couldn't save.");
            }
            app.outgoing.notify_one();
            settings_view(&app, &csrf, "Saved.", "")
        }
        "email" => {
            let email = field(&form, "email");
            if !email.is_empty() && email.parse::<lettre::Address>().is_err() {
                return settings_view(&app, &csrf, "", "That email address doesn't look right.");
            }
            s.email = (!email.is_empty()).then(|| email.to_string());
            let previous = match &s.mail {
                Mail::Smtp(smtp) => smtp.clone(),
                _ => Smtp::default(),
            };
            s.mail = match field(&form, "how") {
                "provider" => {
                    let Some(p) = mail::provider(field(&form, "provider")) else {
                        return settings_view(&app, &csrf, "", "Pick a provider.");
                    };
                    let user = field(&form, "provider_user");
                    let user = if user.is_empty() { email } else { user };
                    let typed = form
                        .get("provider_password")
                        .map(|v| v.replace(' ', ""))
                        .unwrap_or_default();
                    let password = if typed.is_empty() && previous.provider == p.id {
                        previous.password.clone()
                    } else {
                        typed
                    };
                    if user.is_empty() || password.is_empty() {
                        return settings_view(
                            &app,
                            &csrf,
                            "",
                            "Enter your email address with the provider and an app password.",
                        );
                    }
                    Mail::Smtp(Smtp {
                        provider: p.id.into(),
                        host: p.host.into(),
                        port: p.port,
                        security: p.security,
                        username: user.into(),
                        password,
                        from: user.into(),
                    })
                }
                "smtp" => {
                    let host = field(&form, "smtp_host");
                    if host.is_empty() {
                        return settings_view(&app, &csrf, "", "Enter the mail server's name.");
                    }
                    let typed = form.get("smtp_password").cloned().unwrap_or_default();
                    let password = if typed.is_empty() && previous.provider.is_empty() {
                        previous.password.clone()
                    } else {
                        typed
                    };
                    Mail::Smtp(Smtp {
                        provider: String::new(),
                        host: host.into(),
                        port: field(&form, "smtp_port").parse().unwrap_or(587),
                        security: Security::parse(field(&form, "smtp_security")),
                        username: field(&form, "smtp_user").into(),
                        password,
                        from: field(&form, "smtp_from").into(),
                    })
                }
                "direct" => Mail::Direct,
                _ => Mail::Off,
            };
            if app.store.save_settings(&s).is_err() {
                return settings_view(&app, &csrf, "", "Couldn't save.");
            }
            if field(&form, "test") != "1" {
                return settings_view(&app, &csrf, "Saved.", "");
            }
            let (Some(to), Some(notifier)) = (s.email.clone(), app.notifier()) else {
                return settings_view(
                    &app,
                    &csrf,
                    "Saved.",
                    "Enter your email address and your site first.",
                );
            };
            let host = app
                .site()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| "localhost".into());
            match mail::send(&s.mail, &host, &mail::test_email(&to, &notifier)).await {
                Ok(()) => settings_view(
                    &app,
                    &csrf,
                    &format!(
                        "Saved, and sent a test email to {to}. If it isn't in your inbox, look in spam."
                    ),
                    "",
                ),
                Err(e) => settings_view(
                    &app,
                    &csrf,
                    "Saved.",
                    &format!("The test email couldn't be sent: {e}"),
                ),
            }
        }
        "check" => {
            let report = check_site(&app).await;
            settings_view(&app, &csrf, &report, "")
        }
        "autostart" => {
            let opts = app.opts.clone();
            match tokio::task::spawn_blocking(move || service::install_user(&opts)).await {
                Ok(Ok(done)) => {
                    if !service::status().running_as_service {
                        tokio::spawn(async {
                            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                            crate::log::info("Handing over to the service.");
                            service::hand_over();
                            std::process::exit(0);
                        });
                        let mut message = done.join(" ");
                        message.push_str(" The notifier is restarting as a service now: reload this page in a few seconds.");
                        return settings_view(&app, &csrf, &message, "");
                    }
                    settings_view(&app, &csrf, &done.join(" "), "")
                }
                Ok(Err(e)) => settings_view(&app, &csrf, "", &format!("That didn't work: {e}")),
                Err(e) => settings_view(&app, &csrf, "", &format!("That didn't work: {e}")),
            }
        }
        "autostop" => match tokio::task::spawn_blocking(service::remove_user).await {
            Ok(Ok(done)) => settings_view(&app, &csrf, &done.join(" "), ""),
            Ok(Err(e)) => settings_view(&app, &csrf, "", &format!("That didn't work: {e}")),
            Err(e) => settings_view(&app, &csrf, "", &format!("That didn't work: {e}")),
        },
        "key" => {
            s.key = util::token(24);
            if app.store.save_settings(&s).is_err() {
                return settings_view(&app, &csrf, "", "Couldn't save.");
            }
            settings_view(
                &app,
                &csrf,
                "Made a new key. Paste it into the Obsidian plugin's settings.",
                "",
            )
        }
        "password" => {
            let stored = s.password.clone().unwrap_or_default();
            if !check_password(
                form.get("current").map(String::as_str).unwrap_or(""),
                &stored,
            ) {
                return settings_view(&app, &csrf, "", "The current password isn't right.");
            }
            let password = form.get("password").map(String::as_str).unwrap_or("");
            if password.chars().count() < 10 {
                return settings_view(
                    &app,
                    &csrf,
                    "",
                    "The new password needs at least 10 characters.",
                );
            }
            if password != form.get("again").map(String::as_str).unwrap_or("") {
                return settings_view(&app, &csrf, "", "The two new passwords are different.");
            }
            let Ok(hash) = hash_password(password) else {
                return settings_view(&app, &csrf, "", "Couldn't keep the password.");
            };
            s.password = Some(hash);
            if app.store.save_settings(&s).is_err() {
                return settings_view(&app, &csrf, "", "Couldn't save.");
            }
            let _ = app.store.end_all_sessions();
            sign_in(&app, &headers, "/notifier/settings")
        }
        _ => settings_view(&app, &csrf, "", "Unknown form."),
    }
}

/// Checks that a page of the site names this notifier and that the notifier answers at its public
/// address.
async fn check_site(app: &App) -> String {
    let (Some(site), Some(notifier)) = (app.site(), app.notifier()) else {
        return "Save your site's address first.".into();
    };
    let mut report = Vec::new();
    let sample = app.pages().and_then(|pages| {
        let mut stack = vec![pages.clone()];
        while let Some(dir) = stack.pop() {
            let mut entries: Vec<_> = std::fs::read_dir(&dir).ok()?.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let path = entry.path();
                if entry.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                    return util::address_for(&site, &pages, &path);
                }
            }
        }
        None
    });
    let page_address = sample.unwrap_or_else(|| site.clone());
    match app.fetch.get(&page_address).await {
        Ok(fetched) if fetched.ok() => {
            match crate::fetch::endpoint(&fetched) {
                Some(found) if found.as_str() == notifier => {
                    report.push(format!("{page_address} names this notifier. Good."))
                }
                Some(found) => report.push(format!(
                    "{page_address} names a different notifier: {found}."
                )),
                None => report.push(format!(
                    "{page_address} doesn't name a notifier yet: add the Link line."
                )),
            }
            if !fetched.url.path().ends_with('/')
                && !fetched.is_html()
                && !fetched
                    .content_type
                    .as_deref()
                    .unwrap_or("")
                    .starts_with("text/markdown")
            {
                report.push(format!(
                    "It is served as {}; text/markdown is better.",
                    fetched.content_type.as_deref().unwrap_or("an unknown type")
                ));
            }
        }
        Ok(fetched) => report.push(format!("{page_address} answered {}.", fetched.status)),
        Err(e) => report.push(format!("Couldn't read {page_address}: {e}")),
    }
    match Url::parse(&notifier) {
        Ok(endpoint) => match app.fetch.notify(&endpoint, &site, &site).await {
            Ok(400) => report.push(format!("{notifier} reaches this notifier. Good.")),
            Ok(code) => report.push(format!(
                "{notifier} answered {code}: is /notifier passed to the notifier?"
            )),
            Err(e) => report.push(format!("Couldn't reach {notifier}: {e}")),
        },
        Err(_) => report.push("The notifier's address isn't valid.".into()),
    }
    report.join(" ")
}

// Notices.

async fn notices_page(State(app): Shared, headers: HeaderMap) -> Response {
    let Some((_, csrf)) = session(&app, &headers) else {
        return redirect("/notifier/login");
    };
    notices_view(&app, &csrf, "")
}

fn notice_card(notice: &Notice, actions: &str) -> String {
    let words = if notice.words.trim().is_empty() {
        String::new()
    } else {
        format!("<blockquote>{}</blockquote>", esc(notice.words.trim()))
    };
    format!(
        "<article class=\"notice\"><h3>{h}</h3><p class=\"fine\">On <a href=\"{t}\">{t}</a>{when}</p>{words}\
         <p><a href=\"{s}\">Read it on their site</a></p>{actions}</article>",
        h = esc(&mail::headline(notice)),
        t = esc(&notice.target),
        s = esc(&notice.source),
        when = notice
            .published
            .as_deref()
            .map(|p| format!(" · {}", esc(p)))
            .unwrap_or_default(),
    )
}

fn notices_view(app: &App, csrf: &str, note: &str) -> Response {
    let mut body = String::new();
    if !note.is_empty() {
        body.push_str(&format!("<p class=\"note\">{}</p>", esc(note)));
    }
    let pending = app.store.pending().unwrap_or_default();
    if pending.is_empty() {
        body.push_str("<p>Nothing is waiting for you.</p>");
    }
    for notice in &pending {
        let actions = if notice.post.is_some() {
            format!(
                "<form method=\"post\" action=\"/notifier/notices\" class=\"actions\"><input type=\"hidden\" name=\"csrf\" value=\"{c}\">\
                 <input type=\"hidden\" name=\"id\" value=\"{id}\"><button name=\"decision\" value=\"approve\">Approve</button>\
                 <button name=\"decision\" value=\"deny\" class=\"quiet\">Deny</button></form>",
                c = esc(csrf),
                id = esc(&notice.id)
            )
        } else {
            format!(
                "<form method=\"post\" action=\"/notifier/notices\" class=\"actions\"><input type=\"hidden\" name=\"csrf\" value=\"{c}\">\
                 <input type=\"hidden\" name=\"id\" value=\"{id}\"><button name=\"decision\" value=\"dismiss\" class=\"quiet\">Dismiss</button></form>",
                c = esc(csrf),
                id = esc(&notice.id)
            )
        };
        body.push_str(&notice_card(notice, &actions));
    }
    let sent = app.store.recent_sent(15).unwrap_or_default();
    if !sent.is_empty() {
        body.push_str("<h2>Notices this site sent</h2><table><tr><th>When</th><th>Page</th><th>Linked</th><th>Result</th></tr>");
        for s in sent {
            body.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                esc(&util::rfc3339(s.at)),
                esc(&s.source),
                esc(&s.target),
                esc(&if s.endpoint.is_empty() {
                    s.status
                } else {
                    format!("{} from {}", s.status, s.endpoint)
                })
            ));
        }
        body.push_str("</table>");
    }
    html(StatusCode::OK, "Notices", &body, true)
}

async fn notices_submit(State(app): Shared, headers: HeaderMap, Form(form): Fields) -> Response {
    let Some((_, csrf)) = session(&app, &headers) else {
        return redirect("/notifier/login");
    };
    if !same(field(&form, "csrf"), &csrf) {
        return text(
            StatusCode::FORBIDDEN,
            "This form expired. Go back and reload the page.",
        );
    }
    let Ok(Some(notice)) = app.store.notice(field(&form, "id")) else {
        return notices_view(&app, &csrf, "That one was already decided.");
    };
    let note = match decide(&app, &notice, field(&form, "decision")).await {
        Ok(note) => note,
        Err(e) => e,
    };
    notices_view(&app, &csrf, &note)
}

/// Applies a decision. Returns a sentence saying what happened, or why it couldn't.
async fn decide(app: &App, notice: &Notice, decision: &str) -> Result<String, String> {
    let result = match (decision, notice.post.is_some()) {
        ("approve", true) => app.approve(notice).await.map(|_| {
            let mut s = format!(
                "Approved. It's in the comments of {}",
                notice.post.as_deref().unwrap_or("")
            );
            s.push_str(if app.settings().writes == Writes::Obsidian {
                " once Obsidian writes it."
            } else {
                "."
            });
            s
        }),
        ("deny", true) => app
            .deny(notice)
            .map(|_| "Denied. It's forgotten.".to_string()),
        ("dismiss", false) => app.dismiss(notice).map(|_| "Dismissed.".to_string()),
        _ => return Err("That choice doesn't fit this notice.".into()),
    };
    result.map_err(|e| format!("That didn't work: {e}"))
}

// Decisions from email.

async fn decide_page(
    State(app): Shared,
    Path(token): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Ok(Some(notice)) = app.store.notice_by_token(&token) else {
        return html(
            StatusCode::NOT_FOUND,
            "Already decided",
            "<p>This notice was already decided, or it expired after 30 days.</p>",
            false,
        );
    };
    let choice = query.get("choice").map(String::as_str).unwrap_or("");
    let primary = |c: &str| {
        if choice == c || (choice.is_empty() && c == "approve") {
            ""
        } else {
            " class=\"quiet\""
        }
    };
    let actions = if notice.post.is_some() {
        format!(
            "<form method=\"post\" class=\"actions\"><button name=\"decision\" value=\"approve\"{a}>Approve</button>\
             <button name=\"decision\" value=\"deny\"{d}>Deny</button></form>\
             <p class=\"fine\">Approving adds it to the comments of {post}. Denying forgets it.</p>",
            a = primary("approve"),
            d = primary("deny"),
            post = esc(notice.post.as_deref().unwrap_or("")),
        )
    } else {
        "<form method=\"post\" class=\"actions\"><button name=\"decision\" value=\"dismiss\">Dismiss</button></form>\
         <p class=\"fine\">It answers your comment under someone else's post, so there is nothing to approve.</p>"
            .to_string()
    };
    html(
        StatusCode::OK,
        "A comment for you",
        &notice_card(&notice, &actions),
        false,
    )
}

async fn decide_submit(
    State(app): Shared,
    Path(token): Path<String>,
    Form(form): Fields,
) -> Response {
    let Ok(Some(notice)) = app.store.notice_by_token(&token) else {
        return html(
            StatusCode::NOT_FOUND,
            "Already decided",
            "<p>This notice was already decided, or it expired after 30 days.</p>",
            false,
        );
    };
    match decide(&app, &notice, field(&form, "decision")).await {
        Ok(note) => html(
            StatusCode::OK,
            "Done",
            &format!("<p>{}</p>", esc(&note)),
            false,
        ),
        Err(e) => html(
            StatusCode::BAD_REQUEST,
            "Not done",
            &format!("<p>{}</p>", esc(&e)),
            false,
        ),
    }
}

// The API for writing apps (SPEC.md §6).

fn authorized(app: &App, headers: &HeaderMap) -> bool {
    let key = app.settings().key;
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    !key.is_empty() && same(given.trim(), &key)
}

async fn api_status(State(app): Shared, headers: HeaderMap) -> Response {
    if !authorized(&app, &headers) {
        return api_error(StatusCode::UNAUTHORIZED, "Wrong or missing key.");
    }
    let s = app.settings();
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "site": app.site().map(|u| u.to_string()),
        "notifier": app.notifier(),
        "writes": s.writes.as_str(),
        "pending": app.store.pending().map(|p| p.len()).unwrap_or(0),
    }))
    .into_response()
}

async fn api_notices(State(app): Shared, headers: HeaderMap) -> Response {
    if !authorized(&app, &headers) {
        return api_error(StatusCode::UNAUTHORIZED, "Wrong or missing key.");
    }
    match app.store.pending() {
        Ok(notices) => Json(json!({ "notices": notices })).into_response(),
        Err(_) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Couldn't read the notices.",
        ),
    }
}

#[derive(serde::Deserialize)]
struct Decision {
    id: String,
    decision: String,
}

async fn api_decide(
    State(app): Shared,
    headers: HeaderMap,
    Json(body): Json<Decision>,
) -> Response {
    if !authorized(&app, &headers) {
        return api_error(StatusCode::UNAUTHORIZED, "Wrong or missing key.");
    }
    let Ok(Some(notice)) = app.store.notice(&body.id) else {
        return api_error(StatusCode::NOT_FOUND, "No notice is waiting with that id.");
    };
    match decide(&app, &notice, &body.decision).await {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, &e),
    }
}

async fn api_approved(
    State(app): Shared,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&app, &headers) {
        return api_error(StatusCode::UNAUTHORIZED, "Wrong or missing key.");
    }
    let since: i64 = query.get("since").and_then(|s| s.parse().ok()).unwrap_or(0);
    match app.store.feed_since(since) {
        Ok(items) => {
            let next = items.last().map(|i| i.seq).unwrap_or(since);
            Json(json!({ "items": items, "next": next })).into_response()
        }
        Err(_) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Couldn't read the approvals.",
        ),
    }
}

#[derive(serde::Deserialize)]
struct SendRequest {
    page: String,
}

async fn api_send(
    State(app): Shared,
    headers: HeaderMap,
    Json(body): Json<SendRequest>,
) -> Response {
    if !authorized(&app, &headers) {
        return api_error(StatusCode::UNAUTHORIZED, "Wrong or missing key.");
    }
    let (Some(site), Some(address)) = (app.site(), util::normal(&body.page)) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "page must be an http or https address.",
        );
    };
    if !util::under(&site, &address) {
        return api_error(StatusCode::BAD_REQUEST, "page isn't a page of this site.");
    }
    let app = app.clone();
    tokio::spawn(async move {
        if let Err(e) = crate::send::send_now(&app, &address).await {
            crate::log::warn(&format!("Sending the notices for {address} failed: {e}"));
        }
    });
    (StatusCode::ACCEPTED, Json(json!({ "ok": true }))).into_response()
}

const STYLE: &str = "
:root{color-scheme:light dark;--fg:#1f2328;--muted:#59636e;--bg:#fbfaf7;--card:#fff;--line:#d8d4c8;--accent:#2f6f4f;--bad:#a33;--good:#2f6f4f}
@media (prefers-color-scheme:dark){:root{--fg:#e8e6e1;--muted:#a9a49a;--bg:#1b1d1c;--card:#232624;--line:#3a3d3a;--accent:#7cc39c;--bad:#f08a80;--good:#7cc39c}}
*{box-sizing:border-box}body{margin:0;font:16px/1.55 system-ui,sans-serif;color:var(--fg);background:var(--bg)}
header{display:flex;gap:1rem;align-items:center;justify-content:space-between;padding:.8rem 1.2rem;border-bottom:1px solid var(--line)}
header nav a{margin-left:1rem}.brand{font-weight:700;text-decoration:none;color:var(--fg)}
main{max-width:46rem;margin:0 auto;padding:1rem 1.2rem 3rem}footer{max-width:46rem;margin:0 auto;padding:1rem 1.2rem;color:var(--muted);font-size:.85rem}
a{color:var(--accent)}h1{font-size:1.6rem}h2{font-size:1.2rem;margin-top:0}
section,.notice{background:var(--card);border:1px solid var(--line);border-radius:10px;padding:1rem 1.2rem;margin:1rem 0}
label{display:block;margin:.6rem 0}label input,label select{display:block;width:100%;margin-top:.25rem;padding:.5rem;font:inherit;border:1px solid var(--line);border-radius:6px;background:var(--bg);color:var(--fg)}
label.choice{display:flex;gap:.5rem;align-items:flex-start}label.choice input{width:auto;display:inline;margin-top:.35rem}
fieldset{border:1px solid var(--line);border-radius:8px;margin:.8rem 0;padding:.4rem .9rem}.sub{margin-left:1.6rem}
button{font:inherit;padding:.5rem 1rem;border-radius:6px;border:1px solid var(--accent);background:var(--accent);color:#fff;cursor:pointer;margin:.3rem .3rem .3rem 0}
button.quiet{background:transparent;color:var(--fg);border-color:var(--line)}
pre{background:var(--bg);border:1px solid var(--line);border-radius:6px;padding:.7rem;overflow-x:auto;font-size:.85rem}
blockquote{margin:.6rem 0;padding:.4rem .9rem;border-left:4px solid var(--line);white-space:pre-wrap}
.fine{color:var(--muted);font-size:.9rem}.note{border-left:4px solid var(--good);padding:.5rem .8rem;background:var(--card)}
.problem,.bad{color:var(--bad)}.problem{border-left:4px solid var(--bad);padding:.5rem .8rem;background:var(--card)}.good{color:var(--good)}
.warn{color:var(--bad);font-size:.9rem}table{width:100%;border-collapse:collapse;font-size:.85rem}td,th{border-bottom:1px solid var(--line);padding:.3rem;text-align:left;vertical-align:top;word-break:break-all}
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_check_against_their_own_hash_only() {
        let stored = hash_password("correct horse battery").expect("hash");
        assert!(check_password("correct horse battery", &stored));
        assert!(!check_password("wrong horse battery", &stored));
        assert!(!check_password("anything", "not a hash"));
    }

    #[test]
    fn the_session_cookie_is_found_among_others() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("a=1; notifier_session=abc; b=2"),
        );
        assert_eq!(cookie(&headers, "notifier_session").as_deref(), Some("abc"));
        assert_eq!(cookie(&headers, "missing"), None);
    }
}
