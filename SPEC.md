# Comments that travel: the format and the notifier

Version 0.1, December 2026.

This page describes how Markdown sites hold conversations without a comment server. A comment is
a page on its writer's own site. A post lists the comments its writer approved. A **notifier**
tells each writer when someone has commented. Everything travels as plain
[W3C Webmention](https://www.w3.org/TR/webmention/), so ordinary Webmention software can take part.

The key words MUST, SHOULD and MAY are used as in RFC 2119.

## 1. A comment

A comment is a Markdown page on the commenter's own site:

```markdown
---
title: "Re: Webmentions are live"
author: "Ben Lee"
inReplyTo: "https://ann.example/2026/12/14/webmentions-are-live.md"
pubDate: "Tue, 15 Dec 2026 14:05:00 GMT"
notifier: "https://ben.example/notifier"
---

Replying to [Webmentions are live](https://ann.example/2026/12/14/webmentions-are-live.md)

Me too!
```

| Field | Required | Meaning |
|---|---|---|
| `inReplyTo` | yes | The address of the page answered: a post, or another comment. |
| `notifier` | yes | Where notices about answers to **this** comment go (§4). |
| `title` | no | Usually `Re: ` and the title of the page answered. |
| `author` | no | The commenter's name. |
| `pubDate` | no | When it was written. RFC 822/2822 date-time; readers also accept RFC 3339 and `YYYY-MM-DD`. |
| `reaction` | no | One emoji and nothing else: the page is a reaction. At most 8 characters and 32 bytes, with no letters, digits or spaces. |

- The body MUST link the page answered, as the "Replying to" line does. That link is what a notifier
  checks, and it makes sense to readers that ignore front matter.
- A reaction has the same fields plus `reaction`, and a body of the emoji and the link.
- Field names are camelCase. Unknown fields are ignored.

## 2. A post and its `comments`

A post lists the comments its writer approved, in any order:

```markdown
---
title: "Webmentions are live"
notifier: "https://ann.example/notifier"
comments:
  - "https://ben.example/2026/12/15/re-webmentions-are-live.md"
  - "https://cat.example/notes/me-too.md"
  - "https://ann.example/2026/12/15/re-re-webmentions-are-live.md"
---
```

- `comments` holds addresses only. Comments, reactions, answers to comments, and pages that only
  mention the post all go in the one list, in any order.
- Each address appears once. The list holds at most 500.
- Only the post's writer adds to it or takes from it. Approving a comment adds it; nothing else does.
- The words always come from the comment's own site. The post's writer chooses what is shown, but
  can't change what it says, and a comment its writer deletes disappears everywhere.

## 3. Rebuilding a conversation

To show the conversation under a post, a reader:

1. Fetches every address in `comments`, following at most 5 redirects and reading at most 512 KiB
   of each. Addresses that answer 404 or 410, or can't be read, are left out.
2. Finds each comment's **parent**: its `inReplyTo`, resolved against the comment's own address. A
   page without `inReplyTo` (a blog post that mentions the post) has as its parent the first page of
   the conversation it links: the post, else a comment already kept.
3. Keeps a comment only when its parent is the post or another kept comment, repeating until
   nothing more is kept. This leaves out anything since edited to answer something else.
4. Builds the tree from the parents. Siblings are ordered oldest first by `pubDate`; those without
   a date come last, in address order.
5. Counts identical reactions under the same parent together, and shows them apart from the comments.
6. Shows each comment's words with the front matter and the leading "Replying to" line removed. For
   a page without `inReplyTo`, it shows the paragraph that links the conversation and what follows
   it, up to 700 characters.

Addresses are compared after URL parsing, without the fragment.

## 4. Notifiers

A **notifier** is a Webmention receiver that tells a writer about comments and lets them approve or
deny each one.

### 4.1 Finding a notifier

To find where to send a notice about a page, a sender reads that page and uses the first of:

1. the HTTP `Link` header with `rel="webmention"` (Webmention §3.1.2);
2. in Markdown front matter, `notifier`, else `webmention`;
3. in HTML, `<link rel="webmention">` or `<a rel="webmention">`.

Relative addresses are resolved against the page's address. A site SHOULD send the `Link` header
on every page, because that's what existing Webmention software reads first.

### 4.2 Who a comment tells

When a comment is published, edited or deleted, its site sends a Webmention (`source` = the comment,
`target` = the page answered) to:

1. the notifier of the page answered;
2. the notifier of the post at the top of the conversation, found by following `inReplyTo` upward
   (at most 8 steps), when it is a different notifier. So the post's writer can approve an answer to
   a comment as well.

A deleted comment answers 404 or 410. The notifier then takes it out of anything it was added to.

### 4.3 What a notifier accepts

A notifier:

- accepts a notice only when the target is a page of its writer's site, or a comment already
  approved under one of its writer's posts;
- checks the notice later, not while the sender waits, and answers `202 Accepted`;
- reads the source (at most 512 KiB, 5 redirects and 10 seconds, never private or loopback
  addresses), and accepts it only if the text contains the target address. In Markdown that is a
  plain search for the address, as the Webmention spec asks for documents that aren't HTML;
- limits how many notices one host may send;
- never shows anything from a notice until its writer approves it.

## 5. The notifier server

`notifier` is one program that does all of §4 for a Markdown site on an ordinary web server. It
listens on `127.0.0.1:8790` by default, behind the site's web server, which passes everything under
`/notifier` to it. Its address is `https://<site>/notifier`.

| Path | Who | What |
|---|---|---|
| `POST /notifier` | anyone | Takes a Webmention (`source`, `target`, form-encoded). `202`, `400`, `429`, or `503` before setup. |
| `GET /notifier` | anyone | A short page saying whose notifier this is. |
| `/notifier/setup` | the owner, once | Enter the setup code the program printed, then choose a password. |
| `/notifier/settings` | the owner | Site, pages folder, email, starting automatically, the Obsidian key. |
| `/notifier/notices` | the owner | Comments waiting, with Approve and Deny. |
| `/notifier/decide/<token>` | the owner, from an email | Shows one comment, with Approve and Deny buttons. |
| `/notifier/api/...` | the Obsidian plugin | §6. |

## 6. The API for writing apps

Every call carries `Authorization: Bearer <key>`, the key shown in the notifier's settings. Bodies
are JSON. Errors answer `4xx` with `{"error": "…"}`; a wrong or missing key answers `401`.

### `GET /notifier/api/status`

```json
{
  "version": "0.1.0",
  "site": "https://ann.example/",
  "notifier": "https://ann.example/notifier",
  "writes": "obsidian",
  "pending": 2
}
```

`writes` is where approved comments are written into posts: `"server"` (the notifier edits the
files in its pages folder) or `"obsidian"` (the writing app does, from `approved`).

### `GET /notifier/api/notices`

The notices waiting for a decision, newest first:

```json
{
  "notices": [
    {
      "id": "6f1c0a2d9e4b7c31",
      "kind": "comment",
      "source": "https://ben.example/2026/12/15/re-webmentions-are-live.md",
      "target": "https://ann.example/2026/12/14/webmentions-are-live.md",
      "post": "https://ann.example/2026/12/14/webmentions-are-live.md",
      "title": "Re: Webmentions are live",
      "author": "Ben Lee",
      "words": "Me too!",
      "reaction": null,
      "published": "Tue, 15 Dec 2026 14:05:00 GMT",
      "received": "2026-12-15T14:05:09Z"
    }
  ]
}
```

- `kind` is `comment`, `reaction`, `mention` (a page that links the post without `inReplyTo`), or
  `answer` (someone answered your comment under a post that isn't yours).
- `post` is the post whose `comments` an approval adds to. It is `null` for an `answer`, which can
  only be dismissed.
- `words` is at most 700 characters of plain text.

### `POST /notifier/api/decide`

```json
{ "id": "6f1c0a2d9e4b7c31", "decision": "approve" }
```

`decision` is `approve` or `deny`, or `dismiss` for an `answer`. Answers `{"ok": true}`. A notice
already decided, or one that doesn't exist, answers `404`.

### `GET /notifier/api/approved?since=<seq>`

Every change to any post's `comments`, after `seq` (start with `0`):

```json
{
  "items": [
    {
      "seq": 13,
      "action": "add",
      "post": "https://ann.example/2026/12/14/webmentions-are-live.md",
      "comment": "https://ben.example/2026/12/15/re-webmentions-are-live.md",
      "at": "2026-12-15T14:07:30Z"
    }
  ],
  "next": 13
}
```

`action` is `add` or `remove` (its writer deleted the comment, or it no longer links the post).
Applying an item twice changes nothing, so a writing app can apply them all and remember `next`.

- One answer holds at most 500 items. Ask again with `next` until `items` is empty; with no items,
  `next` equals `since`.
- `post` and `comment` are addresses as the sites serve them (http or https, no `#fragment`), for
  example ending in `.md`, so a writing app finds the post's note from its published address.
- A notifier set up again from nothing starts its feed over, with a new key. A writing app that is
  given a new key starts again from `0`.

### `POST /notifier/api/send`

```json
{ "page": "https://ann.example/2026/12/15/re-ben.md" }
```

Sends the notices for one page of the site now (§4.2), instead of waiting for the notifier to notice
the file changed. Answers `202` with `{"ok": true}`.
