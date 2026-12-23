//! Deterministic snapshot tests for rendered cards and `extract` output.

use sukima_core::ansi::strip_ansi;
use sukima_core::config::{CollapseRule, Config};
use sukima_core::diff::{
    DiffSide, PendingCommentTarget, PendingReview, ReviewComment, ReviewThread, parse_unified_diff,
    render_diff_doc,
};
use sukima_core::kitty::{CellMetrics, ImageDims};
use sukima_core::markdown::ImageSlot;
use sukima_core::model::{
    GitHubItem, GitHubLabel, GitHubTimelineEntry, LinearAttachment, LinearComment, LinearIssue,
    LinearRef, LinearRelation, LinearSubIssue,
};
use sukima_core::render::{
    RenderContext, parse_iso8601_utc, render_github_item, render_linear_issue,
};
use sukima_core::target::{TargetKind, extract_targets};

#[test]
fn snapshot_linear_issue_card_with_collapsed_and_threaded_comments() {
    let mut cfg = Config::default();
    cfg.collapse_rules.push(CollapseRule {
        author: "ci-bot".into(),
        body_contains: "Run progress".into(),
        label: "CI telemetry".into(),
    });
    let ignored = cfg.ignored_prefixes();
    let now = parse_iso8601_utc("2026-06-15T12:00:00Z").unwrap();

    let issue = LinearIssue {
        id: "uuid-1".into(),
        identifier: "DEV-42".into(),
        title: "Eliminate stale prefetch race in terminal viewer".into(),
        url: "https://linear.app/acme/issue/DEV-42/fix-race".into(),
        state_name: "In Progress".into(),
        state_color: "#f2c94c".into(),
        project: "Sukima".into(),
        cycle: "Cycle 12".into(),
        branch_name: "feat/dev-42-epoch-guard".into(),
        description: "## Summary\n\nFixes DEV-41.\n\n| Check | Status |\n| --- | --- |\n| TLC | Pass |\n| Kani | Pass |\n".into(),
        labels: Vec::new(),
        parent: Some(LinearRef {
            identifier: "DEV-1".into(),
            title: "Rust rewrite".into(),
        }),
        children: vec![LinearSubIssue {
            identifier: "DEV-43".into(),
            title: "Add Kani proofs".into(),
            state_name: "Done".into(),
            state_color: "#2da44e".into(),
        }],
        blocked_by: vec![LinearRelation {
            identifier: "DEV-40".into(),
            title: "Define epoch invariant in TLA+".into(),
            state_name: "Done".into(),
            state_color: "#2da44e".into(),
        }],
        blocking: vec![LinearRelation {
            identifier: "DEV-50".into(),
            title: "Ship v0.2 release".into(),
            state_name: "Todo".into(),
            state_color: "#5e81ac".into(),
        }],
        attachments: vec![
            LinearAttachment {
                title: "Enforce epoch guard".into(),
                url: "https://github.com/acme/sukima/pull/7".into(),
                status: "open".into(),
            },
            LinearAttachment {
                title: "Architecture RFC".into(),
                url: "https://docs.example.com/rfc-42".into(),
                status: String::new(),
            },
        ],
        comments: vec![
            LinearComment {
                id: "c1".into(),
                parent_id: None,
                author: "ci-bot".into(),
                created_at: "2026-06-15T11:30:00Z".into(),
                body: "## Run progress\nstep 1 ok".into(),
            },
            LinearComment {
                id: "c2".into(),
                parent_id: None,
                author: "alice".into(),
                created_at: "2026-06-15T11:45:00Z".into(),
                body: "Looks solid!".into(),
            },
            LinearComment {
                id: "c3".into(),
                parent_id: Some("c2".into()),
                author: "bob".into(),
                created_at: "2026-06-15T11:55:00Z".into(),
                body: "Agreed, merging after Kani.".into(),
            },
        ],
    };

    let ctx = RenderContext {
        width: 76,
        workspace: "acme",
        config: &cfg,
        ignored_prefixes: &ignored,
        hide_collapsed: true,
        show_images: true,
        cell: CellMetrics::default(),
        now_unix: now,
        max_diagram_rows: 36,
        mermaid_cache_dir: None,
        checks_summary: None,
    };
    let doc = render_linear_issue(&issue, ctx, |_| {
        ImageSlot::Ready(ImageDims {
            width: 800,
            height: 400,
        })
    });
    let plain: String = doc
        .lines
        .iter()
        .map(|l| strip_ansi(l))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("linear_issue_card_plain", plain);
}

#[test]
fn snapshot_github_pr_card() {
    let cfg = Config::default();
    let ignored = cfg.ignored_prefixes();
    let now = parse_iso8601_utc("2026-06-15T12:00:00Z").unwrap();

    let pr = GitHubItem {
        kind: TargetKind::GitHubPr,
        number: 7,
        title: "Enforce epoch guard on async tab prefetches".into(),
        url: "https://github.com/acme/sukima/pull/7".into(),
        state: "OPEN".into(),
        is_draft: false,
        author: "alice".into(),
        created_at: "2026-06-15T09:00:00Z".into(),
        review_decision: "CHANGES_REQUESTED".into(),
        base_ref: "main".into(),
        head_ref: "feat/dev-42-epoch-guard".into(),
        additions: 142,
        deletions: 18,
        changed_files: 4,
        labels: vec![GitHubLabel {
            name: "verified".into(),
            color: "2da44e".into(),
        }],
        body: "- [x] TLA+ model\n- [ ] E2E test\n".into(),
        timeline: vec![GitHubTimelineEntry {
            author: "bob".into(),
            created_at: "2026-06-15T10:30:00Z".into(),
            body: "Please add a replay test for the Naive.cfg trace.".into(),
            review_state: "CHANGES_REQUESTED".into(),
        }],
    };

    let ctx = RenderContext {
        width: 76,
        workspace: "",
        config: &cfg,
        ignored_prefixes: &ignored,
        hide_collapsed: true,
        show_images: false,
        cell: CellMetrics::default(),
        now_unix: now,
        max_diagram_rows: 36,
        mermaid_cache_dir: None,
        checks_summary: None,
    };
    let doc = render_github_item(&pr, ctx, |_| ImageSlot::Loading);
    let plain: String = doc
        .lines
        .iter()
        .map(|l| strip_ansi(l))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("github_pr_card_plain", plain);
}

#[test]
fn snapshot_extract_targets_json() {
    let ignored = Config::default().ignored_prefixes();
    let screen = "\
Opened https://github.com/acme/sukima/pull/7/files
Tracking DEV-42 (ignore UTF-8 and HTTP-2)
Also see https://linear.app/acme/issue/ENG-9/spec
";
    let links = extract_targets(screen, &ignored);
    insta::assert_json_snapshot!("extract_targets", links);
}

#[test]
fn snapshot_diff_with_review_thread_and_pending_draft() {
    let now = parse_iso8601_utc("2026-06-15T12:00:00Z").unwrap();
    let raw_diff = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,4 +10,5 @@ fn demo() {
     let a = 1;
-    let b = 2;
+    let b = 3;
+    let c = a + b;
     println!(\"{b}\");
 }
";
    let files = parse_unified_diff(raw_diff);
    let threads = vec![ReviewThread {
        id: "PRRT_1".into(),
        path: "src/lib.rs".into(),
        side: DiffSide::Right,
        line: Some(13),
        start_line: None,
        start_side: None,
        is_resolved: false,
        is_outdated: false,
        comments: vec![ReviewComment {
            author: "alice".into(),
            body: "Consider structured logging here.".into(),
            created_at: "2026-06-15T11:30:00Z".into(),
        }],
    }];
    let mut pending = PendingReview::default();
    pending.add_comment(
        PendingCommentTarget::Inline {
            path: "src/lib.rs".into(),
            side: DiffSide::Right,
            line: 12,
            start_line: Some(11),
            start_side: Some(DiffSide::Right),
        },
        "Use checked arithmetic.".into(),
        vec![],
    );
    let rendered = render_diff_doc(&files, &threads, &pending, 76, true, now);
    let plain: String = rendered
        .lines
        .iter()
        .map(|l| strip_ansi(l))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("pr_diff_review_plain", plain);
}
