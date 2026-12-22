//! Mermaid diagram rendering via external `mmdc` (`@mermaid-js/mermaid-cli`) with
//! persistent content-addressed PNG disk caching.
//!
//! While `mmdc` renders a new diagram in the background, the TUI displays the raw
//! fenced `mermaid` code block; once ready (or immediately on disk cache hit), the
//! code block is replaced in-place by the rendered PNG via Kitty Graphics Protocol.

use crate::browser::find_bin;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use sukima_core::kitty::ImageDims;

/// Persistent disk cache directory for rendered Mermaid PNGs.
///
/// Uses `$XDG_CACHE_HOME/sukima/mermaid`, then `$HOME/.cache/sukima/mermaid`,
/// falling back to `$TMPDIR/sukima-mermaid`.
pub fn mermaid_cache_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("sukima").join("mermaid");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join(".cache")
            .join("sukima")
            .join("mermaid");
    }
    std::env::temp_dir().join("sukima-mermaid")
}

/// Render a Mermaid diagram into `(ImageDims, png_bytes)` using `mmdc` + disk cache.
pub fn render_mermaid_png(key: &str, source: &str) -> Result<(ImageDims, Vec<u8>), String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("empty mermaid diagram".to_owned());
    }
    let hash = key
        .strip_prefix("mermaid://")
        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| "invalid mermaid cache key".to_owned())?;

    let cache_dir = mermaid_cache_dir();
    let cached_png = cache_dir.join(format!("{hash}.png"));

    // Fast path: persistent disk cache hit (~0 ms).
    if let Ok(png) = std::fs::read(&cached_png)
        && let Some(dims) = parse_png_dims(&png)
    {
        return Ok((dims, png));
    }

    let mmdc = find_bin("mmdc").ok_or_else(|| "mmdc not found".to_owned())?;
    std::fs::create_dir_all(&cache_dir)
        .map_err(|e| format!("failed to create mermaid cache dir: {e}"))?;

    let pid = std::process::id();
    let input_path = cache_dir.join(format!(".{hash}-{pid}.mmd"));
    let tmp_png = cache_dir.join(format!(".{hash}-{pid}.png"));
    std::fs::write(&input_path, format!("{trimmed}\n"))
        .map_err(|e| format!("failed to write mermaid temp input: {e}"))?;

    // If Puppeteer's bundled browser isn't installed, automatically pass a system
    // Chrome/Chromium executable via `-p` so `mmdc` works out of the box on macOS/Linux.
    let puppeteer_cfg = ensure_puppeteer_config(&cache_dir);

    let mut cmd = Command::new(&mmdc);
    if let Some(cfg_path) = &puppeteer_cfg {
        cmd.arg("-p").arg(cfg_path);
    }
    let output = cmd
        .args([
            "-i",
            &input_path.to_string_lossy(),
            "-o",
            &tmp_png.to_string_lossy(),
            "-t",
            "dark",
            "-b",
            "#1E222A",
            "-s",
            "2",
        ])
        .stdin(Stdio::null())
        .output();

    let _ = std::fs::remove_file(&input_path);

    let output = match output {
        Ok(o) => o,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_png);
            return Err(format!("mmdc execution failed: {e}"));
        }
    };

    if !output.status.success() {
        let _ = std::fs::remove_file(&tmp_png);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("mmdc failed: {}", stderr.trim()));
    }

    let png = std::fs::read(&tmp_png).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_png);
        format!("failed to read mmdc output png: {e}")
    })?;
    let Some(dims) = parse_png_dims(&png) else {
        let _ = std::fs::remove_file(&tmp_png);
        return Err("mmdc produced invalid png".to_owned());
    };

    // Atomically move into cache; if rename races with another process, clean up tmp.
    if std::fs::rename(&tmp_png, &cached_png).is_err() {
        let _ = std::fs::remove_file(&tmp_png);
    }

    Ok((dims, png))
}

/// Read `(width, height)` directly from the PNG IHDR header without decoding pixels.
pub(crate) fn parse_png_dims(png: &[u8]) -> Option<ImageDims> {
    if png.len() < 24 || !png.starts_with(b"\x89PNG\r\n\x1a\n") || &png[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    if width == 0 || height == 0 {
        return None;
    }
    Some(ImageDims { width, height })
}

fn find_system_chrome() -> Option<String> {
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ];
    for p in candidates {
        if Path::new(p).is_file() {
            return Some(p.to_owned());
        }
    }
    for bin in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
    ] {
        if let Some(found) = find_bin(bin) {
            return Some(found);
        }
    }
    None
}

fn ensure_puppeteer_config(cache_dir: &Path) -> Option<PathBuf> {
    let chrome = find_system_chrome()?;
    let cfg_path = cache_dir.join("puppeteer-config.json");
    let body = serde_json::json!({ "executablePath": chrome }).to_string();
    let needs_write = std::fs::read_to_string(&cfg_path)
        .map(|existing| existing != body)
        .unwrap_or(true);
    if needs_write && std::fs::write(&cfg_path, body).is_err() {
        return None;
    }
    Some(cfg_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_png_ihdr_dimensions_and_rejects_invalid_bytes() {
        let mut fake_png = Vec::new();
        fake_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        fake_png.extend_from_slice(&13u32.to_be_bytes());
        fake_png.extend_from_slice(b"IHDR");
        fake_png.extend_from_slice(&1568u32.to_be_bytes());
        fake_png.extend_from_slice(&1274u32.to_be_bytes());
        assert_eq!(
            parse_png_dims(&fake_png),
            Some(ImageDims {
                width: 1568,
                height: 1274
            })
        );
        assert_eq!(parse_png_dims(b"not a png"), None);
    }

    #[test]
    fn rejects_empty_source_or_invalid_cache_key() {
        assert!(render_mermaid_png("mermaid://deadbeef", "   ").is_err());
        assert!(render_mermaid_png("https://example.com/a.png", "flowchart LR\nA-->B").is_err());
        assert!(render_mermaid_png("mermaid://../escape", "flowchart LR\nA-->B").is_err());
    }
}
