# Changelog

## 0.1.0 — 2026-12-15

First release.

- Takes Webmentions for a site at `/notifier`, checks them, and emails the writer an Approve / Deny
  choice for each comment, reaction or mention.
- Approving adds the comment's address to the post's front matter `comments` list; denying forgets it.
- Sends Webmentions for the site's own pages whenever they are added, changed or deleted, and tells
  the post at the top of a conversation too.
- Set up and configured in the browser: a one-time setup code, a password, email through an app
  password (Gmail, Fastmail, iCloud Mail, Yahoo Mail), any SMTP server, or a built-in sender as a
  last resort; web server lines for Caddy and nginx; starting automatically with systemd.
- An API for writing apps, used by the Obsidian plugin.
