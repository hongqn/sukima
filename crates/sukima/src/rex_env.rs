//! Single source of truth for Rex terminal environment & session detection.
//!
//! All `REX_*` environment inspection (`REX_BLOCK`, `REX_SESSION`, `REX_SERVER`),
//! `rex whoami --json`, and local-vs-remote GUI client detection live here so
//! `mux.rs`, `browser.rs`, and agent forwarding never drift out of sync.

use serde_json::Value;
use std::process::{Command, Stdio};
use sukima_core::pane::is_remote_rex_client_json;

/// Returns `true` when running inside a Rex terminal block or session.
pub fn in_rex_terminal() -> bool {
    rex_block().is_some() || rex_session_env().is_some()
}

/// Active Rex block ID from `REX_BLOCK`, if set and non-empty.
pub fn rex_block() -> Option<String> {
    std::env::var("REX_BLOCK").ok().filter(|s| !s.is_empty())
}

/// Explicit Rex session ID from `REX_SESSION`, if set and non-empty.
pub fn rex_session_env() -> Option<String> {
    std::env::var("REX_SESSION").ok().filter(|s| !s.is_empty())
}

/// Rex server label from `REX_SERVER` (defaults to `"local"`).
pub fn rex_server_env() -> String {
    std::env::var("REX_SERVER")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_owned())
}

/// Build a `rex` command with inherited `REX_*` vars stripped so explicit `-S` / `-s`
/// flags always govern targeting.
pub fn rex_cmd(rex_bin: &str, server_label: &str) -> Command {
    let mut cmd = Command::new(rex_bin);
    cmd.env_remove("REX_SERVER")
        .env_remove("REX_SESSION")
        .env_remove("REX_BLOCK");
    if !server_label.is_empty() && server_label != "local" {
        cmd.args(["-S", server_label]);
    }
    cmd
}

/// Query `rex whoami --json` (preserving ambient `REX_BLOCK`/`REX_SERVER`) to resolve
/// the caller pane's own `session_id`.
pub fn whoami_session_id(rex_bin: &str) -> Option<String> {
    let out = Command::new(rex_bin)
        .args(["--timeout", "3s", "whoami", "--json"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: Value = serde_json::from_slice(&out.stdout).ok()?;
    val.get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Resolve `(server_label, session_id)` for the current Rex context.
///
/// Order: `REX_SESSION` -> `REX_BLOCK` + `rex whoami --json` -> macOS AppleScript
/// active Rex session fallback (for external openers like `SukimaOpener.app`).
pub fn resolve_current_rex_session(rex_bin: &str) -> Result<(String, String), String> {
    if let Some(sid) = rex_session_env() {
        return Ok((rex_server_env(), sid));
    }

    if rex_block().is_some()
        && let Some(sid) = whoami_session_id(rex_bin)
    {
        return Ok((rex_server_env(), sid));
    }

    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/usr/bin/osascript")
            .args([
                "-e",
                r#"tell application "Rex" to get id of current session"#,
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("osascript failed: {e}"))?;
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let Some((host_uuid, sid)) = raw.split_once('/') else {
            return Err(format!(
                "Could not determine current Rex session: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        };

        // Match host_uuid against `rex hosts --json` (no dependency on private caches).
        if let Ok(rh) = rex_cmd(rex_bin, "local")
            .args(["hosts", "--json"])
            .stdin(Stdio::null())
            .output()
            && rh.status.success()
            && let Ok(val) = serde_json::from_slice::<Value>(&rh.stdout)
        {
            for item in val
                .get("hosts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(h) = item.get("host") {
                    let hid = h
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim_start_matches("host:");
                    let label = h.get("label").and_then(Value::as_str).unwrap_or("");
                    if hid.eq_ignore_ascii_case(host_uuid) && !label.is_empty() {
                        return Ok((label.to_owned(), sid.to_owned()));
                    }
                }
            }
        }
        Ok(("local".to_owned(), sid.to_owned()))
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = rex_bin;
        Err("REX_SESSION/REX_BLOCK not set and --session not provided".to_owned())
    }
}

/// Return `true` when the connected Rex GUI client serving this session is remote
/// (e.g. Tailscale/TCP rather than a local Unix socket).
pub fn is_remote_rex_client(rex_bin: &str) -> bool {
    let session_id = rex_session_env().or_else(|| whoami_session_id(rex_bin));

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

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// Structural guardrail: only `rex_env.rs` may read `REX_BLOCK`, `REX_SESSION`, or
    /// `REX_SERVER` directly so Rex environment handling never diverges across modules.
    #[test]
    fn rex_env_is_single_source_of_truth_for_rex_env_vars() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for entry in std::fs::read_dir(&src_dir).expect("read crates/sukima/src") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname == "rex_env.rs" {
                continue;
            }
            let content = std::fs::read_to_string(&path).expect("read source file");
            for forbidden in ["\"REX_BLOCK\"", "\"REX_SESSION\"", "\"REX_SERVER\""] {
                assert!(
                    !content.contains(forbidden),
                    "{fname} must not inspect {forbidden} directly — use `crate::rex_env` instead"
                );
            }
        }
    }
}
