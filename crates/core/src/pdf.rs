//! PDF export of a saved page or a whole saved thread, from the local copy
//! only. Nothing here touches the network.
//!
//! This module decides what goes into the PDF (and in which order), and
//! merges the pieces. Turning a saved HTML copy into PDF pages needs a web
//! engine, so that step is passed in as `render` (the desktop app prints
//! through the system webview; tests use a stand-in).
//!
//! * A saved copy that already is a PDF is written out byte for byte.
//! * HTML is printed as it was saved. Imported copies whose images were
//!   never embedded print without those images (they are not fetched).
//! * Saved images and plain text are wrapped in a minimal page and printed.
//! * Other file types are skipped, with a note.

use anyhow::{anyhow, bail, Context, Result};
use lopdf::{Dictionary, Document, Object, ObjectId};
use serde::Serialize;
use std::path::Path;

use crate::store::{Page, Store};

/// Prints one HTML document (of the given page id) to PDF bytes.
pub type Render<'a> = dyn FnMut(i64, &[u8]) -> Result<Vec<u8>> + 'a;

/// One piece of the PDF, in order.
#[derive(Debug, Clone)]
pub enum Part {
    /// A self-contained HTML document to print.
    Html { page_id: i64, html: Vec<u8> },
    /// A saved copy that already is a PDF.
    Pdf { page_id: i64, bytes: Vec<u8> },
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Plan {
    /// Title of the page or thread.
    pub title: String,
    /// Suggested file name, ending in `.pdf`.
    pub file_name: String,
    #[serde(skip)]
    pub parts: Vec<Part>,
    /// Pages left out, and why.
    pub notes: Vec<String>,
    /// Imported copies whose images and styles were never embedded: they
    /// print without them. "Embed images now" gives a fuller PDF.
    pub unembedded: usize,
}

/// What [`write`] reports.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Written {
    pub path: String,
    pub bytes: u64,
    pub pages_included: usize,
    pub notes: Vec<String>,
    pub unembedded: usize,
}

/// A file name from a title (or, without one, the address's host).
pub fn file_name(title: Option<&str>, url: &str) -> String {
    let base = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .or_else(|| url::Url::parse(url).ok()?.host_str().map(str::to_string))
        .unwrap_or_else(|| "saved page".into());
    let mut out = String::new();
    let mut last_space = false;
    for c in base.chars() {
        let c = if c.is_control() || "/\\:*?\"<>|".contains(c) {
            ' '
        } else {
            c
        };
        if c.is_whitespace() {
            if !last_space && !out.is_empty() {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(c);
            last_space = false;
        }
    }
    let mut out: String = out.trim().trim_matches('.').chars().take(120).collect();
    out = out.trim().to_string();
    if out.is_empty() {
        out = "saved page".into();
    }
    format!("{out}.pdf")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The printable form of one saved copy, or why it cannot be printed.
fn part_for(store: &Store, page: &Page) -> Result<Part, String> {
    let path = store
        .file_path(page)
        .ok_or_else(|| "there is no saved copy on this computer".to_string())?;
    let bytes = std::fs::read(&path).map_err(|e| format!("could not read the saved copy: {e}"))?;
    let ct = page.content_type.as_str();
    let title = escape(page.title.as_deref().unwrap_or(&page.url));
    if ct == "application/pdf" || bytes.starts_with(b"%PDF-") {
        return Ok(Part::Pdf {
            page_id: page.id,
            bytes,
        });
    }
    if ct == "text/html" || ct == "application/xhtml+xml" {
        return Ok(Part::Html {
            page_id: page.id,
            html: bytes,
        });
    }
    if ct.starts_with("image/") {
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let html = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title>\
             <style>@page{{margin:12mm}}html,body{{margin:0}}img{{max-width:100%;max-height:100vh;object-fit:contain}}</style>\
             </head><body><img alt=\"{title}\" src=\"data:{};base64,{data}\"></body></html>",
            escape(ct)
        );
        return Ok(Part::Html {
            page_id: page.id,
            html: html.into_bytes(),
        });
    }
    if ct.starts_with("text/")
        || ct == "application/json"
        || ct.ends_with("+xml")
        || ct.ends_with("/xml")
    {
        let text = String::from_utf8_lossy(&bytes);
        let html = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title>\
             <style>@page{{margin:15mm}}pre{{white-space:pre-wrap;word-wrap:break-word;font:10pt monospace}}</style>\
             </head><body><pre>{}</pre></body></html>",
            escape(&text)
        );
        return Ok(Part::Html {
            page_id: page.id,
            html: html.into_bytes(),
        });
    }
    Err(format!(
        "its saved copy is a {ct} file, which cannot be put in a PDF"
    ))
}

fn is_unembedded(p: &Page) -> bool {
    p.origin == "import" && p.content_type == "text/html" && p.localized_at.is_none()
}

/// What a PDF of one saved page would contain. Errors if there is no local
/// copy at all, or it cannot be put in a PDF.
pub fn plan_page(store: &Store, page_id: i64) -> Result<Plan> {
    let page = store
        .page(page_id)?
        .ok_or_else(|| anyhow!("that page is not in the archive"))?;
    let part = part_for(store, &page).map_err(|why| {
        anyhow!(
            "Cannot export “{}” as a PDF: {why}.",
            page.title.as_deref().unwrap_or(&page.url)
        )
    })?;
    Ok(Plan {
        title: page.title.clone().unwrap_or_else(|| page.url.clone()),
        file_name: file_name(page.title.as_deref(), &page.url),
        parts: vec![part],
        notes: Vec::new(),
        unembedded: usize::from(is_unembedded(&page)),
    })
}

/// What a PDF of a whole thread would contain: every page in thread order.
/// Pages without a usable copy are left out with a note; errors only when
/// no page at all can be included.
pub fn plan_thread(store: &Store, thread_id: i64) -> Result<Plan> {
    let t = store
        .thread(thread_id)?
        .ok_or_else(|| anyhow!("that thread is not in the archive"))?;
    let title = t
        .title
        .clone()
        .or_else(|| t.pages.first().and_then(|p| p.title.clone()));
    let mut plan = Plan {
        title: title.clone().unwrap_or_else(|| t.url.clone()),
        file_name: file_name(title.as_deref(), &t.url),
        ..Default::default()
    };
    for (i, page) in t.pages.iter().enumerate() {
        match part_for(store, page) {
            Ok(part) => {
                plan.parts.push(part);
                if is_unembedded(page) {
                    plan.unembedded += 1;
                }
            }
            Err(why) => plan
                .notes
                .push(format!("Page {} was left out: {why}.", i + 1)),
        }
    }
    if plan.parts.is_empty() {
        bail!(
            "Cannot export “{}” as a PDF: none of its {} pages has a saved copy on this computer that can go in a PDF.",
            plan.title,
            t.pages.len()
        );
    }
    Ok(plan)
}

/// Turns a plan into one PDF. `render` prints one HTML document to PDF
/// bytes. A single saved PDF is returned unchanged.
pub fn build(plan: &Plan, render: &mut Render) -> Result<(Vec<u8>, Vec<String>)> {
    let mut notes = plan.notes.clone();
    if let [Part::Pdf { bytes, .. }] = plan.parts.as_slice() {
        return Ok((bytes.clone(), notes));
    }
    let mut pdfs = Vec::new();
    for (i, part) in plan.parts.iter().enumerate() {
        match part {
            Part::Pdf { bytes, .. } => pdfs.push(bytes.clone()),
            Part::Html { page_id, html } => {
                let out = render(*page_id, html)
                    .with_context(|| format!("printing page {} to PDF", i + 1))?;
                check_pdf(&out).with_context(|| format!("printing page {} to PDF", i + 1))?;
                pdfs.push(out);
            }
        }
    }
    if pdfs.len() == 1 {
        return Ok((pdfs.pop().unwrap_or_default(), notes));
    }
    let (merged, skipped) = merge(&pdfs)?;
    for i in skipped {
        notes.push(format!(
            "Part {} was left out: its PDF could not be read (it may be encrypted or damaged).",
            i + 1
        ));
    }
    Ok((merged, notes))
}

/// Refuses anything that is not a non-empty PDF.
pub fn check_pdf(bytes: &[u8]) -> Result<()> {
    if bytes.len() < 32 || !bytes.starts_with(b"%PDF-") {
        bail!("the result is not a PDF");
    }
    Ok(())
}

/// Builds the PDF and writes it to `dest`. Nothing is written unless a
/// complete, valid PDF was made.
pub fn write(plan: &Plan, dest: &Path, render: &mut Render) -> Result<Written> {
    let (bytes, notes) = build(plan, render)?;
    check_pdf(&bytes)?;
    std::fs::write(dest, &bytes).with_context(|| format!("could not write {}", dest.display()))?;
    Ok(Written {
        path: dest.display().to_string(),
        bytes: bytes.len() as u64,
        pages_included: plan.parts.len(),
        notes,
        unembedded: plan.unembedded,
    })
}

/// Number of pages in a PDF.
pub fn page_count(bytes: &[u8]) -> Result<usize> {
    Ok(Document::load_mem(bytes)?.get_pages().len())
}

/// The text of every page, as far as it can be extracted (for checks).
pub fn text(bytes: &[u8]) -> Result<String> {
    let doc = Document::load_mem(bytes)?;
    let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    Ok(doc.extract_text(&pages)?)
}

/// Attributes a page may inherit from its parents in the page tree.
const INHERITED: [&[u8]; 4] = [b"Resources", b"MediaBox", b"CropBox", b"Rotate"];

/// Merges PDFs into one, in order. A PDF that cannot be read is skipped and
/// its index returned; fails only if none can be read.
pub fn merge(pdfs: &[Vec<u8>]) -> Result<(Vec<u8>, Vec<usize>)> {
    let mut out = Document::with_version("1.7");
    let mut next_id = 1;
    let mut page_ids: Vec<ObjectId> = Vec::new();
    let mut skipped = Vec::new();
    for (i, bytes) in pdfs.iter().enumerate() {
        let mut doc = match Document::load_mem(bytes) {
            Ok(d) if !d.is_encrypted() => d,
            _ => {
                skipped.push(i);
                continue;
            }
        };
        doc.renumber_objects_with(next_id);
        next_id = doc.max_id + 1;
        let pages: Vec<ObjectId> = doc.get_pages().into_values().collect();
        // Copy inherited attributes onto each page, since the page-tree
        // nodes they lived on are dropped.
        for &pid in &pages {
            let mut add = Dictionary::new();
            if let Ok(Object::Dictionary(page)) = doc.get_object(pid) {
                for key in INHERITED {
                    if page.has(key) {
                        continue;
                    }
                    let mut parent = page.get(b"Parent").and_then(Object::as_reference).ok();
                    let mut depth = 0;
                    while let Some(par) = parent {
                        depth += 1;
                        if depth > 64 {
                            break;
                        }
                        let Ok(node) = doc.get_dictionary(par) else {
                            break;
                        };
                        if let Ok(v) = node.get(key) {
                            add.set(key.to_vec(), v.clone());
                            break;
                        }
                        parent = node.get(b"Parent").and_then(Object::as_reference).ok();
                    }
                }
            }
            if let Ok(Object::Dictionary(page)) = doc.get_object_mut(pid) {
                for (k, v) in add.into_iter() {
                    page.set(k, v);
                }
            }
        }
        for (id, obj) in doc.objects {
            let kind = obj
                .as_dict()
                .ok()
                .and_then(|d| d.get(b"Type").ok())
                .and_then(|t| t.as_name().ok())
                .map(<[u8]>::to_vec);
            match kind.as_deref() {
                Some(b"Catalog") | Some(b"Pages") | Some(b"Outlines") => {}
                _ => {
                    out.objects.insert(id, obj);
                }
            }
        }
        page_ids.extend(pages);
    }
    if page_ids.is_empty() {
        bail!("none of the PDFs could be read");
    }
    out.max_id = next_id;
    let pages_id = out.new_object_id();
    for pid in &page_ids {
        if let Ok(Object::Dictionary(page)) = out.get_object_mut(*pid) {
            page.set("Parent", pages_id);
        }
    }
    let mut pages = Dictionary::new();
    pages.set("Type", Object::Name(b"Pages".to_vec()));
    pages.set("Count", page_ids.len() as i64);
    pages.set(
        "Kids",
        page_ids
            .iter()
            .map(|id| Object::Reference(*id))
            .collect::<Vec<_>>(),
    );
    out.objects.insert(pages_id, Object::Dictionary(pages));
    let mut catalog = Dictionary::new();
    catalog.set("Type", Object::Name(b"Catalog".to_vec()));
    catalog.set("Pages", pages_id);
    let catalog_id = out.add_object(catalog);
    out.trailer.set("Root", catalog_id);
    out.renumber_objects();
    out.compress();
    let mut buf = Vec::new();
    out.save_to(&mut buf).context("writing the merged PDF")?;
    Ok((buf, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        assert_eq!(file_name(Some("A / B: c?"), "https://x.test/"), "A B c.pdf");
        assert_eq!(
            file_name(None, "https://forum.example.org/t/1"),
            "forum.example.org.pdf"
        );
        assert_eq!(file_name(Some("   "), "not a url"), "saved page.pdf");
        assert_eq!(file_name(Some(".."), "x"), "saved page.pdf");
        assert!(file_name(Some(&"x".repeat(500)), "u").len() <= 124);
    }
}
