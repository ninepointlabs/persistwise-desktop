//! Prints a saved HTML copy to PDF through the system webview: WebKitGTK's
//! print operation (to a file, no dialog) on Linux, WebView2's PrintToPdf on
//! Windows. The copy is loaded in a hidden window from the `pwcopy` protocol
//! with a policy that blocks every network request, so the PDF is made from
//! the saved file alone.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::webview::PageLoadEvent;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

/// How long one page may take to load and print.
const PAGE_TIMEOUT: Duration = Duration::from_secs(120);

/// No scripts, no forms, no network: only what is inside the file.
pub const PRINT_CSP: &str =
    "sandbox; default-src 'none'; img-src data:; style-src 'unsafe-inline' data:; \
    font-src data:; media-src data:; base-uri 'none'; form-action 'none'";

/// HTML waiting to be printed, by one-time token. Served at
/// `pwcopy://localhost/print/<token>`.
#[derive(Default, Clone)]
pub struct PrintJobs {
    jobs: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    /// One PDF export at a time.
    running: Arc<Mutex<()>>,
}

impl PrintJobs {
    pub fn get(&self, token: &str) -> Option<Vec<u8>> {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(token)
            .cloned()
    }

    /// Serializes PDF exports. Hold the guard for the whole export.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn put(&self, token: &str, html: Vec<u8>) {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(token.to_string(), html);
    }

    fn remove(&self, token: &str) {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(token);
    }
}

fn print_url(token: &str) -> Result<tauri::Url> {
    let s = if cfg!(windows) {
        format!("http://pwcopy.localhost/print/{token}")
    } else {
        format!("pwcopy://localhost/print/{token}")
    };
    Ok(tauri::Url::parse(&s)?)
}

/// Removes the hidden window and the job when printing ends, however it ends.
struct Cleanup {
    window: Option<tauri::WebviewWindow>,
    jobs: PrintJobs,
    token: String,
    tmp: std::path::PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(w) = self.window.take() {
            let _ = w.destroy();
        }
        self.jobs.remove(&self.token);
        let _ = std::fs::remove_file(&self.tmp);
    }
}

/// Prints one self-contained HTML document to PDF bytes. Call from a
/// worker thread, never the main thread (it waits for the main loop).
pub fn render_html(app: &AppHandle, jobs: &PrintJobs, html: &[u8]) -> Result<Vec<u8>> {
    let token = persistwise_core::util::new_uid();
    let tmp_dir = app
        .path()
        .app_cache_dir()
        .unwrap_or_else(|_| std::env::temp_dir());
    std::fs::create_dir_all(&tmp_dir)?;
    let tmp = tmp_dir.join(format!("print-{token}.pdf"));
    jobs.put(&token, html.to_vec());
    let mut cleanup = Cleanup {
        window: None,
        jobs: jobs.clone(),
        token: token.clone(),
        tmp: tmp.clone(),
    };

    let (loaded_tx, loaded_rx) = mpsc::channel::<()>();
    let loaded_tx = Mutex::new(Some(loaded_tx));
    let window = WebviewWindowBuilder::new(
        app,
        format!("print-{}", &token[..12]),
        WebviewUrl::CustomProtocol(print_url(&token)?),
    )
    .title("Persistwise PDF")
    .visible(false)
    .focused(false)
    .skip_taskbar(true)
    .inner_size(1000.0, 1300.0)
    .on_page_load(move |_w, payload| {
        if payload.event() == PageLoadEvent::Finished {
            if let Some(tx) = loaded_tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = tx.send(());
            }
        }
    })
    .build()
    .context("could not open the print view")?;
    cleanup.window = Some(window.clone());
    loaded_rx
        .recv_timeout(PAGE_TIMEOUT)
        .map_err(|_| anyhow!("the saved copy did not finish loading for printing"))?;

    let (done_tx, done_rx) = mpsc::channel::<Result<(), String>>();
    print_to_file(&window, &tmp, done_tx)?;
    match done_rx.recv_timeout(PAGE_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => bail!("printing to PDF failed: {e}"),
        Err(_) => bail!("printing to PDF did not finish in time"),
    }
    // The file is complete when the job reports back; allow a moment for
    // the last write to land.
    let mut bytes = Vec::new();
    for _ in 0..50 {
        bytes = std::fs::read(&tmp).unwrap_or_default();
        if bytes.starts_with(b"%PDF-") && tail_has_eof(&bytes) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    persistwise_core::pdf::check_pdf(&bytes)?;
    drop(cleanup);
    Ok(bytes)
}

fn tail_has_eof(b: &[u8]) -> bool {
    let tail = &b[b.len().saturating_sub(64)..];
    tail.windows(5).any(|w| w == b"%%EOF")
}

#[cfg(target_os = "linux")]
fn print_to_file(
    window: &tauri::WebviewWindow,
    dest: &std::path::Path,
    done: mpsc::Sender<Result<(), String>>,
) -> Result<()> {
    let uri = tauri::Url::from_file_path(dest)
        .map_err(|_| anyhow!("bad temporary path {}", dest.display()))?
        .to_string();
    window
        .with_webview(move |pw| {
            use webkit2gtk::PrintOperationExt;
            let wv = pw.inner();
            let op = webkit2gtk::PrintOperation::new(&wv);
            let settings = gtk::PrintSettings::new();
            settings.set_printer("Print to File");
            settings.set(gtk::PRINT_SETTINGS_OUTPUT_FILE_FORMAT, Some("pdf"));
            settings.set(gtk::PRINT_SETTINGS_OUTPUT_URI, Some(&uri));
            op.set_print_settings(&settings);
            // The locale's paper size (Letter or A4), default margins.
            op.set_page_setup(&gtk::PageSetup::new());
            // Keep the operation alive until it reports back.
            let keep = std::rc::Rc::new(std::cell::RefCell::new(Some(op.clone())));
            let (k1, k2) = (keep.clone(), keep);
            let d1 = done.clone();
            op.connect_finished(move |_| {
                let _ = d1.send(Ok(()));
                k1.borrow_mut().take();
            });
            op.connect_failed(move |_, err| {
                let _ = done.send(Err(err.to_string()));
                k2.borrow_mut().take();
            });
            op.print();
        })
        .context("could not reach the print view")?;
    Ok(())
}

#[cfg(windows)]
fn print_to_file(
    window: &tauri::WebviewWindow,
    dest: &std::path::Path,
    done: mpsc::Sender<Result<(), String>>,
) -> Result<()> {
    let path = dest.to_path_buf();
    window
        .with_webview(move |pw| {
            use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_7;
            use webview2_com::PrintToPdfCompletedHandler;
            use windows::core::{Interface, HSTRING};
            let result = (|| -> windows::core::Result<()> {
                let core = unsafe { pw.controller().CoreWebView2()? };
                let wv7: ICoreWebView2_7 = core.cast()?;
                let d1 = done.clone();
                let handler = PrintToPdfCompletedHandler::create(Box::new(move |res, ok| {
                    let _ = d1.send(match (res, ok) {
                        (Ok(()), true) => Ok(()),
                        (Ok(()), false) => Err("WebView2 could not write the PDF".into()),
                        (Err(e), _) => Err(e.to_string()),
                    });
                    Ok(())
                }));
                let p = HSTRING::from(path.to_string_lossy().as_ref());
                unsafe { wv7.PrintToPdf(&p, None, &handler) }
            })();
            if let Err(e) = result {
                let _ = done.send(Err(e.to_string()));
            }
        })
        .context("could not reach the print view")?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn print_to_file(
    _window: &tauri::WebviewWindow,
    _dest: &std::path::Path,
    _done: mpsc::Sender<Result<(), String>>,
) -> Result<()> {
    bail!("PDF export is not available on this system")
}
