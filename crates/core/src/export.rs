//! Exports the whole archive as a `persistwise-export` zip (version 1), the
//! same format [`crate::import`] reads, so a library can be backed up or
//! moved to another computer and imported again without duplicates.
//!
//! What goes in: feeds, pages (with their Wayback/IPFS details), every
//! saved copy byte for byte, and thread grouping. What does not: settings,
//! keys and tokens (`settings.json`, `secrets.json`) and feed error text.
//! Back up the archive folder itself to keep those.
//!
//! Optionally an `archive.warc.gz` (WARC 1.1, one response record per saved
//! copy) is added for other web-archive tools. The importer ignores it.

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use std::io::{Read, Write};
use std::path::Path;

use crate::import::{
    ExArchiveRecord, ExFeed, ExPost, ExSavedCopy, ExThread, Manifest, Source, FORMAT, VERSION,
};
use crate::store::{Page, Store};
use crate::util;

/// `source.host` of desktop exports, and the host part of keys made for
/// pages and feeds that have none yet.
pub const DESKTOP_HOST: &str = "persistwise-desktop";

#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// Put every file inside this one top-level folder (the importer finds
    /// them either way). `None` writes them at the root of the zip.
    pub top_folder: Option<String>,
    /// Also write `archive.warc.gz`.
    pub warc: bool,
    pub app_version: String,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            top_folder: None,
            warc: true,
            app_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

/// `persistwise-export-YYYY-MM-DD`, for the file name and top folder.
pub fn default_name() -> String {
    format!(
        "persistwise-export-{}",
        chrono::Local::now().format("%Y-%m-%d")
    )
}

#[derive(Debug, Default, Serialize, Clone, PartialEq)]
pub struct ExportReport {
    pub path: String,
    pub feeds: usize,
    pub posts: usize,
    pub threads: usize,
    pub copies: usize,
    /// Pages that should have had a saved file but it could not be read.
    pub copies_missing: usize,
    pub warc_records: usize,
    pub bytes: u64,
    pub problems: Vec<String>,
}

/// Progress of a running export, for the UI.
#[derive(Debug, Clone, Serialize)]
pub struct ExportProgress {
    /// `copies`, `warc` or `manifest`.
    pub stage: &'static str,
    pub done: usize,
    pub total: usize,
}

/// The key a page is matched by on import. Pages that came from an import
/// keep theirs (so the original source can still re-sync them); others get
/// one under [`DESKTOP_HOST`] built from their random local id, which is
/// stable across exports and unique across archives.
pub fn page_key(page: &Page, remote_key: Option<&str>) -> String {
    match remote_key.filter(|k| !k.trim().is_empty()) {
        Some(k) => k.to_string(),
        None => format!("{DESKTOP_HOST}:post:{}", page.uid),
    }
}

/// Like [`page_key`] for feeds: a feed followed on this computer is keyed by
/// a hash of its address, so the same feed in two archives is one feed.
pub fn feed_key(url: &str, remote_key: Option<&str>) -> String {
    match remote_key.filter(|k| !k.trim().is_empty()) {
        Some(k) => k.to_string(),
        None => format!(
            "{DESKTOP_HOST}:feed:{}",
            &util::sha256_hex(url.as_bytes())[..24]
        ),
    }
}

/// Only plain folder names (letters, digits, `-`, `_`, `.`), never `..`.
fn safe_folder(name: &str) -> Option<String> {
    let n = name.trim();
    let ok = !n.is_empty()
        && n != "."
        && n != ".."
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    ok.then(|| n.to_string())
}

/// Writes the export to `dest`. A page whose saved file cannot be read is
/// listed without a copy and reported; the rest goes on. If writing the zip
/// itself fails, the partial file is removed.
pub fn export(
    store: &Store,
    dest: &Path,
    opts: &ExportOptions,
    progress: &mut dyn FnMut(ExportProgress),
) -> Result<ExportReport> {
    let file = std::fs::File::create(dest)
        .with_context(|| format!("could not create {}", dest.display()))?;
    match write_zip(store, file, opts, progress) {
        Ok(mut r) => {
            r.path = dest.display().to_string();
            r.bytes = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
            Ok(r)
        }
        Err(e) => {
            let _ = std::fs::remove_file(dest);
            Err(e)
        }
    }
}

fn write_zip<W: Write + std::io::Seek>(
    store: &Store,
    out: W,
    opts: &ExportOptions,
    progress: &mut dyn FnMut(ExportProgress),
) -> Result<ExportReport> {
    let prefix = match &opts.top_folder {
        Some(f) => format!(
            "{}/",
            safe_folder(f).ok_or_else(|| anyhow!("unusable folder name {f:?}"))?
        ),
        None => String::new(),
    };
    let mut report = ExportReport::default();
    let mut zw = zip::ZipWriter::new(out);
    let base = zip::write::SimpleFileOptions::default()
        .large_file(true)
        .last_modified_time(zip_now());
    let deflate = base.compression_method(zip::CompressionMethod::Deflated);
    let stored = base.compression_method(zip::CompressionMethod::Stored);

    // Feeds. `id` is the local id: unique within this file, which is all
    // the importer needs; `remote_key` is the identity across archives.
    let mut feeds = Vec::new();
    for (f, rk) in store.feeds_for_export()? {
        feeds.push(ExFeed {
            id: f.id,
            remote_key: Some(feed_key(&f.url, rk.as_deref())),
            origin: Some(f.origin.clone()),
            url: f.url,
            name: f.name,
            kind: f.kind,
            status: f.status,
            last_polled_at: f.last_polled_at,
            created_at: Some(f.created_at),
            // last_error is left out: it can contain server details.
        });
    }
    report.feeds = feeds.len();

    // Posts, with their saved copies written as we go.
    let rows = store.pages_for_export()?;
    let total = rows.len();
    let mut posts = Vec::with_capacity(total);
    // Pages whose copy went into the zip, for the WARC pass.
    let mut warc_items: Vec<i64> = Vec::new();
    for (i, (page, rk)) in rows.iter().enumerate() {
        progress(ExportProgress {
            stage: "copies",
            done: i,
            total,
        });
        let saved_copy = match &page.local_path {
            None => None,
            Some(_) => match read_copy(store, page) {
                Ok(bytes) => {
                    let ext = crate::capture::ext_for(&page.content_type);
                    let path = format!("saved-copies/{}.{ext}", page.id);
                    zw.start_file(format!("{prefix}{path}"), deflate)?;
                    zw.write_all(&bytes)?;
                    report.copies += 1;
                    warc_items.push(page.id);
                    Some(ExSavedCopy {
                        path,
                        sha256: Some(util::sha256_hex(&bytes)),
                        bytes: Some(bytes.len() as u64),
                        content_type: Some(page.content_type.clone()),
                    })
                }
                Err(e) => {
                    report.copies_missing += 1;
                    report.problems.push(format!(
                        "{} ({}): saved copy not exported: {e:#}",
                        page.title.as_deref().unwrap_or("untitled"),
                        page.url
                    ));
                    None
                }
            },
        };
        posts.push(post_for(page, rk.as_deref(), saved_copy));
    }
    report.posts = posts.len();

    // Threads, by manifest post id in page order.
    let mut threads = Vec::new();
    for tid in store.thread_ids()? {
        let Some(t) = store.thread(tid)? else {
            continue;
        };
        if t.pages.is_empty() {
            continue;
        }
        threads.push(ExThread {
            url: t.url,
            title: t.title,
            saved_at: Some(t.saved_at),
            status: Some(t.status),
            note: t.note,
            posts: t.pages.iter().map(|p| p.id).collect(),
        });
    }
    report.threads = threads.len();

    if opts.warc && !warc_items.is_empty() {
        zw.start_file(format!("{prefix}archive.warc.gz"), stored)?;
        let n = warc_items.len();
        write_warcinfo(&mut zw, &opts.app_version)?;
        for (i, id) in warc_items.iter().enumerate() {
            progress(ExportProgress {
                stage: "warc",
                done: i,
                total: n,
            });
            // Read back from the archive (copies are not kept in memory).
            let Some(page) = store.page(*id)? else {
                continue;
            };
            let Ok(bytes) = read_copy(store, &page) else {
                continue;
            };
            let url = page.final_url.as_deref().unwrap_or(&page.url);
            write_warc_response(&mut zw, url, &page.saved_at, &page.content_type, &bytes)?;
            report.warc_records += 1;
        }
    }

    progress(ExportProgress {
        stage: "manifest",
        done: 0,
        total: 1,
    });
    let manifest = Manifest {
        format: FORMAT.into(),
        version: VERSION,
        exported_at: Some(util::now()),
        source: Source {
            app: Some("persistwise-desktop".into()),
            host: Some(DESKTOP_HOST.into()),
            app_version: Some(opts.app_version.clone()),
        },
        feeds,
        posts,
        threads,
    };
    zw.start_file(format!("{prefix}manifest.json"), deflate)?;
    zw.write_all(&serde_json::to_vec_pretty(&manifest)?)?;
    zw.finish()?.flush()?;
    Ok(report)
}

/// The local time as a zip timestamp (zip has no time zones).
fn zip_now() -> zip::DateTime {
    use chrono::{Datelike, Timelike};
    let n = chrono::Local::now();
    zip::DateTime::from_date_and_time(
        n.year().clamp(1980, 2107) as u16,
        n.month() as u8,
        n.day() as u8,
        n.hour() as u8,
        n.minute() as u8,
        n.second().min(58) as u8,
    )
    .unwrap_or_default()
}

fn read_copy(store: &Store, page: &Page) -> Result<Vec<u8>> {
    let path = store
        .file_path(page)
        .ok_or_else(|| anyhow!("the file is missing from the archive folder"))?;
    let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(bytes)
}

fn post_for(page: &Page, remote_key: Option<&str>, saved_copy: Option<ExSavedCopy>) -> ExPost {
    let wb_failed = page.wayback_status == "failed";
    let ipfs_failed = page.ipfs_status == "failed";
    let has_backup = page.wayback_url.is_some()
        || page.cid.is_some()
        || wb_failed
        || ipfs_failed
        || page.wayback_at.is_some()
        || page.ipfs_at.is_some();
    let archive_record = has_backup.then(|| ExArchiveRecord {
        id: page.id,
        original_url: Some(page.url.clone()),
        status: None,
        wayback_url: page.wayback_url.clone(),
        wayback_submitted_at: page.wayback_at.clone(),
        // A failure needs a time for the importer to see it as one.
        wayback_failed_at: wb_failed.then(|| {
            page.wayback_at
                .clone()
                .unwrap_or_else(|| page.saved_at.clone())
        }),
        cid: page.cid.clone(),
        pin_service: page.pin_service.clone(),
        archived_at: page.ipfs_at.clone(),
        pin_failed_at: ipfs_failed.then(|| {
            page.ipfs_at
                .clone()
                .unwrap_or_else(|| page.saved_at.clone())
        }),
        last_error: if wb_failed {
            page.wayback_error.clone()
        } else if ipfs_failed {
            page.ipfs_error.clone()
        } else {
            None
        },
        wayback_error: wb_failed.then(|| page.wayback_error.clone()).flatten(),
        ipfs_error: ipfs_failed.then(|| page.ipfs_error.clone()).flatten(),
    });
    let status = if page.local_path.is_some() {
        "archived"
    } else if page.capture_error.is_some() {
        "failed"
    } else {
        "discovered"
    };
    ExPost {
        id: page.id,
        feed_id: page.feed_id,
        guid: page.guid.clone(),
        url: page.url.clone(),
        title: page.title.clone(),
        author: page.author.clone(),
        published_at: page.published_at.clone(),
        fetched_at: Some(page.saved_at.clone()),
        created_at: Some(page.saved_at.clone()),
        status: Some(status.into()),
        archive_record,
        saved_copy,
        remote_key: Some(page_key(page, remote_key)),
        origin: Some(page.origin.clone()),
        uid: Some(page.uid.clone()),
        final_url: page.final_url.clone(),
        content_type: Some(page.content_type.clone()),
        localized_at: page.localized_at.clone(),
        assets_inlined: Some(page.assets_inlined),
        assets_failed: Some(page.assets_failed),
    }
}

// ---------- WARC 1.1 ----------

fn warc_uuid() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "<urn:uuid:{}-{}-{}-{}-{}>",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// WARC-Date wants `YYYY-MM-DDThh:mm:ssZ`.
fn warc_date(s: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|d| {
            d.with_timezone(&chrono::Utc)
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string()
        })
        .unwrap_or_else(|_| util::now())
}

/// Header values must stay on one line.
fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// One WARC record as its own gzip member (the usual `.warc.gz` layout).
fn write_warc_record(
    out: &mut dyn Write,
    headers: &[(&str, String)],
    block: &[&[u8]],
) -> Result<()> {
    let len: usize = block.iter().map(|b| b.len()).sum();
    let mut gz = flate2::write::GzEncoder::new(out, flate2::Compression::default());
    gz.write_all(b"WARC/1.1\r\n")?;
    for (k, v) in headers {
        write!(gz, "{k}: {}\r\n", one_line(v))?;
    }
    write!(gz, "Content-Length: {len}\r\n\r\n")?;
    for b in block {
        gz.write_all(b)?;
    }
    gz.write_all(b"\r\n\r\n")?;
    gz.finish()?;
    Ok(())
}

fn write_warcinfo(out: &mut dyn Write, version: &str) -> Result<()> {
    let info = format!(
        "software: persistwise-desktop/{version}\r\nformat: WARC File Format 1.1\r\n\
         description: Saved copies from a Persistwise Desktop archive. Payloads are the saved \
         files exactly as stored (HTML has its images, styles and fonts inlined); HTTP headers \
         are reconstructed, not the original ones.\r\n"
    );
    write_warc_record(
        out,
        &[
            ("WARC-Type", "warcinfo".into()),
            ("WARC-Record-ID", warc_uuid()),
            ("WARC-Date", util::now()),
            ("WARC-Filename", "archive.warc.gz".into()),
            ("Content-Type", "application/warc-fields".into()),
        ],
        &[info.as_bytes()],
    )
}

fn write_warc_response(
    out: &mut dyn Write,
    url: &str,
    saved_at: &str,
    content_type: &str,
    payload: &[u8],
) -> Result<()> {
    let ct = if content_type == "text/html" {
        "text/html; charset=utf-8"
    } else {
        content_type
    };
    let http = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\n\r\n",
        one_line(ct),
        payload.len()
    );
    write_warc_record(
        out,
        &[
            ("WARC-Type", "response".into()),
            ("WARC-Record-ID", warc_uuid()),
            ("WARC-Date", warc_date(saved_at)),
            ("WARC-Target-URI", url.into()),
            ("Content-Type", "application/http; msgtype=response".into()),
        ],
        &[http.as_bytes(), payload],
    )
}

/// Reads the response records back out of an `archive.warc.gz` (for tests
/// and checks): (target URI, payload).
pub fn read_warc(gz: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut data = Vec::new();
    flate2::read::MultiGzDecoder::new(gz).read_to_end(&mut data)?;
    let mut out = Vec::new();
    let mut rest = &data[..];
    while !rest.is_empty() {
        let head_end = find(rest, b"\r\n\r\n").ok_or_else(|| anyhow!("truncated WARC header"))?;
        let head = std::str::from_utf8(&rest[..head_end])?;
        if !head.starts_with("WARC/1.1") {
            bail!("not a WARC 1.1 record");
        }
        let field = |name: &str| {
            head.lines()
                .find_map(|l| l.strip_prefix(&format!("{name}: ")).map(str::to_string))
        };
        let len: usize = field("Content-Length")
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| anyhow!("WARC record without Content-Length"))?;
        let block = &rest[head_end + 4..head_end + 4 + len];
        if field("WARC-Type").as_deref() == Some("response") {
            let body_at = find(block, b"\r\n\r\n").ok_or_else(|| anyhow!("no HTTP header"))? + 4;
            out.push((
                field("WARC-Target-URI").unwrap_or_default(),
                block[body_at..].to_vec(),
            ));
        }
        rest = &rest[head_end + 4 + len + 4..];
    }
    Ok(out)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names_are_plain() {
        assert_eq!(
            safe_folder("persistwise-export-2026-12-02").as_deref(),
            Some("persistwise-export-2026-12-02")
        );
        assert!(safe_folder("..").is_none());
        assert!(safe_folder("a/b").is_none());
        assert!(safe_folder("a\\b").is_none());
        assert!(safe_folder("").is_none());
    }

    #[test]
    fn warc_round_trip() {
        let mut buf = Vec::new();
        write_warcinfo(&mut buf, "test").unwrap();
        write_warc_response(
            &mut buf,
            "https://a.test/x",
            "2026-03-01T09:15:00Z",
            "text/html",
            b"<p>hi\r\n\r\nthere</p>",
        )
        .unwrap();
        let recs = read_warc(&buf).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].0, "https://a.test/x");
        assert_eq!(recs[0].1, b"<p>hi\r\n\r\nthere</p>");
        assert_eq!(
            warc_date("2026-03-01T09:15:00+00:00"),
            "2026-03-01T09:15:00Z"
        );
    }
}
