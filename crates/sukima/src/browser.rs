//! Smart browser opening with macOS Chrome tab deduplication and remote Rex forwarding.

use std::path::Path;
use std::process::{Command, Stdio};
use sukima_core::config::{BrowserMode, Config};
use sukima_core::target::strip_browser_marker;
#[cfg(target_os = "macos")]
use sukima_core::target::{CanonicalKey, canonical_browser_key};

/// Open `url` in a browser (reusing an existing Chrome tab on macOS when possible),
/// or open a local `file://` Markdown file in the configured fallback Markdown app.
pub fn open_in_browser(url: &str, config: &Config) -> Result<String, String> {
    let clean = strip_browser_marker(url.trim());
    if clean.is_empty() {
        return Err("No URL available".to_owned());
    }

    if let Some(file_path) = clean.strip_prefix("file://")
        && Path::new(file_path)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
    {
        #[cfg(target_os = "macos")]
        {
            if !config.markdown_app_bundle.trim().is_empty() {
                let _ = Command::new("/usr/bin/open")
                    .args(["-b", config.markdown_app_bundle.trim(), file_path])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                return Ok(format!("Opened in {}", config.markdown_app_bundle.trim()));
            }
            let _ = Command::new("/usr/bin/open")
                .args(["-a", "TextEdit", file_path])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            return Ok("Opened in TextEdit".to_owned());
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = config;
            let opener = find_bin("xdg-open").ok_or_else(|| "xdg-open not found".to_owned())?;
            let _ = Command::new(opener)
                .arg(file_path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            return Ok("Opened file".to_owned());
        }
    }

    let mode = config.browser;

    // If running inside a remote Rex session (or on headless Linux with `rex` CLI),
    // forward `#sukima-browser` to the local machine via `rex open`.
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (mode, BrowserMode::Auto);
        if std::env::var_os("REX_SESSION").is_some()
            && let Some(rex) = find_bin("rex")
        {
            let marked = format!("{clean}#sukima-browser");
            let _ = Command::new(rex)
                .args(["open", &marked])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            return Ok("Sent to local browser via Rex".to_owned());
        }
        let opener = find_bin("xdg-open").ok_or_else(|| "xdg-open not found".to_owned())?;
        let _ = Command::new(opener)
            .arg(clean)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        Ok("Opened in browser".to_owned())
    }

    #[cfg(target_os = "macos")]
    {
        let has_chrome = Path::new("/Applications/Google Chrome.app").exists();
        if mode != BrowserMode::System && has_chrome {
            if let Some(key) = canonical_browser_key(clean)
                && let Some((w_idx, t_idx)) = find_matching_chrome_tab(&key)
                && focus_chrome_tab(w_idx, t_idx)
            {
                return Ok("Focused existing Chrome tab".to_owned());
            }
            let _ = Command::new("/usr/bin/open")
                .args(["-a", "Google Chrome", clean])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            return Ok("Opened in Chrome".to_owned());
        }

        // If inside a remote Rex session without Chrome locally, ask Rex to open on client.
        if std::env::var_os("REX_SESSION").is_some()
            && let Some(rex) = find_bin("rex")
        {
            let marked = format!("{clean}#sukima-browser");
            let _ = Command::new(rex)
                .args(["open", &marked])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            return Ok("Sent to browser via Rex".to_owned());
        }

        let _ = Command::new("/usr/bin/open")
            .arg(clean)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        Ok("Opened in system browser".to_owned())
    }
}

#[cfg(target_os = "macos")]
fn find_matching_chrome_tab(target_key: &CanonicalKey) -> Option<(u32, u32)> {
    const SCRIPT: &str = r#"
if application "Google Chrome" is running then
  tell application "Google Chrome"
    set outLines to {}
    set wIdx to 0
    repeat with w in windows
      set wIdx to wIdx + 1
      set tIdx to 0
      repeat with t in tabs of w
        set tIdx to tIdx + 1
        set end of outLines to (wIdx as text) & tab & (tIdx as text) & tab & (URL of t)
      end repeat
    end repeat
    set AppleScript's text item delimiters to linefeed
    return outLines as text
  end tell
end if
return ""
"#;
    let out = Command::new("/usr/bin/osascript")
        .args(["-e", SCRIPT])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let w = parts.next()?.trim().parse::<u32>().ok()?;
        let t = parts.next()?.trim().parse::<u32>().ok()?;
        let tab_url = parts.next()?.trim();
        if canonical_browser_key(tab_url).as_ref() == Some(target_key) {
            return Some((w, t));
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn focus_chrome_tab(w_idx: u32, t_idx: u32) -> bool {
    let script = format!(
        "tell application \"Google Chrome\"\n  set w to window {w_idx}\n  set active tab index of w to {t_idx}\n  set index of w to 1\n  activate\nend tell"
    );
    Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn find_bin(name: &str) -> Option<String> {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            if dir.is_empty() {
                continue;
            }
            let cand = Path::new(dir).join(name);
            if cand.is_file() {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let extras = [
        format!("{home}/.local/bin"),
        "/opt/homebrew/bin".to_owned(),
        "/usr/local/bin".to_owned(),
        "/usr/bin".to_owned(),
        "/bin".to_owned(),
    ];
    for dir in extras {
        let cand = Path::new(&dir).join(name);
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}
