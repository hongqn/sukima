use super::*;
use crate::ansi::strip_ansi;
use crate::input::KeyEvent;

/// Replay of TLC's `Naive.cfg` cross-target race counterexample:
/// 1. Open PR #1 (epoch=1) -> spawns Overview + Diff + Checks fetches.
/// 2. Overview arrives with link to PR #2 -> user opens Links overlay and switches to PR #2 (epoch=2).
/// 3. Delayed Diff response from PR #1 (epoch=1) arrives AFTER switching to PR #2.
///
/// Invariant: PR #1's delayed payload MUST be rejected, leaving PR #2's Diff cleanly loading.
#[test]
fn tlc_replay_rejects_cross_target_stale_response() {
    let t1 = Target::parse("https://github.com/acme/repo/pull/1", "");
    let (mut app, init_effs) = AppState::new(
        t1,
        Config::default(),
        vec![],
        100,
        30,
        CellMetrics::default(),
        0,
    );
    assert!(init_effs.iter().any(|e| matches!(
        e,
        Effect::FetchTab {
            epoch: 1,
            tab: Tab::Diff,
            ..
        }
    )));

    // Deliver Overview for PR #1 linking to PR #2
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Overview,
        result: Ok(TabPayload::Text(
            "Related: https://github.com/acme/repo/pull/2".into(),
        )),
    });

    // Open links overlay (`l`) and select PR #2 (`Enter`)
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('l'))));
    let switch_effs = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Enter)));
    assert_eq!(app.epoch, 2);
    assert_eq!(app.target.canonical_id(), "pr:acme/repo#2");
    assert!(switch_effs.iter().any(|e| matches!(
        e,
        Effect::FetchTab {
            epoch: 2,
            tab: Tab::Diff,
            ..
        }
    )));

    // Now the stale epoch=1 Diff response arrives out-of-order!
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Diff,
        result: Ok(TabPayload::Text("STALE PR #1 DIFF".into())),
    });
    assert!(app.cache[Tab::Diff.index()].is_none());
    assert!(app.loading[Tab::Diff.index()]);
}

/// Replay of TLC's `Naive.cfg` stale-refresh overwrite counterexample:
/// 1. User refreshes Overview (gen=2) while gen=1 is still in flight.
/// 2. gen=2 arrives first ("FRESH"), then gen=1 arrives late ("STALE").
///
/// Invariant: gen=1 MUST NOT overwrite gen=2.
#[test]
fn tlc_replay_rejects_stale_refresh_overwrite() {
    let t1 = Target::parse("DEV-10", "acme");
    let (mut app, _) = AppState::new(
        t1,
        Config::default(),
        vec![],
        100,
        30,
        CellMetrics::default(),
        0,
    );

    let refresh_effs = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('r'))));
    assert!(refresh_effs.iter().any(|e| matches!(
        e,
        Effect::FetchTab {
            epoch: 1,
            generation: 2,
            ..
        }
    )));

    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 2,
        tab: Tab::Overview,
        result: Ok(TabPayload::Text("FRESH".into())),
    });
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Overview,
        result: Ok(TabPayload::Text("STALE".into())),
    });
    assert_eq!(
        app.cache[Tab::Overview.index()],
        Some(TabPayload::Text("FRESH".into()))
    );
    assert!(!app.loading[Tab::Overview.index()]);
}

#[test]
fn render_frame_wraps_output_in_balanced_dec2026() {
    let t1 = Target::parse("DEV-10", "acme");
    let (mut app, _) = AppState::new(
        t1,
        Config::default(),
        vec![],
        80,
        20,
        CellMetrics::default(),
        0,
    );
    let frame = app.render_frame(|_| None);
    assert!(frame.starts_with(SYNC_BEGIN));
    assert!(frame.ends_with(SYNC_END));
    assert_eq!(frame.matches(SYNC_BEGIN).count(), 1);
    assert_eq!(frame.matches(SYNC_END).count(), 1);
}

#[test]
fn goto_prompt_jumps_linear_and_supports_back_navigation() {
    let t1 = Target::parse("https://linear.app/acme/issue/DEV-100/first", "");
    let (mut app, _) = AppState::new(
        t1,
        Config::default(),
        vec![],
        100,
        30,
        CellMetrics::default(),
        0,
    );

    // Open goto prompt via `O`, type `DEV-204`, edit with Ctrl+W / Backspace, type `205`, Enter
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('O'))));
    assert!(app.goto_mode);
    for ch in "DEV-204".chars() {
        let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char(ch))));
    }
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Backspace)));
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('5'))));
    let effs = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Enter)));

    assert!(!app.goto_mode);
    assert_eq!(app.epoch, 2);
    assert_eq!(app.target.canonical_id(), "lin:DEV-205");
    assert_eq!(app.target.linear_workspace, "acme");
    assert_eq!(app.history_len(), 1);
    assert!(effs.iter().any(|e| matches!(
        e,
        Effect::FetchTab {
            epoch: 2,
            tab: Tab::Overview,
            ..
        }
    )));

    // Open goto via `Ctrl+K` and jump using bare digits (`300` -> `DEV-300`)
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::CtrlK)));
    assert!(app.goto_mode);
    for ch in "300".chars() {
        let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char(ch))));
    }
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Enter)));
    assert_eq!(app.epoch, 3);
    assert_eq!(app.target.canonical_id(), "lin:DEV-300");
    assert_eq!(app.history_len(), 2);

    // `:` with invalid input leaves epoch & history untouched
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char(':'))));
    for ch in "nonsense".chars() {
        let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char(ch))));
    }
    let effs = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Enter)));
    assert!(effs.is_empty());
    assert_eq!(app.epoch, 3);
    assert_eq!(app.target.canonical_id(), "lin:DEV-300");
    assert!(app.status_msg.contains("Invalid target"));

    // Jumping to same target is a no-op
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('O'))));
    for ch in "dev-300".chars() {
        let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char(ch))));
    }
    let effs = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Enter)));
    assert!(effs.is_empty());
    assert_eq!(app.epoch, 3);
    assert!(app.status_msg.contains("Already viewing"));

    // Ctrl+W / Ctrl+U / Esc cancel cleanly
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('O'))));
    for ch in "acme/api#42".chars() {
        let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char(ch))));
    }
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::CtrlW)));
    assert_eq!(app.goto_input, "acme/api#");
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::CtrlU)));
    assert!(app.goto_input.is_empty());
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Esc)));
    assert!(!app.goto_mode);

    // Backspace returns to DEV-205
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Backspace)));
    assert_eq!(app.target.canonical_id(), "lin:DEV-205");
    assert_eq!(app.epoch, 4);
}

#[test]
fn poll_tick_revalidates_silently_preserves_cache_and_updates_on_change() {
    let t1 = Target::parse("https://linear.app/acme/issue/DEV-10", "");
    let cfg = Config {
        refresh_interval_secs: 15,
        ..Config::default()
    };
    let (mut app, _) = AppState::new(t1, cfg, vec![], 100, 30, CellMetrics::default(), 0);

    // Before initial fetch completes, PollTick does not pile up duplicate requests.
    assert!(app.handle(AppEvent::PollTick).is_empty());

    // Deliver initial payload and scroll down.
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Overview,
        result: Ok(TabPayload::Text("v1".into())),
    });
    app.scroll_pos[Tab::Overview.index()] = 5;

    // First PollTick triggers gen=2 while preserving cached v1 (zero flicker).
    let effs = app.handle(AppEvent::PollTick);
    assert!(effs.iter().any(|e| matches!(
        e,
        Effect::FetchTab {
            epoch: 1,
            generation: 2,
            tab: Tab::Overview,
            ..
        }
    )));
    assert_eq!(
        app.cache[Tab::Overview.index()],
        Some(TabPayload::Text("v1".into()))
    );
    // Second PollTick while gen=2 is in flight is skipped.
    assert!(app.handle(AppEvent::PollTick).is_empty());

    // Unchanged response clears loading without showing "Updated".
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 2,
        tab: Tab::Overview,
        result: Ok(TabPayload::Text("v1".into())),
    });
    assert!(!app.loading[Tab::Overview.index()]);
    assert!(app.status_msg.is_empty());

    // Transient error during PollTick (gen=3) preserves cached v1.
    let _ = app.handle(AppEvent::PollTick);
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 3,
        tab: Tab::Overview,
        result: Err("network timeout".into()),
    });
    assert!(!app.loading[Tab::Overview.index()]);
    assert_eq!(
        app.cache[Tab::Overview.index()],
        Some(TabPayload::Text("v1".into()))
    );

    // Changed response (gen=4) updates cache in place, preserves scroll, sets "Updated".
    let _ = app.handle(AppEvent::PollTick);
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 4,
        tab: Tab::Overview,
        result: Ok(TabPayload::Text("v2".into())),
    });
    assert_eq!(
        app.cache[Tab::Overview.index()],
        Some(TabPayload::Text("v2".into()))
    );
    assert_eq!(app.scroll_pos[Tab::Overview.index()], 5);
    assert_eq!(app.status_msg, "Updated");

    // PollTick is paused during goto_mode and when refresh_interval_secs == 0.
    app.goto_mode = true;
    assert!(app.handle(AppEvent::PollTick).is_empty());
    app.goto_mode = false;
    app.config.refresh_interval_secs = 0;
    assert!(app.handle(AppEvent::PollTick).is_empty());
}

#[test]
fn pr_overview_change_triggers_background_diff_and_checks_refresh() {
    use crate::model::GitHubItem;

    let make_pr = |additions: u64| {
        TabPayload::GitHub(Box::new(GitHubItem {
            kind: TargetKind::GitHubPr,
            number: 42,
            title: "Rate limiter".into(),
            url: "https://github.com/acme/api/pull/42".into(),
            state: "OPEN".into(),
            is_draft: false,
            author: "yuki".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            review_decision: String::new(),
            base_ref: "main".into(),
            head_ref: "feat/limiter".into(),
            additions,
            deletions: 5,
            changed_files: 2,
            labels: vec![],
            body: String::new(),
            timeline: vec![],
        }))
    };

    let t1 = Target::parse("https://github.com/acme/api/pull/42", "");
    let (mut app, _) = AppState::new(
        t1,
        Config::default(),
        vec![],
        100,
        30,
        CellMetrics::default(),
        0,
    );
    // Settle initial loads for all three PR tabs.
    for (tab, payload) in [
        (Tab::Overview, make_pr(10)),
        (Tab::Diff, TabPayload::Text("diff1".into())),
        (Tab::Checks, TabPayload::Text("checks1".into())),
    ] {
        let _ = app.handle(AppEvent::FetchCompleted {
            epoch: 1,
            generation: 1,
            tab,
            result: Ok(payload),
        });
    }

    // Manual refresh (`r`) on Overview delivering updated additions -> automatically revalidates Diff & Checks.
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('r'))));
    let effs = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 2,
        tab: Tab::Overview,
        result: Ok(make_pr(25)),
    });
    assert!(effs.iter().any(|e| matches!(
        e,
        Effect::FetchTab {
            epoch: 1,
            generation: 2,
            tab: Tab::Diff,
            ..
        }
    )));
    assert!(effs.iter().any(|e| matches!(
        e,
        Effect::FetchTab {
            epoch: 1,
            generation: 2,
            tab: Tab::Checks,
            ..
        }
    )));
}

#[test]
fn question_mark_toggles_scrollable_help_overlay() {
    let t1 = Target::parse("https://linear.app/acme/issue/DEV-10", "");
    let (mut app, _) = AppState::new(
        t1,
        Config::default(),
        vec![],
        80,
        18,
        CellMetrics::default(),
        0,
    );

    // Deliver background content so we can verify it stays visible (dimmed) behind the modal.
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Overview,
        result: Ok(TabPayload::Text("TOP-BACKDROP-MARKER\nline 2".into())),
    });

    // `?` opens floating Help modal centered over the dimmed document.
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('?'))));
    assert_eq!(app.overlay, Some(Overlay::Help { scroll: 0 }));

    let frame = app.render_frame(|_| None);
    let plain = strip_ansi(&frame);
    assert!(plain.contains("╭─ Keyboard Shortcuts"));
    assert!(plain.contains("TOP-BACKDROP-MARKER"));
    assert!(plain.contains("O / : / Ctrl-k"));

    // `j` scrolls down, `k` scrolls back up, `o` is ignored inside Help.
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('j'))));
    assert_eq!(app.overlay, Some(Overlay::Help { scroll: 1 }));
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('k'))));
    assert_eq!(app.overlay, Some(Overlay::Help { scroll: 0 }));
    let effs = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('o'))));
    assert!(effs.is_empty());
    assert_eq!(app.overlay, Some(Overlay::Help { scroll: 0 }));

    // `?` again toggles Help overlay closed.
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('?'))));
    assert!(app.overlay.is_none());
}

#[test]
fn pr_diff_inline_review_batch_workflow() {
    use crate::diff::{
        DiffSide, PendingCommentTarget, ReviewComment, ReviewThread, ReviewVerdict,
        parse_unified_diff,
    };
    use crate::model::parse_diff_files;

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
    let files = parse_diff_files(raw_diff);
    let parsed_files = parse_unified_diff(raw_diff);
    let threads = vec![ReviewThread {
        id: "PRRT_99".into(),
        path: "src/lib.rs".into(),
        side: DiffSide::Right,
        line: Some(13),
        start_line: None,
        start_side: None,
        is_resolved: false,
        is_outdated: false,
        comments: vec![ReviewComment {
            author: "alice".into(),
            body: "Consider tracing here".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
        }],
    }];

    let t1 = Target::parse("https://github.com/acme/api/pull/42", "");
    let (mut app, _) = AppState::new(
        t1,
        Config::default(),
        vec![],
        90,
        28,
        CellMetrics::default(),
        1_767_225_660,
    );
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Diff,
        result: Ok(TabPayload::Diff {
            rendered: raw_diff.into(),
            files,
            parsed_files,
            head_sha: "deadbeef".into(),
            threads,
        }),
    });

    // Switch to Diff tab (`2`).
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('2'))));
    assert_eq!(app.active_tab, Tab::Diff);

    // Locate row for RIGHT line 11 (`+    let b = 3;`).
    let r11 = app
        .ensure_rendered_diff()
        .row_meta
        .iter()
        .position(|m| {
            matches!(
                m,
                DiffRowMeta::CodeLine {
                    side: DiffSide::Right,
                    line: 11,
                    ..
                }
            )
        })
        .unwrap();
    app.move_diff_cursor_to(r11);

    // Start multi-line visual selection (`V`), extend 1 line down (`j`), press `c`.
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('V'))));
    assert_eq!(app.diff_visual_anchor, Some(r11));
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('j'))));
    let effs = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('c'))));
    let Some(Effect::LaunchReviewCommentEditor {
        draft_id: None,
        comment_target,
        context_snippet,
        ..
    }) = effs.into_iter().next()
    else {
        panic!("expected LaunchReviewCommentEditor");
    };
    assert_eq!(
        comment_target,
        PendingCommentTarget::Inline {
            path: "src/lib.rs".into(),
            side: DiffSide::Right,
            line: 12,
            start_line: Some(11),
            start_side: Some(DiffSide::Right),
        }
    );

    // Editor returns drafted inline comment.
    let _ = app.handle(AppEvent::ReviewCommentDrafted {
        draft_id: None,
        comment_target,
        context_snippet,
        body: Some("Avoid magic constants".into()),
        cancelled: false,
    });
    assert_eq!(app.pending_review.comments.len(), 1);
    assert!(app.diff_visual_anchor.is_none());

    // `q` refuses to silently discard pending drafts; header shows `[R:Review 1]`.
    let quit_effs = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('q'))));
    assert!(quit_effs.is_empty());
    let plain = strip_ansi(&app.render_frame(|_| None));
    assert!(plain.contains("[R:Review 1]"));
    assert!(plain.contains("Avoid magic constants"));

    // Jump to existing thread via `]` and queue a reply via `c`.
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char(']'))));
    let reply_effs = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('c'))));
    let Some(Effect::LaunchReviewCommentEditor {
        draft_id: None,
        comment_target: reply_target,
        context_snippet: reply_snip,
        ..
    }) = reply_effs.into_iter().next()
    else {
        panic!("expected LaunchReviewCommentEditor for thread reply");
    };
    assert!(matches!(
        reply_target,
        PendingCommentTarget::ThreadReply { ref thread_id, .. } if thread_id == "PRRT_99"
    ));
    let _ = app.handle(AppEvent::ReviewCommentDrafted {
        draft_id: None,
        comment_target: reply_target,
        context_snippet: reply_snip,
        body: Some("Good catch, will add tracing".into()),
        cancelled: false,
    });
    assert_eq!(app.pending_review.comments.len(), 2);

    // Open Review modal (`R`), choose Approve (`2`), set summary, and submit (`S`).
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('R'))));
    assert_eq!(app.overlay, Some(Overlay::Review { idx: 0 }));
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('2'))));
    assert_eq!(app.pending_review.verdict, ReviewVerdict::Approve);

    let modal_plain = strip_ansi(&app.render_frame(|_| None));
    assert!(modal_plain.contains("Pull Request Review"));
    assert!(modal_plain.contains("Pending Drafts (2)"));

    let _ = app.handle(AppEvent::ReviewSummaryEdited {
        summary: Some("LGTM with two minor notes".into()),
        cancelled: false,
    });
    let sub_effs = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('S'))));
    assert!(sub_effs.iter().any(|e| matches!(
        e,
        Effect::SubmitReview { head_sha, review, .. }
            if head_sha == "deadbeef"
            && review.verdict == ReviewVerdict::Approve
            && review.comments.len() == 2
            && review.summary == "LGTM with two minor notes"
    )));

    // Submission completes -> clears drafts, closes modal, refreshes Overview + Diff.
    let done_effs = app.handle(AppEvent::ReviewSubmitted {
        ok: true,
        message: "Review submitted (APPROVE · 1 inline · 1 replies)".into(),
    });
    assert!(app.overlay.is_none());
    assert!(!app.pending_review.has_unsaved_work());
    assert!(done_effs.iter().any(|e| matches!(
        e,
        Effect::FetchTab {
            tab: Tab::Overview,
            ..
        }
    )));
    assert!(
        done_effs
            .iter()
            .any(|e| matches!(e, Effect::FetchTab { tab: Tab::Diff, .. }))
    );
}

#[test]
fn command_palette_renders_floating_modal_with_live_preview_and_fuzzy_suggestions() {
    let t1 = Target::parse("https://linear.app/acme/issue/DEV-100/first", "");
    let (mut app, _) = AppState::new(
        t1,
        Config::default(),
        vec![],
        90,
        26,
        CellMetrics::default(),
        0,
    );
    // Populate overview with a linked PR so suggestions appear in Quick Jump.
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Overview,
        result: Ok(TabPayload::Text(
            "Tracking https://github.com/acme/api/pull/77 and DEV-200".into(),
        )),
    });

    // Press `O` -> floating Quick Jump palette appears with suggestions.
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('O'))));
    let plain = strip_ansi(&app.render_frame(|_| None));
    assert!(plain.contains("⌘ Quick Jump"));
    assert!(plain.contains("Linked & Recent"));
    assert!(plain.contains("#77"));

    // Type `DEV-999` -> live target preview badge appears right inside the palette!
    for ch in "DEV-999".chars() {
        let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char(ch))));
    }
    let prev_plain = strip_ansi(&app.render_frame(|_| None));
    assert!(prev_plain.contains("Linear"));
    assert!(prev_plain.contains("DEV-999"));

    // Clear with Ctrl-U, fuzzy-filter by `"77"`, select with Down and hit Enter -> jumps to PR #77!
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::CtrlU)));
    for ch in "77".chars() {
        let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char(ch))));
    }
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Down)));
    let effs = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Enter)));
    assert!(!app.goto_mode);
    assert_eq!(app.target.canonical_id(), "pr:acme/api#77");
    assert!(!effs.is_empty());
}

#[test]
fn live_floating_search_highlights_incrementally_and_restores_on_esc() {
    let t1 = Target::parse("https://linear.app/acme/issue/DEV-10", "");
    let (mut app, _) = AppState::new(
        t1,
        Config::default(),
        vec![],
        84,
        14,
        CellMetrics::default(),
        0,
    );
    let mut lines = Vec::new();
    for i in 0..40 {
        lines.push(format!("line {i} ordinary text"));
    }
    lines[25] = "line 25 needle_token appears here".to_owned();
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Overview,
        result: Ok(TabPayload::Text(lines.join("\n"))),
    });
    assert_eq!(app.scroll_pos[Tab::Overview.index()], 0);

    // Press `/` and type `needle` -> incrementally finds match at line 25 and scrolls there!
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('/'))));
    for ch in "needle".chars() {
        let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char(ch))));
    }
    assert_eq!(app.search_matches, vec![25]);
    assert_eq!(app.scroll_pos[Tab::Overview.index()], 24);
    let plain = strip_ansi(&app.render_frame(|_| None));
    assert!(plain.contains("/ Find"));
    assert!(plain.contains("1/1"));

    // Press `Esc` -> cancels search and restores original scroll position (0).
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Esc)));
    assert!(!app.search_mode);
    assert!(app.search_query.is_empty());
    assert_eq!(app.scroll_pos[Tab::Overview.index()], 0);
}

#[test]
fn resize_reflows_markdown_and_preserves_diff_cursor_anchor() {
    use crate::diff::{DiffSide, parse_unified_diff};
    use crate::model::{MarkdownDoc, parse_diff_files};

    // 1. Markdown reflow across 110 -> 44 -> 110 cols: every line stays <= cols & clears cleanly.
    let t_md = Target::parse("/tmp/spec.md", "");
    let (mut app, _) = AppState::new(
        t_md,
        Config::default(),
        vec![],
        110,
        24,
        CellMetrics::default(),
        0,
    );
    let md_body = "# A Very Long Heading That Must Reflow Cleanly When Terminal Width Shrinks\n\n\
                   ## Another Subheading Exceeding Narrow Pane Columns For Sure\n\n\
                   | Column Alpha | Column Beta | Column Gamma | Column Delta |\n\
                   | --- | --- | --- | --- |\n\
                   | value one long | value two long | value three | value four |\n";
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Overview,
        result: Ok(TabPayload::Markdown(Box::new(MarkdownDoc {
            title: "spec.md".into(),
            subtitle: "/tmp/spec.md".into(),
            url: "file:///tmp/spec.md".into(),
            base_dir: "/tmp".into(),
            content: md_body.into(),
        }))),
    });
    let wide_lines = app.ensure_rendered(Tab::Overview).lines.len();
    let _ = app.handle(AppEvent::Resize {
        cols: 44,
        rows: 24,
        cell: CellMetrics::default(),
    });
    let narrow_doc = app.ensure_rendered(Tab::Overview).clone();
    assert!(narrow_doc.lines.len() > wide_lines);
    for ln in &narrow_doc.lines {
        assert!(
            styled_width(ln) <= 44,
            "line overflowed 44 cols ({}): {:?}",
            styled_width(ln),
            strip_ansi(ln)
        );
    }
    let frame = app.render_frame(|_| None);
    assert!(frame.contains("\x1b[2J"));

    // 2. PR Diff resize preserves exact semantic `(path, side, line)` cursor anchor.
    let raw_diff = "\
diff --git a/src/long.rs b/src/long.rs
index 1111111..2222222 100644
--- a/src/long.rs
+++ b/src/long.rs
@@ -1,3 +1,4 @@ pub fn very_long_function_signature_that_must_not_overflow_narrow_terminal_widths(alpha: usize, beta: usize) {
 let long_wrapped_statement = alpha.saturating_add(beta).saturating_mul(1234567890);
+    let target_line = long_wrapped_statement + 42;
 println!(\"{target_line}\");
 }
";
    let t_pr = Target::parse("https://github.com/acme/api/pull/7", "");
    let (mut pr_app, _) = AppState::new(
        t_pr,
        Config::default(),
        vec![],
        120,
        24,
        CellMetrics::default(),
        0,
    );
    let _ = pr_app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Diff,
        result: Ok(TabPayload::Diff {
            rendered: raw_diff.into(),
            files: parse_diff_files(raw_diff),
            parsed_files: parse_unified_diff(raw_diff),
            head_sha: "abc".into(),
            threads: vec![],
        }),
    });
    let _ = pr_app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('2'))));
    let r_target = pr_app
        .ensure_rendered_diff()
        .row_meta
        .iter()
        .position(|m| {
            matches!(
                m,
                DiffRowMeta::CodeLine {
                    side: DiffSide::Right,
                    line: 2,
                    ..
                }
            )
        })
        .unwrap();
    pr_app.move_diff_cursor_to(r_target);

    // Shrink 120 -> 42 cols (previous line wraps into multiple rows!) -> cursor stays on RIGHT line 2!
    let _ = pr_app.handle(AppEvent::Resize {
        cols: 42,
        rows: 24,
        cell: CellMetrics::default(),
    });
    let cur = pr_app.diff_cursor;
    let meta = pr_app.ensure_rendered_diff().row_meta[cur].clone();
    assert!(matches!(
        meta,
        DiffRowMeta::CodeLine {
            side: DiffSide::Right,
            line: 2,
            ..
        }
    ));
    for ln in &pr_app.ensure_rendered_diff().lines {
        assert!(
            styled_width(ln) <= 40,
            "diff line overflowed 40 content cols ({}): {:?}",
            styled_width(ln),
            strip_ansi(ln)
        );
    }
}

#[test]
fn dynamic_rex_status_and_osc2_title_track_target_tab_and_loading() {
    // 1. GitHub PR starts loading Overview -> working + app=github.
    let pr = Target::parse("https://github.com/acme/api/pull/42", "");
    let (mut app, _) = AppState::new(
        pr,
        Config::default(),
        vec![],
        100,
        30,
        CellMetrics::default(),
        0,
    );
    assert_eq!(
        app.rex_status_seq().as_deref(),
        Some("\x1b]7501;state=working:app=github\x1b\\")
    );
    assert_eq!(app.terminal_title_seq(), "\x1b]2;⎇ PR #42 · acme/api\x1b\\");

    // Once Overview finishes loading -> idle + app=github, title includes PR title.
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Overview,
        result: Ok(TabPayload::GitHub(Box::new(crate::model::GitHubItem {
            kind: TargetKind::GitHubPr,
            number: 42,
            title: "Refactor parser".into(),
            url: "https://github.com/acme/api/pull/42".into(),
            state: "OPEN".into(),
            is_draft: false,
            author: "alice".into(),
            created_at: String::new(),
            review_decision: String::new(),
            base_ref: "main".into(),
            head_ref: "feat/parser".into(),
            additions: 10,
            deletions: 2,
            changed_files: 1,
            labels: vec![],
            body: String::new(),
            timeline: vec![],
        }))),
    });
    assert_eq!(
        app.rex_status_seq().as_deref(),
        Some("\x1b]7501;state=idle:app=github\x1b\\")
    );
    assert_eq!(
        app.terminal_title_seq(),
        "\x1b]2;⎇ PR #42 · Refactor parser\x1b\\"
    );

    // Switch to Diff tab (loading) -> working + app=hunk; loaded -> idle + app=hunk.
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('2'))));
    assert_eq!(
        app.rex_status_seq().as_deref(),
        Some("\x1b]7501;state=working:app=hunk\x1b\\")
    );
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Diff,
        result: Ok(TabPayload::Diff {
            rendered: String::new(),
            files: vec![],
            parsed_files: vec![],
            head_sha: "abc".into(),
            threads: vec![],
        }),
    });
    assert_eq!(
        app.rex_status_seq().as_deref(),
        Some("\x1b]7501;state=idle:app=hunk\x1b\\")
    );

    // 2. Linear Issue -> app=task; Markdown -> app=bat.
    let lin = Target::parse("DEV-99", "acme");
    let (lin_app, _) = AppState::new(
        lin,
        Config::default(),
        vec![],
        100,
        30,
        CellMetrics::default(),
        0,
    );
    assert_eq!(
        lin_app.rex_status_seq().as_deref(),
        Some("\x1b]7501;state=working:app=task\x1b\\")
    );
    assert!(lin_app.terminal_title_seq().starts_with("\x1b]2;◈ DEV-99"));

    let md = Target::parse("/tmp/README.md", "");
    let (md_app, _) = AppState::new(
        md,
        Config::default(),
        vec![],
        100,
        30,
        CellMetrics::default(),
        0,
    );
    assert_eq!(
        md_app.rex_status_seq().as_deref(),
        Some("\x1b]7501;state=working:app=bat\x1b\\")
    );

    // 3. Fixed override and "off" disable modes.
    let mut fixed_cfg = Config::default();
    fixed_cfg.rex_icons.mode = "aside".into();
    let (fixed_app, _) = AppState::new(
        Target::parse("DEV-99", "acme"),
        fixed_cfg,
        vec![],
        100,
        30,
        CellMetrics::default(),
        0,
    );
    assert_eq!(
        fixed_app.rex_status_seq().as_deref(),
        Some("\x1b]7501;state=working:app=aside\x1b\\")
    );

    let mut off_cfg = Config::default();
    off_cfg.rex_icons.mode = "off".into();
    let (off_app, _) = AppState::new(
        Target::parse("DEV-99", "acme"),
        off_cfg,
        vec![],
        100,
        30,
        CellMetrics::default(),
        0,
    );
    assert_eq!(off_app.rex_status_seq(), None);
}

#[test]
fn mermaid_blocks_trigger_render_effect_and_reuse_kitty_image_pipeline() {
    let md_target = Target::parse("/tmp/diagram.md", "");
    let (mut app, _) = AppState::new(
        md_target,
        Config::default(),
        vec![],
        100,
        30,
        CellMetrics::default(),
        0,
    );
    let effects = app.handle(AppEvent::FetchCompleted {
        epoch: app.epoch,
        generation: app.tab_gen[Tab::Overview.index()],
        tab: Tab::Overview,
        result: Ok(TabPayload::Markdown(Box::new(crate::model::MarkdownDoc {
            title: "diagram.md".into(),
            subtitle: "/tmp/diagram.md".into(),
            url: "file:///tmp/diagram.md".into(),
            content: "# Architecture\n\n```mermaid\nflowchart LR\n  A --> B\n```\n".into(),
            base_dir: "/tmp".into(),
        }))),
    });

    let mermaid_eff = effects.iter().find_map(|e| match e {
        Effect::RenderMermaid { key, source } => Some((key.clone(), source.clone())),
        _ => None,
    });
    let (key, source) = mermaid_eff.expect("expected RenderMermaid effect");
    assert!(key.starts_with("mermaid://"));
    assert_eq!(source, "flowchart LR\n  A --> B");

    // Completing the render via ImageLoaded places the diagram in the rendered doc.
    let _ = app.handle(AppEvent::ImageLoaded {
        url: key.clone(),
        result: Ok(ImageDims {
            width: 800,
            height: 400,
        }),
    });
    let doc = app.ensure_rendered(Tab::Overview);
    assert_eq!(doc.placements.len(), 1);
    assert_eq!(doc.placements[0].url, key);

    // Pressing `i` toggles images off and falls back to displaying the raw Mermaid source.
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('i'))));
    let doc_off = app.ensure_rendered(Tab::Overview);
    assert!(doc_off.placements.is_empty());
    let plain_off: String = doc_off.lines.iter().map(|l| strip_ansi(l)).collect();
    assert!(plain_off.contains("flowchart LR"));
}

#[test]
fn footer_bar_advertises_open_web_and_help_for_every_supported_target() {
    let targets = [
        Target::parse("https://github.com/acme/repo/pull/7", ""),
        Target::parse("https://github.com/acme/repo/issues/7", ""),
        Target::parse("https://linear.app/acme/issue/DEV-42", "acme"),
        Target::parse("/tmp/README.md", ""),
    ];
    for t in targets {
        let (mut app, _) = AppState::new(
            t.clone(),
            Config::default(),
            vec![],
            120,
            30,
            CellMetrics::default(),
            0,
        );
        let frame = strip_ansi(&app.render_frame(|_| None));
        assert!(
            frame.contains(" ?  Help"),
            "missing `? Help` hint for {:?}",
            t.kind
        );
        assert!(
            frame.contains(" o  Web") || frame.contains(" o  Open"),
            "missing `o Web`/`o Open` hint for {:?}",
            t.kind
        );
    }
}

#[test]
fn pr_checks_arrival_updates_overview_card_and_tab_badge() {
    let pr_target = Target::parse("https://github.com/acme/repo/pull/42", "");
    let (mut app, _) = AppState::new(
        pr_target,
        Config::default(),
        vec![],
        120,
        30,
        CellMetrics::default(),
        0,
    );
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: app.epoch,
        generation: app.tab_gen[Tab::Overview.index()],
        tab: Tab::Overview,
        result: Ok(TabPayload::GitHub(Box::new(crate::model::GitHubItem {
            kind: TargetKind::GitHubPr,
            number: 42,
            title: "Ship outcome-first checks pill".into(),
            url: "https://github.com/acme/repo/pull/42".into(),
            state: "OPEN".into(),
            is_draft: false,
            author: "alice".into(),
            created_at: "2026-12-23T00:00:00Z".into(),
            review_decision: String::new(),
            base_ref: "main".into(),
            head_ref: "feat/checks".into(),
            additions: 10,
            deletions: 2,
            changed_files: 1,
            labels: Vec::new(),
            body: "Summary".into(),
            timeline: Vec::new(),
        }))),
    });

    // Background Checks prefetch completes with 1 failing check.
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: app.epoch,
        generation: app.tab_gen[Tab::Checks.index()],
        tab: Tab::Checks,
        result: Ok(TabPayload::Text(
            "✓  Verify  30s  https://example.com/1\nX  e2e  10s  https://example.com/2\n".into(),
        )),
    });

    let frame = strip_ansi(&app.render_frame(|_| None));
    assert!(frame.contains("✗ 1/2 checks failed"));
    assert!(frame.contains("e2e"));
    assert!(frame.contains("3 Checks ✗1"));
}

#[test]
fn diff_auto_folds_generated_files_and_supports_z_toggle_and_category_badges() {
    let raw_diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,3 @@
 pub fn core() {}
+pub fn added() {}
diff --git a/Cargo.lock b/Cargo.lock
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1,2 +1,3 @@
 version = 4
+name = \"noisy-dep\"
diff --git a/tests/e2e.rs b/tests/e2e.rs
--- a/tests/e2e.rs
+++ b/tests/e2e.rs
@@ -1,1 +1,2 @@
 #[test]
+fn it_works() {}
";
    let parsed_files = crate::diff::parse_unified_diff(raw_diff);
    let files: Vec<DiffFile> = parsed_files
        .iter()
        .map(|pf| DiffFile {
            path: pf.path.clone(),
            added: pf.added,
            removed: pf.removed,
            line: 0,
        })
        .collect();
    let pr_target = Target::parse("https://github.com/acme/repo/pull/9", "");
    let (mut app, _) = AppState::new(
        pr_target,
        Config::default(),
        vec![],
        120,
        40,
        CellMetrics::default(),
        0,
    );
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: app.epoch,
        generation: app.tab_gen[Tab::Diff.index()],
        tab: Tab::Diff,
        result: Ok(TabPayload::Diff {
            rendered: raw_diff.into(),
            files,
            parsed_files,
            head_sha: "abc123".into(),
            threads: Vec::new(),
        }),
    });
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('2'))));

    // 1. Cargo.lock is auto-folded while src/lib.rs stays expanded.
    let rd = app.ensure_rendered_diff().clone();
    assert_eq!(rd.folded_files, 1);
    let plain_folded: String = rd
        .lines
        .iter()
        .map(|l| strip_ansi(l))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plain_folded.contains("pub fn added()"));
    assert!(plain_folded.contains("Cargo.lock"));
    assert!(plain_folded.contains("folded"));
    assert!(!plain_folded.contains("noisy-dep"));

    // 2. Moving cursor to Cargo.lock header and pressing `z` expands it.
    let lock_row = *rd.file_lines.get("Cargo.lock").expect("Cargo.lock row");
    app.move_diff_cursor_to(lock_row);
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('z'))));
    let rd_exp = app.ensure_rendered_diff().clone();
    assert_eq!(rd_exp.folded_files, 0);
    let plain_exp: String = rd_exp
        .lines
        .iter()
        .map(|l| strip_ansi(l))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plain_exp.contains("noisy-dep"));

    // 3. `f` Changed Files modal displays [gen] and [test] category badges.
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('f'))));
    let modal_frame = strip_ansi(&app.render_frame(|_| None));
    assert!(modal_frame.contains("[gen]"));
    assert!(modal_frame.contains("[test]"));
}

#[test]
fn pressing_a_in_diff_or_review_modal_emits_send_to_agent_effect() {
    let raw_diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,2 +10,3 @@
 fn old() {}
+fn new_buggy() {}
";
    let parsed_files = crate::diff::parse_unified_diff(raw_diff);
    let files: Vec<DiffFile> = parsed_files
        .iter()
        .map(|pf| DiffFile {
            path: pf.path.clone(),
            added: pf.added,
            removed: pf.removed,
            line: 0,
        })
        .collect();
    let pr_target = Target::parse("https://github.com/acme/repo/pull/15", "");
    let (mut app, _) = AppState::new(
        pr_target,
        Config::default(),
        vec![],
        120,
        40,
        CellMetrics::default(),
        0,
    );
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: app.epoch,
        generation: app.tab_gen[Tab::Diff.index()],
        tab: Tab::Diff,
        result: Ok(TabPayload::Diff {
            rendered: raw_diff.into(),
            files,
            parsed_files,
            head_sha: "deadbeef".into(),
            threads: Vec::new(),
        }),
    });
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('2'))));

    // Move cursor to the added code line and press `a`.
    let code_row = app
        .ensure_rendered_diff()
        .row_meta
        .iter()
        .position(|m| matches!(m, DiffRowMeta::CodeLine { line: 11, .. }))
        .expect("added code row");
    app.move_diff_cursor_to(code_row);

    let effs = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('a'))));
    let prompt = effs.iter().find_map(|e| match e {
        Effect::SendToAgent { prompt } => Some(prompt.clone()),
        _ => None,
    });
    let prompt = prompt.expect("expected SendToAgent effect");
    assert!(prompt.contains("src/lib.rs:L11"));
    assert!(prompt.contains("new_buggy"));
}

#[test]
fn reconciles_pr_target_to_issue_and_cancels_secondary_tabs() {
    let pr_target = Target::parse("https://github.com/acme/repo/pull/6", "");
    let (mut app, init_effs) = AppState::new(
        pr_target,
        Config::default(),
        vec![],
        120,
        30,
        CellMetrics::default(),
        0,
    );
    assert!(init_effs.iter().any(|e| matches!(
        e,
        Effect::FetchTab {
            tab: Tab::Diff,
            generation: 1,
            ..
        }
    )));

    // Speculative Diff fails before Overview finishes, and user switches to Diff / opens Review.
    let _ = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Diff,
        result: Err("gh pr diff failed".into()),
    });
    assert_eq!(app.status_msg, "Load error");
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('2'))));
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('R'))));
    assert_eq!(app.active_tab, Tab::Diff);
    assert!(matches!(app.overlay, Some(Overlay::Review { .. })));

    // Overview resolves #6 as an Issue rather than a PR.
    let issue_item = crate::model::GitHubItem {
        kind: TargetKind::GitHubIssue,
        number: 6,
        title: "Real issue title".into(),
        url: "https://github.com/acme/repo/issues/6".into(),
        state: "OPEN".into(),
        is_draft: false,
        author: "alice".into(),
        created_at: "2026-06-15T00:00:00Z".into(),
        review_decision: String::new(),
        base_ref: String::new(),
        head_ref: String::new(),
        additions: 0,
        deletions: 0,
        changed_files: 0,
        labels: Vec::new(),
        body: "Issue body".into(),
        timeline: Vec::new(),
    };
    let effs = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Overview,
        result: Ok(TabPayload::GitHub(Box::new(issue_item))),
    });

    assert_eq!(app.target.kind, TargetKind::GitHubIssue);
    assert_eq!(app.target.url, "https://github.com/acme/repo/issues/6");
    assert_eq!(app.target.title, "Issue #6 · acme/repo");
    assert_eq!(app.active_tab, Tab::Overview);
    assert!(app.overlay.is_none());
    assert!(app.status_msg.is_empty());
    assert!(app.cache[Tab::Diff.index()].is_none());
    assert!(app.cache[Tab::Checks.index()].is_none());
    assert_eq!(app.loading, [false, false, false]);

    // Persisted history replaces the speculative pull/6 entry with issues/6.
    let history = effs
        .iter()
        .find_map(|e| match e {
            Effect::PersistHistory(h) => Some(h),
            _ => None,
        })
        .expect("expected updated PersistHistory effect");
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].canonical, "ghi:acme/repo#6");
    assert_eq!(history[0].raw, "https://github.com/acme/repo/issues/6");
    assert_eq!(history[0].tab, Tab::Overview);

    // Late secondary completions from generation 1 are ignored for both Diff and Checks.
    for secondary in [Tab::Diff, Tab::Checks] {
        assert!(app.tab_gen[secondary.index()] > 1);
        let _ = app.handle(AppEvent::FetchCompleted {
            epoch: 1,
            generation: 1,
            tab: secondary,
            result: Ok(TabPayload::Text("stale secondary payload".into())),
        });
        assert!(app.cache[secondary.index()].is_none());
    }

    // Pressing `2` no longer switches to PR Diff, and frame omits PR-only tabs.
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('2'))));
    assert_eq!(app.active_tab, Tab::Overview);
    let plain = strip_ansi(&app.render_frame(|_| None));
    assert!(plain.contains("Issue #6"));
    assert!(!plain.contains("2 Diff"));
}

#[test]
fn reconciles_issue_target_to_pr_and_prefetches_diff_and_checks() {
    let issue_target = Target::parse("https://github.com/acme/repo/issues/7", "");
    let (mut app, init_effs) = AppState::new(
        issue_target,
        Config::default(),
        vec![],
        120,
        30,
        CellMetrics::default(),
        0,
    );
    assert!(!init_effs.iter().any(|e| matches!(
        e,
        Effect::FetchTab {
            tab: Tab::Diff | Tab::Checks,
            ..
        }
    )));

    // Overview resolves #7 as a PR rather than an Issue.
    let pr_item = crate::model::GitHubItem {
        kind: TargetKind::GitHubPr,
        number: 7,
        title: "Real PR title".into(),
        url: "https://github.com/acme/repo/pull/7".into(),
        state: "OPEN".into(),
        is_draft: false,
        author: "bob".into(),
        created_at: "2026-06-15T00:00:00Z".into(),
        review_decision: String::new(),
        base_ref: "main".into(),
        head_ref: "feat/fix".into(),
        additions: 12,
        deletions: 3,
        changed_files: 1,
        labels: Vec::new(),
        body: "PR body".into(),
        timeline: Vec::new(),
    };
    let effs = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Overview,
        result: Ok(TabPayload::GitHub(Box::new(pr_item))),
    });

    assert_eq!(app.target.kind, TargetKind::GitHubPr);
    assert_eq!(app.target.url, "https://github.com/acme/repo/pull/7");
    assert_eq!(app.target.title, "PR #7 · acme/repo");
    assert!(app.loading[Tab::Diff.index()]);
    assert!(app.loading[Tab::Checks.index()]);

    // Secondary PR tabs are fetched against the reconciled PR URL.
    for tab in [Tab::Diff, Tab::Checks] {
        assert!(
            effs.iter().any(|e| matches!(
                e,
                Effect::FetchTab {
                    epoch: 1,
                    tab: t,
                    target,
                    ..
                } if *t == tab
                    && target.kind == TargetKind::GitHubPr
                    && target.url == "https://github.com/acme/repo/pull/7"
            )),
            "expected FetchTab for {tab:?}, got: {effs:?}"
        );
    }

    // Persisted history replaces the speculative issues/7 entry with pull/7.
    let history = effs
        .iter()
        .find_map(|e| match e {
            Effect::PersistHistory(h) => Some(h),
            _ => None,
        })
        .expect("expected updated PersistHistory effect");
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].canonical, "pr:acme/repo#7");
    assert_eq!(history[0].raw, "https://github.com/acme/repo/pull/7");
}

#[test]
fn reconciliation_deduplicates_prior_history_preserves_help_and_uses_canonical_url() {
    // Reopening `sukima 6` when `issues/6` is already at the top of prior history:
    // speculative `pull/6` did not match `ghi:acme/repo#6` in `AppState::new`, so
    // reconciliation must drop the duplicate in-memory history frame while keeping Help open.
    let prior = vec![
        PersistedHistoryEntry {
            raw: "https://github.com/acme/repo/pull/1".into(),
            canonical: "pr:acme/repo#1".into(),
            ws: String::new(),
            tab: Tab::Overview,
        },
        PersistedHistoryEntry {
            raw: "https://github.com/acme/repo/issues/6".into(),
            canonical: "ghi:acme/repo#6".into(),
            ws: String::new(),
            tab: Tab::Overview,
        },
    ];
    let speculative = Target::parse("https://github.com/acme/repo/pull/6", "");
    let (mut app, _) = AppState::new(
        speculative,
        Config::default(),
        prior,
        120,
        30,
        CellMetrics::default(),
        0,
    );
    assert_eq!(app.history_len(), 2);

    // Open Help overlay (`?`) while Overview is still loading.
    let _ = app.handle(AppEvent::Input(InputEvent::Key(KeyEvent::Char('?'))));
    assert!(matches!(app.overlay, Some(Overlay::Help { .. })));

    // Overview resolves #6 as an Issue (and even handles canonical URLs from transferred/renamed repos).
    let issue_item = crate::model::GitHubItem {
        kind: TargetKind::GitHubIssue,
        number: 6,
        title: "Existing issue".into(),
        url: "https://github.com/acme/repo/issues/6".into(),
        state: "OPEN".into(),
        is_draft: false,
        author: "alice".into(),
        created_at: "2026-06-15T00:00:00Z".into(),
        review_decision: String::new(),
        base_ref: String::new(),
        head_ref: String::new(),
        additions: 0,
        deletions: 0,
        changed_files: 0,
        labels: Vec::new(),
        body: "Body".into(),
        timeline: Vec::new(),
    };
    let effs = app.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Overview,
        result: Ok(TabPayload::GitHub(Box::new(issue_item))),
    });

    // Duplicate `ghi:acme/repo#6` frame was popped, leaving only `pr:acme/repo#1`.
    assert_eq!(app.history_len(), 1);
    assert!(matches!(app.overlay, Some(Overlay::Help { .. })));
    let history = effs
        .iter()
        .find_map(|e| match e {
            Effect::PersistHistory(h) => Some(h),
            _ => None,
        })
        .expect("expected PersistHistory effect");
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].canonical, "pr:acme/repo#1");
    assert_eq!(history[1].canonical, "ghi:acme/repo#6");

    // Empty/unparseable URL from payload does not clobber target.
    let speculative2 = Target::parse("https://github.com/acme/repo/pull/8", "");
    let (mut app2, _) = AppState::new(
        speculative2,
        Config::default(),
        vec![],
        120,
        30,
        CellMetrics::default(),
        0,
    );
    let empty_url_issue = crate::model::GitHubItem {
        kind: TargetKind::GitHubIssue,
        number: 8,
        title: "Missing URL".into(),
        url: String::new(),
        state: "OPEN".into(),
        is_draft: false,
        author: "alice".into(),
        created_at: "2026-06-15T00:00:00Z".into(),
        review_decision: String::new(),
        base_ref: String::new(),
        head_ref: String::new(),
        additions: 0,
        deletions: 0,
        changed_files: 0,
        labels: Vec::new(),
        body: String::new(),
        timeline: Vec::new(),
    };
    let _ = app2.handle(AppEvent::FetchCompleted {
        epoch: 1,
        generation: 1,
        tab: Tab::Overview,
        result: Ok(TabPayload::GitHub(Box::new(empty_url_issue))),
    });
    assert_eq!(app2.target.kind, TargetKind::GitHubPr);
}
