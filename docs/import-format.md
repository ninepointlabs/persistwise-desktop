# Persistwise export format (`persistwise-export`, version 1)

This is the file Persistwise Desktop imports. Two things make it:

* **Persistwise Desktop's Export archive** (sidebar, Settings → Storage, or
  `persistwise-desktop --export <file.zip>`): a backup or move of a whole
  desktop library. See [Desktop exports](#desktop-exports) below.
* **The one-time web migration script** `tools/web-export/export_archive.rb`
  (see `docs/web-migration.md`), to bring over a Persistwise web account; the
  web app itself has no export feature.

Both are version 1. Desktop exports only add optional fields, so a desktop
export still imports into an app that only knows the web format (as plain
pages, without thread grouping), and web exports import exactly as before.

A working web example is in `crates/core/tests/fixtures/export-v1/`.

## Container

A `.zip` file (or the same files in a plain folder):

```text
manifest.json
saved-copies/<archive_record_id>.html
```

The files may also sit inside one top-level folder in the zip
(`persistwise-export-2026-11-23/manifest.json`); the importer finds them.

Paths in the manifest are relative, use `/`, and may not contain `..`, a
leading `/` or a backslash. The importer only ever reads entries the manifest
names, so stray or hostile zip entries are ignored.

## `manifest.json`

```json
{
  "format": "persistwise-export",
  "version": 1,
  "exported_at": "2026-11-23T12:00:00Z",
  "source": { "app": "persistwise-web", "host": "persistwise.com", "app_version": "<git sha>" },
  "feeds": [ Feed, ... ],
  "posts": [ Post, ... ]
}
```

`source.host` scopes the ids: the importer keys records as
`<host>:feed:<id>` and `<host>:post:<id>`. It defaults to `persistwise.com`.
A feed or post with its own `remote_key` (desktop exports) is keyed by that
instead.

### Feed (one row of the web app's `feeds` table, minus `user_id`)

| field | type | notes |
| --- | --- | --- |
| `id` | integer | web `feeds.id` |
| `url` | string | feed URL |
| `name` | string or null | |
| `kind` | string or null | `blog`, `newsletter`, `social` |
| `status` | string or null | `active`, `paused`, `errored` |
| `last_polled_at` | RFC 3339 or null | |
| `created_at` | RFC 3339 or null | |

`last_error` is deliberately left out (it can contain server details).

### Post (one row of `posts`, with its `archive_records` row and saved copy)

| field | type | notes |
| --- | --- | --- |
| `id` | integer | web `posts.id` |
| `feed_id` | integer or null | web `feeds.id` |
| `guid`, `url`, `title`, `author` | string / null | |
| `published_at`, `fetched_at`, `created_at` | RFC 3339 or null | |
| `status` | string or null | `discovered`, `fetched`, `archiving`, `archived`, `failed` |
| `archive_record` | object or null | see below |
| `saved_copy` | object or null | null when the web app never stored a copy |

`archive_record` (from `archive_records`):

| field | notes |
| --- | --- |
| `id` | web `archive_records.id` (used to name the saved copy) |
| `original_url`, `status` | |
| `wayback_url`, `wayback_submitted_at`, `wayback_failed_at` | |
| `cid`, `pin_service`, `archived_at`, `pin_failed_at` | `pin_service` is `pinata` or `lighthouse` |
| `last_error` | shown on the desktop when a step failed |

`wayback_job_id` is not exported (it is only meaningful to the web app's SPN2 polling).

`saved_copy`:

| field | notes |
| --- | --- |
| `path` | e.g. `saved-copies/101.html` |
| `sha256` | lowercase hex of the file; the importer refuses a mismatch |
| `bytes` | file size |
| `content_type` | `text/html` from the web app; desktop exports give the real type (`application/pdf`, `image/png`, ...) |

## Desktop exports

Written by Persistwise Desktop's Export archive. Same container and fields as
above, with `source` set to
`{ "app": "persistwise-desktop", "host": "persistwise-desktop", "app_version": "<version>" }`
and these optional additions (all may be absent; unknown fields are ignored):

* Files sit in one top-level folder, `persistwise-export-YYYY-MM-DD/`.
* Saved copies are named `saved-copies/<id>.<ext>` with the extension of
  their type (`.html`, `.pdf`, `.png`, ...), byte for byte as stored.
* `archive.warc.gz`: a WARC 1.1 file (one gzip member per record) with a
  `warcinfo` record and one `response` record per saved copy
  (`WARC-Target-URI` = the page's final address, or its address;
  `WARC-Date` = when it was saved; payload = the saved file). The HTTP headers
  in it are reconstructed (status 200, content type, length), not the
  original ones. The importer does not read it.

`id` and `feed_id` are the exporting archive's local ids. They are unique in
the file, which is all references inside it need; identity across archives
is `remote_key`.

Feed:

| field | notes |
| --- | --- |
| `remote_key` | the key the importer matches the feed by. A feed that came from an import keeps its original key (e.g. `persistwise.com:feed:7`); one followed on the desktop gets `persistwise-desktop:feed:<first 24 hex of sha256(url)>` |
| `origin` | `desktop` or `import` |

Post:

| field | notes |
| --- | --- |
| `remote_key` | the key the importer matches the post by. A page that came from an import keeps its original key (e.g. `persistwise.com:post:501`), so a later web export still updates it; others get `persistwise-desktop:post:<uid>` |
| `uid` | the page's 32-hex-digit local id. A new page keeps it when it is free; importing back into the archive the export came from finds the page by it, so nothing is duplicated |
| `origin` | `desktop`, `feed` or `import` (defaults to `import` when absent) |
| `final_url` | the address after redirects |
| `content_type` | the page's type, also when there is no saved copy |
| `localized_at` | when an imported copy had its images embedded, so it is not done again |
| `assets_inlined`, `assets_failed` | counts shown in the reader |

`archive_record` may also carry `wayback_error` and `ipfs_error` (the web app
has one `last_error` for both); `last_error` is still filled for older
readers. `status` and `id` there are informational.

Thread (new top-level array `threads`):

```json
{ "url": "https://forum.example/t/1", "title": "A thread", "saved_at": "2026-12-01T09:00:00Z",
  "status": "complete", "note": null, "posts": [12, 13, 14] }
```

`posts` lists the manifest post `id`s in page order. After the posts are
imported, the importer puts those pages into one thread in that order. If any
of them is already in a thread, that thread is reused, so importing again
does not add a second one. `status` is `complete` or `partial`; `note` says
why a thread is partial.

What is never in a desktop export: `settings.json`, `secrets.json` (keys and
tokens) and feed `last_error`. Back up the archive folder to keep those.

## What the importer does

* Feeds and posts are upserted by their `remote_key`, or `<host>:<kind>:<id>`. Importing the same or a
  newer export again updates titles, statuses and links, writes saved copies
  whose checksum changed, and adds new posts. Nothing is duplicated.
* Wayback/IPFS fields are copied as recorded: a `wayback_url` shows as
  "Wayback ✓", a `wayback_failed_at` without a URL as "Wayback failed" with
  `last_error`; the same for `cid` / `pin_failed_at`.
* Saved copies are indexed for full-text search (HTML and other text types).
* Threads are rebuilt from `threads`, in order.
* One bad post (checksum mismatch, unsafe path) is skipped and reported; the
  rest of the import continues. A missing file is counted, not fatal.
* The desktop app never deletes local pages because they vanished from a newer
  export.

Run it from the app (Import archive) or headless:

```sh
persistwise-desktop --import ~/Downloads/persistwise-export.zip
```

which prints a JSON report and exits 0 (all good), 3 (some posts skipped) or 1 (failed).
