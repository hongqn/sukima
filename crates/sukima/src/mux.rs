//! Multiplexer pane integration for Rex and tmux.
//!
//! Uses `sukima_core::pane::plan_open` so pane reuse is guaranteed never to close
//! the last remaining block in a window or anchor on a closed block.

use crate::browser::find_bin;
use serde_json::Value;
use std::process::{Command, Stdio};
use sukima_core::config::{Config, MuxMode};
use sukima_core::pane::{BlockInfo, WindowView, plan_open};

/// Open `target` inside a reusable right-hand split pane in Rex or tmux.
pub fn open_in_pane(
    target: &str,
    config: &Config,
    mux_override: Option<MuxMode>,
    server: Option<&str>,
    session: Option<&str>,
    anchor_block: Option<&str>,
) -> Result<(), String> {
    let mode = mux_override.unwrap_or(config.mux);
    let chosen = match mode {
        MuxMode::Rex => MuxMode::Rex,
        MuxMode::Tmux => MuxMode::Tmux,
        MuxMode::Auto => {
            if session.is_some_and(|s| !s.is_empty())
                || std::env::var_os("REX_SESSION").is_some()
                || std::env::var_os("REX_BLOCK").is_some()
                || (cfg!(target_os = "macos")
                    && find_bin("rex").is_some()
                    && std::env::var_os("TMUX").is_none())
            {
                MuxMode::Rex
            } else if std::env::var_os("TMUX").is_some() {
                MuxMode::Tmux
            } else {
                return Err(
                    "No active Rex or tmux session detected; run `sukima <target>` directly."
                        .to_owned(),
                );
            }
        }
    };

    match chosen {
        MuxMode::Rex => open_in_rex(target, config, server, session, anchor_block),
        MuxMode::Tmux => open_in_tmux(target, config),
        MuxMode::Auto => unreachable!(),
    }
}

fn open_in_rex(
    target: &str,
    config: &Config,
    server: Option<&str>,
    session: Option<&str>,
    anchor_block: Option<&str>,
) -> Result<(), String> {
    let rex = find_bin("rex").ok_or_else(|| "`rex` CLI not found in PATH".to_owned())?;
    let (server_label, session_id) = match (server, session) {
        (Some(sv), Some(sid)) if !sv.is_empty() && !sid.is_empty() => {
            (sv.to_owned(), sid.to_owned())
        }
        (sv_opt, sid_opt) => {
            let (det_srv, det_sid) = resolve_current_rex_session(&rex)?;
            let sv = sv_opt
                .filter(|s| !s.is_empty())
                .map_or(det_srv, str::to_owned);
            let sid = sid_opt
                .filter(|s| !s.is_empty())
                .map_or(det_sid, str::to_owned);
            (sv, sid)
        }
    };

    let env_rex_block = std::env::var("REX_BLOCK").ok().filter(|s| !s.is_empty());
    let effective_anchor = anchor_block.filter(|s| !s.is_empty()).or_else(|| {
        if session.is_none_or(str::is_empty) {
            env_rex_block.as_deref()
        } else {
            None
        }
    });

    // Inspect session windows via `rex session inspect <sid> --json`.
    let insp = rex_cmd(&rex, &server_label)
        .args([
            "--timeout",
            "6s",
            "session",
            "inspect",
            &session_id,
            "--json",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("rex session inspect failed: {e}"))?;
    if !insp.status.success() {
        return Err(format!(
            "rex session inspect failed: {}",
            String::from_utf8_lossy(&insp.stderr).trim()
        ));
    }

    let view_json: Value = serde_json::from_slice(&insp.stdout)
        .map_err(|e| format!("invalid rex inspect JSON: {e}"))?;
    let win_view = parse_rex_target_window(&view_json, effective_anchor)?;
    let plan = plan_open(&win_view, &config.viewer_label, effective_anchor);

    // Close previous viewer block(s) according to the Kani-verified plan.
    if !plan.close_blocks.is_empty() {
        let mut close_cmd = rex_cmd(&rex, &server_label);
        close_cmd
            .args(["--timeout", "5s", "block", "close", "-s", &session_id])
            .args(&plan.close_blocks)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = close_cmd.status();
    }

    let mut split = rex_cmd(&rex, &server_label);
    split.args([
        "--timeout",
        "8s",
        "split",
        "-s",
        &session_id,
        "--split=right",
        &format!("--ratio={}", config.split_ratio),
        &format!("--label={}", config.viewer_label),
        "--shell=none",
    ]);
    if let Some(anchor) = &plan.anchor {
        split.args(["-b", anchor]);
    }
    if server_label == "local" {
        let viewer_bin = std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "sukima".to_owned());
        split.args(["--", &viewer_bin, target]);
    } else {
        // If `target` is a local macOS temp Markdown file (e.g. downloaded by Rex when
        // Cmd+Clicking a remote `file://...md` link), stage it onto the remote host via `rex cp`.
        let mut effective_target = target.to_owned();
        let clean_local = target.strip_prefix("file://").unwrap_or(target);
        let local_path = std::path::Path::new(clean_local);
        let in_temp = clean_local.starts_with("/tmp/")
            || clean_local.starts_with("/private/tmp/")
            || clean_local.starts_with("/var/folders/")
            || clean_local.starts_with("/private/var/folders/");
        if in_temp && local_path.is_file() && clean_local.to_ascii_lowercase().ends_with(".md") {
            let fname = local_path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "preview.md".to_owned());
            let remote_tmp = format!("/tmp/sukima-{}-{fname}", std::process::id());
            let cp_ok = rex_cmd(&rex, "local")
                .args([
                    "cp",
                    "-s",
                    &session_id,
                    clean_local,
                    &format!("{server_label}:{remote_tmp}"),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if cp_ok {
                effective_target = remote_tmp;
            }
        }
        // Remote launchd/systemd Rex daemons often omit ~/.local/bin and ~/.cargo/bin from PATH.
        // Pass target as positional "$1" to avoid any shell interpolation.
        split.args([
            "--",
            "/bin/sh",
            "-c",
            r#"PATH="$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH" exec sukima "$1""#,
            "sukima",
            &effective_target,
        ]);
    }

    let out = split
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("rex split failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "rex split failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn rex_cmd(rex_bin: &str, server_label: &str) -> Command {
    let mut cmd = Command::new(rex_bin);
    cmd.env_remove("REX_SERVER")
        .env_remove("REX_SESSION")
        .env_remove("REX_BLOCK");
    if !server_label.is_empty() && server_label != "local" {
        cmd.args(["-S", server_label]);
    }
    cmd
}

fn resolve_current_rex_session(rex_bin: &str) -> Result<(String, String), String> {
    if let Ok(sid) = std::env::var("REX_SESSION")
        && !sid.is_empty()
    {
        let srv = std::env::var("REX_SERVER").unwrap_or_else(|_| "local".to_owned());
        return Ok((srv, sid));
    }

    // When running inside a Rex terminal pane, Rex sets `REX_BLOCK` (not `REX_SESSION`).
    // Query `rex whoami --json` so we target the caller's own session instead of
    // hijacking whichever Rex window happens to have GUI focus.
    if std::env::var_os("REX_BLOCK").is_some_and(|v| !v.is_empty())
        && let Ok(out) = Command::new(rex_bin)
            .args(["--timeout", "4s", "whoami", "--json"])
            .stdin(Stdio::null())
            .output()
        && out.status.success()
        && let Ok(val) = serde_json::from_slice::<Value>(&out.stdout)
        && let Some(sid) = val
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    {
        let srv = std::env::var("REX_SERVER").unwrap_or_else(|_| "local".to_owned());
        return Ok((srv, sid.to_owned()));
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
        Err("REX_SESSION not set and --session not provided".to_owned())
    }
}

fn parse_rex_target_window(view: &Value, anchor_block: Option<&str>) -> Result<WindowView, String> {
    let active_wid = view.get("active_window_id").and_then(Value::as_str);
    let windows = view
        .get("windows")
        .and_then(Value::as_array)
        .ok_or_else(|| "No windows in Rex session".to_owned())?;

    let window_has_block = |w: &Value, target_id: &str| -> bool {
        w.get("layers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|l| l.get("kind").and_then(Value::as_str) == Some("tiled"))
            .flat_map(|l| {
                l.get("blocks")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
            })
            .any(|b| b.get("block_id").and_then(Value::as_str) == Some(target_id))
    };

    let target_win = anchor_block
        .and_then(|bid| windows.iter().find(|w| window_has_block(w, bid)))
        .or_else(|| {
            windows
                .iter()
                .find(|w| w.get("window_id").and_then(Value::as_str) == active_wid)
        })
        .or_else(|| windows.first())
        .ok_or_else(|| "No active window in Rex session".to_owned())?;

    let focused_block_id = target_win
        .get("focused_block_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut blocks = Vec::new();
    for layer in target_win
        .get("layers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if layer.get("kind").and_then(Value::as_str) == Some("tiled") {
            for b in layer
                .get("blocks")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                blocks.push(BlockInfo {
                    block_id: b
                        .get("block_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    label: b
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                });
            }
        }
    }

    Ok(WindowView {
        focused_block_id,
        blocks,
    })
}

fn open_in_tmux(target: &str, config: &Config) -> Result<(), String> {
    let tmux = find_bin("tmux").ok_or_else(|| "`tmux` not found in PATH".to_owned())?;
    let out = Command::new(&tmux)
        .args([
            "list-panes",
            "-F",
            "#{pane_id}\t#{pane_title}\t#{pane_active}",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("tmux list-panes failed: {e}"))?;
    if !out.status.success() {
        return Err("tmux list-panes failed (are you inside tmux?)".to_owned());
    }

    let mut focused = None;
    let mut blocks = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.splitn(3, '\t');
        let Some(pid) = parts.next() else { continue };
        let title = parts.next().unwrap_or("");
        let active = parts.next().unwrap_or("0") == "1";
        if active {
            focused = Some(pid.to_owned());
        }
        blocks.push(BlockInfo {
            block_id: pid.to_owned(),
            label: title.to_owned(),
        });
    }

    let plan = plan_open(
        &WindowView {
            focused_block_id: focused,
            blocks,
        },
        &config.viewer_label,
        None,
    );
    for pid in &plan.close_blocks {
        let _ = Command::new(&tmux)
            .args(["kill-pane", "-t", pid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    let viewer_bin = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "sukima".to_owned());
    let mut split = Command::new(&tmux);
    split.args(["split-window", "-h", "-p", &config.split_ratio.to_string()]);
    if let Some(anchor) = &plan.anchor {
        split.args(["-t", anchor]);
    }
    // Set pane title to viewer_label so subsequent `sukima open` calls reuse this pane.
    let escaped_title = config.viewer_label.replace('\'', "");
    let cmd_str = format!(
        "printf '\\033]2;{escaped_title}\\033\\\\'; exec '{}' '{}'",
        viewer_bin.replace('\'', "'\\''"),
        target.replace('\'', "'\\''")
    );
    split.arg(cmd_str);
    let status = split
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("tmux split-window failed: {e}"))?;
    if !status.success() {
        return Err("tmux split-window failed".to_owned());
    }
    Ok(())
}
