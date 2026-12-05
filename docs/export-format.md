# Persistwise export format (`persistwise-export`, version 1)

**Export archive** in Persistwise Desktop (or `persistwise-desktop --export
<file.zip>`) writes your whole library as one zip in this format, and
**Import archive** (or `persistwise-desktop --import <file.zip|folder>`)
reads it back. This page describes what is in the zip, so you can check a
backup, read it with your own tools, or write a file Persistwise can import.

The source of truth is the code: `crates/core/src/export.rs` (writer) and
`crates/core/src/import.rs` (reader).

## What is in the zip

```text
persistwise-export-YYYY-MM-DD/
  manifest.json
  saved-copies/<id>.<ext>
  archive.warc.gz          (optional)
```

* Everything sits inside one top folder named after the export date. The
  importer also accepts the same files at the root of the zip, or unpacked
  into a folder.
* `manifest.json` lists feeds, pages and threads (below). It is written last.
* `saved-copies/<id>.<ext>` holds each saved copy **byte for byte** as it is
  stored in the archive. `<id>` is the page's `id` in the manifest; `<ext>`
  comes from the content type: `html` (`text/html`, `application/xhtml+xml`),
  `pdf`, `png`, `jpg`, `gif`, `webp`, `svg`, `txt`, `json`, `xml`, otherwise
  `bin`. Saved HTML is self-contained: its images, stylesheets, icons and
  fonts are inlined as `data:` URIs and scripts are removed.
* `archive.warc.gz` is added unless you untick "Also include a WARC file" (or
  pass `--no-warc`). See [WARC file](#warc-file). The importer does not read it.

Not in the export: `settings.json`, `secrets.json` (IPFS token or Pinata key)
and feed error messages. Back up the archive folder itself to keep those.

## `manifest.json`

```json
{
  "format": "persistwise-export",
  "version": 1,
  "exported_at": "2026-12-05T14:02:11Z",
  "source": { "app": "persistwise-desktop", "host": "persistwise-desktop", "app_version": "0.1.3" },
  "feeds": [ … ],
  "posts": [ … ],
  "threads": [ … ]
}
```

The importer refuses a file whose `format` is not `persistwise-export` or
whose `version` is not `1`. `source`, `feeds`, `posts` and `threads` may be
left out (they default to empty). Times are RFC 3339 strings.

### Feeds

| Field | Meaning |
| --- | --- |
| `id` | Number, unique within this file. Pages point at it with `feed_id`. |
| `url` | The feed's address. |
| `name` | Feed title, if known. |
| `kind` | Feed kind; feeds followed in the app are `blog`. |
| `status` | `active` or `paused`. |
| `last_polled_at` | When the feed was last checked. |
| `created_at` | When it was followed. |
| `remote_key` | The key the feed is matched by on import (see [Identity](#identity-and-re-importing)). Written as `persistwise-desktop:feed:<first 24 hex digits of the SHA-256 of the url>` for feeds followed on this computer. |
| `origin` | `desktop` (followed here) or `import` (came from an earlier import). |

### Posts (saved pages)

| Field | Meaning |
| --- | --- |
| `id` | Number, unique within this file. Also names the saved copy file. |
| `feed_id` | The feed it came from, or `null` for pages saved by hand. |
| `guid` | The feed entry's id, for posts from a feed. |
| `url` | The address that was saved. |
| `final_url` | The address after redirects, if different. |
| `title`, `author`, `published_at` | As found on the page or in the feed. |
| `fetched_at`, `created_at` | When the page was saved (both written with the same time). |
| `status` | `archived` (has a saved copy), `failed` (download failed) or `discovered` (no copy yet). |
| `content_type` | Content type of the page, also when there is no saved copy. |
| `saved_copy` | `{ "path", "sha256", "bytes", "content_type" }`, or `null`. `path` is relative to the manifest, e.g. `saved-copies/42.html`; `sha256` is the hex SHA-256 of the file. |
| `archive_record` | Wayback and IPFS details, or `null` when the page has none (below). |
| `remote_key` | The key the page is matched by on import. Written as `persistwise-desktop:post:<uid>` for pages saved on this computer. |
| `uid` | The page's local id (32 hex digits), so a re-import into the same archive finds it. |
| `origin` | `desktop` (saved by hand), `feed` (saved from a feed) or `import`. |
| `localized_at` | For imported copies: when their images and styles were embedded. |
| `assets_inlined`, `assets_failed` | How many images, styles, icons and fonts were inlined, and how many could not be fetched. |

`archive_record`:

| Field | Meaning |
| --- | --- |
| `id` | Same as the post's `id`. |
| `original_url` | The page's address. |
| `wayback_url` | The Wayback Machine snapshot, if there is one. |
| `wayback_submitted_at` | When it was sent to Save Page Now. |
| `wayback_failed_at` | Set when the Wayback backup failed. |
| `wayback_error` | Why it failed. |
| `cid` | IPFS content id, if pinned. |
| `pin_service` | `kubo` (your own node) or `pinata`. |
| `archived_at` | When it was pinned. |
| `pin_failed_at` | Set when pinning failed. |
| `ipfs_error` | Why it failed. |
| `last_error` | The Wayback error if that failed, otherwise the IPFS error. Read only when `wayback_error` or `ipfs_error` is missing. |
| `status` | Written as `null`; not used. |

On import a backup counts as done when `wayback_url` (or `cid`) is set, as
failed when only `wayback_failed_at` (or `pin_failed_at`) is set, and as off
otherwise.

### Threads

Pages saved with **Save the whole thread** are listed once each in `posts`
and grouped here:

| Field | Meaning |
| --- | --- |
| `url` | The address the thread was saved from. |
| `title` | Thread title. |
| `saved_at` | When it was last saved. |
| `status` | `complete` or `partial`. |
| `note` | Why it is partial, if it is. |
| `posts` | Post `id`s in page order, first page first. |

## Identity and re-importing

Importing is safe to repeat. Each feed and post is matched by its
`remote_key`; if that is missing, by `<source.host>:feed:<id>` or
`<source.host>:post:<id>`. A post whose `uid` is already in the archive, or
whose `feed_id` and `guid` match a post the archive already saved from that
feed, is also treated as the same post. Matched items are updated and new
ones are added; nothing in the archive is deleted.

When a matched page already has a saved copy that was made on this computer
(or an imported copy whose images have since been embedded), that copy is
kept. Otherwise the copy from the export replaces it if its SHA-256
differs. A saved copy whose `sha256` does not match its file is refused, and
the post is reported as a problem. Missing copy files are counted and
reported; the rest of the import goes on.

Limits: `manifest.json` up to 256 MB, each saved copy up to 200 MB. Paths in
the manifest must be plain relative paths (no `..`, no absolute paths, no
backslashes).

## WARC file

`archive.warc.gz` is WARC 1.1 for other web-archive tools. It holds one
`warcinfo` record and one `response` record per saved copy in the zip, each
record its own gzip member (the usual `.warc.gz` layout).

* `WARC-Target-URI` is the page's final address (or its address).
* `WARC-Date` is when the page was saved.
* The payload is the saved file exactly as stored, so HTML has its images,
  styles and fonts inlined. The HTTP headers are reconstructed
  (`HTTP/1.1 200 OK`, `Content-Type`, `Content-Length`), not the original ones.

It roughly doubles the size of the zip. Persistwise does not need it to
import.
