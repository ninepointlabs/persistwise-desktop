//! PDF export planning and merging, no display and no network. The real
//! HTML-to-PDF step needs the webview; it is checked by `--smoke-test`.

mod common;

use common::{Reply, Server};
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, Object, Stream};
use persistwise_core::pdf;
use persistwise_core::store::{NewPage, Page, Store};
use persistwise_core::util;

/// A one-page PDF showing `text`. Resources and MediaBox sit on the page
/// tree node, as some PDFs have them, to check that merging keeps them.
fn text_pdf(text: &str) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
    });
    let resources_id = doc.add_object(dictionary! { "Font" => dictionary! { "F1" => font_id } });
    let content = Content {
        operations: vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 24.into()]),
            Operation::new("Td", vec![72.into(), 700.into()]),
            Operation::new("Tj", vec![Object::string_literal(text)]),
            Operation::new("ET", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages_id, "Contents" => content_id,
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
            "Resources" => resources_id, "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut buf = Vec::new();
    doc.save_to(&mut buf).unwrap();
    buf
}

fn page_texts(pdf: &[u8]) -> Vec<String> {
    let doc = Document::load_mem(pdf).unwrap();
    let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    pages
        .iter()
        .map(|n| doc.extract_text(&[*n]).unwrap().trim().to_string())
        .collect()
}

/// Stand-in for the webview: a PDF whose text is the `<p>` of the HTML.
fn fake_render(_id: i64, html: &[u8]) -> anyhow::Result<Vec<u8>> {
    let s = String::from_utf8_lossy(html);
    let text = s
        .split("<p>")
        .nth(1)
        .and_then(|r| r.split("</p>").next())
        .unwrap_or("no text");
    Ok(text_pdf(text))
}

fn add(
    store: &Store,
    url: &str,
    title: &str,
    ct: &str,
    origin: &str,
    bytes: Option<&[u8]>,
) -> Page {
    let uid = util::new_uid();
    let file = bytes.map(|b| {
        store
            .write_file(&uid, persistwise_core::capture::ext_for(ct), b)
            .unwrap()
    });
    store
        .insert_page(
            NewPage {
                url: url.into(),
                title: Some(title.into()),
                content_type: ct.into(),
                origin: origin.into(),
                ..Default::default()
            },
            file,
            &uid,
        )
        .unwrap()
}

#[test]
fn a_saved_pdf_is_written_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path().join("a")).unwrap();
    let original = text_pdf("original paper");
    let p = add(
        &s,
        "https://x.test/paper.pdf",
        "A paper",
        "application/pdf",
        "desktop",
        Some(&original),
    );
    let plan = pdf::plan_page(&s, p.id).unwrap();
    assert_eq!(plan.file_name, "A paper.pdf");
    let dest = dir.path().join("out.pdf");
    let w = pdf::write(&plan, &dest, &mut |_, _| {
        panic!("a saved PDF is not re-rendered")
    })
    .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), original);
    assert_eq!(w.bytes, original.len() as u64);
}

#[test]
fn saved_html_goes_to_the_renderer_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path().join("a")).unwrap();
    let html = b"<!doctype html><html><body><img src=\"data:image/png;base64,iVBORw0KGgo=\"><p>Zanzibar quokka 4471</p></body></html>";
    let p = add(
        &s,
        "https://x.test/a",
        "Quokka",
        "text/html",
        "desktop",
        Some(html),
    );
    let plan = pdf::plan_page(&s, p.id).unwrap();
    let mut seen = Vec::new();
    let dest = dir.path().join("q.pdf");
    pdf::write(&plan, &dest, &mut |id, h| {
        seen.push((id, h.to_vec()));
        fake_render(id, h)
    })
    .unwrap();
    assert_eq!(seen, vec![(p.id, html.to_vec())]);
    let out = std::fs::read(&dest).unwrap();
    assert!(out.starts_with(b"%PDF-"));
    assert_eq!(page_texts(&out), vec!["Zanzibar quokka 4471"]);
}

#[test]
fn a_thread_is_one_pdf_in_page_order() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path().join("a")).unwrap();
    let tid = s
        .create_thread("https://f.test/t", Some("Long: thread?"), "complete", None)
        .unwrap();
    // Inserted out of order; positions decide.
    for n in [3, 1, 2] {
        let body = format!("<html><body><p>thread page {n}</p></body></html>");
        let p = add(
            &s,
            &format!("https://f.test/t?p={n}"),
            "t",
            "text/html",
            "desktop",
            Some(body.as_bytes()),
        );
        s.set_thread_page(tid, p.id, n).unwrap();
    }
    let plan = pdf::plan_thread(&s, tid).unwrap();
    assert_eq!(plan.file_name, "Long thread.pdf");
    assert_eq!(plan.parts.len(), 3);
    let dest = dir.path().join("t.pdf");
    let w = pdf::write(&plan, &dest, &mut fake_render).unwrap();
    assert_eq!(w.pages_included, 3);
    assert_eq!(
        page_texts(&std::fs::read(&dest).unwrap()),
        vec!["thread page 1", "thread page 2", "thread page 3"]
    );
}

#[test]
fn a_thread_appends_saved_pdfs_and_notes_what_it_leaves_out() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path().join("a")).unwrap();
    let tid = s
        .create_thread("https://f.test/t", Some("Mixed"), "complete", None)
        .unwrap();
    let a = add(
        &s,
        "https://f.test/1",
        "1",
        "text/html",
        "desktop",
        Some(b"<p>first html</p>"),
    );
    let b = add(
        &s,
        "https://f.test/2.pdf",
        "2",
        "application/pdf",
        "desktop",
        Some(&text_pdf("saved pdf page")),
    );
    let c = add(&s, "https://f.test/3", "3", "text/html", "desktop", None);
    let d = add(
        &s,
        "https://f.test/4.bin",
        "4",
        "application/octet-stream",
        "desktop",
        Some(b"\x00\x01"),
    );
    let e = add(
        &s,
        "https://f.test/5.txt",
        "5",
        "text/plain",
        "desktop",
        Some(b"plain <words>"),
    );
    for (i, p) in [&a, &b, &c, &d, &e].iter().enumerate() {
        s.set_thread_page(tid, p.id, i as i64).unwrap();
    }
    let plan = pdf::plan_thread(&s, tid).unwrap();
    assert_eq!(plan.parts.len(), 3);
    assert_eq!(plan.notes.len(), 2, "{:?}", plan.notes);
    assert!(plan.notes[0].starts_with("Page 3 was left out"));
    assert!(plan.notes[1].contains("application/octet-stream"));
    let mut rendered = Vec::new();
    let dest = dir.path().join("m.pdf");
    pdf::write(&plan, &dest, &mut |id, h| {
        rendered.push(String::from_utf8_lossy(h).to_string());
        if id == e.id {
            Ok(text_pdf("plain text page"))
        } else {
            fake_render(id, h)
        }
    })
    .unwrap();
    // The text file was wrapped in a page, escaped.
    assert!(
        rendered[1].contains("<pre>plain &lt;words&gt;</pre>"),
        "{}",
        rendered[1]
    );
    assert_eq!(
        page_texts(&std::fs::read(&dest).unwrap()),
        vec!["first html", "saved pdf page", "plain text page"]
    );
}

#[test]
fn no_local_copy_is_a_clear_error_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path().join("a")).unwrap();
    let p = add(
        &s,
        "https://x.test/gone",
        "Gone page",
        "text/html",
        "feed",
        None,
    );
    let err = pdf::plan_page(&s, p.id).unwrap_err().to_string();
    assert!(
        err.contains("Gone page") && err.contains("no saved copy"),
        "{err}"
    );

    // A file that vanished from disk is the same.
    let q = add(
        &s,
        "https://x.test/q",
        "Q",
        "text/html",
        "desktop",
        Some(b"<p>q</p>"),
    );
    std::fs::remove_file(s.file_path(&q).unwrap()).unwrap();
    assert!(pdf::plan_page(&s, q.id).is_err());

    let tid = s
        .create_thread("https://x.test/t", Some("Empty"), "complete", None)
        .unwrap();
    s.set_thread_page(tid, p.id, 0).unwrap();
    assert!(pdf::plan_thread(&s, tid).is_err());

    // A renderer that fails or returns junk leaves no file behind.
    let r = add(
        &s,
        "https://x.test/r",
        "R",
        "text/html",
        "desktop",
        Some(b"<p>r</p>"),
    );
    let plan = pdf::plan_page(&s, r.id).unwrap();
    let dest = dir.path().join("r.pdf");
    assert!(pdf::write(&plan, &dest, &mut |_, _| Ok(Vec::new())).is_err());
    assert!(pdf::write(&plan, &dest, &mut |_, _| anyhow::bail!("print failed")).is_err());
    assert!(!dest.exists());
}

#[test]
fn unembedded_imports_print_offline_with_a_note() {
    // The saved copy links its image on a (local) server. Planning and
    // writing the PDF must not fetch it.
    let server = Server::start(|_, _| Reply::ok("image/png", vec![0u8; 8]));
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path().join("a")).unwrap();
    let html = format!(
        "<html><body><img src=\"{}/remote.png\"><p>imported words</p></body></html>",
        server.base
    );
    let p = add(
        &s,
        &format!("{}/post", server.base),
        "Imported",
        "text/html",
        "import",
        Some(html.as_bytes()),
    );
    let plan = pdf::plan_page(&s, p.id).unwrap();
    assert_eq!(plan.unembedded, 1);
    let w = pdf::write(&plan, &dir.path().join("i.pdf"), &mut fake_render).unwrap();
    assert_eq!(w.unembedded, 1);
    assert!(server.seen.lock().unwrap().is_empty(), "no HTTP requests");
}

#[test]
fn a_damaged_pdf_in_a_thread_is_skipped_with_a_note() {
    let (merged, skipped) = pdf::merge(&[
        text_pdf("one"),
        b"%PDF-1.4 garbage".to_vec(),
        text_pdf("three"),
    ])
    .unwrap();
    assert_eq!(skipped, vec![1]);
    assert_eq!(page_texts(&merged), vec!["one", "three"]);
    assert!(pdf::merge(&[b"nope".to_vec()]).is_err());
}
