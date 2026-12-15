//! Emailing notices: through an email provider with an app password, through any SMTP server, or, as a
//! last resort, straight to the recipient's mail server.

use std::time::Duration;

use hickory_resolver::TokioResolver;
use hickory_resolver::proto::rr::RData;
use lettre::message::{Mailbox, MultiPart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde::{Deserialize, Serialize};

use crate::db::Notice;
use crate::util::esc;

/// How notices are emailed.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(tag = "how", rename_all = "lowercase")]
pub enum Mail {
    /// No email: notices wait in the notifier's own pages and in the writing app.
    #[default]
    Off,
    /// Through an SMTP server: an email provider with an app password, or any other.
    Smtp(Smtp),
    /// Straight to the recipient's mail server. Most providers file it as spam.
    Direct,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Smtp {
    /// A [`PROVIDERS`] id, or empty for a server entered by hand.
    pub provider: String,
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub username: String,
    pub password: String,
    /// The From address; the username when empty.
    pub from: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Security {
    /// Plain connection upgraded with STARTTLS (usually port 587).
    #[default]
    Starttls,
    /// TLS from the start (usually port 465).
    Tls,
    /// No encryption: only for a mail server on the same machine.
    Plain,
}

impl Security {
    pub fn parse(value: &str) -> Self {
        match value {
            "tls" => Security::Tls,
            "plain" => Security::Plain,
            _ => Security::Starttls,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Security::Starttls => "starttls",
            Security::Tls => "tls",
            Security::Plain => "plain",
        }
    }
}

/// An email provider that hands out app passwords.
pub struct Provider {
    pub id: &'static str,
    pub name: &'static str,
    pub host: &'static str,
    pub port: u16,
    pub security: Security,
    /// Where to make an app password.
    pub help: &'static str,
}

pub const PROVIDERS: &[Provider] = &[
    Provider {
        id: "gmail",
        name: "Gmail",
        host: "smtp.gmail.com",
        port: 587,
        security: Security::Starttls,
        help: "https://myaccount.google.com/apppasswords",
    },
    Provider {
        id: "fastmail",
        name: "Fastmail",
        host: "smtp.fastmail.com",
        port: 465,
        security: Security::Tls,
        help: "https://www.fastmail.help/hc/en-us/articles/360058752854-App-passwords",
    },
    Provider {
        id: "icloud",
        name: "iCloud Mail",
        host: "smtp.mail.me.com",
        port: 587,
        security: Security::Starttls,
        help: "https://support.apple.com/en-us/102654",
    },
    Provider {
        id: "yahoo",
        name: "Yahoo Mail",
        host: "smtp.mail.yahoo.com",
        port: 465,
        security: Security::Tls,
        help: "https://help.yahoo.com/kb/SLN15241.html",
    },
];

pub fn provider(id: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|p| p.id == id)
}

/// One email.
#[derive(Clone, Debug)]
pub struct Email {
    pub to: String,
    pub subject: String,
    pub text: String,
    pub html: String,
}

/// Sends an email the way the owner chose. `site_host` names this machine to mail servers and, for the
/// built-in sender, makes the From address.
pub async fn send(mail: &Mail, site_host: &str, email: &Email) -> anyhow::Result<()> {
    let to: Mailbox = email.to.parse()?;
    match mail {
        Mail::Off => anyhow::bail!("Email is off."),
        Mail::Smtp(smtp) => {
            let from_address = [smtp.from.trim(), smtp.username.trim()]
                .into_iter()
                .find(|a| a.contains('@'))
                .map(str::to_string)
                .unwrap_or_else(|| format!("notifier@{site_host}"));
            let from = Mailbox::new(Some("Notifier".into()), from_address.parse()?);
            let message = build(from, to, email)?;
            let mut builder = match smtp.security {
                Security::Starttls => {
                    AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&smtp.host)?
                }
                Security::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(&smtp.host)?,
                Security::Plain => {
                    AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&smtp.host)
                }
            }
            .port(smtp.port)
            .timeout(Some(Duration::from_secs(30)));
            if !smtp.username.is_empty() {
                builder = builder.credentials(Credentials::new(
                    smtp.username.clone(),
                    smtp.password.clone(),
                ));
            }
            builder.build().send(message).await?;
            Ok(())
        }
        Mail::Direct => {
            let from = Mailbox::new(
                Some("Notifier".into()),
                format!("notifier@{site_host}").parse()?,
            );
            let message = build(from, to.clone(), email)?;
            let domain = to.email.domain().to_string();
            let mut last = anyhow::anyhow!("{domain} has no mail server");
            for host in mail_servers(&domain).await {
                let tls = TlsParameters::builder(host.clone())
                    .dangerous_accept_invalid_certs(true)
                    .build_rustls()?;
                let transport = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&host)
                    .port(25)
                    .tls(Tls::Opportunistic(tls))
                    .hello_name(ClientId::Domain(site_host.to_string()))
                    .timeout(Some(Duration::from_secs(30)))
                    .build();
                match transport.send(message.clone()).await {
                    Ok(_) => return Ok(()),
                    Err(e) => last = anyhow::anyhow!("{host}: {e}"),
                }
            }
            Err(last)
        }
    }
}

fn build(from: Mailbox, to: Mailbox, email: &Email) -> anyhow::Result<Message> {
    Ok(Message::builder()
        .from(from)
        .to(to)
        .subject(email.subject.clone())
        .multipart(MultiPart::alternative_plain_html(
            email.text.clone(),
            email.html.clone(),
        ))?)
}

/// A domain's mail servers, best first; the domain itself when it names none (RFC 5321 §5.1).
async fn mail_servers(domain: &str) -> Vec<String> {
    let Ok(builder) = TokioResolver::builder_tokio() else {
        return vec![domain.to_string()];
    };
    let Ok(resolver) = builder.build() else {
        return vec![domain.to_string()];
    };
    let mut found: Vec<(u16, String)> = match resolver.mx_lookup(domain).await {
        Ok(lookup) => lookup
            .answers()
            .iter()
            .filter_map(|record| match &record.data {
                RData::MX(mx) => Some((
                    mx.preference,
                    mx.exchange.to_utf8().trim_end_matches('.').to_string(),
                )),
                _ => None,
            })
            .filter(|(_, host)| !host.is_empty())
            .collect(),
        Err(_) => Vec::new(),
    };
    found.sort();
    if found.is_empty() {
        return vec![domain.to_string()];
    }
    found.into_iter().map(|(_, host)| host).collect()
}

/// Who wrote a notice's page: its author, else its site.
pub fn who(notice: &Notice) -> String {
    if !notice.author.trim().is_empty() {
        return notice.author.trim().to_string();
    }
    url::Url::parse(&notice.source)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "Someone".into())
}

/// The one-line headline for a notice, used in emails and on the notices page.
pub fn headline(notice: &Notice) -> String {
    let who = who(notice);
    let title = notice.title.trim();
    match notice.kind.as_str() {
        "reaction" => format!(
            "{who} reacted {} to your page",
            notice.reaction.as_deref().unwrap_or("")
        ),
        "mention" if !title.is_empty() => format!("{who} mentioned your page in “{title}”"),
        "mention" => format!("{who} mentioned your page"),
        "answer" => format!("{who} answered your comment"),
        _ if !title.is_empty() => format!("{who} commented: “{title}”"),
        _ => format!("{who} commented on your page"),
    }
}

/// The email for a new notice.
pub fn notice_email(to: &str, notice: &Notice, notifier: &str) -> Email {
    let decide = format!("{notifier}/decide/{}", notice.token);
    let headline = headline(notice);
    let words = notice.words.trim();
    let where_to = match &notice.post {
        Some(post) => format!("Approving adds it to the comments of {post}. Denying forgets it."),
        None => {
            "It answers your comment under someone else's post, so there is nothing to approve."
                .into()
        }
    };
    let mut text = format!("{headline}\n\nOn: {}\n\n", notice.target);
    if !words.is_empty() {
        text.push_str(words);
        text.push_str("\n\n");
    }
    text.push_str(&format!("Read it: {}\n\n", notice.source));
    if notice.post.is_some() {
        text.push_str(&format!(
            "Approve: {decide}?choice=approve\nDeny: {decide}?choice=deny\n\n"
        ));
    } else {
        text.push_str(&format!("Dismiss: {decide}\n\n"));
    }
    text.push_str(&format!(
        "{where_to} Nothing is shown with your post until you approve it.\n\n-- \nYour notifier, {notifier}\n"
    ));

    let buttons = if notice.post.is_some() {
        format!(
            "<a href=\"{d}?choice=approve\" style=\"{b}background:#2f6f4f;color:#fff\">Approve</a> \
             <a href=\"{d}?choice=deny\" style=\"{b}background:#eee;color:#222\">Deny</a>",
            d = esc(&decide),
            b = "display:inline-block;padding:10px 18px;border-radius:6px;text-decoration:none;font-weight:600;"
        )
    } else {
        format!("<a href=\"{}\">Dismiss</a>", esc(&decide))
    };
    let words_html = if words.is_empty() {
        String::new()
    } else {
        format!(
            "<blockquote style=\"margin:16px 0;padding:8px 14px;border-left:4px solid #ccc;white-space:pre-wrap\">{}</blockquote>",
            esc(words)
        )
    };
    let html = format!(
        "<!doctype html><html><body style=\"font-family:system-ui,sans-serif;line-height:1.5;color:#222\">\
         <p style=\"font-size:1.1em\"><strong>{h}</strong></p>\
         <p>On <a href=\"{t}\">{t}</a></p>{w}\
         <p><a href=\"{s}\">Read it on their site</a></p>\
         <p>{buttons}</p>\
         <p style=\"color:#555\">{wt} Nothing is shown with your post until you approve it.</p>\
         <p style=\"color:#777;font-size:.9em\">Your notifier, <a href=\"{n}\">{n}</a></p>\
         </body></html>",
        h = esc(&headline),
        t = esc(&notice.target),
        w = words_html,
        s = esc(&notice.source),
        wt = esc(&where_to),
        n = esc(notifier),
    );
    Email {
        to: to.to_string(),
        subject: headline,
        text,
        html,
    }
}

/// The email the "Send a test email" button sends.
pub fn test_email(to: &str, notifier: &str) -> Email {
    Email {
        to: to.to_string(),
        subject: "Your notifier can send email".into(),
        text: format!(
            "This test came from your notifier at {notifier}. Notices about comments will arrive like this.\n"
        ),
        html: format!(
            "<p>This test came from your notifier at <a href=\"{n}\">{n}</a>. Notices about comments will arrive like this.</p>",
            n = esc(notifier)
        ),
    }
}
