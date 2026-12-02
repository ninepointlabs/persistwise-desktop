// Persistwise Desktop UI. Plain JS, no build step, no third-party code.
"use strict";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (sel) => document.querySelector(sel);
const PAGE_SIZE = 100;
const HIT_START = "";
const HIT_END = "";

const state = {
  query: "",
  feedId: null,
  pages: [],
  offset: 0,
  current: null,
  // The thread the reader is showing, when the current page is part of one.
  thread: null,
  platform: "linux",
  // The archive folder is missing; only the recovery screen is shown.
  recovering: false,
  settings: null,
};

// ---------- small helpers ----------

function h(tag, attrs = {}, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v == null || v === false) continue;
    if (k === "class") el.className = v;
    else if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else el.setAttribute(k, v === true ? "" : v);
  }
  for (const c of children.flat()) {
    if (c == null || c === false) continue;
    el.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return el;
}

function escapeHtml(s) {
  return s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
}

// Search snippets mark hits with private-use characters; escape first, then mark.
function snippetNode(s) {
  const span = document.createElement("p");
  span.className = "snippet";
  span.innerHTML = escapeHtml(s).split(HIT_START).join("<mark>").split(HIT_END).join("</mark>");
  return span;
}

function hostOf(url) {
  try { return new URL(url).host; } catch { return url; }
}

function fmtDate(s) {
  if (!s) return "";
  const d = new Date(s);
  return isNaN(d) ? s : d.toLocaleDateString(undefined, { year: "numeric", month: "short", day: "numeric" });
}

function fmtBytes(n) {
  if (n == null) return "";
  const u = ["B", "KB", "MB", "GB"];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return `${n.toFixed(i ? 1 : 0)} ${u[i]}`;
}

function setStatus(msg, isError = false) {
  const el = $("#status");
  el.textContent = msg || "";
  el.classList.toggle("error", !!isError);
}

function openExternal(url) {
  invoke("open_external", { url }).catch((e) => setStatus(String(e), true));
}

const BADGE_TEXT = {
  wayback: { done: "Wayback ✓", pending: "Wayback…", failed: "Wayback failed" },
  ipfs: { done: "IPFS ✓", pending: "IPFS…", failed: "IPFS failed" },
};

function badges(p) {
  const out = [p.local_path ? h("span", { class: "badge done" }, "Saved locally")
    : p.capture_error ? h("span", { class: "badge failed", title: p.capture_error }, "Download failed, will retry")
    : h("span", { class: "badge" }, "No local copy")];
  if (p.wayback_status !== "off") out.push(h("span", { class: `badge ${p.wayback_status}` }, BADGE_TEXT.wayback[p.wayback_status] || p.wayback_status));
  if (p.ipfs_status !== "off") out.push(h("span", { class: `badge ${p.ipfs_status}` }, BADGE_TEXT.ipfs[p.ipfs_status] || p.ipfs_status));
  if (p.origin === "import") out.push(h("span", { class: "badge" }, "Imported"));
  if (p.thread_status === "partial") out.push(h("span", { class: "badge pending", title: "Not every page of this thread could be saved" }, "Partial thread"));
  return h("div", { class: "badges" }, out);
}

// ---------- views ----------

function show(view) {
  for (const v of document.querySelectorAll(".view")) v.hidden = v.id !== `view-${view}`;
  for (const b of document.querySelectorAll(".nav-item")) {
    const isPages = b.dataset.view === "pages";
    const active = view === "reader" ? isPages && String(state.feedId ?? "") === b.dataset.feed
      : b.dataset.view === view && (!isPages || String(state.feedId ?? "") === b.dataset.feed);
    b.classList.toggle("active", active);
  }
  if (view === "settings") loadSettings();
  if (view === "about") loadAbout();
}

async function refreshSidebar() {
  const [info, feeds] = await Promise.all([invoke("app_info"), invoke("list_feeds")]);
  state.platform = info.platform;
  $("#count-all").textContent = info.stats.pages || "";
  const box = $("#feeds");
  box.replaceChildren();
  state.feeds = feeds;
  if (!feeds.length) box.append(h("p", { class: "hint", style: "padding:0 8px" }, "Follow a blog or newsletter with +."));
  for (const f of feeds) {
    const flag = f.status === "paused" ? h("span", { class: "paused" }, "paused")
      : f.status === "errored" ? h("span", { class: "errored", title: f.last_error || "" }, "error") : null;
    const b = h("button", { class: "nav-item", "data-view": "pages", "data-feed": String(f.id), title: f.url },
      h("span", { class: "name" }, f.name || hostOf(f.url), " ", flag), h("span", { class: "count" }, f.page_count));
    b.addEventListener("click", () => selectFeed(f.id));
    box.append(b);
  }
  renderFeedHeader();
  return info;
}

function selectFeed(id) {
  state.feedId = id;
  renderFeedHeader();
  loadPages();
  show("pages");
}

function renderFeedHeader() {
  const el = $("#feed-header");
  const f = (state.feeds || []).find((x) => x.id === state.feedId);
  if (!f) { el.hidden = true; el.replaceChildren(); return; }
  el.hidden = false;
  const paused = f.status === "paused";
  el.replaceChildren(
    h("h2", {}, f.name || hostOf(f.url)),
    h("div", { class: "meta" },
      h("span", {}, f.url),
      h("span", {}, f.last_polled_at ? `Checked ${fmtDateTime(f.last_polled_at)}` : "Not checked yet"),
      paused ? h("span", {}, "Paused") : null,
      f.origin === "import" ? h("span", {}, "Imported from Persistwise web") : null,
      f.last_error ? h("span", { class: "err" }, `Last check failed: ${f.last_error}`) : null),
    h("div", { class: "row" },
      h("button", { onclick: () => checkFeeds(f.id) }, "Check now"),
      h("button", { onclick: () => pauseFeed(f, !paused) }, paused ? "Resume" : "Pause"),
      h("button", { class: "danger", onclick: () => removeFeed(f) }, "Stop following")),
  );
}

function fmtDateTime(s) {
  const d = new Date(s);
  return isNaN(d) ? s : d.toLocaleString(undefined, { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
}

async function checkFeeds(id = null) {
  await invoke("check_feeds", { feedId: id });
  $("#poll-status").textContent = "Checking feeds…";
}

async function pauseFeed(f, paused) {
  await invoke("set_feed_paused", { id: f.id, paused });
  await refreshSidebar();
}

async function removeFeed(f) {
  if (!confirm(`Stop following “${f.name || f.url}”? Pages already saved from it stay in your archive.`)) return;
  await invoke("remove_feed", { id: f.id });
  state.feedId = null;
  await refreshSidebar();
  await loadPages();
  show("pages");
}

$("#feed-add-toggle").addEventListener("click", () => {
  const form = $("#feed-add");
  form.hidden = !form.hidden;
  if (!form.hidden) $("#feed-url").focus();
});
$("#feeds-check").addEventListener("click", () => checkFeeds(null));
$("#feed-add").addEventListener("submit", async (e) => {
  e.preventDefault();
  let url = $("#feed-url").value.trim();
  if (!url) return;
  if (!/^https?:\/\//i.test(url)) url = `https://${url}`;
  const btn = $("#feed-add-btn");
  btn.disabled = true;
  btn.textContent = "Looking…";
  try {
    const feed = await invoke("add_feed", { url });
    $("#feed-url").value = "";
    $("#feed-add").hidden = true;
    $("#poll-status").textContent = `Following ${feed.name || hostOf(feed.url)}. Saving its posts…`;
    await refreshSidebar();
    selectFeed(feed.id);
  } catch (err) {
    alert(`Could not follow that: ${err}`);
  } finally {
    btn.disabled = false;
    btn.textContent = "Follow";
  }
});

listen("poll-state", async (e) => {
  const st = e.payload;
  const el = $("#poll-status");
  if (st.running) { el.textContent = "Checking feeds…"; return; }
  if (st.message) { el.textContent = st.message; }
  else {
    const n = st.reports.reduce((a, r) => a + r.new_pages, 0);
    const errs = st.reports.filter((r) => r.error).length;
    el.textContent = `Checked ${st.reports.length} feed${st.reports.length === 1 ? "" : "s"} at ${new Date().toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })}: ${n} new post${n === 1 ? "" : "s"}${errs ? `, ${errs} failed` : ""}.`;
  }
  await refreshSidebar();
  if (!$("#view-pages").hidden) await loadPages();
});

async function loadPages(append = false) {
  if (!append) state.offset = 0;
  try {
    const rows = await invoke("list_pages", { query: state.query || null, feedId: state.feedId, limit: PAGE_SIZE, offset: state.offset });
    state.pages = append ? state.pages.concat(rows) : rows;
    state.offset += rows.length;
    renderPages(rows.length === PAGE_SIZE);
  } catch (e) {
    setStatus(String(e), true);
  }
}

function renderPages(hasMore) {
  const list = $("#page-list");
  list.replaceChildren(...state.pages.map(pageItem));
  $("#empty").hidden = state.pages.length > 0 || !!state.query || state.feedId != null;
  $("#more").hidden = !hasMore;
  if (!state.pages.length && state.query) setStatus(`Nothing in your archive matches “${state.query}”.`);
}

function pageItem(p) {
  // Without a search, a thread shows as one item (its first page stands in
  // for it); a search hit inside a thread says which page it is on.
  const asThread = p.thread_id != null && !p.snippet && !state.query;
  const threadTitle = p.thread_title || p.title || hostOf(p.url);
  const li = h("li", { class: "page", tabindex: "0", "data-id": String(p.id) },
    h("h4", {}, asThread ? threadTitle : (p.title || hostOf(p.url))),
    h("div", { class: "meta" },
      h("span", {}, hostOf(p.url)),
      p.feed_name ? h("span", {}, p.feed_name) : null,
      asThread ? h("span", {}, `${p.thread_page_count} page${p.thread_page_count === 1 ? "" : "s"}`) : null,
      !asThread && p.thread_id != null ? h("span", {}, `Page ${p.thread_page} of ${p.thread_page_count} in “${threadTitle}”`) : null,
      h("span", {}, asThread ? `Saved ${fmtDate(p.thread_saved_at || p.saved_at)}`
        : p.published_at ? `Published ${fmtDate(p.published_at)}` : `Saved ${fmtDate(p.saved_at)}`),
      !asThread && p.size_bytes ? h("span", {}, fmtBytes(p.size_bytes)) : null),
    p.snippet ? snippetNode(p.snippet) : null,
    asThread ? h("div", { class: "badges" }, h("span", { class: "badge thread" }, "Thread"),
      p.thread_status === "partial" ? h("span", { class: "badge pending", title: "Not every page of this thread could be saved" }, "Partial thread") : null)
      : badges(p));
  li.addEventListener("click", () => openReader(p.id));
  li.addEventListener("keydown", (e) => { if (e.key === "Enter") openReader(p.id); });
  return li;
}

function copyUrl(id) {
  return state.platform === "windows" ? `http://pwcopy.localhost/${id}` : `pwcopy://localhost/${id}`;
}

async function openReader(id) {
  const p = await invoke("get_page", { id });
  if (!p) return;
  readerStatus();
  state.current = p;
  state.thread = p.thread_id != null ? await invoke("get_thread", { id: p.thread_id }) : null;
  renderReader(p, true);
  show("reader");
  $("#main").scrollTop = 0;
}

function renderThreadNav(p) {
  const nav = $("#thread-nav");
  const t = state.thread;
  if (!t || p.thread_id !== t.id) { nav.hidden = true; nav.replaceChildren(); return; }
  const idx = t.pages.findIndex((x) => x.id === p.id);
  const prev = t.pages[idx - 1];
  const next = t.pages[idx + 1];
  const select = h("select", { "aria-label": "Page of this thread" },
    t.pages.map((x, i) => h("option", { value: String(x.id), selected: x.id === p.id }, `Page ${i + 1} of ${t.pages.length}`)));
  select.addEventListener("change", () => openReader(Number(select.value)));
  nav.hidden = false;
  // replaceChildren would print a null child as the text "null".
  nav.replaceChildren(...[
    h("strong", {}, "Thread"),
    h("button", { disabled: !prev, onclick: () => prev && openReader(prev.id) }, "‹ Previous page"),
    select,
    h("button", { disabled: !next, onclick: () => next && openReader(next.id) }, "Next page ›"),
    t.status === "partial" ? h("span", { class: "note", title: t.note || "" }, `Partial thread${t.note ? `: ${t.note}` : ""}`) : null,
    h("span", { class: "spacer" }),
    h("button", { class: "danger", onclick: () => deleteThread(t) }, "Delete thread"),
  ].filter(Boolean));
}

async function renderReader(p, reloadFrame) {
  $("#reader-title").textContent = p.title || hostOf(p.url);
  $("#reader-url").textContent = p.url;
  const actions = $("#reader-actions");
  actions.replaceChildren(...[
    h("button", { onclick: () => openExternal(p.url) }, "Open original"),
    p.wayback_url ? h("button", { onclick: () => openExternal(p.wayback_url) }, "Open in Wayback") : null,
    p.wayback_status !== "pending" ? h("button", { onclick: () => sendWayback(p.id) }, p.wayback_url ? "Capture again" : "Send to Wayback") : null,
    p.cid ? h("button", { onclick: async () => openExternal(await invoke("ipfs_link", { cid: p.cid })) }, "Open on IPFS") : null,
    !p.cid && p.ipfs_status !== "pending" && p.local_path ? h("button", { onclick: () => pinIpfs(p.id) }, "Pin to IPFS") : null,
    p.origin === "import" && p.local_path && !p.localized_at && p.content_type === "text/html"
      ? h("button", { onclick: (e) => embedImages(p.id, e.target) }, "Embed images now") : null,
    p.local_path ? h("button", { onclick: () => invoke("open_saved_file", { id: p.id }).catch((e) => alert(e)) }, "Open file") : null,
    p.local_path || p.thread_id != null ? pdfButton(p) : null,
    h("button", { class: "danger", onclick: () => deletePage(p) }, p.thread_id != null ? "Delete this page" : "Delete"),
  ].filter(Boolean));
  renderThreadNav(p);
  const meta = $("#reader-meta");
  meta.replaceChildren(...[
    h("span", {}, `Saved ${fmtDate(p.saved_at)}`),
    p.size_bytes ? h("span", {}, fmtBytes(p.size_bytes)) : null,
    p.origin !== "import" ? h("span", {}, `${p.assets_inlined} resources inlined${p.assets_failed ? `, ${p.assets_failed} could not be` : ""}`) : h("span", {}, p.localized_at ? `Imported from Persistwise web; ${p.assets_inlined} images and styles embedded`
      : "Imported from Persistwise web; images still load from the original site until they are embedded (on the next feed check)"),
    p.capture_error && !p.local_path ? h("span", { class: "err" }, `Download failed (will retry on the next check): ${p.capture_error}`) : null,
    p.wayback_status === "pending" ? h("span", {}, "Waiting for Save Page Now…") : null,
    p.wayback_error && p.wayback_status === "failed" ? h("span", { class: "err" }, `Wayback: ${p.wayback_error}`) : null,
    p.ipfs_status === "pending" ? h("span", {}, "Pinning to IPFS…") : null,
    p.cid ? h("span", {}, `CID ${p.cid}`) : null,
    p.ipfs_error && p.ipfs_status === "failed" ? h("span", { class: "err" }, `IPFS: ${p.ipfs_error}`) : null,
    h("span", {}, "Links in saved copies are inactive; use Open original."),
  ].filter(Boolean));
  if (reloadFrame) {
    const frame = $("#reader-frame");
    if (!p.local_path) {
      frame.removeAttribute("src");
      frame.srcdoc = "<p style='font:14px system-ui;padding:20px'>There is no local copy of this page.</p>";
    } else if (p.content_type === "text/html" || p.content_type.startsWith("image/") || p.content_type === "text/plain") {
      frame.removeAttribute("srcdoc");
      frame.src = copyUrl(p.id);
    } else {
      frame.removeAttribute("src");
      frame.srcdoc = "<p style='font:14px system-ui;padding:20px'>This saved file is not a web page. Use “Open file” to view it.</p>";
    }
  }
}

// ---------- PDF export ----------

const PDF_LIMITS = "Made from the copy saved on this computer, without going online. "
  + "Pages that build their content with JavaScript, threads that only load more pages by scrolling, "
  + "and pages behind a login print as they were saved.";

function readerStatus(...children) {
  const el = $("#reader-status");
  el.classList.remove("error");
  el.hidden = children.length === 0;
  el.replaceChildren(...children);
  return el;
}

// In a thread the button exports the whole thread; it says so.
function pdfButton(p) {
  const thread = p.thread_id != null && (p.thread_page_count || 0) > 1;
  return h("button", {
    title: (thread ? `One PDF of all ${p.thread_page_count} pages of this thread, in order. ` : "") + PDF_LIMITS,
    onclick: (e) => exportPdf(p, thread, e.currentTarget),
  }, thread ? "Export thread as PDF…" : "Export PDF…");
}

async function exportPdf(p, wholeThread, btn) {
  const label = btn.textContent;
  btn.disabled = true;
  readerStatus(wholeThread ? "Choose where to save the thread PDF…" : "Choose where to save the PDF…");
  try {
    const w = await invoke("export_pdf", { id: p.id, wholeThread });
    if (!w) { readerStatus(); return; }
    const notes = [...w.notes];
    if (w.unembedded) {
      notes.push(`${w.unembedded === 1 ? "This page's" : `${w.unembedded} pages'`} images were never embedded, so they are missing from the PDF. `
        + "Use “Embed images now” (or wait for the next feed check), then export again for a fuller PDF.");
    }
    readerStatus(
      h("span", {}, `Saved ${wholeThread ? `${w.pages_included}-page thread ` : ""}PDF (${fmtBytes(w.bytes)}) to ${w.path}.`),
      ...notes.map((n) => h("span", { class: "warn" }, " ", n)));
  } catch (e) {
    readerStatus(`Could not export the PDF: ${e}`).classList.add("error");
  } finally {
    btn.disabled = false;
    btn.textContent = label;
  }
}

listen("pdf-progress", (e) => {
  const [n, total] = e.payload;
  if (total > 1) readerStatus(`Printing page ${n} of ${total} to PDF…`);
  else readerStatus("Printing to PDF…");
});

async function embedImages(id, btn) {
  btn.disabled = true;
  btn.textContent = "Embedding…";
  try {
    const p = await invoke("localize_page", { id });
    state.current = p;
    renderReader(p, true);
  } catch (e) {
    alert(`Could not embed images: ${e}`);
    btn.disabled = false;
    btn.textContent = "Embed images now";
  }
}

async function sendWayback(id) {
  try { await invoke("send_to_wayback", { id }); await refreshCurrent(id); } catch (e) { alert(e); }
}

async function pinIpfs(id) {
  try { await invoke("pin_to_ipfs", { id }); await refreshCurrent(id); } catch (e) { alert(e); }
}

async function refreshCurrent(id) {
  const p = await invoke("get_page", { id });
  if (p && state.current && state.current.id === id) { state.current = p; renderReader(p, false); }
  const idx = state.pages.findIndex((x) => x.id === id);
  if (p && idx >= 0) { state.pages[idx] = { ...p, snippet: state.pages[idx].snippet }; renderPages(!$("#more").hidden); }
}

async function deleteThread(t) {
  if (!confirm(`Delete all ${t.pages.length} saved pages of the thread “${t.title || t.url}” from this computer? This cannot be undone. (Wayback and IPFS copies are not affected.)`)) return;
  await invoke("delete_thread", { id: t.id });
  state.current = null;
  state.thread = null;
  await refreshSidebar();
  await loadPages();
  show("pages");
}

async function deletePage(p) {
  if (!confirm(`Delete the saved copy of “${p.title || p.url}” from this computer? This cannot be undone. (Wayback and IPFS copies are not affected.)`)) return;
  await invoke("delete_page", { id: p.id });
  state.current = null;
  await refreshSidebar();
  await loadPages();
  show("pages");
}

// ---------- saving ----------

$("#save-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const input = $("#save-url");
  let url = input.value.trim();
  if (!url) return;
  if (!/^https?:\/\//i.test(url)) url = `https://${url}`;
  const btn = $("#save-btn");
  const wholeThread = $("#save-thread").checked;
  btn.disabled = true;
  btn.textContent = "Saving…";
  setStatus(wholeThread ? `Saving page 1 of … (${url})` : `Saving ${url} …`);
  try {
    if (wholeThread) {
      const r = await invoke("save_thread", { url, wayback: $("#save-wayback").checked });
      input.value = "";
      $("#save-thread").checked = false;
      const title = r.thread?.title || r.pages[0]?.title || url;
      setStatus(`“${title}”: ${r.message}`);
    } else {
      const page = await invoke("save_page", { url, wayback: $("#save-wayback").checked });
      input.value = "";
      setStatus(`Saved “${page.title || url}”${page.assets_failed ? ` (${page.assets_failed} resources could not be fetched)` : ""}.`);
    }
    state.query = "";
    $("#search").value = "";
    state.feedId = null;
    await refreshSidebar();
    await loadPages();
    show("pages");
  } catch (err) {
    setStatus(`Could not save: ${err}`, true);
  } finally {
    btn.disabled = false;
    btn.textContent = "Save";
  }
});

listen("thread-progress", (e) => {
  const p = e.payload;
  setStatus(`Saving page ${p.page} of … (${p.url})`);
  $("#save-btn").textContent = `Page ${p.page}…`;
});

// ---------- search & nav ----------

let searchTimer;
$("#search").addEventListener("input", (e) => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(() => {
    state.query = e.target.value.trim();
    setStatus("");
    loadPages();
    show("pages");
  }, 180);
});

document.querySelector('.nav-item[data-view="pages"]').addEventListener("click", () => selectFeed(null));
for (const b of document.querySelectorAll('.nav-bottom .nav-item')) b.addEventListener("click", () => show(b.dataset.view));
$("#reader-back").addEventListener("click", () => show("pages"));
$("#more").addEventListener("click", () => loadPages(true));
document.addEventListener("click", (e) => {
  const ext = e.target.closest("[data-ext]");
  if (ext) { e.preventDefault(); openExternal(ext.dataset.ext); }
  const go = e.target.closest("[data-goto]");
  if (go) { e.preventDefault(); show(go.dataset.goto); }
});

// ---------- import ----------

async function runImport(folder) {
  const out = $("#import-result");
  out.replaceChildren(h("p", { class: "hint" }, "Waiting for you to choose…"));
  try {
    const res = await invoke("import_export", { folder });
    if (!res) { out.replaceChildren(); return; }
    const r = res.report;
    out.replaceChildren(
      h("h2", {}, "Import finished"),
      h("p", { class: "hint" }, res.path),
      h("table", { class: "report" },
        h("tr", {}, h("td", {}, "Feeds"), h("td", {}, `${r.feeds_created} new, ${r.feeds_updated} updated`)),
        h("tr", {}, h("td", {}, "Pages"), h("td", {}, `${r.pages_created} new, ${r.pages_updated} updated`)),
        h("tr", {}, h("td", {}, "Saved copies"), h("td", {}, `${r.copies_saved} written, ${r.copies_unchanged} unchanged, ${r.copies_missing} missing from export`))),
      r.problems.length ? h("div", { class: "problems" }, h("p", {}, `${r.problems.length} item(s) were skipped:`), h("ul", {}, r.problems.map((p) => h("li", {}, p)))) : "",
    );
    await refreshSidebar();
    await loadPages();
  } catch (e) {
    out.replaceChildren(h("p", { class: "problems" }, `Import failed: ${e}`));
  }
}
$("#import-zip").addEventListener("click", () => runImport(false));
$("#import-folder").addEventListener("click", () => runImport(true));

// ---------- archive export ----------

let exportOut = null;

const EXPORT_STAGE = { copies: "Adding saved copies", warc: "Writing the WARC file", manifest: "Finishing" };

async function runExportArchive(out, btn) {
  const others = [$("#export-archive"), $("#settings-export")];
  for (const b of others) b.disabled = true;
  exportOut = out;
  out.replaceChildren(h("p", { class: "hint" }, "Choose where to save the export…"));
  try {
    const r = await invoke("export_archive", { warc: $("#export-warc").checked });
    if (!r) { out.replaceChildren(); return; }
    out.replaceChildren(
      h("h2", { class: "ok" }, "Export finished"),
      h("p", { class: "hint" }, `${r.path} (${fmtBytes(r.bytes)})`),
      h("table", { class: "report" },
        h("tr", {}, h("td", {}, "Feeds"), h("td", {}, String(r.feeds))),
        h("tr", {}, h("td", {}, "Pages"), h("td", {}, `${r.posts}${r.threads ? `, in ${r.threads} thread${r.threads === 1 ? "" : "s"} and single pages` : ""}`)),
        h("tr", {}, h("td", {}, "Saved copies"), h("td", {}, `${r.copies} included${r.copies_missing ? `, ${r.copies_missing} missing from the archive folder` : ""}`)),
        r.warc_records ? h("tr", {}, h("td", {}, "WARC"), h("td", {}, `${r.warc_records} records`)) : null),
      r.problems.length ? h("div", { class: "problems" }, h("p", {}, `${r.problems.length} item(s) were exported without their saved copy:`), h("ul", {}, r.problems.map((p) => h("li", {}, p)))) : "",
      h("p", { class: "hint" }, "Settings and API keys are not in the export."),
    );
  } catch (e) {
    out.replaceChildren(h("p", { class: "problems" }, `Export failed: ${e}`));
  } finally {
    exportOut = null;
    for (const b of others) b.disabled = false;
  }
}

listen("export-progress", (e) => {
  if (!exportOut) return;
  const p = e.payload;
  const label = EXPORT_STAGE[p.stage] || "Exporting";
  exportOut.replaceChildren(
    h("p", {}, p.total > 1 ? `${label}: ${Math.min(p.done + 1, p.total)} of ${p.total}…` : `${label}…`),
    h("progress", { max: String(Math.max(p.total, 1)), value: String(Math.min(p.done + 1, p.total)) }));
});

$("#export-archive").addEventListener("click", (e) => runExportArchive($("#export-result"), e.currentTarget));
$("#settings-export").addEventListener("click", (e) => runExportArchive($("#settings-export-result"), e.currentTarget));

// ---------- settings ----------

function ipfsModeChanged() {
  const mode = document.querySelector('input[name="ipfs-mode"]:checked')?.value || "off";
  $("#kubo-fields").hidden = mode !== "kubo";
  $("#pinata-fields").hidden = mode !== "pinata";
  $("#ipfs-common").hidden = mode === "off";
}
for (const r of document.querySelectorAll('input[name="ipfs-mode"]')) r.addEventListener("change", ipfsModeChanged);

function fillSettings(view) {
  state.settings = view.settings;
  const s = view.settings;
  $("#set-wayback").checked = s.wayback_on_save;
  $("#poll-minutes").value = String(s.feeds.poll_minutes);
  const radio = document.querySelector(`input[name="ipfs-mode"][value="${s.ipfs.mode}"]`);
  if (radio) radio.checked = true;
  $("#kubo-url").value = s.ipfs.kubo_api_url;
  $("#pin-on-save").checked = s.ipfs.pin_on_save;
  $("#gateway").value = s.ipfs.gateway;
  $("#gateway").placeholder = view.gateway_default;
  $("#kubo-token").value = "";
  $("#pinata-jwt").value = "";
  $("#kubo-token-state").textContent = view.kubo_token ? `Saved token ${view.kubo_token}. Type a new one to replace it, or a single space to remove it.` : "";
  $("#pinata-jwt-state").textContent = view.pinata_jwt ? `Saved key ${view.pinata_jwt}. Paste a new one to replace it, or a single space to remove it.` : "";
  ipfsModeChanged();
}

async function loadSettings() {
  const [view, bg, loc] = await Promise.all([invoke("get_settings"), invoke("background_status"), invoke("archive_location")]);
  fillSettings(view);
  fillLocation(loc);
  fillBackground(bg);
}

// ---------- archive folder ----------

function fillLocation(loc) {
  $("#data-dir").textContent = loc.path;
  $("#folder-choose").disabled = loc.env_locked;
  $("#folder-default").hidden = loc.is_default || loc.env_locked;
  $("#folder-hint").textContent = loc.env_locked
    ? "The PERSISTWISE_DATA_DIR environment variable sets this folder, so it cannot be changed here."
    : loc.is_default ? "This is the default folder."
    : `This is a folder you chose. The default is ${loc.default_path}.`;
}

// The folder choices show in Settings, or on the recovery screen while the
// archive folder is missing.
function folderUi() {
  return state.recovering
    ? { box: $("#recovery-choice"), hint: $("#recovery-hint") }
    : { box: $("#folder-choice"), hint: $("#folder-hint") };
}

function folderChoice(...children) {
  const { box } = folderUi();
  box.hidden = children.length === 0;
  box.replaceChildren(...children);
}

function folderHint(text) {
  folderUi().hint.textContent = text;
}

async function afterFolderChange(res) {
  if (state.recovering) {
    // Nothing was loaded yet: start the app on the archive now open.
    location.reload();
    return;
  }
  folderChoice();
  fillLocation(res.location);
  folderHint(`Now using ${res.location.path}.` + (res.warning ? ` Note: ${res.warning}` : ""));
  state.current = null;
  state.thread = null;
  state.feedId = null;
  state.query = "";
  $("#search").value = "";
  await refreshSidebar();
  await loadPages();
  const view = await invoke("get_settings");
  fillSettings(view);
  $("#save-wayback").checked = view.settings.wayback_on_save;
  fillBackground(await invoke("background_status"));
}

async function changeFolder(path, how, btns) {
  for (const b of btns) b.disabled = true;
  folderHint(how === "move" ? "Moving your archive… (large archives take a while)"
    : how === "copy" ? "Copying your archive… (large archives take a while)" : "Switching…");
  try {
    await afterFolderChange(await invoke("change_archive_folder", { path, how }));
  } catch (e) {
    folderHint(`Could not change the folder: ${e}`);
    for (const b of btns) b.disabled = false;
  }
}

function cancelButton(label = "Cancel") {
  return h("button", { class: "ghost", onclick: () => folderChoice() }, label);
}

// Start fresh: ask whether to keep the current settings and keys.
function askFresh(check, where) {
  const keep = h("button", { class: "primary" }, "Keep my settings and API keys");
  const fresh = h("button", {}, "Start with fresh settings");
  const back = h("button", { class: "ghost", onclick: () => offerFolder(check) }, "Back");
  const all = [keep, fresh, back];
  keep.addEventListener("click", () => changeFolder(check.path, "fresh_keep_settings", all));
  fresh.addEventListener("click", () => changeFolder(check.path, "fresh", all));
  folderChoice(
    h("p", {}, h("strong", {}, `Start a fresh, empty archive in ${where}?`)),
    h("p", { class: "hint" }, "Your current archive stays where it is, untouched. The new one starts with no pages and no feeds. "
      + "Keep my settings and API keys copies your Wayback, feed-checking and IPFS settings and your saved keys into it; "
      + "fresh settings starts it with the defaults and no keys."),
    h("div", { class: "row" }, keep, fresh, back));
}

// "the default folder (…)" at the start of a sentence.
const capital = (t) => t.charAt(0).toUpperCase() + t.slice(1);

function offerFolder(check) {
  const where = check.is_default ? `the default folder (${check.path})` : check.path;
  if (check.kind === "notempty") {
    const sub = { ...check, path: check.subfolder, kind: check.subfolder_kind, is_default: false, subfolder: null };
    const use = h("button", { class: "primary", onclick: () => offerFolder(sub) },
      check.subfolder_kind === "existing" ? "Use the Persistwise folder inside it" : "Create a Persistwise folder inside it");
    folderChoice(
      h("p", {}, h("strong", {}, `${capital(where)} already has other files in it.`)),
      h("p", { class: "hint" }, check.subfolder_kind === "existing"
        ? `It has a Persistwise folder that already holds an archive (${check.subfolder}). Persistwise can use that.`
        : `Persistwise keeps its archive in a folder of its own, so it will not mix with your files. It can create one here: ${check.subfolder}. Nothing is created until you choose what to do next.`),
      h("div", { class: "row" }, use, cancelButton()));
    return;
  }
  if (check.kind === "existing") {
    const open = h("button", { class: "primary" }, "Open that archive");
    const cancel = cancelButton();
    open.addEventListener("click", () => changeFolder(check.path, "open", [open, cancel]));
    folderChoice(
      h("p", {}, h("strong", {}, `${capital(where)} already holds a Persistwise archive.`)),
      h("p", { class: "hint" }, check.recovering
        ? "Persistwise will open it as it is. Your missing archive is not changed; you can switch back to it once it is connected again."
        : "Persistwise will open it as it is. Your current archive stays where it is, untouched; nothing is merged or overwritten."),
      h("div", { class: "row" }, open, cancel));
    return;
  }
  if (check.recovering) {
    // No archive is open: nothing to move or copy, and no settings to keep.
    const fresh = h("button", { class: "primary" }, "Start a new, empty archive there");
    const cancel = cancelButton();
    fresh.addEventListener("click", () => changeFolder(check.path, "fresh", [fresh, cancel]));
    folderChoice(
      h("p", {}, h("strong", {}, `${capital(where)} has no Persistwise archive.`)),
      h("p", { class: "hint" }, "Persistwise can start a new, empty archive there. Your missing archive is not changed: reconnect it later and choose its folder again to go back to it."),
      h("div", { class: "row" }, fresh, cancel));
    return;
  }
  const move = h("button", { class: "primary" }, "Move my archive there (recommended)");
  const copy = h("button", {}, "Copy it there");
  const fresh = h("button", { onclick: () => askFresh(check, where) }, "Start a fresh, empty archive there…");
  const cancel = cancelButton();
  const all = [move, copy, fresh, cancel];
  move.addEventListener("click", () => changeFolder(check.path, "move", all));
  copy.addEventListener("click", () => changeFolder(check.path, "copy", all));
  folderChoice(
    h("p", {}, h("strong", {}, `Use ${where} for your archive?`)),
    h("p", { class: "hint" }, "Move: everything (pages, feeds, settings and keys) goes to the new folder and is removed from the old one once the copy is checked, so you keep one archive. "
      + "Copy: the old folder keeps a full copy too. Start fresh: an empty archive (you choose next whether to keep your settings and keys); your current one stays where it is."),
    h("div", { class: "row" }, move, copy, fresh, cancel));
}

async function pickFolder() {
  folderChoice();
  try {
    const check = await invoke("pick_archive_folder");
    if (check) offerFolder(check);
  } catch (e) {
    folderHint(`That folder cannot be used: ${e}`);
  }
}

async function useDefaultFolder() {
  folderChoice();
  try { offerFolder(await invoke("check_default_folder")); }
  catch (e) { folderHint(`The default folder cannot be used: ${e}`); }
}

$("#folder-choose").addEventListener("click", pickFolder);
$("#folder-default").addEventListener("click", useDefaultFolder);

// ---------- recovery: the archive folder is missing at launch ----------

function showRecovery(loc) {
  state.recovering = true;
  document.body.classList.add("recovering");
  $("#recovery").hidden = false;
  $("#recovery-path").textContent = loc.path;
  $("#recovery-moved").hidden = !loc.unavailable.moved_from;
  $("#recovery-moved").textContent = loc.unavailable.moved_from
    ? `Your archive was moved there from ${loc.unavailable.moved_from}.` : "";
  $("#recovery-default").title = loc.default_path;
  $("#recovery-default").hidden = loc.is_default;
}

$("#recovery-retry").addEventListener("click", async (e) => {
  folderChoice();
  e.target.disabled = true;
  folderHint("Looking for the folder…");
  try {
    await invoke("retry_archive_folder");
    location.reload();
  } catch (err) {
    folderHint(String(err));
    e.target.disabled = false;
  }
});
$("#recovery-choose").addEventListener("click", pickFolder);
$("#recovery-default").addEventListener("click", useDefaultFolder);

function fillBackground(bg) {
  const box = $("#bg-enabled");
  box.checked = bg.enabled;
  box.disabled = !bg.supported;
  const win = state.platform === "windows";
  $("#bg-status").textContent = !bg.supported ? bg.reason
    : win ? (bg.enabled
      ? "On: closing the window keeps Persistwise in the tray (right-click the icon to quit), and it starts hidden when you sign in."
      : "Off: closing the window quits Persistwise, and it does not start when you sign in.")
    : bg.enabled ? `On: a systemd user timer runs ${bg.command}. If you move the AppImage, turn this off and on again.`
    : "Uses a systemd user timer on this computer (no root, nothing runs on our servers).";
}

$("#bg-enabled").addEventListener("change", async (e) => {
  try { fillBackground(await invoke("set_background", { enabled: e.target.checked })); }
  catch (err) { e.target.checked = !e.target.checked; $("#bg-status").textContent = `Could not change it: ${err}`; }
});

function secretField(el) {
  const v = el.value;
  if (v === "") return null; // keep
  return v.trim() === "" ? "" : v.trim(); // a lone space clears it
}

$("#settings-save").addEventListener("click", async () => {
  const s = structuredClone(state.settings);
  s.wayback_on_save = $("#set-wayback").checked;
  s.feeds.poll_minutes = Number($("#poll-minutes").value);
  s.ipfs.mode = document.querySelector('input[name="ipfs-mode"]:checked')?.value || "off";
  s.ipfs.kubo_api_url = $("#kubo-url").value.trim() || "http://127.0.0.1:5001";
  s.ipfs.pin_on_save = $("#pin-on-save").checked;
  s.ipfs.gateway = $("#gateway").value.trim();
  const secrets = {};
  const kt = secretField($("#kubo-token"));
  if (kt !== null) secrets.kubo_token = kt;
  const pj = secretField($("#pinata-jwt"));
  if (pj !== null) secrets.pinata_jwt = pj;
  try {
    const view = await invoke("save_settings", { settings: s, secrets });
    fillSettings(view);
    $("#save-wayback").checked = view.settings.wayback_on_save;
    $("#settings-saved").textContent = "Saved.";
    setTimeout(() => ($("#settings-saved").textContent = ""), 2500);
  } catch (e) {
    $("#settings-saved").textContent = `Could not save: ${e}`;
  }
});

$("#ipfs-test").addEventListener("click", async () => {
  const out = $("#ipfs-test-result");
  out.textContent = "Testing… (save settings first if you changed them)";
  try { out.textContent = await invoke("test_ipfs"); } catch (e) { out.textContent = String(e); }
});

$("#open-data").addEventListener("click", () => invoke("open_data_dir").catch((e) => alert(e)));

// ---------- about ----------

let about = null;

function setLicenseShown(shown) {
  $("#about-license-text").hidden = !shown;
  const b = $("#about-license-toggle");
  b.textContent = shown ? "Hide" : "Read it";
  b.setAttribute("aria-expanded", String(shown));
}

let aboutNoticeTimer = null;
function aboutNotice(msg, isError = false) {
  const el = $("#about-notice");
  el.textContent = msg;
  el.classList.toggle("problems", isError);
  clearTimeout(aboutNoticeTimer);
  aboutNoticeTimer = setTimeout(() => { el.textContent = ""; }, 2500);
}

// The async Clipboard API, with the older copy command as a fallback for
// web views that refuse it.
async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const t = h("textarea", { style: "position:fixed;opacity:0" });
    t.value = text;
    document.body.append(t);
    t.select();
    let ok = false;
    try { ok = document.execCommand("copy"); } catch { /* not supported */ }
    t.remove();
    return ok;
  }
}

async function copyFromAbout(text, what) {
  if (await copyText(text)) aboutNotice(`Copied ${what}.`);
  else aboutNotice("Could not copy to the clipboard.", true);
}

async function loadAbout() {
  setLicenseShown(false);
  const [facts, info] = await Promise.all([invoke("about_info"), invoke("app_info")]);
  about = facts;
  $("#about-name").textContent = facts.name;
  $("#about-tagline").textContent = facts.tagline;
  $("#about-version").textContent = `Version ${facts.version}`;
  $("#about-org").textContent = facts.organization;
  $("#about-created").textContent = facts.created;
  $("#about-license").textContent = `${facts.license}, ${facts.copyright}`;
  $("#about-license-text").textContent = facts.license_text;
  $("#about-email").textContent = facts.support_email;
  $("#about-built").textContent = facts.built_with;
  const pages = info.stats.pages;
  $("#about-archive").replaceChildren(`${pages.toLocaleString()} ${pages === 1 ? "page" : "pages"} in `, h("code", {}, info.data_dir));
}

$("#about-license-toggle").addEventListener("click", () => setLicenseShown($("#about-license-text").hidden));
$("#about-email-send").addEventListener("click", () => invoke("email_support").catch((e) => aboutNotice(`Could not open your email app: ${e}`, true)));
$("#about-email-copy").addEventListener("click", () => about && copyFromAbout(about.support_email, "the address"));
$("#about-copy-details").addEventListener("click", () => about && copyFromAbout(about.details, "version details"));
$("#about-back").addEventListener("click", () => show("pages"));
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !$("#view-about").hidden && !e.defaultPrevented) show("pages");
});

// ---------- Omarchy theme follow (falls back to light/dark system palette) ----------

const THEME_MAP = {
  "--bg": "background", "--bg2": "dark_background", "--bg3": "lighter_background",
  "--fg": "foreground", "--muted": "dark_foreground", "--accent": "accent",
  "--sel": "selection", "--ok": "green", "--warn": "yellow", "--bad": "red",
};
// WCAG contrast helpers for "#rrggbb" colours.
const hexRgb = (c) => /^#[0-9a-f]{6}$/i.test(c || "") ? [1, 3, 5].map((i) => parseInt(c.slice(i, i + 2), 16)) : null;
const rgbHex = (rgb) => "#" + rgb.map((v) => Math.round(v).toString(16).padStart(2, "0")).join("");
function luminance(rgb) {
  const [r, g, b] = rgb.map((v) => { v /= 255; return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}
function contrast(a, b) {
  const [x, y] = [luminance(a), luminance(b)].sort((p, q) => q - p);
  return (x + 0.05) / (y + 0.05);
}
// `colour`, or the least mix of it with black (on light surfaces) or white
// (on dark ones) that reaches `min` (4.5:1, WCAG AA for small text) against
// every surface it is drawn on. Mixing with black or white keeps its hue.
function readable(colour, surfaces, min = 4.5) {
  const c = hexRgb(colour);
  const bgs = surfaces.map(hexRgb).filter(Boolean);
  if (!c || !bgs.length) return colour;
  const light = luminance(bgs[0]) > 0.18;
  const to = light ? [0, 0, 0] : [255, 255, 255];
  for (let step = 0; step <= 20; step++) {
    const f = step / 20;
    const mixed = c.map((v, i) => v + (to[i] - v) * f);
    if (bgs.every((bg) => contrast(mixed, bg) >= min)) return step ? rgbHex(mixed) : colour;
  }
  return rgbHex(to);
}

let themeGen = null;
async function applyTheme() {
  let t = null;
  try { t = await invoke("omarchy_theme"); } catch { /* not on Omarchy */ }
  if (!t) {
    if (themeGen !== null) { for (const k of Object.keys(THEME_MAP)) document.documentElement.style.removeProperty(k); themeGen = null; }
    return false;
  }
  if (t.generation === themeGen) return true;
  themeGen = t.generation;
  const root = document.documentElement.style;
  for (const [cssVar, key] of Object.entries(THEME_MAP)) {
    if (t.colors[key]) root.setProperty(cssVar, t.colors[key]);
  }
  // A theme's yellow is often too faint for small text, mostly on light
  // backgrounds (Flexoki Light: under 2:1). Darken or lighten it until it
  // is readable; it is used for the Partial thread badge and other warnings.
  const surfaces = [t.colors.background, t.colors.dark_background, t.colors.lighter_background];
  if (t.colors.yellow) root.setProperty("--warn", readable(t.colors.yellow, surfaces));
  root.setProperty("--border", t.colors.selection || t.colors.lighter_background || "");
  root.setProperty("--accent-fg", t.colors.background || "#000");
  root.setProperty("color-scheme", t.mode === "light" ? "light" : "dark");
  return true;
}

// ---------- start ----------

listen("page-updated", (e) => refreshCurrent(e.payload.id));

(async function start() {
  try {
    const loc = await invoke("archive_location");
    if (loc.unavailable) {
      showRecovery(loc);
      if (await applyTheme()) setInterval(applyTheme, 4000);
      return;
    }
    const info = await refreshSidebar();
    const view = await invoke("get_settings");
    state.settings = view.settings;
    $("#save-wayback").checked = view.settings.wayback_on_save;
    await loadPages();
    if (info.omarchy && (await applyTheme())) setInterval(applyTheme, 4000);
  } catch (e) {
    setStatus(`Could not open your archive: ${e}`, true);
  }
})();
