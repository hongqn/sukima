//! Pure split-pane reuse planner.
//!
//! Guarantees that reopening the viewer pane in an active window:
//! 1. Only closes blocks labeled with `viewer_label`.
//! 2. Never closes the last remaining block in the window.
//! 3. Never selects a block scheduled for closure as the split anchor.

use serde::{Deserialize, Serialize};

/// Minimal description of a tiled block inside a multiplexer window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockInfo {
    pub block_id: String,
    pub label: String,
}

/// Snapshot of the active window's tiled blocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowView {
    pub focused_block_id: Option<String>,
    pub blocks: Vec<BlockInfo>,
}

/// Pure plan emitted for the shell crate to execute via `rex` or `tmux`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanePlan {
    /// Existing viewer blocks to close before splitting.
    pub close_blocks: Vec<String>,
    /// Block to split from (guaranteed not to be in `close_blocks`).
    pub anchor: Option<String>,
}

/// Pure zero-allocation pane-reuse decision kernel (called directly by `plan_open`).
///
/// Writes `close_mask[i] = true` for every viewer block to close, and returns the
/// surviving anchor block index (guaranteed never to be marked closed).
#[must_use]
pub fn plan_open_mask(
    is_viewer: &[bool],
    focused_idx: Option<usize>,
    requested_idx: Option<usize>,
    close_mask: &mut [bool],
) -> Option<usize> {
    let n = is_viewer.len().min(close_mask.len());
    let mut has_non_viewer = false;
    let mut first_viewer: Option<usize> = None;
    for (i, &v) in is_viewer.iter().take(n).enumerate() {
        if !v {
            has_non_viewer = true;
        } else if first_viewer.is_none() {
            first_viewer = Some(i);
        }
    }

    let mut last_surviving: Option<usize> = None;
    for i in 0..n {
        let should_close = if has_non_viewer {
            is_viewer[i]
        } else {
            is_viewer[i] && first_viewer != Some(i)
        };
        close_mask[i] = should_close;
        if !should_close {
            last_surviving = Some(i);
        }
    }

    if let Some(r) = requested_idx
        && r < n
        && !close_mask[r]
    {
        return Some(r);
    }
    if let Some(f) = focused_idx
        && f < n
        && !close_mask[f]
    {
        return Some(f);
    }
    last_surviving
}

/// Compute which existing viewer panes to close and which block to split from.
#[must_use]
pub fn plan_open(
    view: &WindowView,
    viewer_label: &str,
    requested_anchor: Option<&str>,
) -> PanePlan {
    let valid_blocks: Vec<&BlockInfo> = view
        .blocks
        .iter()
        .filter(|b| !b.block_id.is_empty())
        .collect();
    let is_viewer: Vec<bool> = valid_blocks
        .iter()
        .map(|b| b.label == viewer_label)
        .collect();
    let focused_idx = view
        .focused_block_id
        .as_deref()
        .and_then(|fid| valid_blocks.iter().position(|b| b.block_id == fid));
    let requested_idx =
        requested_anchor.and_then(|rid| valid_blocks.iter().position(|b| b.block_id == rid));

    let mut close_mask = vec![false; valid_blocks.len()];
    let anchor_idx = plan_open_mask(&is_viewer, focused_idx, requested_idx, &mut close_mask);
    let close_blocks = close_mask
        .into_iter()
        .enumerate()
        .filter(|&(_, close)| close)
        .map(|(i, _)| valid_blocks[i].block_id.clone())
        .collect();
    PanePlan {
        close_blocks,
        anchor: anchor_idx.map(|i| valid_blocks[i].block_id.clone()),
    }
}

/// Choose the best sibling non-viewer pane in the same window to receive prompts
/// from `sukima` (e.g. a Coding Agent terminal running beside the viewer).
///
/// Never selects `self_block` or any block labeled with `viewer_label`.
#[must_use]
pub fn select_companion_pane(
    view: &WindowView,
    viewer_label: &str,
    self_block: Option<&str>,
) -> Option<String> {
    let is_candidate = |b: &BlockInfo| {
        !b.block_id.is_empty()
            && b.label != viewer_label
            && self_block.is_none_or(|sb| b.block_id != sb)
    };
    // Prefer the window's focused non-viewer block if any, otherwise the first sibling block.
    if let Some(fid) = view.focused_block_id.as_deref()
        && let Some(b) = view
            .blocks
            .iter()
            .find(|b| b.block_id == fid && is_candidate(b))
    {
        return Some(b.block_id.clone());
    }
    view.blocks
        .iter()
        .find(|b| is_candidate(b))
        .map(|b| b.block_id.clone())
}

/// Decide from `rex client ls --json` output whether the connected Rex GUI app
/// serving this host (or `session_id`, when known) is on a remote machine.
///
/// Local GUI clients connect over a Unix domain socket (`principal.transport == "unix"`),
/// whereas remote clients connect over Tailscale/TCP (`"tailscale"`, `"tcp"`, etc.).
/// Returns `true` only when at least one matching connected `"app"` client is present
/// and none of them uses `"unix"` transport.
#[must_use]
pub fn is_remote_rex_client_json(raw: &str, session_id: Option<&str>) -> bool {
    let Ok(root) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    let Some(clients) = root.get("clients").and_then(serde_json::Value::as_array) else {
        return false;
    };

    let app_clients: Vec<&serde_json::Value> = clients
        .iter()
        .filter(|c| {
            c.pointer("/info/kind").and_then(serde_json::Value::as_str) == Some("app")
                && c.get("connection_state")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|s| s == "connected")
        })
        .collect();

    let relevant: Vec<&serde_json::Value> = if let Some(sid) = session_id.filter(|s| !s.is_empty())
    {
        let matched: Vec<&serde_json::Value> = app_clients
            .iter()
            .copied()
            .filter(|c| {
                c.get("session_ids")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|sids| sids.iter().any(|v| v.as_str().is_some_and(|s| s == sid)))
            })
            .collect();
        if matched.is_empty() {
            app_clients
        } else {
            matched
        }
    } else {
        app_clients
    };

    if relevant.is_empty() {
        return false;
    }

    let has_local_unix = relevant.iter().any(|c| {
        c.pointer("/principal/transport")
            .and_then(serde_json::Value::as_str)
            == Some("unix")
    });
    !has_local_unix
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Exhaustive proof over ALL combinations of up to 4 blocks (viewer vs non-viewer,
    /// arbitrary focus & requested anchor):
    /// - Only viewer blocks are closed.
    /// - At least one block survives whenever the window had >= 1 block.
    /// - The chosen anchor exists, is in bounds, and is never marked closed.
    #[kani::proof]
    #[kani::unwind(6)]
    fn pane_plan_preserves_window_and_valid_anchor() {
        let n: usize = kani::any();
        kani::assume((1..=4).contains(&n));
        let flags: [bool; 4] = kani::any();
        let focus_raw: usize = kani::any();
        kani::assume(focus_raw <= n);
        let focused = (focus_raw < n).then_some(focus_raw);

        let req_raw: usize = kani::any();
        kani::assume(req_raw <= n);
        let requested = (req_raw < n).then_some(req_raw);

        let mut close_mask = [false; 4];
        let anchor = plan_open_mask(&flags[..n], focused, requested, &mut close_mask[..n]);

        let mut closed_count = 0usize;
        for i in 0..n {
            if close_mask[i] {
                assert!(flags[i], "non-viewer block must never be closed");
                closed_count += 1;
            }
        }
        // 1. Never close all blocks in the window.
        assert!(closed_count < n);

        // 2. Anchor must exist, be in bounds, and never be closed.
        let anc = anchor.expect("non-empty window has anchor");
        assert!(anc < n);
        assert!(!close_mask[anc]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blk(id: &str, label: &str) -> BlockInfo {
        BlockInfo {
            block_id: id.to_owned(),
            label: label.to_owned(),
        }
    }

    #[test]
    fn closes_existing_viewer_and_keeps_requested_anchor() {
        let view = WindowView {
            focused_block_id: Some("v1".into()),
            blocks: vec![blk("t1", "shell"), blk("t2", "shell"), blk("v1", "sukima")],
        };
        let plan = plan_open(&view, "sukima", Some("t1"));
        assert_eq!(plan.close_blocks, vec!["v1"]);
        assert_eq!(plan.anchor.as_deref(), Some("t1"));
    }

    #[test]
    fn falls_back_to_focused_non_viewer_then_last() {
        let view = WindowView {
            focused_block_id: Some("t1".into()),
            blocks: vec![blk("t1", "shell"), blk("t2", "shell"), blk("v1", "sukima")],
        };
        let plan = plan_open(&view, "sukima", Some("v1"));
        assert_eq!(plan.close_blocks, vec!["v1"]);
        assert_eq!(plan.anchor.as_deref(), Some("t1"));

        let view2 = WindowView {
            focused_block_id: Some("v1".into()),
            blocks: vec![blk("t1", "shell"), blk("t2", "shell"), blk("v1", "sukima")],
        };
        let plan2 = plan_open(&view2, "sukima", None);
        assert_eq!(plan2.anchor.as_deref(), Some("t2"));
    }

    #[test]
    fn never_closes_only_viewer_block_in_window() {
        let view = WindowView {
            focused_block_id: Some("v1".into()),
            blocks: vec![blk("v1", "sukima")],
        };
        let plan = plan_open(&view, "sukima", None);
        assert!(plan.close_blocks.is_empty());
        assert_eq!(plan.anchor.as_deref(), Some("v1"));
    }

    #[test]
    fn closes_extra_viewers_when_only_viewers_exist() {
        let view = WindowView {
            focused_block_id: Some("v2".into()),
            blocks: vec![blk("v1", "sukima"), blk("v2", "sukima")],
        };
        let plan = plan_open(&view, "sukima", None);
        assert_eq!(plan.close_blocks, vec!["v2"]);
        assert_eq!(plan.anchor.as_deref(), Some("v1"));
    }

    #[test]
    fn ignores_empty_block_ids() {
        let view = WindowView {
            focused_block_id: None,
            blocks: vec![blk("", "shell")],
        };
        let plan = plan_open(&view, "sukima", None);
        assert!(plan.close_blocks.is_empty());
        assert_eq!(plan.anchor, None);
    }

    #[test]
    fn plan_open_mask_rejects_out_of_bounds_requested_and_focused() {
        let flags = [false, true];
        let mut mask = [false; 2];
        // Both requested=2 and focused=2 are == len (out of bounds) and must fall back safely.
        let anchor = plan_open_mask(&flags, Some(2), Some(2), &mut mask);
        assert_eq!(mask, [false, true]);
        assert_eq!(anchor, Some(0));
    }

    #[test]
    fn detects_remote_vs_local_rex_app_clients() {
        let local = r#"{
            "clients": [
                {
                    "info": { "kind": "app", "name": "Rex" },
                    "principal": { "transport": "unix" },
                    "connection_state": "connected",
                    "session_ids": ["session:local-1"]
                }
            ]
        }"#;
        assert!(!is_remote_rex_client_json(local, Some("session:local-1")));
        assert!(!is_remote_rex_client_json(local, None));

        let remote = r#"{
            "clients": [
                {
                    "info": { "kind": "app", "name": "Rex" },
                    "principal": { "transport": "tailscale" },
                    "connection_state": "connected",
                    "session_ids": ["session:remote-1"]
                },
                {
                    "info": { "kind": "cli", "name": "rex" },
                    "principal": { "transport": "unix" },
                    "connection_state": "connected"
                }
            ]
        }"#;
        assert!(is_remote_rex_client_json(remote, Some("session:remote-1")));
        assert!(is_remote_rex_client_json(remote, None));

        // Mixed local + remote clients: scoped by session_id.
        let mixed = r#"{
            "clients": [
                {
                    "info": { "kind": "app" },
                    "principal": { "transport": "unix" },
                    "connection_state": "connected",
                    "session_ids": ["session:local"]
                },
                {
                    "info": { "kind": "app" },
                    "principal": { "transport": "tailscale" },
                    "connection_state": "connected",
                    "session_ids": ["session:remote"]
                }
            ]
        }"#;
        assert!(!is_remote_rex_client_json(mixed, Some("session:local")));
        assert!(is_remote_rex_client_json(mixed, Some("session:remote")));

        assert!(!is_remote_rex_client_json("not json", None));
        assert!(!is_remote_rex_client_json(r#"{"clients":[]}"#, None));
    }

    #[test]
    fn select_companion_pane_picks_non_viewer_sibling() {
        let view = WindowView {
            focused_block_id: Some("v1".into()),
            blocks: vec![blk("agent-1", "shell"), blk("v1", "sukima")],
        };
        assert_eq!(
            select_companion_pane(&view, "sukima", Some("v1")).as_deref(),
            Some("agent-1")
        );

        // When only viewer panes exist, returns None.
        let only_viewer = WindowView {
            focused_block_id: Some("v1".into()),
            blocks: vec![blk("v1", "sukima")],
        };
        assert_eq!(
            select_companion_pane(&only_viewer, "sukima", Some("v1")),
            None
        );
    }
}
