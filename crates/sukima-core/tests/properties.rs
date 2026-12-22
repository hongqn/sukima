//! Property-based tests for `sukima-core` invariants.

use proptest::prelude::*;
use sukima_core::ansi::{
    fit_ansi, has_unclosed_osc8, highlight_ansi_line, osc8, slice_plain_cols, strip_ansi,
    styled_width, visible_width, wrap_ansi_line,
};
use sukima_core::app::remap_scroll_on_resize;
use sukima_core::config::Config;
use sukima_core::diff::{
    DiffSide, PendingReview, clamp_cursor_and_scroll, normalize_line_endpoints, parse_unified_diff,
    render_diff_doc,
};
use sukima_core::input::InputParser;
use sukima_core::kitty::{CellMetrics, ImageDims, calc_cell_box, encode_transmit_chunks};
use sukima_core::markdown::{
    ImageSlot, MarkdownOpts, compute_table_col_widths_into, render_markdown,
};
use sukima_core::model::LinearComment;
use sukima_core::pane::{BlockInfo, WindowView, plan_open};
use sukima_core::render::order_threaded_comments;
use sukima_core::secret::AuthToken;
use sukima_core::target::{
    Target, extract_targets, parse_github_remote_url, should_attach_linear_token,
};

proptest! {
    /// Oracle cross-check: whenever `should_attach_linear_token` returns true,
    /// the WHATWG `url::Url` parser MUST agree that scheme == "https",
    /// username/password are empty, and host == "linear.app" or ends with ".linear.app".
    #[test]
    fn linear_token_policy_agrees_with_whatwg_url_oracle(
        scheme in prop_oneof![Just("https"), Just("http"), Just("HTTPS"), Just("ftp")],
        prefix in "[a-zA-Z0-9.@:\\\\/-]{0,20}",
        host in prop_oneof![
            Just("linear.app"),
            Just("uploads.linear.app"),
            Just("evillinear.app"),
            Just("linear.app.evil.com"),
            Just("evil.com"),
        ],
        tail in "[a-zA-Z0-9/?#._@:-]{0,20}",
    ) {
        let candidate = format!("{scheme}://{prefix}{host}{tail}");
        if should_attach_linear_token(&candidate) {
            let parsed = url::Url::parse(&candidate).expect("allowed URL must parse as valid URL");
            prop_assert_eq!(parsed.scheme(), "https");
            prop_assert!(parsed.username().is_empty());
            prop_assert!(parsed.password().is_none());
            let h = parsed.host_str().expect("allowed URL must have host");
            prop_assert!(h == "linear.app" || h.ends_with(".linear.app"));
        }
    }

    /// `AuthToken` debug representation never leaks the inner token.
    #[test]
    fn auth_token_debug_never_leaks(raw in "[A-Za-z0-9_]{8,40}") {
        let tok = AuthToken::new(&raw).unwrap();
        let dbg = format!("{tok:?}");
        prop_assert!(!dbg.contains(&raw));
    }

    /// Wrapping styled lines preserves plain-text content (modulo tab expansion & CR)
    /// and never leaks an unclosed OSC 8 link onto any output line.
    #[test]
    fn wrap_preserves_plain_text_and_closes_osc8(
        before in "[a-zA-Z0-9 ]{0,20}",
        label in "[a-zA-Z0-9_-]{1,30}",
        after in "[a-zA-Z0-9 ]{0,20}",
        width in 8usize..40,
    ) {
        let link = osc8("https://github.com/acme/repo/pull/1", &label, None);
        let line = format!("{before}{link}{after}");
        let wrapped = wrap_ansi_line(&line, width);
        prop_assert!(!wrapped.is_empty());
        for wl in &wrapped {
            prop_assert!(!has_unclosed_osc8(wl));
            prop_assert!(styled_width(wl) <= width);
        }
        let plain_out: String = wrapped.iter().map(|l| strip_ansi(l)).collect();
        prop_assert_eq!(plain_out, format!("{before}{label}{after}"));
    }

    /// Highlighting search matches never alters plain-text characters or corrupts OSC 8.
    #[test]
    fn highlight_preserves_plain_text(
        text in "[a-zA-Z0-9 _-]{0,40}",
        query in "[a-zA-Z0-9]{0,8}",
    ) {
        let styled = osc8("https://linear.app/acme/issue/DEV-1", &text, None);
        let hl = highlight_ansi_line(&styled, &query);
        prop_assert_eq!(strip_ansi(&hl), text);
        prop_assert!(!has_unclosed_osc8(&hl));
    }

    /// `InputParser` never panics on arbitrary byte streams and keeps its buffer bounded.
    #[test]
    fn input_parser_never_panics_and_stays_bounded(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
        let mut parser = InputParser::new();
        let _ = parser.feed(&bytes);
        prop_assert!(parser.buffered_len() <= sukima_core::input::MAX_INPUT_BUF);
    }

    /// Feeding valid key/mouse sequences byte-by-byte produces the same non-wheel events
    /// as feeding all bytes at once.
    #[test]
    fn input_parser_chunk_invariance_on_valid_keys(
        tokens in prop::collection::vec(
            prop_oneof![
                Just(b"j".to_vec()),
                Just(b"k".to_vec()),
                Just(b"\x1b[A".to_vec()),
                Just(b"\x1b[B".to_vec()),
                Just(b"\x1b[5~".to_vec()),
                Just(b"\x1b[6~".to_vec()),
                Just("\u{9699}".as_bytes().to_vec()), // 隙
            ],
            0..30,
        )
    ) {
        let stream: Vec<u8> = tokens.into_iter().flatten().collect();
        let mut whole = InputParser::new();
        let ev_whole = whole.feed(&stream);

        let mut split = InputParser::new();
        let mut ev_split = Vec::new();
        for b in &stream {
            ev_split.extend(split.feed(&[*b]));
        }
        prop_assert_eq!(ev_whole, ev_split);
    }

    /// Kitty `calc_cell_box` never overflows and always fits inside `(max_cols, max_rows)`.
    #[test]
    fn kitty_cell_box_bounds(
        w in 0u32..100_000,
        h in 0u32..100_000,
        px_w in 0u16..100,
        px_h in 0u16..100,
        max_cols in 1u16..400,
        max_rows in 1u16..100,
    ) {
        let (c, r) = calc_cell_box(
            ImageDims { width: w, height: h },
            CellMetrics { px_w, px_h },
            max_cols,
            max_rows,
        );
        prop_assert!(c >= 1 && c <= max_cols);
        prop_assert!(r >= 1 && r <= max_rows);
    }

    /// Kitty chunk encoding round-trips exact payload with valid termination.
    #[test]
    fn kitty_chunk_roundtrip(payload in "[A-Za-z0-9+/=]{1,200}", chunk_size in 1usize..64) {
        let encoded = encode_transmit_chunks(1, &payload, chunk_size);
        let mut rebuilt = String::new();
        for part in encoded.split("\x1b\\").filter(|p| !p.is_empty()) {
            let (_, body) = part.split_once(';').expect("chunk must contain ;");
            rebuilt.push_str(body);
        }
        prop_assert_eq!(rebuilt, payload);
    }

    /// `order_threaded_comments` visits every comment exactly once even on arbitrary cyclic parent graphs.
    #[test]
    fn threaded_comments_bijection_on_random_graphs(
        parents in prop::collection::vec(0usize..8, 1..8)
    ) {
        let n = parents.len();
        let comments: Vec<LinearComment> = (0..n)
            .map(|i| LinearComment {
                id: format!("c{i}"),
                parent_id: if parents[i] < n {
                    Some(format!("c{}", parents[i]))
                } else {
                    None
                },
                author: "u".into(),
                created_at: format!("2026-01-{:02}T00:00:00Z", i + 1),
                body: String::new(),
            })
            .collect();
        let ordered = order_threaded_comments(&comments);
        prop_assert_eq!(ordered.len(), n);
        let mut seen = vec![false; n];
        for (idx, depth) in ordered {
            prop_assert!(depth <= 2);
            prop_assert!(!seen[idx]);
            seen[idx] = true;
        }
        prop_assert!(seen.into_iter().all(|v| v));
    }

    /// `pane::plan_open` never closes all blocks and never uses a closed block as anchor.
    #[test]
    fn pane_plan_safety_properties(
        is_viewer in prop::collection::vec(any::<bool>(), 1..10),
        focus_idx in 0usize..12,
        req_idx in 0usize..12,
    ) {
        let n = is_viewer.len();
        let blocks: Vec<BlockInfo> = is_viewer
            .iter()
            .enumerate()
            .map(|(i, &v)| BlockInfo {
                block_id: format!("b{i}"),
                label: if v { "sukima".into() } else { "shell".into() },
            })
            .collect();
        let view = WindowView {
            focused_block_id: (focus_idx < n).then(|| format!("b{focus_idx}")),
            blocks,
        };
        let req = (req_idx < n).then(|| format!("b{req_idx}"));
        let plan = plan_open(&view, "sukima", req.as_deref());

        prop_assert!(plan.close_blocks.len() < n);
        for cid in &plan.close_blocks {
            let b = view.blocks.iter().find(|b| &b.block_id == cid).unwrap();
            prop_assert_eq!(&b.label, "sukima");
        }
        let anchor = plan.anchor.as_ref().expect("non-empty window must have anchor");
        prop_assert!(!plan.close_blocks.contains(anchor));
    }

    /// `Target::parse` canonicalization is idempotent on GitHub PR URLs.
    #[test]
    fn github_pr_canonicalization_is_idempotent(
        owner in "[a-zA-Z0-9_-]{1,12}",
        repo in "[a-zA-Z0-9_-]{1,12}",
        num in 1u64..100_000,
    ) {
        let url = format!("https://github.com/{owner}/{repo}/pull/{num}/files#diff");
        let t1 = Target::parse(&url, "");
        let t2 = Target::parse(&t1.url, "");
        prop_assert_eq!(t1.canonical_id(), t2.canonical_id());
        prop_assert_eq!(t1.url, t2.url);
    }

    /// Ignored prefixes are never extracted as bare Linear IDs.
    #[test]
    fn ignored_prefixes_never_extracted(num in 1u32..9999) {
        let ignored = Config::default().ignored_prefixes();
        let text = format!("Error HTTP-{num} UTF-{num} SHA-{num} CVE-{num}");
        prop_assert!(extract_targets(&text, &ignored).is_empty());
    }

    /// `Target::resolve_jump` never panics on arbitrary Unicode input and always returns
    /// a supported target when `Some`.
    #[test]
    fn resolve_jump_always_produces_supported_target(raw in "\\PC{0,80}") {
        let cur_lin = Target::parse("https://linear.app/acme/issue/DEV-10", "");
        if let Some(t) = Target::resolve_jump(&raw, &cur_lin) {
            prop_assert!(t.is_supported());
        }
        let cur_pr = Target::parse("https://github.com/acme/api/pull/10", "acme");
        if let Some(t) = Target::resolve_jump(&raw, &cur_pr) {
            prop_assert!(t.is_supported());
        }
    }

    /// `parse_github_remote_url` round-trips valid SSH/HTTPS GitHub remotes and rejects lookalikes.
    #[test]
    fn github_remote_parser_roundtrips_and_rejects_lookalikes(
        owner in "[a-zA-Z0-9][a-zA-Z0-9_-]{0,12}",
        repo in "[a-zA-Z0-9][a-zA-Z0-9_-]{0,12}",
    ) {
        let ssh = format!("git@github.com:{owner}/{repo}.git");
        let https = format!("https://github.com/{owner}/{repo}.git");
        let ssh_url = format!("ssh://git@github.com/{owner}/{repo}.git");
        prop_assert_eq!(parse_github_remote_url(&ssh), Some((owner.clone(), repo.clone())));
        prop_assert_eq!(parse_github_remote_url(&https), Some((owner.clone(), repo.clone())));
        prop_assert_eq!(parse_github_remote_url(&ssh_url), Some((owner.clone(), repo.clone())));
        prop_assert_eq!(
            parse_github_remote_url(&format!("https://evilgithub.com/{owner}/{repo}.git")),
            None
        );
    }

    /// `slice_plain_cols` always produces an exact-width slice even across CJK wide characters.
    #[test]
    fn slice_plain_cols_has_exact_display_width(
        text in "[a-zA-Z0-9 隙間日本語]{0,30}",
        start in 0usize..25,
        width in 0usize..30,
    ) {
        let sliced = slice_plain_cols(&text, start, width);
        prop_assert_eq!(visible_width(&sliced), width);
    }

    /// `fit_ansi` always produces an exact display width even with embedded SGR escapes & CJK.
    #[test]
    fn fit_ansi_always_matches_target_width(
        a in "[a-zA-Z0-9 隙間]{0,15}",
        b in "[a-zA-Z0-9 日本語]{0,15}",
        width in 0usize..35,
    ) {
        let styled = format!("\x1b[1m\x1b[38;2;136;192;208m{a}\x1b[0m{b}");
        let fitted = fit_ansi(&styled, width, "\x1b[48;2;30;36;48m");
        prop_assert_eq!(styled_width(&fitted), width);
    }

    /// `parse_unified_diff` + `render_diff_doc` never panic on arbitrary fuzz strings and
    /// preserve exact `lines.len() == row_meta.len()` alignment.
    #[test]
    fn diff_parse_and_render_never_panic_and_align_metadata(
        raw in "(\n|diff --git a/x b/x|@@ -1,2 +1,2 @@|\\+foo|-bar| ctx|\\PC){0,40}",
        width in 30usize..120,
    ) {
        let files = parse_unified_diff(&raw);
        let rendered = render_diff_doc(&files, &[], &PendingReview::default(), width, true, 0);
        prop_assert_eq!(rendered.lines.len(), rendered.row_meta.len());
    }

    /// `normalize_line_endpoints` always guarantees `end_line >= 1` and `start_line < end_line`.
    #[test]
    fn diff_line_endpoints_always_strictly_ordered(
        s1_left in any::<bool>(),
        l1 in any::<u32>(),
        s2_left in any::<bool>(),
        l2 in any::<u32>(),
    ) {
        let s1 = if s1_left { DiffSide::Left } else { DiffSide::Right };
        let s2 = if s2_left { DiffSide::Left } else { DiffSide::Right };
        let (start_side, start_line, _end_side, end_line) = normalize_line_endpoints(s1, l1, s2, l2);
        prop_assert!(end_line >= 1);
        match (start_side, start_line) {
            (Some(_), Some(sl)) => {
                prop_assert!(sl >= 1);
                prop_assert!(sl < end_line);
            }
            (None, None) => {}
            _ => prop_assert!(false, "start_side and start_line must match"),
        }
    }

    /// `clamp_cursor_and_scroll` always keeps cursor within bounds and visible in viewport.
    #[test]
    fn diff_cursor_and_scroll_always_visible(
        cursor in 0usize..500,
        scroll in 0usize..500,
        total in 0usize..300,
        rows in 0usize..80,
    ) {
        let (c, top) = clamp_cursor_and_scroll(cursor, scroll, total, rows);
        if total == 0 {
            prop_assert_eq!((c, top), (0, 0));
        } else {
            let eff_rows = rows.max(1);
            prop_assert!(c < total);
            prop_assert!(c >= top);
            prop_assert!(c < top + eff_rows);
        }
    }

    /// Markdown reflow (headings, paragraphs, tables, code blocks) never overflows terminal width.
    #[test]
    fn markdown_reflow_respects_arbitrary_terminal_width(width in 30usize..140) {
        let md = "# Long Heading With Many Words And 隙間 CJK Characters\n\n\
                  ## Secondary Heading For Narrow Width Stress Test\n\n\
                  A paragraph with **bold**, `inline_code`, and https://github.com/acme/api/pull/42.\n\n\
                  | Column One | Column Two | Column Three | Column Four |\n\
                  | --- | --- | --- | --- |\n\
                  | alpha_value | beta_value | gamma_value | delta_value |\n";
        let rendered = render_markdown(
            md,
            MarkdownOpts {
                width,
                linear_workspace: "acme",
                indent: "",
                ignored_prefixes: &Config::default().ignored_prefixes(),
                show_images: false,
                cell: CellMetrics::default(),
                image_base_dir: None,
                max_diagram_rows: 36,
                mermaid_cache_dir: None,
            },
            |_| ImageSlot::Failed,
        );
        for ln in &rendered.lines {
            prop_assert!(
                styled_width(ln) <= width,
                "width={width}, actual={}, line={:?}",
                styled_width(ln),
                strip_ansi(ln)
            );
        }
    }

    /// Table column width allocator always fits terminal width when `width >= n * 5 + 1`.
    #[test]
    fn table_col_width_allocator_fits_and_never_panics(
        nat in prop::collection::vec(0usize..2000, 1..=8),
        width in 0usize..300,
    ) {
        let mut out = vec![0usize; nat.len()];
        let got = compute_table_col_widths_into(&nat, width, &mut out);
        prop_assert_eq!(got, nat.len());
        let sum: usize = out.iter().sum();
        for &w in &out {
            prop_assert!(w >= 2);
        }
        if width > nat.len() * 5 {
            prop_assert!(sum + nat.len() * 3 < width);
        }
    }

    /// `remap_scroll_on_resize` is bounded and monotonic across arbitrary `usize` values.
    #[test]
    fn scroll_remap_on_resize_is_bounded_and_monotonic(
        a in any::<usize>(),
        b in any::<usize>(),
        old_len in any::<usize>(),
        new_len in any::<usize>(),
        body_rows in 0usize..200,
    ) {
        let (s1, s2) = (a.min(b), a.max(b));
        let r1 = remap_scroll_on_resize(s1, old_len, new_len, body_rows);
        let r2 = remap_scroll_on_resize(s2, old_len, new_len, body_rows);
        let max_top = new_len.saturating_sub(body_rows.max(1));
        prop_assert!(r1 <= max_top);
        prop_assert!(r2 <= max_top);
        prop_assert!(r1 <= r2);
    }
}
