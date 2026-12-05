// Points the download links at the latest GitHub release.
// The HTML already links a real release, so if this request fails (offline,
// rate-limited, blocked) the page still works as written.
(function () {
  var api = "https://api.github.com/repos/ninepointlabs/persistwise-desktop/releases/latest";
  var patterns = {
    "appimage": /^persistwise-desktop-[^/]+-x86_64\.AppImage$/,
    "flatpak": /^persistwise-desktop-[^/]+-x86_64\.flatpak$/,
    "deb": /^persistwise-desktop_[^/]+_amd64\.deb$/,
    "rpm": /^persistwise-desktop-[^/]+\.x86_64\.rpm$/,
    "arch": /^persistwise-desktop-bin-[^/]+-x86_64\.pkg\.tar\.zst$/
  };

  fetch(api, { headers: { "Accept": "application/vnd.github+json" } })
    .then(function (r) { return r.ok ? r.json() : null; })
    .then(function (release) {
      if (!release || !release.tag_name || !Array.isArray(release.assets)) return;
      var urls = {};
      release.assets.forEach(function (a) { urls[a.name] = a.browser_download_url; });

      // Only switch a link when the file and its checksum are both there.
      Object.keys(patterns).forEach(function (key) {
        var name = Object.keys(urls).filter(function (n) { return patterns[key].test(n); })[0];
        if (!name || !urls[name + ".sha256"]) return;
        var file = document.querySelector('[data-asset="' + key + '"]');
        var sha = document.querySelector('[data-asset="' + key + '-sha"]');
        if (file) file.href = urls[name];
        if (sha) sha.href = urls[name + ".sha256"];
      });

      var version = release.tag_name.replace(/^v/, "");
      document.querySelectorAll("[data-release-version]").forEach(function (el) { el.textContent = version; });
      document.querySelectorAll("[data-release-link]").forEach(function (el) { el.href = release.html_url; });

      // Export (zip and PDF) shipped after 0.1.3; drop the "next release" note
      // once a newer release is out.
      if (version !== "0.1.3") {
        var note = document.getElementById("export-next");
        if (note) note.hidden = true;
      }
    })
    .catch(function () { /* keep the links in the HTML */ });
})();
