//! Smart browser opening with macOS Chrome tab deduplication and remote Rex forwarding.

use std::path::Path;
use std::process::{Command, Stdio};
use sukima_core::config::{BrowserMode, Config};
use sukima_core::pane::is_remote_rex_client_json;
use sukima_core::target::strip_browser_marker;
#[cfg(target_os = "macos")]
use sukima_core::target::{CanonicalKey, canonical_browser_key};

fn in_rex_terminal() -> bool {
    std::env::var_os("REX_BLOCK").is_some_and(|v| !v.is_empty())
        || std::env::var_os("REX_SESSION").is_some_and(|v| !v.is_empty())
}

fn is_remote_rex_client(rex_bin: &str) -> bool {
    let session_id = std::env::var("REX_SESSION")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let out = Command::new(rex_bin)
                .args(["--timeout", "3s", "whoami", "--json"])
                .stdin(Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let val: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
            val.get("session_id")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });

    let Ok(out) = Command::new(rex_bin)
        .args(["--timeout", "3s", "client", "ls", "--json"])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    is_remote_rex_client_json(&raw, session_id.as_deref())
}

fn open_via_rex(rex_bin: &str, arg: &str) -> Result<String, String> {
    let out = Command::new(rex_bin)
        .args(["--timeout", "8s", "open", arg])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("rex open failed: {e}"))?;
    if out.status.success() {
        Ok("Opened on client via Rex".to_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr.trim();
        if msg.is_empty() {
            Err("rex open failed".to_owned())
        } else {
            Err(format!("rex open: {msg}"))
        }
    }
}

/// Open `url` in a browser (reusing an existing Chrome tab on macOS when possible),
/// or open a local `file://` Markdown file in the configured fallback Markdown app.
///
/// When running inside a remote Rex session (including remote macOS hosts like a Mac
/// Studio accessed over Tailscale), forwards the open request back to the client
/// machine via `rex open`.
pub fn open_in_browser(url: &str, config: &Config) -> Result<String, String> {
    let clean = strip_browser_marker(url.trim());
    if clean.is_empty() {
        return Err("No URL available".to_owned());
    }

    let remote_rex = if in_rex_terminal()
        && let Some(rex) = find_bin("rex")
    {
        if cfg!(target_os = "macos") {
            is_remote_rex_client(&rex).then_some(rex)
        } else {
            Some(rex)
        }
    } else {
        None
    };

    if let Some(file_path) = clean.strip_prefix("file://")
        && Path::new(file_path)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
    {
        if let Some(rex) = &remote_rex {
            return open_via_rex(rex, file_path);
        }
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

    if let Some(rex) = &remote_rex {
        let marked = format!("{clean}#sukima-browser");
        return open_via_rex(rex, &marked);
    }

    let mode = config.browser;

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (mode, BrowserMode::Auto);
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

const REX_APP_MACOS_BIN_REL: &str = "Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS";

pub fn find_bin(name: &str) -> Option<String> {
    let path = std::env::var("PATH").ok();
    let home = std::env::var("HOME").ok();
    find_bin_in(
        name,
        path.as_deref(),
        home.as_deref(),
        cfg!(target_os = "macos"),
    )
}

fn fallback_bin_dirs(home: Option<&str>, is_macos: bool) -> Vec<String> {
    let mut dirs = Vec::new();
    if let Some(home) = home.filter(|h| !h.is_empty()) {
        dirs.push(format!("{home}/.local/bin"));
        dirs.push(format!("{home}/.cargo/bin"));
        if is_macos {
            dirs.push(format!("{home}/{REX_APP_MACOS_BIN_REL}"));
        }
    }
    dirs.push("/opt/homebrew/bin".to_owned());
    dirs.push("/usr/local/bin".to_owned());
    dirs.push("/usr/bin".to_owned());
    dirs.push("/bin".to_owned());
    dirs
}

fn find_bin_in(
    name: &str,
    path_var: Option<&str>,
    home: Option<&str>,
    is_macos: bool,
) -> Option<String> {
    if let Some(path) = path_var {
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
    for dir in fallback_bin_dirs(home, is_macos) {
        let cand = Path::new(&dir).join(name);
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const LAUNCHD_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "sukima-browser-test-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create test temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn find_bin_discovers_cargo_bin_under_launchd_path() {
        let tmp = TestDir::new("cargo-bin");
        let cargo_bin = tmp.path().join(".cargo/bin");
        fs::create_dir_all(&cargo_bin).unwrap();
        let tool = cargo_bin.join("sukima-test-tool");
        fs::write(&tool, "#!/bin/sh\n").unwrap();

        let found = find_bin_in(
            "sukima-test-tool",
            Some(LAUNCHD_PATH),
            tmp.path().to_str(),
            true,
        );
        assert_eq!(found.as_deref(), tool.to_str());
    }

    #[test]
    fn find_bin_prefers_path_then_local_bin_then_cargo_bin() {
        let tmp = TestDir::new("precedence");
        let path_dir = tmp.path().join("custom-path");
        let local_bin = tmp.path().join(".local/bin");
        let cargo_bin = tmp.path().join(".cargo/bin");
        fs::create_dir_all(&path_dir).unwrap();
        fs::create_dir_all(&local_bin).unwrap();
        fs::create_dir_all(&cargo_bin).unwrap();

        let cargo_tool = cargo_bin.join("sukima-order-tool");
        let local_tool = local_bin.join("sukima-order-tool");
        let path_tool = path_dir.join("sukima-order-tool");
        fs::write(&cargo_tool, "").unwrap();
        fs::write(&local_tool, "").unwrap();

        // Without PATH hit, ~/.local/bin wins over ~/.cargo/bin.
        let found = find_bin_in(
            "sukima-order-tool",
            Some(LAUNCHD_PATH),
            tmp.path().to_str(),
            true,
        );
        assert_eq!(found.as_deref(), local_tool.to_str());

        // With PATH hit, PATH wins over fallback dirs.
        fs::write(&path_tool, "").unwrap();
        let custom_path = format!("{}:{LAUNCHD_PATH}", path_dir.display());
        let found = find_bin_in(
            "sukima-order-tool",
            Some(&custom_path),
            tmp.path().to_str(),
            true,
        );
        assert_eq!(found.as_deref(), path_tool.to_str());
    }

    #[test]
    fn find_bin_discovers_macos_rex_app_bundle_only_on_macos() {
        let tmp = TestDir::new("rex-app");
        let rex_dir = tmp.path().join(REX_APP_MACOS_BIN_REL);
        fs::create_dir_all(&rex_dir).unwrap();
        let bundled = rex_dir.join("sukima-rex-test");
        fs::write(&bundled, "#!/bin/sh\n").unwrap();

        let on_macos = find_bin_in(
            "sukima-rex-test",
            Some(LAUNCHD_PATH),
            tmp.path().to_str(),
            true,
        );
        assert_eq!(on_macos.as_deref(), bundled.to_str());

        let on_linux = find_bin_in(
            "sukima-rex-test",
            Some(LAUNCHD_PATH),
            tmp.path().to_str(),
            false,
        );
        assert_eq!(on_linux, None);
    }

    #[test]
    fn fallback_bin_dirs_omits_home_paths_when_home_missing_or_empty() {
        let expected = vec![
            "/opt/homebrew/bin".to_owned(),
            "/usr/local/bin".to_owned(),
            "/usr/bin".to_owned(),
            "/bin".to_owned(),
        ];
        assert_eq!(fallback_bin_dirs(None, true), expected);
        assert_eq!(fallback_bin_dirs(Some(""), true), expected);
    }
}
