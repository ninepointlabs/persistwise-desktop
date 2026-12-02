// Persistwise Desktop: the window around persistwise-core. Everything runs
// on this machine; the only network traffic is fetching the pages you save
// and the optional backups you turn on.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod about;
mod background;
mod hostenv;
mod pdfprint;
mod poller;
mod theme;

use persistwise_core::capture::CaptureOptions;
use persistwise_core::location::{self, FolderKind, Locator, Source, Transfer};
use persistwise_core::settings::{self, Secrets, Settings};
use persistwise_core::store::{Feed, Page, Stats, Store, Thread};
use persistwise_core::thread::{ThreadOptions, ThreadSave};
use persistwise_core::wayback::Wayback;
use persistwise_core::{export, import, ipfs, pdf, util};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use tauri::http::{header, Response, StatusCode};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

/// The open archive. Swapped when the user moves the archive to another
/// folder, so everything reads it through here rather than keeping a copy.
/// The open archive. None while the chosen archive folder is missing at
/// launch (the UI then shows the recovery screen); never an empty stand-in.
pub type SharedStore = Arc<RwLock<Option<Arc<Store>>>>;

struct AppState {
    shared: SharedStore,
    /// Why no archive is open, while it is not.
    unavailable: Arc<std::sync::Mutex<Option<location::Unavailable>>>,
    /// Saves and backups running right now; the archive folder is not
    /// switched while any are.
    busy: Arc<AtomicUsize>,
    /// Set while the archive is being moved to another folder.
    switching: Arc<AtomicBool>,
    /// Running in --smoke-test mode (enables the PDF self-check).
    smoke: bool,
}

impl AppState {
    fn store(&self) -> CmdResult<Arc<Store>> {
        current(&self.shared).ok_or_else(|| {
            "Your archive folder is not available. Reconnect it or choose a folder first.".into()
        })
    }
    fn unavailable(&self) -> Option<location::Unavailable> {
        self.unavailable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    /// Starts using `store` (after a switch or a recovery).
    fn install(&self, store: Arc<Store>) {
        *self.shared.write().unwrap_or_else(|e| e.into_inner()) = Some(store);
        *self.unavailable.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    fn busy(&self) -> Busy {
        Busy::new(&self.busy)
    }
    /// Refuses new work while the archive is switching folders.
    fn not_switching(&self) -> CmdResult<()> {
        if self.switching.load(Ordering::SeqCst) {
            return Err(
                "Your archive is being moved to its new folder. Try again in a moment.".into(),
            );
        }
        Ok(())
    }
}

pub fn current(shared: &SharedStore) -> Option<Arc<Store>> {
    shared.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Counts one piece of running work for as long as it lives.
struct Busy(Arc<AtomicUsize>);

impl Busy {
    fn new(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter.clone())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Runs blocking archive work off the UI thread.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> CmdResult<T> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(err)?
        .map_err(|e| format!("{e:#}"))
}

#[derive(Serialize)]
struct AppInfo {
    version: &'static str,
    data_dir: String,
    platform: &'static str,
    stats: Stats,
    omarchy: bool,
}

#[tauri::command]
fn app_info(state: State<AppState>) -> CmdResult<AppInfo> {
    Ok(AppInfo {
        version: env!("CARGO_PKG_VERSION"),
        data_dir: state.store()?.root().display().to_string(),
        platform: std::env::consts::OS,
        stats: state.store()?.stats().map_err(err)?,
        omarchy: theme::omarchy_theme_dir().is_some(),
    })
}

/// The About view's facts. Needs no archive.
#[tauri::command]
fn about_info() -> about::About {
    about::current()
}

/// Opens a new email to support, with the version details as a signature.
#[tauri::command]
fn email_support(app: AppHandle) -> CmdResult<()> {
    open_target(&app, &about::mailto(&about::current().details), true)
}

#[tauri::command]
fn list_pages(
    state: State<AppState>,
    query: Option<String>,
    feed_id: Option<i64>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> CmdResult<Vec<Page>> {
    state
        .store()?
        .list_pages(
            query.as_deref().filter(|q| !q.trim().is_empty()),
            feed_id,
            limit.unwrap_or(100).clamp(1, 500),
            offset.unwrap_or(0).max(0),
        )
        .map_err(err)
}

#[tauri::command]
fn get_page(state: State<AppState>, id: i64) -> CmdResult<Option<Page>> {
    state.store()?.page(id).map_err(err)
}

#[tauri::command]
fn list_feeds(state: State<AppState>) -> CmdResult<Vec<Feed>> {
    state.store()?.feeds().map_err(err)
}

#[tauri::command]
async fn save_page(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
    wayback: bool,
) -> CmdResult<Page> {
    state.not_switching()?;
    let busy = state.busy();
    let store = state.store()?;
    let s2 = store.clone();
    let page = blocking(move || persistwise_core::save_page(&s2, &url, &CaptureOptions::default()))
        .await?;
    let pin = pin_on_save(&store);
    if wayback {
        spawn_wayback(app.clone(), store.clone(), page.id, state.busy());
    }
    if pin {
        spawn_ipfs(app, store, page.id, state.busy());
    }
    drop(busy);
    Ok(page)
}

/// True when IPFS is set up and new saves should be pinned.
fn pin_on_save(store: &Store) -> bool {
    let s = settings::load(store.root());
    s.ipfs.pin_on_save && ipfs::is_configured(&s.ipfs, &settings::load_secrets(store.root()))
}

/// Saves a whole multi-page thread. Progress is announced as
/// `thread-progress` events; Wayback (when asked for) and IPFS (when
/// pin-on-save is on) then run for each page, one after another.
#[tauri::command]
async fn save_thread(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
    wayback: bool,
) -> CmdResult<ThreadSave> {
    state.not_switching()?;
    let busy = state.busy();
    let store = state.store()?;
    let s2 = store.clone();
    let app2 = app.clone();
    let saved = blocking(move || {
        persistwise_core::thread::save_thread(&s2, &url, &ThreadOptions::default(), &mut |p| {
            let _ = app2.emit("thread-progress", p);
        })
    })
    .await?;
    let pin = pin_on_save(&store);
    // Pages captured or refreshed now, plus reused ones never sent to
    // Wayback. A re-saved thread does not resend its unchanged pages.
    let ids: Vec<i64> = saved
        .pages
        .iter()
        .filter(|p| {
            saved.new_page_ids.contains(&p.id)
                || saved.refreshed_page_ids.contains(&p.id)
                || (p.wayback_url.is_none() && p.wayback_status != "pending")
        })
        .map(|p| p.id)
        .collect();
    let to_pin: Vec<i64> = saved
        .pages
        .iter()
        .filter(|p| p.cid.is_none())
        .map(|p| p.id)
        .collect();
    let to_wayback: Vec<i64> = if wayback { ids } else { Vec::new() };
    let to_pin: Vec<i64> = if pin { to_pin } else { Vec::new() };
    if !to_wayback.is_empty() || !to_pin.is_empty() {
        for &id in &to_wayback {
            let _ = store.set_wayback(id, "pending", None, None);
        }
        for &id in &to_pin {
            let _ = store.set_ipfs(id, "pending", None, None, None);
        }
        // In thread order, each page once.
        let order: Vec<i64> = saved
            .pages
            .iter()
            .map(|p| p.id)
            .filter(|id| to_wayback.contains(id) || to_pin.contains(id))
            .collect();
        let busy2 = state.busy();
        let store2 = store.clone();
        std::thread::spawn(move || {
            let _busy = busy2;
            // One page at a time: Save Page Now and pinning services
            // rate-limit bursts.
            for id in order {
                if to_wayback.contains(&id) {
                    if let Ok(p) =
                        persistwise_core::backup_wayback(&store2, id, &Wayback::default())
                    {
                        let _ = app.emit("page-updated", p);
                    }
                }
                if to_pin.contains(&id) {
                    if let Ok(p) = persistwise_core::backup_ipfs(&store2, id) {
                        let _ = app.emit("page-updated", p);
                    }
                }
            }
        });
    }
    drop(busy);
    Ok(saved)
}

#[tauri::command]
fn get_thread(state: State<AppState>, id: i64) -> CmdResult<Option<Thread>> {
    state.store()?.thread(id).map_err(err)
}

#[tauri::command]
fn delete_thread(state: State<AppState>, id: i64) -> CmdResult<()> {
    state.store()?.delete_thread(id).map_err(err)
}

fn spawn_wayback(app: AppHandle, store: Arc<Store>, id: i64, busy: Busy) {
    let _ = store.set_wayback(id, "pending", None, None);
    std::thread::spawn(move || {
        let _busy = busy;
        let result = persistwise_core::backup_wayback(&store, id, &Wayback::default());
        if let Ok(page) = result {
            let _ = app.emit("page-updated", page);
        }
    });
}

fn spawn_ipfs(app: AppHandle, store: Arc<Store>, id: i64, busy: Busy) {
    let _ = store.set_ipfs(id, "pending", None, None, None);
    std::thread::spawn(move || {
        let _busy = busy;
        if let Ok(page) = persistwise_core::backup_ipfs(&store, id) {
            let _ = app.emit("page-updated", page);
        }
    });
}

#[tauri::command]
fn send_to_wayback(app: AppHandle, state: State<AppState>, id: i64) -> CmdResult<()> {
    state
        .store()?
        .page(id)
        .map_err(err)?
        .ok_or("no such page")?;
    spawn_wayback(app, state.store()?, id, state.busy());
    Ok(())
}

#[tauri::command]
fn pin_to_ipfs(app: AppHandle, state: State<AppState>, id: i64) -> CmdResult<()> {
    let s = settings::load(state.store()?.root());
    if !ipfs::is_configured(&s.ipfs, &settings::load_secrets(state.store()?.root())) {
        return Err("IPFS is not set up. You can set it up in Settings.".into());
    }
    spawn_ipfs(app, state.store()?, id, state.busy());
    Ok(())
}

#[tauri::command]
fn delete_page(state: State<AppState>, id: i64) -> CmdResult<()> {
    state.store()?.delete_page(id).map_err(err)
}

// ---------- feeds ----------

#[tauri::command]
async fn add_feed(
    state: State<'_, AppState>,
    poller: State<'_, poller::Poller>,
    url: String,
) -> CmdResult<Feed> {
    state.not_switching()?;
    let _busy = state.busy();
    let store = state.store()?;
    let (feed, _created) =
        blocking(move || persistwise_core::feeds::subscribe(&store, &url)).await?;
    poller.check_now(Some(feed.id));
    Ok(feed)
}

/// Embeds images/styles into one imported copy now.
#[tauri::command]
async fn localize_page(state: State<'_, AppState>, id: i64) -> CmdResult<Page> {
    state.not_switching()?;
    let _busy = state.busy();
    let store = state.store()?;
    blocking(move || persistwise_core::localize_page(&store, id, &CaptureOptions::default())).await
}

#[tauri::command]
fn check_feeds(poller: State<poller::Poller>, feed_id: Option<i64>) {
    poller.check_now(feed_id);
}

#[tauri::command]
fn polling_now(poller: State<poller::Poller>) -> bool {
    poller.running.load(std::sync::atomic::Ordering::SeqCst)
}

#[tauri::command]
fn set_feed_paused(state: State<AppState>, id: i64, paused: bool) -> CmdResult<()> {
    state
        .store()?
        .set_feed_status(id, if paused { "paused" } else { "active" }, None, false)
        .map_err(err)
}

#[tauri::command]
fn remove_feed(state: State<AppState>, id: i64) -> CmdResult<()> {
    state.store()?.delete_feed(id).map_err(err)
}

#[tauri::command]
fn background_status(state: State<AppState>) -> CmdResult<background::Status> {
    Ok(background::status(state.store()?.root()))
}

#[tauri::command]
fn set_background(state: State<AppState>, enabled: bool) -> CmdResult<background::Status> {
    if enabled {
        let minutes = settings::load(state.store()?.root()).feeds.poll_minutes;
        background::enable(
            state.store()?.root(),
            if minutes == 0 { 15 } else { minutes },
        )
    } else {
        background::disable(state.store()?.root())
    }
}

#[derive(Serialize)]
struct SettingsView {
    settings: Settings,
    kubo_token: Option<String>,
    pinata_jwt: Option<String>,
    gateway_default: String,
}

fn settings_view(store: &Store) -> SettingsView {
    let s = settings::load(store.root());
    let sec = settings::load_secrets(store.root());
    let mask = |v: Option<String>| v.filter(|v| !v.is_empty()).map(|v| util::mask_secret(&v));
    SettingsView {
        gateway_default: s.ipfs.gateway_or_default(),
        settings: s,
        kubo_token: mask(sec.kubo_token),
        pinata_jwt: mask(sec.pinata_jwt),
    }
}

#[tauri::command]
fn get_settings(state: State<AppState>) -> CmdResult<SettingsView> {
    Ok(settings_view(state.store()?.as_ref()))
}

/// For each secret: absent = keep as is, "" = remove, anything else = replace.
#[derive(Deserialize)]
struct SecretsUpdate {
    kubo_token: Option<String>,
    pinata_jwt: Option<String>,
}

#[tauri::command]
fn save_settings(
    state: State<AppState>,
    settings: Settings,
    secrets: Option<SecretsUpdate>,
) -> CmdResult<SettingsView> {
    let store = state.store()?;
    let root = store.root();
    settings::save(root, &settings).map_err(err)?;
    // Keep the background timer's schedule in step with the setting.
    if cfg!(target_os = "linux")
        && background::status(root).enabled
        && settings.feeds.poll_minutes > 0
    {
        let _ = background::enable(root, settings.feeds.poll_minutes);
    }
    if let Some(up) = secrets {
        let mut cur: Secrets = settings::load_secrets(root);
        let apply = |slot: &mut Option<String>, v: Option<String>| {
            if let Some(v) = v {
                let v = v.trim().to_string();
                *slot = if v.is_empty() { None } else { Some(v) };
            }
        };
        apply(&mut cur.kubo_token, up.kubo_token);
        apply(&mut cur.pinata_jwt, up.pinata_jwt);
        settings::save_secrets(root, &cur).map_err(err)?;
    }
    Ok(settings_view(state.store()?.as_ref()))
}

#[tauri::command]
async fn test_ipfs(state: State<'_, AppState>) -> CmdResult<String> {
    let root = state.store()?.root().to_path_buf();
    blocking(move || {
        let s = settings::load(&root);
        ipfs::test_connection(
            &s.ipfs,
            &settings::load_secrets(&root),
            &ipfs::Endpoints::default(),
        )
    })
    .await
}

#[derive(Serialize)]
struct ImportResult {
    path: String,
    report: import::Report,
}

/// Lets the user pick an export (.zip or folder) and imports it.
/// Returns None if the picker was cancelled.
#[tauri::command]
async fn import_export(
    app: AppHandle,
    state: State<'_, AppState>,
    folder: bool,
) -> CmdResult<Option<ImportResult>> {
    let dialog = app.dialog().file().set_title("Choose a Persistwise export");
    let picked = if folder {
        dialog.blocking_pick_folder()
    } else {
        dialog
            .add_filter("Persistwise export", &["zip"])
            .blocking_pick_file()
    };
    let Some(picked) = picked else {
        return Ok(None);
    };
    let path = picked.into_path().map_err(err)?;
    state.not_switching()?;
    let _busy = state.busy();
    let store = state.store()?;
    let shown = path.display().to_string();
    let report = blocking(move || import::import(&store, &path)).await?;
    Ok(Some(ImportResult {
        path: shown,
        report,
    }))
}

/// Asks where to save, then writes the whole archive as an export zip (the
/// same format Import reads). Progress is announced as `export-progress`
/// events. Returns None if the save dialog was cancelled.
#[tauri::command]
async fn export_archive(
    app: AppHandle,
    state: State<'_, AppState>,
    warc: bool,
) -> CmdResult<Option<export::ExportReport>> {
    let name = export::default_name();
    let picked = app
        .dialog()
        .file()
        .set_title("Export your Persistwise archive")
        .set_file_name(format!("{name}.zip"))
        .add_filter("Persistwise export", &["zip"])
        .blocking_save_file();
    let Some(picked) = picked else {
        return Ok(None);
    };
    let dest = picked.into_path().map_err(err)?;
    state.not_switching()?;
    let _busy = state.busy();
    let store = state.store()?;
    let opts = export::ExportOptions {
        top_folder: Some(name),
        warc,
        ..Default::default()
    };
    let report = blocking(move || {
        let mut last = std::time::Instant::now() - std::time::Duration::from_secs(1);
        export::export(&store, &dest, &opts, &mut |p| {
            // A few updates a second is plenty.
            if last.elapsed().as_millis() >= 150 || p.done + 1 >= p.total {
                last = std::time::Instant::now();
                let _ = app.emit("export-progress", &p);
            }
        })
    })
    .await?;
    Ok(Some(report))
}

/// What a PDF of a page (or its whole thread) would hold, before asking
/// where to save it. Errors when there is no local copy to print.
#[tauri::command]
async fn pdf_plan(state: State<'_, AppState>, id: i64, whole_thread: bool) -> CmdResult<pdf::Plan> {
    let store = state.store()?;
    blocking(move || plan_for(&store, id, whole_thread)).await
}

fn plan_for(store: &Store, id: i64, whole_thread: bool) -> anyhow::Result<pdf::Plan> {
    let page = store
        .page(id)?
        .ok_or_else(|| anyhow::anyhow!("that page is not in the archive"))?;
    match (whole_thread, page.thread_id) {
        (true, Some(tid)) => pdf::plan_thread(store, tid),
        _ => pdf::plan_page(store, id),
    }
}

/// Asks where to save, then makes a PDF of a saved page, or of its whole
/// thread, from the local copy only. None = the dialog was cancelled.
#[tauri::command]
async fn export_pdf(
    app: AppHandle,
    state: State<'_, AppState>,
    jobs: State<'_, pdfprint::PrintJobs>,
    id: i64,
    whole_thread: bool,
) -> CmdResult<Option<pdf::Written>> {
    let store = state.store()?;
    // Fails early (no dialog) when there is nothing to print.
    let s2 = store.clone();
    let plan = blocking(move || plan_for(&s2, id, whole_thread)).await?;
    let picked = app
        .dialog()
        .file()
        .set_title(if whole_thread {
            "Export thread as PDF"
        } else {
            "Export page as PDF"
        })
        .set_file_name(&plan.file_name)
        .add_filter("PDF", &["pdf"])
        .blocking_save_file();
    let Some(picked) = picked else {
        return Ok(None);
    };
    let dest = picked.into_path().map_err(err)?;
    let _busy = state.busy();
    let jobs = jobs.inner().clone();
    blocking(move || {
        let _one = jobs.lock();
        let total = plan.parts.len();
        let mut n = 0;
        pdf::write(&plan, &dest, &mut |_, html| {
            n += 1;
            let _ = app.emit("pdf-progress", (n, total));
            pdfprint::render_html(&app, &jobs, html)
        })
    })
    .await
    .map(Some)
}

/// --smoke-test only: prints a fixed page through the real webview and
/// checks the PDF (valid, has the page's text, two pages merge) and that
/// printing made no network connection. Also prints the first saved page.
#[tauri::command]
async fn smoke_pdf_check(
    app: AppHandle,
    state: State<'_, AppState>,
    jobs: State<'_, pdfprint::PrintJobs>,
) -> CmdResult<String> {
    if !state.smoke {
        return Err("only available in --smoke-test".into());
    }
    let store = state.store()?;
    let jobs = jobs.inner().clone();
    blocking(move || {
        let _one = jobs.lock();
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        // 1x1 PNG.
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let html = format!(
            "<!doctype html><html><head><meta charset=utf-8><title>PDF check</title>\
             <link rel=stylesheet href=\"http://127.0.0.1:{port}/style.css\"></head><body>\
             <h1>Persistwise PDF check</h1><p>Zanzibar quokka 4471</p>\
             <img alt=inline src=\"data:image/png;base64,{png}\" width=40 height=40>\
             <img alt=remote src=\"http://127.0.0.1:{port}/remote.png\"></body></html>"
        );
        let one = pdfprint::render_html(&app, &jobs, html.as_bytes())?;
        let text = pdf::text(&one).unwrap_or_default();
        let has_text = text.contains("Zanzibar quokka 4471");
        let (merged, _) = pdf::merge(&[one.clone(), one.clone()])?;
        let pages = pdf::page_count(&merged)?;
        let mut out = format!(
            "pdf ok, {} bytes, text {}, merged {} pages",
            one.len(),
            if has_text { "found" } else { "NOT FOUND" },
            pages
        );
        // PERSISTWISE_SMOKE_PDF_DIR: keep the PDFs made here, to look at.
        let keep = std::env::var_os("PERSISTWISE_SMOKE_PDF_DIR").map(PathBuf::from);
        let save = |name: &str, bytes: &[u8]| {
            if let Some(dir) = &keep {
                let _ = std::fs::create_dir_all(dir);
                let _ = std::fs::write(dir.join(name), bytes);
            }
        };
        save("check.pdf", &one);
        // A real saved page, and a saved thread, if there are some.
        if let Some(p) = store
            .list_pages(None, None, 20, 0)?
            .into_iter()
            .find(|p| p.local_path.is_some() && p.content_type == "text/html")
        {
            let plan = pdf::plan_page(&store, p.id)?;
            let (bytes, _) = pdf::build(&plan, &mut |_, h| pdfprint::render_html(&app, &jobs, h))?;
            out.push_str(&format!(", saved page {} bytes", bytes.len()));
            save("page.pdf", &bytes);
        }
        if let Some(tid) = store.thread_ids()?.first() {
            let plan = pdf::plan_thread(&store, *tid)?;
            let (bytes, _) = pdf::build(&plan, &mut |_, h| pdfprint::render_html(&app, &jobs, h))?;
            let n = pdf::page_count(&bytes)?;
            out.push_str(&format!(", thread of {} saved pages -> {n} PDF pages", plan.parts.len()));
            save("thread.pdf", &bytes);
            if n < plan.parts.len() {
                anyhow::bail!("{out}");
            }
        }
        let mut connections = 0;
        while listener.accept().is_ok() {
            connections += 1;
        }
        out.push_str(&format!(", network connections {connections}"));
        if !has_text || pages != 2 || connections != 0 {
            anyhow::bail!("{out}");
        }
        Ok(out)
    })
    .await
}

/// Opens a URL or file with the desktop's default app. On Linux this runs
/// xdg-open with the host environment restored (see hostenv.rs), falling
/// back to the opener plugin; elsewhere it uses the opener plugin.
fn open_target(app: &AppHandle, target: &str, is_url: bool) -> CmdResult<()> {
    #[cfg(target_os = "linux")]
    if hostenv::xdg_open(target).is_ok() {
        return Ok(());
    }
    if is_url {
        app.opener().open_url(target, None::<&str>).map_err(err)
    } else {
        app.opener().open_path(target, None::<&str>).map_err(err)
    }
}

#[tauri::command]
fn open_data_dir(app: AppHandle, state: State<AppState>) -> CmdResult<()> {
    open_target(&app, &state.store()?.root().display().to_string(), false)
}

// ---------- archive folder ----------

#[derive(Serialize)]
struct LocationView {
    path: String,
    default_path: String,
    source: Source,
    is_default: bool,
    /// PERSISTWISE_DATA_DIR is set, so the folder cannot be changed here.
    env_locked: bool,
    /// Set while the archive folder is missing: the UI shows the recovery
    /// screen and `path` is the missing folder.
    unavailable: Option<UnavailableView>,
}

#[derive(Serialize)]
struct UnavailableView {
    /// Why, in a sentence.
    message: String,
    /// The folder the archive was moved away from, if a moved-to note led
    /// to the missing folder.
    moved_from: Option<String>,
}

fn location_view(state: &AppState) -> CmdResult<LocationView> {
    let loc = Locator::from_env().map_err(err)?;
    let (root, unavailable) = match current(&state.shared) {
        Some(store) => (store.root().to_path_buf(), None),
        None => {
            let u = state
                .unavailable()
                .ok_or("no archive is open, and no reason was recorded")?;
            let view = UnavailableView {
                message: format!(
                    "Persistwise cannot find your archive folder {}. If it is on a drive that is not connected, reconnect it and press Retry.",
                    u.path.display()
                ),
                moved_from: u.followed_from.as_ref().map(|p| p.display().to_string()),
            };
            (u.path, Some(view))
        }
    };
    let is_default = location::same_dir(&root, &loc.default_dir);
    let source = if loc.env_dir.is_some() {
        Source::Env
    } else if is_default {
        Source::Default
    } else {
        Source::Chosen
    };
    Ok(LocationView {
        path: root.display().to_string(),
        default_path: loc.default_dir.display().to_string(),
        source,
        is_default,
        env_locked: loc.env_dir.is_some(),
        unavailable,
    })
}

#[tauri::command]
fn archive_location(state: State<AppState>) -> CmdResult<LocationView> {
    location_view(&state)
}

/// The folder new choices are checked against: the open archive, or the
/// missing one while recovering.
fn reference_root(state: &AppState) -> CmdResult<PathBuf> {
    match current(&state.shared) {
        Some(s) => Ok(s.root().to_path_buf()),
        None => state
            .unavailable()
            .map(|u| u.path)
            .ok_or_else(|| "no archive is open".to_string()),
    }
}

#[derive(Serialize)]
struct FolderCheck {
    path: String,
    kind: FolderKind,
    is_default: bool,
    /// For a folder with other files in it: the Persistwise subfolder that is
    /// offered instead, and what it holds.
    subfolder: Option<String>,
    subfolder_kind: Option<FolderKind>,
    /// No archive is open (recovery): only opening an archive or starting a
    /// fresh one is possible.
    recovering: bool,
}

fn check_folder(reference: &Path, path: PathBuf, recovering: bool) -> CmdResult<FolderCheck> {
    let default = location::default_dir().map_err(err)?;
    let c = location::check_folder(reference, &path).map_err(|e| format!("{e:#}"))?;
    Ok(FolderCheck {
        is_default: location::same_dir(&c.path, &default),
        path: c.path.display().to_string(),
        kind: c.kind,
        subfolder: c.subfolder.map(|p| p.display().to_string()),
        subfolder_kind: c.subfolder_kind,
        recovering,
    })
}

fn refuse_if_env_locked() -> CmdResult<()> {
    if std::env::var_os(location::ENV_VAR).is_some_and(|v| !v.is_empty()) {
        return Err(format!(
            "{} is set, so the archive folder comes from it. Unset it to choose a folder here.",
            location::ENV_VAR
        ));
    }
    Ok(())
}

/// Lets the user pick a new archive folder (through the desktop's folder
/// picker, which is the file-chooser portal in the Flatpak) and says what is
/// in it. Nothing changes until `change_archive_folder`. None = cancelled.
#[tauri::command]
async fn pick_archive_folder(
    app: AppHandle,
    state: State<'_, AppState>,
) -> CmdResult<Option<FolderCheck>> {
    refuse_if_env_locked()?;
    let picked = app
        .dialog()
        .file()
        .set_title("Choose a folder for your Persistwise archive")
        .blocking_pick_folder();
    let Some(picked) = picked else {
        return Ok(None);
    };
    let path = picked.into_path().map_err(err)?;
    let reference = reference_root(&state)?;
    let recovering = current(&state.shared).is_none();
    blocking(move || check_folder(&reference, path, recovering).map_err(anyhow::Error::msg))
        .await
        .map(Some)
}

/// Like `pick_archive_folder`, for going back to the default folder.
#[tauri::command]
fn check_default_folder(state: State<AppState>) -> CmdResult<FolderCheck> {
    refuse_if_env_locked()?;
    check_folder(
        &reference_root(&state)?,
        location::default_dir().map_err(err)?,
        current(&state.shared).is_none(),
    )
}

/// Recovery: tries the archive folder again (after the user reconnected its
/// drive). On success the app opens it as usual.
#[tauri::command]
fn retry_archive_folder(state: State<AppState>) -> CmdResult<LocationView> {
    if current(&state.shared).is_some() {
        return location_view(&state);
    }
    let resolved = Locator::from_env()
        .and_then(|l| l.resolve())
        .map_err(|e| match e.downcast_ref::<location::Unavailable>() {
            Some(u) => format!(
                "{} is still not available. Check that its drive is connected, or choose another folder.",
                u.path.display()
            ),
            None => format!("{e:#}"),
        })?;
    let store = Arc::new(Store::open(&resolved.path).map_err(|e| format!("{e:#}"))?);
    state.install(store.clone());
    background::sync_windows(store.root());
    location_view(&state)
}

#[derive(Serialize)]
struct ChangeResult {
    location: LocationView,
    /// Something that went wrong after the switch itself succeeded.
    warning: Option<String>,
}

/// Switches the archive to `path`: opens the archive already there, or
/// moves / copies the current one there, or starts a fresh one (with or
/// without the current settings and keys). The running app then uses the
/// new folder, the choice is remembered for next time and the Linux
/// background timer (if on) is pointed at it. While recovering from a
/// missing folder, only opening an archive or starting a fresh one works.
#[tauri::command]
async fn change_archive_folder(
    state: State<'_, AppState>,
    poller: State<'_, poller::Poller>,
    path: String,
    how: Transfer,
) -> CmdResult<ChangeResult> {
    refuse_if_env_locked()?;
    let loc = Locator::from_env().map_err(err)?;
    if poller.running.load(Ordering::SeqCst) {
        return Err("Feeds are being checked right now. Try again when that has finished.".into());
    }
    if state.busy.load(Ordering::SeqCst) > 0 {
        return Err("A save or backup is still running. Try again when it has finished.".into());
    }
    if state.switching.swap(true, Ordering::SeqCst) {
        return Err("Your archive is already being moved.".into());
    }
    struct Reset(Arc<AtomicBool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let _reset = Reset(state.switching.clone());

    let dest = PathBuf::from(path);
    let old = current(&state.shared);
    let old_root = old.as_ref().map(|s| s.root().to_path_buf());
    let prepared = match old {
        Some(old) => blocking(move || location::prepare(&old, &dest, how)).await?,
        None => {
            let missing = reference_root(&state)?;
            blocking(move || location::prepare_without_archive(&missing, &dest, how)).await?
        }
    };
    let new_store = Arc::new(Store::open(&prepared.dest).map_err(|e| format!("{e:#}"))?);
    loc.set_chosen(&prepared.dest)
        .map_err(|e| format!("could not remember the new folder: {e:#}"))?;
    state.install(new_store.clone());

    let mut warnings = Vec::new();
    if let (Transfer::Move, Some(old_root)) = (how, old_root) {
        let p = prepared.clone();
        let r = blocking(move || location::finish_move(&old_root, &p)).await;
        if let Err(e) = r {
            warnings.push(e);
        }
    }
    let new_root = new_store.root().to_path_buf();
    if cfg!(target_os = "linux") && background::status(&new_root).enabled {
        let minutes = settings::load(&new_root).feeds.poll_minutes;
        if let Err(e) = background::enable(&new_root, if minutes == 0 { 15 } else { minutes }) {
            warnings.push(format!(
                "could not point the background feed timer at the new folder: {e}"
            ));
        }
    }
    background::sync_windows(&new_root);
    Ok(ChangeResult {
        location: location_view(&state)?,
        warning: (!warnings.is_empty()).then(|| warnings.join(" ")),
    })
}

/// Opens a page's saved file in the system's default app (for PDFs etc).
#[tauri::command]
fn open_saved_file(app: AppHandle, state: State<AppState>, id: i64) -> CmdResult<()> {
    let page = state
        .store()?
        .page(id)
        .map_err(err)?
        .ok_or("no such page")?;
    let path = state
        .store()?
        .file_path(&page)
        .ok_or("the saved copy is missing")?;
    open_target(&app, &path.display().to_string(), false)
}

#[tauri::command]
fn open_external(app: AppHandle, url: String) -> CmdResult<()> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("only web links can be opened".into());
    }
    open_target(&app, &url, true)
}

#[tauri::command]
fn ipfs_link(state: State<AppState>, cid: String) -> CmdResult<String> {
    Ok(ipfs::gateway_url(
        &settings::load(state.store()?.root()).ipfs,
        &cid,
    ))
}

#[tauri::command]
fn omarchy_theme() -> Option<theme::ThemeColors> {
    theme::read()
}

/// A saved page is someone else's HTML, shown with no scripts, no forms, no
/// plugins and an opaque origin. Inlined assets are data: URIs; remote
/// images/styles/fonts are allowed for copies whose assets were not inlined
/// (imports from the web app keep absolute links).
const SAVED_COPY_CSP: &str = "sandbox; default-src 'none'; img-src data: https: http:; style-src 'unsafe-inline' data: https: http:; \
    font-src data: https: http:; media-src data:; base-uri 'none'; form-action 'none'";

/// Origins of the app's own UI (Linux/macOS-style and Windows-style). Only
/// these may read saved copies with fetch(); iframes need no CORS.
const APP_ORIGINS: [&str; 3] = [
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
];

fn serve_saved_copy(store: &Store, request: &tauri::http::Request<Vec<u8>>) -> Response<Vec<u8>> {
    let path = request.uri().path();
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|o| o.to_str().ok())
        .filter(|o| APP_ORIGINS.contains(o))
        .map(str::to_string);
    let mut resp = serve_saved_copy_inner(store, path);
    if let Some(o) = origin {
        if let Ok(v) = header::HeaderValue::from_str(&o) {
            resp.headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
            resp.headers_mut().insert(
                header::ACCESS_CONTROL_EXPOSE_HEADERS,
                header::HeaderValue::from_static("Content-Security-Policy"),
            );
        }
    }
    resp
}

/// A document waiting to be printed to PDF (see pdfprint.rs), served with
/// a policy that allows no network at all.
fn serve_print_job(jobs: &pdfprint::PrintJobs, path: &str) -> Option<Response<Vec<u8>>> {
    let token = path.trim_matches('/').strip_prefix("print/")?;
    let html = jobs.get(token)?;
    Some(
        Response::builder()
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header("Content-Security-Policy", pdfprint::PRINT_CSP)
            .header("X-Content-Type-Options", "nosniff")
            .header("Referrer-Policy", "no-referrer")
            .header(header::CACHE_CONTROL, "no-store")
            .body(html)
            .unwrap(),
    )
}

fn serve_saved_copy_inner(store: &Store, path: &str) -> Response<Vec<u8>> {
    let not_found = || {
        Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain")
            .body(b"Not found".to_vec())
            .unwrap()
    };
    let Ok(id) = path.trim_matches('/').parse::<i64>() else {
        return not_found();
    };
    let Ok(Some(page)) = store.page(id) else {
        return not_found();
    };
    let Some(file) = store.file_path(&page) else {
        return not_found();
    };
    let Ok(bytes) = std::fs::read(file) else {
        return not_found();
    };
    let ct = if page.content_type == "text/html" {
        "text/html; charset=utf-8".to_string()
    } else {
        page.content_type.clone()
    };
    Response::builder()
        .header(header::CONTENT_TYPE, ct)
        .header("Content-Security-Policy", SAVED_COPY_CSP)
        .header("X-Content-Type-Options", "nosniff")
        .header("Referrer-Policy", "no-referrer")
        .header(header::CACHE_CONTROL, "no-store")
        .body(bytes)
        .unwrap()
}

/// The desktop file id. Used as the Wayland app_id and X11 WM_CLASS so docks
/// and launchers group the window under the right icon.
pub const APP_ID: &str = "com.ninepointlabs.Persistwise";

const SMOKE_JS: &str = r##"
(async () => {
  const out = [];
  try {
    const { invoke } = window.__TAURI__.core;
    const where = await invoke("archive_location");
    if (where.unavailable) {
      // Launched on a missing archive folder: the recovery screen, not an
      // empty archive.
      const shown = !document.querySelector("#recovery").hidden && document.querySelector(".layout").offsetParent === null;
      const blocked = await invoke("app_info").then(() => false, () => true);
      out.push("recovery screen " + (shown ? "shown" : "MISSING") + " for " + where.path + ", archive commands " + (blocked ? "refused" : "ANSWERED"));
      if (!shown || !blocked) throw new Error("recovery screen misbehaved");
      await invoke("smoke_report", { ok: true, details: out.join("; ") });
      return;
    }
    const info = await invoke("app_info");
    out.push("ipc ok, pages=" + info.stats.pages);
    const loc = await invoke("archive_location");
    out.push("archive folder " + loc.source + (loc.path === info.data_dir ? "" : " MISMATCH"));
    if (loc.path !== info.data_dir) throw new Error("archive_location disagrees with app_info");
    const pages = await invoke("list_pages", { limit: 5 });
    out.push("list ok, " + pages.length + " rows, ui rendered " + document.querySelectorAll(".page").length + " cards");
    const withCopy = pages.find((p) => p.local_path);
    if (withCopy) {
      const url = info.platform === "windows" ? "http://pwcopy.localhost/" + withCopy.id : "pwcopy://localhost/" + withCopy.id;
      const r = await fetch(url);
      const body = await r.text();
      out.push("copy " + r.status + " csp=" + (r.headers.get("content-security-policy") || "").startsWith("sandbox") + " bytes=" + body.length);
      const missing = await fetch(url.replace(/\d+$/, "999999"));
      out.push("missing copy " + missing.status);
      const csp = (r.headers.get("content-security-policy") || "").startsWith("sandbox");
      if (r.status !== 200 || !csp || missing.status !== 404) throw new Error("saved copy protocol misbehaved");
    }
    // The About view, rendered by the real web view.
    const facts = await invoke("about_info");
    show("about");
    await new Promise((r) => setTimeout(r, 300));
    const shownLicense = document.querySelector("#about-license-text").textContent;
    const licensePaneHidden = document.querySelector("#about-license-text").hidden;
    const supportShown = document.querySelector("#about-email").textContent;
    out.push("about " + facts.version + ", license " + (shownLicense === facts.license_text ? "ok" : "MISMATCH") + ", support " + supportShown);
    if (shownLicense !== facts.license_text || !licensePaneHidden || supportShown !== "help@ninepointlabs.com" || facts.version !== info.version) throw new Error("about view misbehaved");
    show("pages");

    // PDF export through the real webview (print to file, no network).
    out.push(await invoke("smoke_pdf_check"));
    // Feed polling through the real poller thread and its events.
    const feeds = await invoke("list_feeds");
    if (feeds.length) {
      const done = new Promise((resolve) => {
        window.__TAURI__.event.listen("poll-state", (e) => { if (!e.payload.running) resolve(e.payload); });
      });
      await invoke("check_feeds", { feedId: null });
      const st = await done;
      if (st.message) throw new Error("poll: " + st.message);
      out.push("poll ok, " + st.reports.length + " feeds, " + st.reports.reduce((a, r) => a + r.new_pages, 0) + " new, errors=" + st.reports.filter((r) => r.error).length);
    }
    await invoke("smoke_report", { ok: true, details: out.join("; ") });
  } catch (e) {
    await window.__TAURI__.core.invoke("smoke_report", { ok: false, details: out.join("; ") + " ERROR " + e });
  }
})();
"##;

#[tauri::command]
fn smoke_report(app: AppHandle, ok: bool, details: String) {
    println!(
        "smoke test {}: {details}",
        if ok { "passed" } else { "FAILED" }
    );
    app.exit(if ok { 0 } else { 5 });
}

/// Shows and focuses the main window (it starts hidden).
fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

#[cfg(windows)]
mod tray {
    //! Tray icon so Persistwise can keep checking feeds with its window closed.
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    use tauri::Manager;

    pub fn install(app: &mut tauri::App) -> tauri::Result<()> {
        let open = MenuItem::with_id(app, "open", "Open Persistwise", true, None::<&str>)?;
        let check = MenuItem::with_id(app, "check", "Check feeds now", true, None::<&str>)?;
        let quit = MenuItem::with_id(app, "quit", "Quit Persistwise", true, None::<&str>)?;
        let menu = Menu::with_items(app, &[&open, &check, &quit])?;
        let mut tray = TrayIconBuilder::with_id("main")
            .tooltip("Persistwise")
            .menu(&menu)
            .show_menu_on_left_click(false)
            .on_menu_event(|app, event| match event.id.as_ref() {
                "open" => super::show_main(app),
                "check" => app.state::<super::poller::Poller>().check_now(None),
                "quit" => app.exit(0),
                _ => {}
            })
            .on_tray_icon_event(|tray, event| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    super::show_main(tray.app_handle());
                }
            });
        if let Some(icon) = app.default_window_icon() {
            tray = tray.icon(icon.clone());
        }
        tray.build(app)?;
        Ok(())
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    {
        glib::set_prgname(Some(APP_ID));
        glib::set_application_name("Persistwise");
        // Wayland app_id and X11 WM_CLASS instance both come from this. (On
        // X11 GTK capitalises the class part; launchers match the instance.)
    }
    if std::env::args().any(|a| a == "--version") {
        println!("persistwise-desktop {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let args: Vec<String> = std::env::args().collect();
    // Modes that run without a window (or, for --background, only to check
    // feeds) cannot show the recovery screen; a missing folder is an error
    // there, as before.
    let headless = args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--import"
                | "--export"
                | "--poll"
                | "--self-test"
                | "--print-child-env"
                | "--background"
        )
    });
    // PERSISTWISE_DATA_DIR, else the folder chosen in Settings, else the
    // default. Every mode below (--poll, --import, --self-test,
    // --smoke-test and the window) uses the same answer. When the chosen
    // folder is missing, the window opens on the recovery screen instead;
    // nothing is created anywhere until the user picks what to do.
    let mut unavailable: Option<location::Unavailable> = None;
    let opened: Option<(PathBuf, Arc<Store>)> = match Locator::from_env().and_then(|l| l.resolve())
    {
        Ok(r) => {
            if let Some(from) = &r.followed_from {
                eprintln!(
                    "Persistwise: the archive in {} was moved; using {}",
                    from.display(),
                    r.path.display()
                );
            }
            match Store::open(&r.path) {
                Ok(s) => Some((r.path, Arc::new(s))),
                Err(e) => {
                    eprintln!(
                        "Persistwise: could not open the archive in {}: {e:#}",
                        r.path.display()
                    );
                    std::process::exit(1);
                }
            }
        }
        Err(e) => match e.downcast_ref::<location::Unavailable>() {
            // PERSISTWISE_DATA_DIR keeps its plain behaviour: no fallback.
            Some(u) if !headless && u.source != Source::Env => {
                eprintln!("Persistwise: {e:#}. Opening the window to choose what to do.");
                unavailable = Some(u.clone());
                None
            }
            _ => {
                eprintln!("Persistwise: {e:#}");
                std::process::exit(1);
            }
        },
    };
    // Only the window can run without an archive; the modes below need one.
    let (root, store) = match &opened {
        Some((r, s)) => (Some(r.clone()), Some(s.clone())),
        None => (None, None),
    };
    let need = |store: &Option<Arc<Store>>| -> Arc<Store> {
        store
            .clone()
            .expect("headless modes exit above when no archive opens")
    };
    // `--import <export.zip|folder>`: import or re-sync a Persistwise web
    // export without opening a window (handy for a scheduled sync).
    if let Some(i) = args.iter().position(|a| a == "--import") {
        let Some(path) = args.get(i + 1) else {
            eprintln!("usage: persistwise-desktop --import <export.zip|folder>");
            std::process::exit(2);
        };
        match import::import(&need(&store), &hostenv::user_path(path)) {
            Ok(r) => {
                println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
                std::process::exit(if r.problems.is_empty() { 0 } else { 3 });
            }
            Err(e) => {
                eprintln!("import failed: {e:#}");
                std::process::exit(1);
            }
        }
    }
    // `--export <file.zip> [--no-warc]`: write the whole archive as an export
    // zip (the format --import reads) without opening a window.
    if let Some(i) = args.iter().position(|a| a == "--export") {
        let Some(path) = args.get(i + 1).filter(|p| !p.starts_with("--")) else {
            eprintln!("usage: persistwise-desktop --export <file.zip> [--no-warc]");
            std::process::exit(2);
        };
        let opts = export::ExportOptions {
            top_folder: Some(export::default_name()),
            warc: !args.iter().any(|a| a == "--no-warc"),
            ..Default::default()
        };
        match export::export(&need(&store), &hostenv::user_path(path), &opts, &mut |_| {}) {
            Ok(r) => {
                println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
                std::process::exit(if r.problems.is_empty() { 0 } else { 3 });
            }
            Err(e) => {
                eprintln!("export failed: {e:#}");
                std::process::exit(1);
            }
        }
    }
    // `--print-child-env`: show the environment a program started by the app
    // (xdg-open) would get. Used to check the AppImage does not leak its
    // bundled library paths.
    if args.iter().any(|a| a == "--print-child-env") {
        let out = hostenv::host_command("env").output();
        match out {
            Ok(o) => print!("{}", String::from_utf8_lossy(&o.stdout)),
            Err(e) => eprintln!("could not run env: {e}"),
        }
        return;
    }
    // `--self-test`: open the archive, print a summary and exit. Used by the
    // packaging smoke tests; no window, no network.
    // `--poll`: check feeds once, archive new posts, print a JSON report and
    // exit. This is what the background timer runs.
    if args.iter().any(|a| a == "--poll") {
        let store = need(&store);
        let opts = persistwise_core::feeds::PollOptions::from_settings(&store);
        match persistwise_core::feeds::poll_all(&store, None, &opts, &mut |_| {}) {
            Ok(reports) => {
                let localized =
                    persistwise_core::localize_imported(&store, 25, &opts.capture, &mut |_| {});
                println!(
                    "{}",
                    serde_json::to_string_pretty(&reports).unwrap_or_default()
                );
                if localized > 0 {
                    eprintln!("embedded images into {localized} imported page(s)");
                }
                return;
            }
            Err(e)
                if e.downcast_ref::<persistwise_core::feeds::AlreadyPolling>()
                    .is_some() =>
            {
                println!("Feeds are already being checked; nothing to do.");
                return;
            }
            Err(e) => {
                eprintln!("feed check failed: {e:#}");
                std::process::exit(1);
            }
        }
    }
    if args.iter().any(|a| a == "--self-test") {
        let stats = need(&store).stats().expect("stats");
        println!(
            "persistwise-desktop {} ok: data_dir={} pages={}",
            env!("CARGO_PKG_VERSION"),
            need(&store).root().display(),
            stats.pages
        );
        return;
    }

    let smoke = args.iter().any(|a| a == "--smoke-test");
    // `--background` (Windows sign-in start): run hidden in the tray, only
    // when the user has "keep checking feeds when closed" on.
    let background_launch = args.iter().any(|a| a == "--background");
    if background_launch
        && !(cfg!(windows)
            && root
                .as_deref()
                .is_some_and(|r| settings::load(r).feeds.background))
    {
        return;
    }
    if let Some(root) = &root {
        background::sync_windows(root);
    }
    let shared: SharedStore = Arc::new(RwLock::new(store));
    let switching = Arc::new(AtomicBool::new(false));
    let protocol_store = shared.clone();
    let print_jobs = pdfprint::PrintJobs::default();
    let protocol_jobs = print_jobs.clone();
    let poller_store = shared.clone();
    let poller_switching = switching.clone();
    let builder = tauri::Builder::default();
    // Windows: a second launch shows the running window instead of starting
    // another copy (it may be hidden in the tray).
    #[cfg(windows)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
        show_main(app);
    }));
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(AppState {
            shared,
            unavailable: Arc::new(std::sync::Mutex::new(unavailable)),
            busy: Arc::new(AtomicUsize::new(0)),
            switching,
            smoke,
        })
        .manage(print_jobs)
        .register_uri_scheme_protocol("pwcopy", move |_ctx, request| {
            if let Some(resp) = serve_print_job(&protocol_jobs, request.uri().path()) {
                return resp;
            }
            match current(&protocol_store) {
                Some(store) => serve_saved_copy(&store, &request),
                None => Response::builder()
                    .status(503)
                    .body(Vec::new())
                    .unwrap_or_default(),
            }
        })
        .setup(move |app| {
            let poller = poller::Poller::start(
                app.handle().clone(),
                poller_store.clone(),
                poller_switching.clone(),
            );
            app.manage(poller);
            #[cfg(windows)]
            tray::install(app)?;
            if !background_launch {
                show_main(app.handle());
            }
            if smoke {
                // Exercises the real webview: IPC, the app CSP and the saved
                // copy protocol. The page reports back through smoke_report.
                if let Some(w) = app.get_webview_window("main") {
                    let w2 = w.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        let _ = w2.eval(SMOKE_JS);
                    });
                }
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(120));
                    eprintln!("smoke test: timed out");
                    handle.exit(4);
                });
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Windows with background checking on: closing hides to the tray.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if cfg!(windows) {
                    let keep = current(&window.state::<AppState>().shared)
                        .is_some_and(|s| settings::load(s.root()).feeds.background);
                    if keep {
                        api.prevent_close();
                        let _ = window.hide();
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            app_info,
            about_info,
            email_support,
            list_pages,
            get_page,
            list_feeds,
            save_page,
            send_to_wayback,
            pin_to_ipfs,
            delete_page,
            get_settings,
            save_settings,
            test_ipfs,
            import_export,
            open_data_dir,
            open_saved_file,
            open_external,
            ipfs_link,
            omarchy_theme,
            smoke_report,
            add_feed,
            localize_page,
            check_feeds,
            polling_now,
            set_feed_paused,
            remove_feed,
            background_status,
            set_background,
            save_thread,
            get_thread,
            delete_thread,
            archive_location,
            pick_archive_folder,
            check_default_folder,
            retry_archive_folder,
            change_archive_folder,
            export_archive,
            pdf_plan,
            export_pdf,
            smoke_pdf_check
        ])
        .run(tauri::generate_context!())
        .expect("error while running Persistwise");
}
