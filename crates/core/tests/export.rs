//! Archive export: round trips through the importer, no network.

use persistwise_core::export::{export, read_warc, ExportOptions, ExportReport};
use persistwise_core::import::{import, read_manifest, Report};
use persistwise_core::store::{NewPage, Page, Store};
use persistwise_core::util;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/export-v1")
}

fn opts() -> ExportOptions {
    ExportOptions {
        app_version: "test".into(),
        ..Default::default()
    }
}

fn export_to(store: &Store, dir: &Path, name: &str, o: &ExportOptions) -> (PathBuf, ExportReport) {
    let dest = dir.join(name);
    let mut seen = 0;
    let r = export(store, &dest, o, &mut |_| seen += 1).unwrap();
    assert!(seen > 0, "progress is reported");
    (dest, r)
}

/// Every entry name in the zip, and the bytes of one.
fn zip_names(path: &Path) -> Vec<String> {
    let z = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    z.file_names().map(|n| n.unwrap().to_string()).collect()
}

fn zip_entry(path: &Path, name: &str) -> Vec<u8> {
    let mut z = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut e = z.by_name(name).unwrap();
    let mut out = Vec::new();
    e.read_to_end(&mut out).unwrap();
    out
}

/// A comparable view of a page: everything a round trip must keep.
#[derive(Debug, PartialEq)]
struct View {
    url: String,
    final_url: Option<String>,
    title: Option<String>,
    author: Option<String>,
    feed: Option<String>,
    guid: Option<String>,
    published_at: Option<String>,
    saved_at: String,
    content_type: String,
    sha256: Option<String>,
    size: Option<i64>,
    wayback: (String, Option<String>, Option<String>, Option<String>),
    ipfs: (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ),
    origin: String,
    localized_at: Option<String>,
    thread: Option<(Option<String>, i64, i64, Option<String>)>,
}

fn view(p: &Page) -> View {
    View {
        url: p.url.clone(),
        final_url: p.final_url.clone(),
        title: p.title.clone(),
        author: p.author.clone(),
        feed: p.feed_name.clone(),
        guid: p.guid.clone(),
        published_at: p.published_at.clone(),
        saved_at: p.saved_at.clone(),
        content_type: p.content_type.clone(),
        sha256: p.sha256.clone(),
        size: p.size_bytes,
        wayback: (
            p.wayback_status.clone(),
            p.wayback_url.clone(),
            p.wayback_error.clone(),
            p.wayback_at.clone(),
        ),
        ipfs: (
            p.ipfs_status.clone(),
            p.cid.clone(),
            p.pin_service.clone(),
            p.ipfs_error.clone(),
            p.ipfs_at.clone(),
        ),
        origin: p.origin.clone(),
        localized_at: p.localized_at.clone(),
        thread: p.thread_id.map(|_| {
            (
                p.thread_title.clone(),
                p.thread_page.unwrap(),
                p.thread_page_count.unwrap(),
                p.thread_status.clone(),
            )
        }),
    }
}

/// All pages, keyed by url (unique in these tests).
fn all(store: &Store) -> BTreeMap<String, View> {
    let mut out = BTreeMap::new();
    for (p, _) in store.pages_for_export().unwrap() {
        out.insert(
            format!("{}#{}", p.url, p.thread_page.unwrap_or(0)),
            view(&p),
        );
    }
    out
}

/// url, name, kind, status, origin, page count.
type FeedView = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    i64,
);

fn feeds(store: &Store) -> Vec<FeedView> {
    let mut v: Vec<_> = store
        .feeds()
        .unwrap()
        .into_iter()
        .map(|f| (f.url, f.name, f.kind, f.status, f.origin, f.page_count))
        .collect();
    v.sort();
    v
}

fn search(store: &Store, q: &str) -> Vec<String> {
    let mut v: Vec<String> = store
        .list_pages(Some(q), None, 50, 0)
        .unwrap()
        .into_iter()
        .map(|p| p.url)
        .collect();
    v.sort();
    v
}

fn bytes_of(store: &Store, p: &Page) -> Vec<u8> {
    std::fs::read(store.file_path(p).unwrap()).unwrap()
}

fn assert_no_new(r: &Report) {
    assert_eq!(r.pages_created, 0, "{r:?}");
    assert_eq!(r.feeds_created, 0, "{r:?}");
    assert!(r.problems.is_empty(), "{r:?}");
}

#[test]
fn fixture_survives_export_and_reimport() {
    let dir = tempfile::tempdir().unwrap();
    let a = Store::open(dir.path().join("a")).unwrap();
    import(&a, &fixture()).unwrap();

    let (zip, rep) = export_to(&a, dir.path(), "a.zip", &opts());
    assert_eq!((rep.feeds, rep.posts, rep.copies), (2, 3, 2));
    assert_eq!(rep.copies_missing, 0);
    assert!(rep.problems.is_empty());

    // The manifest is still a plain version 1 export.
    let m = read_manifest(&zip).unwrap();
    assert_eq!(m.format, "persistwise-export");
    assert_eq!(m.version, 1);
    assert_eq!(m.source.app.as_deref(), Some("persistwise-desktop"));
    assert_eq!(m.source.host.as_deref(), Some("persistwise-desktop"));
    // Keys from the original export survive.
    let keys: Vec<_> = m
        .posts
        .iter()
        .filter_map(|p| p.remote_key.clone())
        .collect();
    assert!(
        keys.contains(&"persistwise.example:post:501".to_string()),
        "{keys:?}"
    );
    assert!(m
        .feeds
        .iter()
        .any(|f| f.remote_key.as_deref() == Some("persistwise.example:feed:7")));
    for p in &m.posts {
        if let Some(sc) = &p.saved_copy {
            assert_eq!(sc.content_type.as_deref(), Some("text/html"));
            assert_eq!(sc.sha256.as_deref().unwrap().len(), 64);
        }
    }

    let b = Store::open(dir.path().join("b")).unwrap();
    let r = import(&b, &zip).unwrap();
    assert_eq!(
        (r.feeds_created, r.pages_created, r.copies_saved),
        (2, 3, 2),
        "{r:?}"
    );
    assert!(r.problems.is_empty());
    assert_eq!(all(&a), all(&b));
    assert_eq!(feeds(&a), feeds(&b));
    for q in ["compost patience", "lighthouses", "Example Letters"] {
        assert_eq!(search(&a, q), search(&b, q), "search {q}");
        assert!(!search(&b, q).is_empty());
    }
    // Checksums match the fixture's.
    let m1 = read_manifest(&fixture()).unwrap();
    for p in b.list_pages(None, None, 50, 0).unwrap() {
        if let Some(sha) = &p.sha256 {
            assert!(m1
                .posts
                .iter()
                .any(|x| x.saved_copy.as_ref().and_then(|s| s.sha256.as_ref()) == Some(sha)));
            assert_eq!(&util::sha256_hex(&bytes_of(&b, &p)), sha);
        }
    }

    // Importing again, or the original export, adds nothing.
    assert_no_new(&import(&b, &zip).unwrap());
    assert_no_new(&import(&b, &fixture()).unwrap());
    assert_eq!(b.stats().unwrap().pages, 3);

    // And once more through a third archive.
    let (zip2, _) = export_to(&b, dir.path(), "b.zip", &opts());
    let c = Store::open(dir.path().join("c")).unwrap();
    import(&c, &zip2).unwrap();
    assert_eq!(all(&a), all(&c));
    assert_no_new(&import(&c, &fixture()).unwrap());
    let slow = &c.list_pages(Some("compost"), None, 5, 0).unwrap()[0];
    assert_eq!(slow.pin_service.as_deref(), Some("pinata"));
    assert!(slow
        .wayback_url
        .as_deref()
        .unwrap()
        .starts_with("https://web.archive.org/"));
}

fn add_page(store: &Store, new: NewPage, bytes: Option<&[u8]>) -> Page {
    let uid = util::new_uid();
    let ext = persistwise_core::capture::ext_for(&new.content_type);
    let file = bytes.map(|b| store.write_file(&uid, ext, b).unwrap());
    store.insert_page(new, file, &uid).unwrap()
}

fn html(title: &str, body: &str) -> Vec<u8> {
    format!(
        "<!doctype html><html><head><title>{title}</title></head><body><p>{body}</p></body></html>"
    )
    .into_bytes()
}

const PDF_BYTES: &[u8] =
    b"%PDF-1.4\n% not parsed by the export, only copied\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n";

/// An archive with one of everything a desktop archive can hold.
fn mixed_store(root: &Path) -> Store {
    let s = Store::open(root).unwrap();
    import(&s, &fixture()).unwrap();

    let manual = add_page(
        &s,
        NewPage {
            url: "https://manual.test/essay".into(),
            final_url: Some("https://manual.test/essay/".into()),
            title: Some("A manual essay".into()),
            content_type: "text/html".into(),
            body_text: "Quinces ripen slowly in autumn".into(),
            assets_inlined: 4,
            assets_failed: 1,
            origin: "desktop".into(),
            ..Default::default()
        },
        Some(&html("A manual essay", "Quinces ripen slowly in autumn")),
    );
    s.set_backup_fields(
        manual.id,
        (
            "done",
            Some("https://web.archive.org/web/1/https://manual.test/essay"),
            None,
            Some("2026-11-01T10:00:00Z"),
        ),
        (
            "failed",
            None,
            None,
            Some("node unreachable"),
            Some("2026-11-01T10:01:00Z"),
        ),
    )
    .unwrap();

    let (feed, _) = s
        .add_feed(
            "https://desk.test/feed.xml",
            Some("Desk feed"),
            Some("blog"),
        )
        .unwrap();
    s.set_feed_status(feed, "errored", Some("secret-server-detail 10.0.0.7"), true)
        .unwrap();
    add_page(
        &s,
        NewPage {
            url: "https://desk.test/post-1".into(),
            title: Some("Feed post".into()),
            feed_id: Some(feed),
            guid: Some("desk-1".into()),
            published_at: Some("2026-10-10T10:10:10Z".into()),
            author: Some("Desk Author".into()),
            content_type: "text/html".into(),
            body_text: "Marmalade notes".into(),
            origin: "feed".into(),
            ..Default::default()
        },
        Some(&html("Feed post", "Marmalade notes")),
    );
    let no_file = add_page(
        &s,
        NewPage {
            url: "https://desk.test/post-2".into(),
            title: Some("Never downloaded".into()),
            feed_id: Some(feed),
            guid: Some("desk-2".into()),
            content_type: "text/html".into(),
            origin: "feed".into(),
            ..Default::default()
        },
        None,
    );
    s.record_capture_failure(no_file.id, "timed out").unwrap();

    add_page(
        &s,
        NewPage {
            url: "https://docs.test/paper.pdf".into(),
            title: Some("paper.pdf".into()),
            content_type: "application/pdf".into(),
            origin: "desktop".into(),
            ..Default::default()
        },
        Some(PDF_BYTES),
    );

    let tid = s
        .create_thread(
            "https://forum.test/t/1",
            Some("Big thread"),
            "partial",
            Some("page 4 failed"),
        )
        .unwrap();
    // Added out of order on purpose: positions decide the order.
    for n in [2, 1, 3] {
        let p = add_page(
            &s,
            NewPage {
                url: format!("https://forum.test/t/1?page={n}"),
                title: Some(format!("Big thread, page {n}")),
                content_type: "text/html".into(),
                body_text: format!("thread page number {n}"),
                origin: "desktop".into(),
                ..Default::default()
            },
            Some(&html("t", &format!("thread page number {n}"))),
        );
        s.set_thread_page(tid, p.id, n - 1).unwrap();
    }
    s
}

#[test]
fn desktop_archive_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let a = mixed_store(&dir.path().join("a"));
    assert_eq!(a.stats().unwrap().pages, 10);

    let (zip, rep) = export_to(&a, dir.path(), "a.zip", &opts());
    assert_eq!((rep.feeds, rep.posts, rep.threads), (3, 10, 1));
    assert_eq!(rep.copies, 8);
    assert!(rep.problems.is_empty(), "{rep:?}");
    let m = read_manifest(&zip).unwrap();
    let pdf = m.posts.iter().find(|p| p.url.ends_with(".pdf")).unwrap();
    let sc = pdf.saved_copy.as_ref().unwrap();
    assert_eq!(sc.content_type.as_deref(), Some("application/pdf"));
    assert!(sc.path.ends_with(".pdf"));
    assert!(m
        .posts
        .iter()
        .any(|p| p.url.ends_with("post-2") && p.saved_copy.is_none()));

    let b = Store::open(dir.path().join("b")).unwrap();
    let r = import(&b, &zip).unwrap();
    assert!(r.problems.is_empty(), "{r:?}");
    assert_eq!((r.pages_created, r.feeds_created, r.threads), (10, 3, 1));
    assert_eq!(all(&a), all(&b));
    assert_eq!(feeds(&a), feeds(&b));

    // The thread is one item again, pages in order.
    let first = b
        .list_pages(None, None, 50, 0)
        .unwrap()
        .into_iter()
        .find(|p| p.thread_id.is_some())
        .unwrap();
    let t = b.thread(first.thread_id.unwrap()).unwrap().unwrap();
    assert_eq!(t.title.as_deref(), Some("Big thread"));
    assert_eq!(t.status, "partial");
    assert_eq!(t.note.as_deref(), Some("page 4 failed"));
    let order: Vec<_> = t.pages.iter().map(|p| p.url.clone()).collect();
    assert_eq!(
        order,
        (1..=3)
            .map(|n| format!("https://forum.test/t/1?page={n}"))
            .collect::<Vec<_>>()
    );
    // Listed as one item, as before.
    assert_eq!(a.list_pages(None, None, 50, 0).unwrap().len(), 8);
    assert_eq!(b.list_pages(None, None, 50, 0).unwrap().len(), 8);

    // The PDF is byte for byte the same.
    let bp = b.list_pages(Some("paper"), None, 5, 0).unwrap();
    let bp = bp
        .iter()
        .find(|p| p.content_type == "application/pdf")
        .unwrap();
    assert_eq!(bytes_of(&b, bp), PDF_BYTES);
    assert_eq!(bp.origin, "desktop");

    // Origins and search come back.
    assert_eq!(search(&a, "quinces"), search(&b, "quinces"));
    assert_eq!(
        search(&b, "marmalade"),
        vec!["https://desk.test/post-1".to_string()]
    );
    let manual = &b.list_pages(Some("quinces"), None, 5, 0).unwrap()[0];
    assert_eq!(manual.ipfs_error.as_deref(), Some("node unreachable"));
    assert_eq!(manual.assets_inlined, 4);

    // No duplicates: again into B, into A itself, and the original export again.
    assert_no_new(&import(&b, &zip).unwrap());
    assert_no_new(&import(&a, &zip).unwrap());
    assert_no_new(&import(&b, &fixture()).unwrap());
    assert_eq!(b.stats().unwrap().pages, 10);
    assert_eq!(a.stats().unwrap().pages, 10);
    assert_eq!(all(&a), all(&b));
    assert_eq!(b.thread_ids().unwrap().len(), 1);
    assert_eq!(a.thread_ids().unwrap().len(), 1);

    // B's own export into C gives the same archive.
    let (zip_b, _) = export_to(&b, dir.path(), "b.zip", &opts());
    let c = Store::open(dir.path().join("c")).unwrap();
    import(&c, &zip_b).unwrap();
    assert_eq!(all(&a), all(&c));
}

#[test]
fn no_settings_secrets_or_feed_errors_in_the_zip() {
    let dir = tempfile::tempdir().unwrap();
    let a = mixed_store(&dir.path().join("a"));
    std::fs::write(
        a.root().join("secrets.json"),
        r#"{"pinata_jwt":"jwt-SECRET-123"}"#,
    )
    .unwrap();
    std::fs::write(
        a.root().join("settings.json"),
        r#"{"wayback_on_save":true}"#,
    )
    .unwrap();
    let (zip, _) = export_to(&a, dir.path(), "a.zip", &opts());
    let names = zip_names(&zip);
    for n in &names {
        assert!(!n.contains("secrets") && !n.contains("settings"), "{n}");
        assert!(
            !n.contains("..") && !n.starts_with('/') && !n.contains('\\'),
            "{n}"
        );
        assert!(
            n == "manifest.json" || n == "archive.warc.gz" || n.starts_with("saved-copies/"),
            "{n}"
        );
    }
    let raw = std::fs::read(&zip).unwrap();
    let manifest = String::from_utf8(zip_entry(&zip, "manifest.json")).unwrap();
    for needle in [
        "jwt-SECRET-123",
        "secret-server-detail",
        "last_error\": \"secret",
    ] {
        assert!(!manifest.contains(needle), "{needle}");
        assert!(
            !raw.windows(needle.len()).any(|w| w == needle.as_bytes()),
            "{needle}"
        );
    }
}

#[test]
fn zip_is_valid_and_top_folder_imports() {
    let dir = tempfile::tempdir().unwrap();
    let a = mixed_store(&dir.path().join("a"));
    let o = ExportOptions {
        top_folder: Some("persistwise-export-2026-12-02".into()),
        ..opts()
    };
    let (zip, rep) = export_to(&a, dir.path(), "a.zip", &o);
    for n in zip_names(&zip) {
        assert!(n.starts_with("persistwise-export-2026-12-02/"), "{n}");
    }
    // Every entry reads back with a good CRC.
    let mut z = zip::ZipArchive::new(std::fs::File::open(&zip).unwrap()).unwrap();
    for i in 0..z.len() {
        let mut e = z.by_index(i).unwrap();
        std::io::copy(&mut e, &mut std::io::sink()).unwrap();
    }
    // `unzip -t` agrees, when it is installed.
    if let Ok(out) = std::process::Command::new("unzip")
        .arg("-tq")
        .arg(&zip)
        .output()
    {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    let b = Store::open(dir.path().join("b")).unwrap();
    let r = import(&b, &zip).unwrap();
    assert_eq!(r.pages_created, rep.posts);
    assert_eq!(all(&a), all(&b));

    // Unsafe folder names are refused.
    for bad in ["../x", "/abs", "a/b", ".."] {
        let o = ExportOptions {
            top_folder: Some(bad.into()),
            ..opts()
        };
        assert!(export(&a, &dir.path().join("bad.zip"), &o, &mut |_| {}).is_err());
        assert!(!dir.path().join("bad.zip").exists(), "no partial file left");
    }
}

#[test]
fn a_missing_file_is_reported_and_the_rest_exported() {
    let dir = tempfile::tempdir().unwrap();
    let a = mixed_store(&dir.path().join("a"));
    let victim = &a.list_pages(Some("quinces"), None, 5, 0).unwrap()[0];
    std::fs::remove_file(a.file_path(victim).unwrap()).unwrap();
    let (zip, rep) = export_to(&a, dir.path(), "a.zip", &opts());
    assert_eq!(rep.copies_missing, 1);
    assert_eq!(rep.copies, 7);
    assert_eq!(rep.posts, 10);
    assert_eq!(rep.problems.len(), 1);
    assert!(
        rep.problems[0].contains("A manual essay"),
        "{:?}",
        rep.problems
    );

    let b = Store::open(dir.path().join("b")).unwrap();
    let r = import(&b, &zip).unwrap();
    assert!(r.problems.is_empty(), "{r:?}");
    assert_eq!(r.pages_created, 10);
    let p = b.list_pages(Some("manual essay"), None, 5, 0).unwrap();
    assert!(p[0].local_path.is_none());
}

#[test]
fn an_empty_archive_exports_a_valid_zip() {
    let dir = tempfile::tempdir().unwrap();
    let a = Store::open(dir.path().join("a")).unwrap();
    let (zip, rep) = export_to(&a, dir.path(), "empty.zip", &opts());
    assert_eq!(
        (rep.feeds, rep.posts, rep.copies, rep.threads),
        (0, 0, 0, 0)
    );
    assert_eq!(zip_names(&zip), vec!["manifest.json".to_string()]);
    let m = read_manifest(&zip).unwrap();
    assert!(m.feeds.is_empty() && m.posts.is_empty());
    let b = Store::open(dir.path().join("b")).unwrap();
    assert_eq!(import(&b, &zip).unwrap(), Report::default());
}

#[test]
fn warc_holds_every_saved_copy() {
    let dir = tempfile::tempdir().unwrap();
    let a = mixed_store(&dir.path().join("a"));
    let (zip, rep) = export_to(&a, dir.path(), "a.zip", &opts());
    assert_eq!(rep.warc_records, rep.copies);
    let recs = read_warc(&zip_entry(&zip, "archive.warc.gz")).unwrap();
    assert_eq!(recs.len(), rep.copies);
    let pdf = recs.iter().find(|(u, _)| u.ends_with("paper.pdf")).unwrap();
    assert_eq!(pdf.1, PDF_BYTES);
    // final_url is used as the target when there is one.
    assert!(recs.iter().any(|(u, _)| u == "https://manual.test/essay/"));

    // And it can be left out.
    let o = ExportOptions {
        warc: false,
        ..opts()
    };
    let (zip2, rep2) = export_to(&a, dir.path(), "nowarc.zip", &o);
    assert_eq!(rep2.warc_records, 0);
    assert!(!zip_names(&zip2).iter().any(|n| n.ends_with(".warc.gz")));
}

#[test]
fn an_older_reader_sees_plain_posts() {
    // Unknown fields are ignored by a reader that only knows version 1
    // without the desktop additions: simulate with a minimal struct.
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct OldPost {
        id: i64,
        url: String,
    }
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct Old {
        format: String,
        version: u32,
        posts: Vec<OldPost>,
    }
    let dir = tempfile::tempdir().unwrap();
    let a = mixed_store(&dir.path().join("a"));
    let (zip, _) = export_to(&a, dir.path(), "a.zip", &opts());
    let old: Old = serde_json::from_slice(&zip_entry(&zip, "manifest.json")).unwrap();
    assert_eq!(old.version, 1);
    assert_eq!(old.posts.len(), 10);
    let mut ids: Vec<_> = old.posts.iter().map(|p| p.id).collect();
    ids.dedup();
    assert_eq!(ids.len(), 10, "manifest ids are unique");
}
