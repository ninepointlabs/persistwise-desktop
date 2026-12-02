//! The About view's facts: who made Persistwise Desktop, its license, how to
//! reach support, and the version details to paste into a support email.
//!
//! The license text is the repository's own `LICENSE`, compiled in, so the
//! copy shown in the app cannot drift from it. The license name and
//! copyright line are read out of that same text.

use serde::Serialize;

pub const APP_NAME: &str = "Persistwise Desktop";
pub const TAGLINE: &str = "A personal web archive that runs entirely on your own computer.";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const ORGANIZATION: &str = "Nine Point Labs";
pub const SUPPORT_EMAIL: &str = "help@ninepointlabs.com";
pub const CREATED: &str = "November 2026"; // first commit: 2026-11-23

/// The repository's LICENSE, byte for byte.
pub const LICENSE: &str = include_str!("../../LICENSE");

/// The Rust compiler that built this binary (set by build.rs).
const RUSTC_VERSION: &str = env!("PERSISTWISE_RUSTC_VERSION");

/// The system web view this platform uses.
const WEBVIEW: &str = if cfg!(target_os = "windows") {
    "WebView2"
} else if cfg!(target_os = "macos") {
    "WKWebView"
} else {
    "WebKitGTK"
};

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct About {
    pub name: &'static str,
    pub tagline: &'static str,
    pub version: &'static str,
    pub organization: &'static str,
    pub created: &'static str,
    pub license: String,
    pub copyright: String,
    /// The full license, one line per paragraph so it wraps to the view.
    pub license_text: String,
    pub support_email: &'static str,
    pub built_with: String,
    /// Three lines for a support email: app and version, runtimes, system.
    pub details: String,
}

/// The license's name: the first line of LICENSE ("MIT License").
pub fn license_name() -> &'static str {
    LICENSE.lines().next().unwrap_or_default().trim()
}

/// The copyright holder line from LICENSE, written with ©.
pub fn copyright() -> String {
    LICENSE
        .lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("Copyright (c)"))
        .map(|rest| format!("© {}", rest.trim()))
        .unwrap_or_default()
}

/// LICENSE with each paragraph joined onto one line. A Windows checkout
/// may have CRLF line endings, so those are normalised first.
pub fn license_text() -> String {
    shape_license(LICENSE)
}

fn shape_license(text: &str) -> String {
    text.replace("\r\n", "\n")
        .split("\n\n")
        .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// "Tauri 2.x, Rust 1.x, WebKitGTK 2.x".
pub fn built_with(webview_version: Option<&str>) -> String {
    let webview = match webview_version {
        Some(v) if !v.trim().is_empty() => format!("{WEBVIEW} {}", v.trim()),
        _ => WEBVIEW.to_string(),
    };
    format!("Tauri {}, Rust {RUSTC_VERSION}, {webview}", tauri::VERSION)
}

/// The operating system and desktop, as far as this process can tell.
pub fn system_line(
    desktop: Option<&str>,
    session: Option<&str>,
    appimage: bool,
    flatpak: bool,
) -> String {
    let mut parts: Vec<String> = vec![match std::env::consts::OS {
        "linux" => "Linux".into(),
        "windows" => "Windows".into(),
        "macos" => "macOS".into(),
        other => other.into(),
    }];
    if cfg!(target_os = "linux") {
        let pick = |v: Option<&str>, fallback: &str| {
            v.map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or(fallback)
                .to_string()
        };
        parts.push(pick(desktop, "unknown desktop"));
        parts.push(pick(session, "unknown session"));
    }
    if appimage {
        parts.push("AppImage".into());
    }
    if flatpak {
        parts.push("Flatpak".into());
    }
    parts.join(", ")
}

pub fn details(built_with: &str, system: &str) -> String {
    format!("{APP_NAME} {VERSION}\n{built_with}\n{system}")
}

/// Everything the About view shows, for this process.
pub fn current() -> About {
    let env = |k: &str| std::env::var(k).ok();
    let built = built_with(tauri::webview_version().ok().as_deref());
    let system = system_line(
        env("XDG_CURRENT_DESKTOP").as_deref(),
        env("XDG_SESSION_TYPE").as_deref(),
        env("APPIMAGE").is_some(),
        env("FLATPAK_ID").is_some(),
    );
    About {
        name: APP_NAME,
        tagline: TAGLINE,
        version: VERSION,
        organization: ORGANIZATION,
        created: CREATED,
        license: license_name().to_string(),
        copyright: copyright(),
        license_text: license_text(),
        support_email: SUPPORT_EMAIL,
        details: details(&built, &system),
        built_with: built,
    }
}

/// Percent-encodes like JavaScript's encodeURIComponent.
fn encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The support email: subject "{App} {version}", and a body that is empty
/// except for a signature block holding the version details.
pub fn mailto(details: &str) -> String {
    format!(
        "mailto:{SUPPORT_EMAIL}?subject={}&body={}",
        encode_component(&format!("{APP_NAME} {VERSION}")),
        encode_component(&format!("\n\n--\n{details}"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn repo_file(rel: &str) -> String {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
    }

    #[test]
    fn shown_license_is_the_repo_license() {
        // The About view shows the compiled-in copy; it must be LICENSE.
        assert_eq!(LICENSE, repo_file("LICENSE"));
        let shown = license_text();
        let words = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(words(&shown), words(&repo_file("LICENSE")));
        assert_eq!(shown.split("\n\n").count(), 5, "one line per paragraph");
        assert!(!shown.split("\n\n").any(|p| p.contains('\n')));
    }

    #[test]
    fn crlf_license_still_splits_into_paragraphs() {
        let crlf = LICENSE.replace("\r\n", "\n").replace('\n', "\r\n");
        assert_eq!(
            shape_license(&crlf),
            shape_license(&crlf.replace("\r\n", "\n"))
        );
        assert_eq!(shape_license(&crlf).split("\n\n").count(), 5);
    }

    #[test]
    fn facts_agree_with_the_license() {
        assert_eq!(license_name(), "MIT License");
        assert_eq!(copyright(), "© 2026 Nine Point Labs");
        let license = repo_file("LICENSE");
        assert!(license.contains(&copyright().replace('©', "Copyright (c)")));
        assert_eq!(ORGANIZATION, "Nine Point Labs");
        assert_eq!(SUPPORT_EMAIL, "help@ninepointlabs.com");
        assert_eq!(CREATED, "November 2026");
    }

    #[test]
    fn version_is_the_shipped_version() {
        // tauri.conf.json is what the bundles are stamped with.
        let conf: serde_json::Value =
            serde_json::from_str(&repo_file("src-tauri/tauri.conf.json")).unwrap();
        assert_eq!(conf["version"].as_str(), Some(VERSION));
        let pkg: serde_json::Value = serde_json::from_str(&repo_file("package.json")).unwrap();
        assert_eq!(pkg["version"].as_str(), Some(VERSION));
        assert!(repo_file("Cargo.toml").contains(&format!("version = \"{VERSION}\"")));
    }

    #[test]
    fn built_with_names_the_runtimes() {
        let b = built_with(Some("2.50.1"));
        assert!(
            b.starts_with(&format!("Tauri {}, Rust 1.", tauri::VERSION)),
            "{b}"
        );
        assert!(b.ends_with(&format!("{WEBVIEW} 2.50.1")), "{b}");
        assert!(built_with(None).ends_with(WEBVIEW));
    }

    #[test]
    fn details_are_three_lines() {
        let system = system_line(Some("Hyprland"), Some("wayland"), true, false);
        if cfg!(target_os = "linux") {
            assert_eq!(system, "Linux, Hyprland, wayland, AppImage");
            assert_eq!(
                system_line(None, Some(" "), false, true),
                "Linux, unknown desktop, unknown session, Flatpak"
            );
        }
        let d = details("Tauri 2, Rust 1, WebKitGTK", &system);
        let lines: Vec<_> = d.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], format!("Persistwise Desktop {VERSION}"));
        let about = current();
        assert_eq!(about.details.lines().count(), 3);
        assert_eq!(
            about.details.lines().nth(1),
            Some(about.built_with.as_str())
        );
        assert_eq!(about.license_text, license_text());
    }

    #[test]
    fn mailto_has_subject_and_signature_only() {
        let m = mailto("Persistwise Desktop 0.1.3\nTauri 2\nLinux, Hyprland, wayland");
        let subject = format!("Persistwise%20Desktop%20{VERSION}");
        assert!(m.starts_with(&format!(
            "mailto:help@ninepointlabs.com?subject={subject}&body="
        )));
        assert!(m.ends_with(
            "&body=%0A%0A--%0APersistwise%20Desktop%200.1.3%0ATauri%202%0ALinux%2C%20Hyprland%2C%20wayland"
        ));
        assert_eq!(encode_component("a&b=c?d#é"), "a%26b%3Dc%3Fd%23%C3%A9");
    }
}
