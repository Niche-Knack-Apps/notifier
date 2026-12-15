# notifier

[![ci](https://github.com/Niche-Knack-Apps/notifier/actions/workflows/ci.yml/badge.svg)](https://github.com/Niche-Knack-Apps/notifier/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/Niche-Knack-Apps/notifier)](https://github.com/Niche-Knack-Apps/notifier/releases/latest)
[![license](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)

> Comments for a Markdown site, between sites, and you choose which ones appear.

Made by [Niche-Knack](https://nk.tools) — Smart Tools. Sharp Solutions.

`notifier` is one small program you run next to your website. When someone else's page links one of
your posts, their notifier tells yours. Yours emails you the comment with two buttons: **Approve**
or **Deny**. Approve, and the comment's address is added to your post. Deny, and it's forgotten.

It works the other way round too. When you write a page that links someone else's post, your
notifier tells theirs.

- No database server, no accounts, no third-party service: one file to download and run.
- Comments stay on their writers' own sites. Your post only lists their addresses in its front matter.
- Nothing appears with your post until you approve it.
- It uses [Webmention](https://www.w3.org/TR/webmention/), so it also talks to the many blogs that
  already do.
- Writing in Obsidian? The [Notifier plugin](https://github.com/Niche-Knack-Apps/obsidian-notifier)
  shows the notices in Obsidian, adds approved comments to your notes, and shows them under the post
  you're writing.

## How comments are kept

A comment is an ordinary page on its writer's site that says which page it answers:

```yaml
---
title: "Re: Hello"
author: Ben
inReplyTo: https://ann.example/hello.md
notifier: https://ben.example/notifier
pubDate: 2026-12-15T10:00:00Z
---

Nice post, Ann.
```

When Ann approves it, her post gets one line in its front matter:

```yaml
---
title: Hello
comments:
  - "https://ben.example/re-hello.md"
---
```

Anyone reading Ann's post can gather the comments from that list, nest them by `inReplyTo` and sort
them by `pubDate`. A reaction is a comment with `reaction: "👍"` and no text. The full conventions
are in [SPEC.md](SPEC.md).

## What you need

- A website whose pages are files in a folder (Markdown or HTML), on a Linux machine you can run a
  program on: a VPS, a home server or a Raspberry Pi.
- A web server in front of it, such as Caddy or nginx, with HTTPS.
- An email address to receive notices. Sending them is easiest with an
  [app password](#email) from your email provider.

## Set it up

1. **Download** the binary for your machine from the
   [latest release](https://github.com/Niche-Knack-Apps/notifier/releases/latest): `notifier_linux_amd64`
   for most PCs and servers, `notifier_linux_arm64` for a Raspberry Pi or an ARM server. Check it and
   make it executable:

   ```sh
   sha256sum --ignore-missing -c SHA256SUMS
   chmod +x notifier_linux_amd64
   sudo mv notifier_linux_amd64 /usr/local/bin/notifier
   ```

2. **Start it** as the user that owns your site's files:

   ```sh
   notifier
   ```

   It listens on `127.0.0.1:8790`, only for this machine, and prints a **setup code**. The code is
   also saved in `~/.local/share/notifier/setup-code.txt`.

3. **Send `/notifier` to it** from your web server, and add the `Link` header that tells other
   sites where your notifier is. For Caddy:

   ```caddy
   example.com {
   	header +Link `<https://example.com/notifier>; rel="webmention"`
   	@md path *.md
   	header @md >Content-Type "text/markdown; charset=utf-8"
   	handle /notifier* {
   		reverse_proxy 127.0.0.1:8790
   	}
   	# ...your existing lines (root, file_server)
   }
   ```

   For nginx:

   ```nginx
   location ~* \.md$ {
       types { }
       default_type text/markdown;
       add_header Link '<https://example.com/notifier>; rel="webmention"' always;
   }
   location /notifier {
       proxy_pass http://127.0.0.1:8790;
       proxy_set_header Host $host;
       proxy_set_header X-Forwarded-For $remote_addr;
       proxy_set_header X-Forwarded-Proto $scheme;
   }
   ```

   In nginx, an `add_header` inside a `location` replaces every `add_header` from the `server`
   block, so copy any you rely on into it. Can't change headers? Put `notifier:
   https://example.com/notifier` in each page's front matter, or `<link rel="webmention"
   href="https://example.com/notifier">` in each HTML page.

4. **Open `https://example.com/notifier/setup`** in a browser. Enter the setup code, your site's
   address and a password.

5. **Fill in the settings page:**
   - **Your site:** the folder your pages are served from, and where you write them.
   - **Email:** where to send notices, and how (see [Email](#email)). Press *Save and send a test
     email*.
   - **Your web server:** the lines above, with your own address filled in, and a *Check my site*
     button.
   - **Start automatically:** one button installs a systemd service, so the notifier starts with
     the machine.
   - **Obsidian:** the address and key for the Obsidian plugin.

That's it. From now on, the notifier looks at your pages folder every 15 seconds. When you publish a
page that links someone else's, it tells their notifier. When their pages link yours, you get an
email.

## Email

The settings page offers four ways, from easiest to last resort:

| Choice | What you need |
|---|---|
| **App password** | An account with Gmail, Fastmail, iCloud Mail or Yahoo Mail, and an app password made for the notifier. The page links to where each provider makes one. |
| **Mail server (SMTP)** | The server name, port and login of any other mail service. |
| **Built-in sender** | Nothing. It sends straight from your machine, but **most providers mark these messages as spam or refuse them**, and many hosting companies block it. Use it only if nothing else is possible, and check your spam folder. |
| **No email** | Notices wait on the notifier's Notices page and in the Obsidian plugin. |

The links in an email only open a page with the choice on it. Nothing is decided until you press
Approve or Deny there, so a mail scanner opening the link can't approve anything.

## Where you write

- **On the server, or anywhere else:** the notifier adds approved comments to your post files
  itself. If you write elsewhere and copy files to the server, copy the server's version back first
  (or write in Obsidian, below), so an approval isn't overwritten.
- **In Obsidian:** choose *In Obsidian* on the settings page. The plugin adds approved comments to
  your notes, and your next publish brings them to the server.

## Starting automatically

The *Start automatically* button on the settings page installs a systemd user service and lets it
run without anyone signed in, then hands over to it. If your system doesn't allow that, an
administrator can install a system service instead:

```sh
sudo notifier install-service --user YOURNAME --data /home/YOURNAME/.local/share/notifier
```

## Command line

```text
notifier [--data DIR] [--listen ADDRESS]      run it
notifier reset-password [--data DIR]          forget the password; prints a new setup code
sudo notifier install-service --user NAME     start it with the machine, as NAME
notifier --version
```

## For writing apps

Writing apps talk to the notifier with the key from the settings page
(`Authorization: Bearer <key>`):

| Call | What it does |
|---|---|
| `GET /notifier/api/status` | version, site, notifier address, where comments are written, notices waiting |
| `GET /notifier/api/notices` | the notices waiting for a decision |
| `POST /notifier/api/decide` | `{"id": "...", "decision": "approve" \| "deny" \| "dismiss"}` |
| `GET /notifier/api/approved?since=N` | changes to posts' `comments` lists since change `N` |
| `POST /notifier/api/send` | `{"page": "https://..."}`: send a page's notices now |

Details are in [SPEC.md](SPEC.md) §6.

## Security notes

- The notifier listens only on `127.0.0.1` unless told otherwise; your web server is its front door.
- It never reads private network addresses, so a notice can't make it probe your own network.
- Its data folder (`~/.local/share/notifier`) is readable only by you. The email password you enter
  is kept there, because the notifier needs it to send.
- Your password is stored as an Argon2 hash. Signing in is limited to 10 tries per quarter hour.
- A denied comment is remembered only as a hash, so it doesn't email you again.
- Notices nobody decided on are forgotten after 30 days.

## Build from source

```sh
cargo build --release
```

A static binary, as released: `cargo build --release --target x86_64-unknown-linux-musl` with
`musl-tools` installed and `CC_x86_64_unknown_linux_musl=musl-gcc`.

## Support

notifier is free and open. Niche-Knack also makes small, sharp, offline-first apps — see them at
[nk.tools](https://nk.tools).

Really believe in this project's potential and want to contribute to its
development? [Buy Me a Coffee](https://buymeacoffee.com/nicheknack).

## License

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
