//! Imports a Persistwise export (format `persistwise-export`,
//! version 1): web account exports and Persistwise Desktop archive exports.
//! The format is defined by the types and the reader below.
//!
//! The export is a `.zip` (or the same files unpacked into a folder):
//!
//! ```text
//! manifest.json
//! saved-copies/<archive_record_id>.html
//! ```
//!
//! Importing is idempotent: running it again with a newer export updates
//! what changed and adds what is new (keyed by the web app's ids), so a
//! local copy can be kept in sync until the web account is retired.
//!
//! Persistwise Desktop writes the same format for its own archive export
//! ([`crate::export`]), with optional fields (all `serde` defaults, so older
//! readers ignore them): per-item `remote_key`, `origin`, `uid`, a few page
//! details, and a `threads` list. This importer reads both.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Component, Path};

use crate::store::{NewPage, Store};
use crate::{text, util};

pub const FORMAT: &str = "persistwise-export";
pub const VERSION: u32 = 1;
const MAX_MANIFEST_BYTES: u64 = 256 * 1024 * 1024;
const MAX_COPY_BYTES: u64 = 200 * 1024 * 1024;

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Manifest {
    pub format: String,
    pub version: u32,
    pub exported_at: Option<String>,
    #[serde(default)]
    pub source: Source,
    #[serde(default)]
    pub feeds: Vec<ExFeed>,
    #[serde(default)]
    pub posts: Vec<ExPost>,
    /// Desktop exports: multi-page threads, each listing its posts (by
    /// manifest `id`) in page order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub threads: Vec<ExThread>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ExThread {
    pub url: String,
    pub title: Option<String>,
    pub saved_at: Option<String>,
    pub status: Option<String>,
    pub note: Option<String>,
    /// Manifest post ids, first page first.
    pub posts: Vec<i64>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct Source {
    pub app: Option<String>,
    pub host: Option<String>,
    pub app_version: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ExFeed {
    pub id: i64,
    pub url: String,
    pub name: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub last_polled_at: Option<String>,
    pub created_at: Option<String>,
    /// Desktop exports: the key this feed is matched by on import, instead
    /// of `<source.host>:feed:<id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_key: Option<String>,
    /// Desktop exports: `desktop` or `import`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ExPost {
    pub id: i64,
    pub feed_id: Option<i64>,
    pub guid: Option<String>,
    pub url: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub published_at: Option<String>,
    pub fetched_at: Option<String>,
    pub created_at: Option<String>,
    pub status: Option<String>,
    pub archive_record: Option<ExArchiveRecord>,
    pub saved_copy: Option<ExSavedCopy>,
    /// Desktop exports: the key this post is matched by on import, instead
    /// of `<source.host>:post:<id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_key: Option<String>,
    /// Desktop exports: `desktop`, `feed` or `import`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Desktop exports: the page's local id (32 hex digits), kept so a
    /// re-import into the same archive finds the page it came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_url: Option<String>,
    /// Content type of the page even when there is no saved copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// When an imported copy had its images and styles embedded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub localized_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets_inlined: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets_failed: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ExArchiveRecord {
    pub id: i64,
    pub original_url: Option<String>,
    pub status: Option<String>,
    pub wayback_url: Option<String>,
    pub wayback_submitted_at: Option<String>,
    pub wayback_failed_at: Option<String>,
    pub cid: Option<String>,
    pub pin_service: Option<String>,
    pub archived_at: Option<String>,
    pub pin_failed_at: Option<String>,
    pub last_error: Option<String>,
    /// Desktop exports: the Wayback and IPFS errors separately (the web app
    /// has one `last_error`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wayback_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipfs_error: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ExSavedCopy {
    /// Path inside the export, e.g. `saved-copies/42.html`.
    pub path: String,
    pub sha256: Option<String>,
    pub bytes: Option<u64>,
    pub content_type: Option<String>,
}

#[derive(Debug, Default, Serialize, Clone, PartialEq)]
pub struct Report {
    pub feeds_created: usize,
    pub feeds_updated: usize,
    pub pages_created: usize,
    pub pages_updated: usize,
    pub copies_saved: usize,
    pub copies_unchanged: usize,
    pub copies_missing: usize,
    #[serde(default)]
    pub threads: usize,
    pub problems: Vec<String>,
}

/// Where the export's files come from.
enum Source_ {
    Dir(std::path::PathBuf),
    Zip(zip::ZipArchive<std::fs::File>),
}

impl Source_ {
    fn open(path: &Path) -> Result<Self> {
        if path.is_dir() {
            return Ok(Self::Dir(path.to_path_buf()));
        }
        let f = std::fs::File::open(path)
            .with_context(|| format!("could not open {}", path.display()))?;
        let z = zip::ZipArchive::new(f).map_err(|_| anyhow!("that file is not a zip export"))?;
        Ok(Self::Zip(z))
    }

    fn read(&mut self, name: &str, max: u64) -> Result<Option<Vec<u8>>> {
        let rel = safe_rel(name).ok_or_else(|| anyhow!("unsafe path in export: {name}"))?;
        match self {
            Self::Dir(root) => {
                let p = root.join(&rel);
                if !p.is_file() {
                    return Ok(None);
                }
                if std::fs::metadata(&p)?.len() > max {
                    bail!("{name} is larger than allowed");
                }
                Ok(Some(std::fs::read(p)?))
            }
            Self::Zip(z) => {
                // Also accept exports whose files sit inside one top folder.
                let names: Vec<String> = z
                    .file_names()
                    .filter_map(|n| n.ok().map(|n| n.into_owned()))
                    .collect();
                let found = names
                    .iter()
                    .find(|n| n.as_str() == rel)
                    .or_else(|| {
                        names
                            .iter()
                            .find(|n| n.split_once('/').map(|(_, r)| r) == Some(rel.as_str()))
                    })
                    .cloned();
                let Some(found) = found else { return Ok(None) };
                let entry = z.by_name(&found)?;
                if entry.size() > max {
                    bail!("{name} is larger than allowed");
                }
                let mut buf = Vec::with_capacity(entry.size() as usize);
                entry.take(max + 1).read_to_end(&mut buf)?;
                if buf.len() as u64 > max {
                    bail!("{name} is larger than allowed");
                }
                Ok(Some(buf))
            }
        }
    }
}

/// Only plain relative paths, no `..`, no absolute paths, no backslashes.
fn safe_rel(name: &str) -> Option<String> {
    if name.is_empty() || name.contains('\\') || name.contains('\0') {
        return None;
    }
    let p = Path::new(name);
    if p.components().all(|c| matches!(c, Component::Normal(_))) {
        Some(name.to_string())
    } else {
        None
    }
}

pub fn read_manifest(path: &Path) -> Result<Manifest> {
    let mut src = Source_::open(path)?;
    parse_manifest(&mut src)
}

fn parse_manifest(src: &mut Source_) -> Result<Manifest> {
    let bytes = src
        .read("manifest.json", MAX_MANIFEST_BYTES)?
        .ok_or_else(|| anyhow!("no manifest.json in the export"))?;
    let m: Manifest = serde_json::from_slice(&bytes).context("manifest.json is not valid")?;
    if m.format != FORMAT {
        bail!(
            "this is not a Persistwise export (format is {:?})",
            m.format
        );
    }
    if m.version != VERSION {
        bail!(
            "this export is version {}; this app reads version {VERSION}",
            m.version
        );
    }
    Ok(m)
}

/// Imports (or re-syncs) an export into the local archive.
pub fn import(store: &Store, path: &Path) -> Result<Report> {
    let mut src = Source_::open(path)?;
    let m = parse_manifest(&mut src)?;
    let host = m
        .source
        .host
        .clone()
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| "persistwise.com".into());
    let mut report = Report::default();
    let mut feed_ids = std::collections::HashMap::new();

    for f in &m.feeds {
        let key = f
            .remote_key
            .clone()
            .filter(|k| !k.trim().is_empty())
            .unwrap_or_else(|| format!("{host}:feed:{}", f.id));
        let origin = f
            .origin
            .as_deref()
            .filter(|o| matches!(*o, "desktop" | "import"));
        let (id, created) = store.upsert_feed(
            &key,
            &f.url,
            f.name.as_deref(),
            f.kind.as_deref(),
            f.status.as_deref(),
            f.last_polled_at.as_deref(),
            f.created_at.as_deref(),
            origin,
        )?;
        feed_ids.insert(f.id, id);
        if created {
            report.feeds_created += 1;
        } else {
            report.feeds_updated += 1;
        }
    }

    let mut page_ids = std::collections::HashMap::new();
    for p in &m.posts {
        match import_post(store, &mut src, &host, p, &feed_ids, &mut report) {
            Ok(id) => {
                page_ids.insert(p.id, id);
            }
            Err(e) => report
                .problems
                .push(format!("post {} ({}): {e:#}", p.id, p.url)),
        }
    }

    for t in &m.threads {
        if let Err(e) = import_thread(store, t, &page_ids) {
            report
                .problems
                .push(format!("thread {:?} ({}): {e:#}", t.title, t.url));
        } else {
            report.threads += 1;
        }
    }
    Ok(report)
}

/// Rebuilds a thread from its posts, after they were imported. Idempotent:
/// if any of its pages is already in a thread, that thread is reused.
fn import_thread(
    store: &Store,
    t: &ExThread,
    page_ids: &std::collections::HashMap<i64, i64>,
) -> Result<()> {
    let pages: Vec<i64> = t
        .posts
        .iter()
        .filter_map(|id| page_ids.get(id).copied())
        .collect();
    if pages.is_empty() {
        bail!("none of its pages were imported");
    }
    let saved_at = t.saved_at.clone().unwrap_or_else(util::now);
    let status = match t.status.as_deref() {
        Some("partial") => "partial",
        _ => "complete",
    };
    let mut existing = None;
    for &pid in &pages {
        if let Some((tid, _)) = store.thread_of_page(pid)? {
            existing = Some(tid);
            break;
        }
    }
    let tid = match existing {
        Some(tid) => {
            store.set_thread_meta(
                tid,
                t.title.as_deref(),
                &saved_at,
                status,
                t.note.as_deref(),
            )?;
            tid
        }
        None => store.create_thread_at(
            &t.url,
            t.title.as_deref(),
            &saved_at,
            status,
            t.note.as_deref(),
        )?,
    };
    for (i, pid) in pages.iter().enumerate() {
        store.set_thread_page(tid, *pid, i as i64)?;
    }
    Ok(())
}

fn valid_uid(uid: &str) -> bool {
    uid.len() == 32 && uid.chars().all(|c| c.is_ascii_hexdigit())
}

fn import_post(
    store: &Store,
    src: &mut Source_,
    host: &str,
    p: &ExPost,
    feed_ids: &std::collections::HashMap<i64, i64>,
    report: &mut Report,
) -> Result<i64> {
    let key = p
        .remote_key
        .clone()
        .filter(|k| !k.trim().is_empty())
        .unwrap_or_else(|| format!("{host}:post:{}", p.id));
    let mut existing = store.page_by_remote_key(&key)?;
    // A desktop export imported back into the archive it came from: the
    // page is found by its local id.
    let uid = p.uid.as_deref().filter(|u| valid_uid(u));
    let mut uid_free = true;
    if let Some(uid) = uid {
        if let Some((page, rk)) = store.page_by_uid(uid)? {
            uid_free = false;
            if existing.is_none() && rk.as_deref().is_none_or(|k| k == key) {
                store.set_remote_key(page.id, &key)?;
                existing = Some(page);
            }
        }
    }
    // The same entry may already have been saved by local feed polling.
    if existing.is_none() {
        if let (Some(fid), Some(guid)) = (
            p.feed_id.and_then(|f| feed_ids.get(&f).copied()),
            p.guid.as_deref(),
        ) {
            if let Some(page) = store.page_by_feed_guid(fid, guid)? {
                store.set_remote_key(page.id, &key)?;
                existing = Some(page);
            }
        }
    }

    // The saved copy, verified against its checksum when one is given.
    let mut copy: Option<(Vec<u8>, String)> = None;
    if let Some(sc) = &p.saved_copy {
        match src.read(&sc.path, MAX_COPY_BYTES)? {
            Some(bytes) => {
                let sha = util::sha256_hex(&bytes);
                if let Some(want) = sc.sha256.as_deref() {
                    if !want.eq_ignore_ascii_case(&sha) {
                        bail!("saved copy {} does not match its checksum", sc.path);
                    }
                }
                copy = Some((bytes, sha));
            }
            None => report.copies_missing += 1,
        }
    }

    let content_type = p
        .saved_copy
        .as_ref()
        .and_then(|s| s.content_type.clone())
        .or_else(|| p.content_type.clone())
        .filter(|c| !c.trim().is_empty())
        .unwrap_or_else(|| "text/html".into());
    let ext = crate::capture::ext_for(&content_type);
    let body_text = match &copy {
        Some((bytes, _)) if ext == "html" => text::extract(&util::decode_html(bytes, None)).text,
        // Plain text and other text/* copies are searchable as they are.
        Some((bytes, _)) if content_type.starts_with("text/") => String::from_utf8_lossy(bytes)
            .chars()
            .take(text::MAX_TEXT_BYTES)
            .collect(),
        _ => String::new(),
    };
    let origin = match p.origin.as_deref() {
        Some(o @ ("desktop" | "feed" | "import")) => o.to_string(),
        _ => "import".to_string(),
    };
    let new = NewPage {
        url: p.url.clone(),
        final_url: p.final_url.clone(),
        title: p.title.clone(),
        author: p.author.clone(),
        feed_id: p.feed_id.and_then(|f| feed_ids.get(&f).copied()),
        guid: p.guid.clone(),
        published_at: p.published_at.clone(),
        saved_at: p.fetched_at.clone().or_else(|| p.created_at.clone()),
        content_type,
        body_text,
        assets_inlined: p.assets_inlined.unwrap_or(0),
        assets_failed: p.assets_failed.unwrap_or(0),
        origin,
        remote_key: Some(key),
    };

    let page = match existing {
        Some(page) => {
            // A copy this computer saved itself (fully inlined) is kept over
            // the web app's HTML; imported copies are refreshed when changed.
            // Same for an imported copy whose images were embedded since.
            let local_is_better = (page.origin != "import" || page.localized_at.is_some())
                && store.file_path(&page).is_some();
            let file = match &copy {
                Some(_) if local_is_better => {
                    report.copies_unchanged += 1;
                    None
                }
                Some((bytes, sha))
                    if page.sha256.as_deref() != Some(sha.as_str())
                        || store.file_path(&page).is_none() =>
                {
                    report.copies_saved += 1;
                    Some(store.write_file(&page.uid, ext, bytes)?)
                }
                Some(_) => {
                    report.copies_unchanged += 1;
                    None
                }
                None => None,
            };
            let wrote = file.is_some();
            store.update_imported_page(page.id, &new, file)?;
            if wrote && page.localized_at.is_none() {
                if let Some(at) = p.localized_at.as_deref() {
                    store.set_localized_at(page.id, at)?;
                }
            }
            report.pages_updated += 1;
            page
        }
        None => {
            // Keep the exported local id when this archive does not use it.
            let uid = match uid {
                Some(u) if uid_free => u.to_ascii_lowercase(),
                _ => util::new_uid(),
            };
            let file = match &copy {
                Some((bytes, _)) => {
                    report.copies_saved += 1;
                    Some(store.write_file(&uid, ext, bytes)?)
                }
                None => None,
            };
            report.pages_created += 1;
            let page = store.insert_page(new, file, &uid)?;
            if let Some(at) = p.localized_at.as_deref() {
                store.set_localized_at(page.id, at)?;
            }
            page
        }
    };

    // Wayback and IPFS results exactly as the web app recorded them.
    let ar = p.archive_record.as_ref();
    let wb_url = ar
        .and_then(|a| a.wayback_url.as_deref())
        .filter(|s| !s.is_empty());
    let cid = ar.and_then(|a| a.cid.as_deref()).filter(|s| !s.is_empty());
    let err = ar.and_then(|a| a.last_error.as_deref());
    let wb_err = ar.and_then(|a| a.wayback_error.as_deref()).or(err);
    let ipfs_err = ar.and_then(|a| a.ipfs_error.as_deref()).or(err);
    let wb_status = match (wb_url, ar.and_then(|a| a.wayback_failed_at.as_deref())) {
        (Some(_), _) => "done",
        (None, Some(_)) => "failed",
        _ => "off",
    };
    let ipfs_status = match (cid, ar.and_then(|a| a.pin_failed_at.as_deref())) {
        (Some(_), _) => "done",
        (None, Some(_)) => "failed",
        _ => "off",
    };
    store.set_backup_fields(
        page.id,
        (
            wb_status,
            wb_url,
            if wb_status == "failed" { wb_err } else { None },
            ar.and_then(|a| a.wayback_submitted_at.as_deref()),
        ),
        (
            ipfs_status,
            cid,
            ar.and_then(|a| a.pin_service.as_deref()),
            if ipfs_status == "failed" {
                ipfs_err
            } else {
                None
            },
            ar.and_then(|a| a.archived_at.as_deref()),
        ),
    )?;
    Ok(page.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_paths() {
        assert!(safe_rel("saved-copies/1.html").is_some());
        assert!(safe_rel("../etc/passwd").is_none());
        assert!(safe_rel("/etc/passwd").is_none());
        assert!(safe_rel("a\\b").is_none());
        assert!(safe_rel("saved-copies/../../x").is_none());
    }
}
