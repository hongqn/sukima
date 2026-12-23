//! Floating modal compositor and overlay renderers (Quick Jump, Search, Links, Files, Review, Help).

use super::GotoCandidate;
use crate::ansi::{
    BOLD, C_BORDER, C_CYAN, C_GREEN, C_H3, C_MUTED, C_PURPLE, C_RED, C_YELLOW, DIM, RST, bg_rgb,
    fg_rgb, fit_ansi, pill, slice_plain_cols, strip_ansi, styled_width, wrap_ansi_line,
};
use crate::diff::{PendingCommentTarget, PendingReview, ReviewVerdict, classify_diff_file};
use crate::model::{DiffFile, LinkedItem};
use crate::target::{Target, TargetKind};
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
enum ModalAlign {
    Center,
    TopThird,
}

struct ModalSpec<'a> {
    title: &'a str,
    title_right: &'a str,
    footer_left: &'a str,
    footer_right: &'a str,
    border_rgb: (u8, u8, u8),
    max_w: usize,
    min_w: usize,
    align: ModalAlign,
}

/// Unified floating rounded-box modal compositor with soft 1-cell drop shadow over
/// the dimmed underlying document lines. Every row is strictly fitted to `inner_w`
/// via `fit_ansi` so box borders never overflow or misalign even on narrow panes or CJK text.
fn composite_floating_modal(
    bg_lines: &[String],
    bg_top: usize,
    cols: usize,
    body_rows: usize,
    spec: &ModalSpec<'_>,
    content: &[(String, bool)],
    scroll_top: usize,
) -> Vec<String> {
    let modal_bg = bg_rgb(30, 36, 48);
    let sel_bg = bg_rgb(56, 70, 96);
    let shadow_bg = bg_rgb(13, 16, 22);
    let (br, bg, bb) = spec.border_rgb;
    let border_fg = fg_rgb(br, bg, bb);
    let title_fg = fg_rgb(245, 247, 250);
    let dim_bg_fg = fg_rgb(76, 86, 106);

    let box_w = cols
        .saturating_sub(6)
        .clamp(spec.min_w.min(cols), spec.max_w.min(cols));
    let inner_w = box_w.saturating_sub(4).max(10);

    let max_box_h = body_rows.saturating_sub(2).max(4.min(body_rows));
    let box_h = (content.len() + 2).min(max_box_h).max(4.min(body_rows));

    let box_x = cols.saturating_sub(box_w) / 2;
    let box_y = match spec.align {
        ModalAlign::Center => body_rows.saturating_sub(box_h) / 2,
        ModalAlign::TopThird => (body_rows.saturating_sub(box_h) / 4).min(3),
    };

    // Top border: `╭─ Title ────────────── Right ─╮`
    let title_w = styled_width(spec.title);
    let tr_w = styled_width(spec.title_right);
    let top_border = if !spec.title_right.is_empty() && box_w >= 5 + title_w + tr_w {
        let mid = box_w - 4 - title_w - tr_w;
        format!(
            "{modal_bg}{border_fg}╭─{BOLD}{title_fg}{}{RST}{modal_bg}{border_fg}{}{}{modal_bg}{border_fg}─╮{RST}",
            spec.title,
            "─".repeat(mid),
            spec.title_right
        )
    } else if box_w >= 4 + title_w {
        let fill = box_w - 3 - title_w;
        format!(
            "{modal_bg}{border_fg}╭─{BOLD}{title_fg}{}{RST}{modal_bg}{border_fg}{}╮{RST}",
            spec.title,
            "─".repeat(fill)
        )
    } else {
        format!(
            "{modal_bg}{border_fg}╭{}╮{RST}",
            "─".repeat(box_w.saturating_sub(2))
        )
    };

    // Bottom border: `╰─ Hints ─────────────── 1/5 ─╯`
    let fl_w = styled_width(spec.footer_left);
    let fr_w = styled_width(spec.footer_right);
    let bot_border = if !spec.footer_right.is_empty() && box_w >= 5 + fl_w + fr_w {
        let mid = box_w - 4 - fl_w - fr_w;
        format!(
            "{modal_bg}{border_fg}╰─{C_MUTED}{}{RST}{modal_bg}{border_fg}{}{C_CYAN}{}{RST}{modal_bg}{border_fg}─╯{RST}",
            spec.footer_left,
            "─".repeat(mid),
            spec.footer_right
        )
    } else if !spec.footer_left.is_empty() && box_w >= 5 + fl_w {
        let mid = box_w - 4 - fl_w;
        format!(
            "{modal_bg}{border_fg}╰─{C_MUTED}{}{RST}{modal_bg}{border_fg}{}─╯{RST}",
            spec.footer_left,
            "─".repeat(mid)
        )
    } else {
        format!(
            "{modal_bg}{border_fg}╰{}╯{RST}",
            "─".repeat(box_w.saturating_sub(2))
        )
    };

    let mut out = Vec::with_capacity(body_rows);
    for row in 0..body_rows {
        let bg_plain = bg_lines
            .get(bg_top + row)
            .map(|l| strip_ansi(l))
            .unwrap_or_default();

        if row >= box_y && row < box_y + box_h {
            let local_r = row - box_y;
            let modal_row = if local_r == 0 {
                top_border.clone()
            } else if local_r + 1 == box_h {
                bot_border.clone()
            } else {
                let (line, is_sel) = content
                    .get(scroll_top + local_r - 1)
                    .map(|(s, b)| (s.as_str(), *b))
                    .unwrap_or(("", false));
                let fill_bg = if is_sel { &sel_bg } else { &modal_bg };
                let fitted = fit_ansi(line, inner_w, fill_bg);
                format!("{modal_bg}{border_fg}│ {RST}{fill_bg}{fitted}{modal_bg}{border_fg} │{RST}")
            };

            let left_bg = slice_plain_cols(&bg_plain, 0, box_x);
            let has_r_shadow = local_r > 0 && box_x + box_w < cols;
            let r_start = box_x + box_w + usize::from(has_r_shadow);
            let right_bg = slice_plain_cols(&bg_plain, r_start, cols.saturating_sub(r_start));
            let r_shadow = if has_r_shadow {
                format!("{shadow_bg} {RST}")
            } else {
                String::new()
            };

            out.push(format!(
                "{DIM}{dim_bg_fg}{left_bg}{RST}{modal_row}{r_shadow}{DIM}{dim_bg_fg}{right_bg}{RST}"
            ));
        } else if row == box_y + box_h && box_x + 1 < cols {
            let sh_x = box_x + 1;
            let sh_w = box_w.min(cols.saturating_sub(sh_x));
            let left_bg = slice_plain_cols(&bg_plain, 0, sh_x);
            let r_start = sh_x + sh_w;
            let right_bg = slice_plain_cols(&bg_plain, r_start, cols.saturating_sub(r_start));
            out.push(format!(
                "{DIM}{dim_bg_fg}{left_bg}{RST}{shadow_bg}{}{RST}{DIM}{dim_bg_fg}{right_bg}{RST}",
                " ".repeat(sh_w)
            ));
        } else {
            let full_bg = slice_plain_cols(&bg_plain, 0, cols);
            out.push(format!("{DIM}{dim_bg_fg}{full_bg}{RST}"));
        }
    }
    out
}

fn tag_pill(tag: &str) -> String {
    match tag {
        "PR" => pill("PR", Some("#a3be8c"), (163, 190, 140)),
        "BlkdBy" => pill("BlkdBy", Some("#bf616a"), (191, 97, 106)),
        "Blocks" => pill("Blocks", Some("#ebcb8b"), (235, 203, 139)),
        "Parent" => pill("Parent", Some("#b48ead"), (180, 142, 173)),
        "Sub" => pill("Sub", Some("#5e81ac"), (94, 129, 172)),
        "Linear" => pill("Linear", Some("#5e81ac"), (94, 129, 172)),
        "GH" => pill("Issue", Some("#88c0d0"), (136, 192, 208)),
        "MD" => pill("MD", Some("#b48ead"), (180, 142, 173)),
        "Recent" => pill("Recent", Some("#4c566a"), (76, 86, 106)),
        other => pill(other, Some("#4c566a"), (76, 86, 106)),
    }
}

fn target_kind_badge(target: &Target) -> String {
    match target.kind {
        TargetKind::GitHubPr => pill("PR", Some("#a3be8c"), (163, 190, 140)),
        TargetKind::GitHubIssue => pill("Issue", Some("#88c0d0"), (136, 192, 208)),
        TargetKind::LinearIssue => pill("Linear", Some("#5e81ac"), (94, 129, 172)),
        TargetKind::MarkdownFile | TargetKind::GitHubMarkdown => {
            pill("MD", Some("#b48ead"), (180, 142, 173))
        }
        TargetKind::Unknown => String::new(),
    }
}

/// Modern Command Palette modal (`O` / `:` / `Ctrl-K`) with live parsed-target preview
/// and fuzzy-filtered Linked + Recent suggestions.
#[allow(clippy::too_many_arguments)]
pub(super) fn compose_goto_palette(
    bg_lines: &[String],
    bg_top: usize,
    cols: usize,
    body_rows: usize,
    current_target: &Target,
    input: &str,
    selected: Option<usize>,
    preview: Option<&Target>,
    candidates: &[GotoCandidate],
) -> (Vec<String>, String) {
    let modal_bg = bg_rgb(30, 36, 48);
    let input_bg = bg_rgb(42, 50, 66);
    let sel_bg = bg_rgb(56, 70, 96);
    let box_w = cols.saturating_sub(6).clamp(36.min(cols), 76.min(cols));
    let inner_w = box_w.saturating_sub(4).max(12);

    let placeholder = match current_target.kind {
        TargetKind::LinearIssue => {
            let team = current_target.linear_team_prefix().unwrap_or("DEV");
            format!("{team}-123, 123, PR#42, README.md, or filter…")
        }
        TargetKind::GitHubPr => "#42, issue#42, DEV-123, README.md, or filter…".to_owned(),
        TargetKind::GitHubIssue => "#42, PR#42, DEV-123, README.md, or filter…".to_owned(),
        _ => "DEV-123, PR#42, README.md, URL, or filter…".to_owned(),
    };

    let mut content: Vec<(String, bool)> = Vec::new();

    // Styled command input box row
    let prompt_left = if input.is_empty() {
        format!(
            "{input_bg} {BOLD}{C_CYAN}❯{RST}{input_bg} {C_CYAN}█{DIM}{C_MUTED}{placeholder}{RST}{input_bg}"
        )
    } else {
        format!(
            "{input_bg} {BOLD}{C_CYAN}❯{RST}{input_bg} {BOLD}{}{input_bg}{C_CYAN}█{RST}{input_bg}",
            input
        )
    };
    let preview_right = if let Some(t) = preview {
        format!(
            "{} {C_CYAN}{}{RST}{input_bg} ",
            target_kind_badge(t),
            t.title
        )
    } else if !input.trim().is_empty() && !candidates.is_empty() {
        format!("{DIM}{C_MUTED}↵ fuzzy match{RST}{input_bg} ")
    } else {
        String::new()
    };
    let lw = styled_width(&prompt_left);
    let rw = styled_width(&preview_right);
    let input_row = if !preview_right.is_empty() && inner_w > lw + rw + 1 {
        format!(
            "{prompt_left}{}{preview_right}",
            " ".repeat(inner_w - lw - rw)
        )
    } else {
        fit_ansi(&prompt_left, inner_w, &input_bg)
    };
    content.push((input_row, false));

    content.push((
        format!("{modal_bg}{C_BORDER}{}{RST}{modal_bg}", "─".repeat(inner_w)),
        false,
    ));

    if candidates.is_empty() {
        let msg = if input.trim().is_empty() {
            "Type an issue ID (DEV-123), PR#42, path (README.md), or URL"
        } else if preview.is_some() {
            "Press Enter to open target"
        } else {
            "No matching linked/recent items"
        };
        content.push((
            format!("{modal_bg}  {DIM}{C_MUTED}{msg}{RST}{modal_bg}"),
            false,
        ));
    } else {
        let sec_hdr = if input.trim().is_empty() {
            "Linked & Recent"
        } else {
            "Matches"
        };
        content.push((
            format!(
                "{modal_bg}{DIM}{C_MUTED} {sec_hdr} ({}){RST}{modal_bg}",
                candidates.len()
            ),
            false,
        ));
        for (i, c) in candidates.iter().enumerate() {
            let is_sel = selected == Some(i);
            let row_bg = if is_sel { &sel_bg } else { &modal_bg };
            let mark = if is_sel {
                format!("{BOLD}{C_CYAN}▸{RST}{row_bg}")
            } else {
                " ".to_owned()
            };
            let badge = tag_pill(&c.tag);
            let row = format!(
                "{row_bg}{mark} {badge}{row_bg} {BOLD}{}{RST}{row_bg}",
                c.label
            );
            content.push((row, is_sel));
        }
    }

    let max_inner_h = body_rows.saturating_sub(4).max(2);
    let sel_row = content.iter().position(|(_, s)| *s).unwrap_or(0);
    let scroll_top = if sel_row >= max_inner_h {
        (sel_row + 1).saturating_sub(max_inner_h)
    } else {
        0
    };

    let title_right = if let Some(t) = preview {
        format!(" {C_GREEN}✓ {}{RST} ", t.title)
    } else {
        String::new()
    };
    let footer_right = match selected {
        Some(i) if !candidates.is_empty() => format!(" {}/{} ", i + 1, candidates.len()),
        _ if !candidates.is_empty() => format!(" {} ", candidates.len()),
        _ => String::new(),
    };
    let spec = ModalSpec {
        title: " ⌘ Quick Jump ",
        title_right: &title_right,
        footer_left: " ↑/↓:Select  Tab:Fill  Enter:Jump  Esc:Close ",
        footer_right: &footer_right,
        border_rgb: (136, 192, 208),
        max_w: 76,
        min_w: 36,
        align: ModalAlign::TopThird,
    };
    let out = composite_floating_modal(
        bg_lines, bg_top, cols, body_rows, &spec, &content, scroll_top,
    );
    (out, footer_right.trim().to_owned())
}

/// Top-right docked floating search pill overlaid over the non-dimmed live-highlighted document.
pub(super) fn compose_search_pill(
    rendered_view: &[String],
    cols: usize,
    body_rows: usize,
    input: &str,
    match_badge: &str,
) -> Vec<String> {
    if body_rows < 3 || cols < 30 {
        return rendered_view.to_vec();
    }
    let modal_bg = bg_rgb(30, 36, 48);
    let shadow_bg = bg_rgb(13, 16, 22);
    let border_fg = fg_rgb(235, 203, 139);
    let title_fg = fg_rgb(245, 247, 250);

    let box_w = cols.saturating_sub(4).clamp(28.min(cols), 46.min(cols));
    let inner_w = box_w.saturating_sub(4).max(10);
    let box_x = cols.saturating_sub(box_w + 2);

    let title = " / Find ";
    let badge = if match_badge.is_empty() {
        String::new()
    } else if match_badge == "0/0" {
        format!(" {C_RED}{match_badge}{RST} ")
    } else {
        format!(" {C_GREEN}{match_badge}{RST} ")
    };
    let tw = styled_width(title);
    let bw = styled_width(&badge);
    let top_border = if !badge.is_empty() && box_w >= 5 + tw + bw {
        format!(
            "{modal_bg}{border_fg}╭─{BOLD}{title_fg}{title}{RST}{modal_bg}{border_fg}{}{badge}{modal_bg}{border_fg}─╮{RST}",
            "─".repeat(box_w - 4 - tw - bw)
        )
    } else {
        format!(
            "{modal_bg}{border_fg}╭─{BOLD}{title_fg}{title}{RST}{modal_bg}{border_fg}{}╮{RST}",
            "─".repeat(box_w.saturating_sub(3 + tw))
        )
    };

    let prompt = if input.is_empty() {
        format!(
            "{modal_bg}{C_YELLOW}❯{RST}{modal_bg} {C_YELLOW}█{DIM}{C_MUTED}type to search…{RST}{modal_bg}"
        )
    } else {
        format!("{modal_bg}{C_YELLOW}❯{RST}{modal_bg} {BOLD}{input}{C_YELLOW}█{RST}{modal_bg}")
    };
    let mid_row = format!(
        "{modal_bg}{border_fg}│ {RST}{modal_bg}{}{modal_bg}{border_fg} │{RST}",
        fit_ansi(&prompt, inner_w, &modal_bg)
    );

    let hint = " ↑/↓:Match  Enter:Lock  Esc:Clr ";
    let hw = styled_width(hint);
    let bot_border = if box_w >= 5 + hw {
        format!(
            "{modal_bg}{border_fg}╰─{C_MUTED}{hint}{RST}{modal_bg}{border_fg}{}─╯{RST}",
            "─".repeat(box_w - 4 - hw)
        )
    } else {
        format!(
            "{modal_bg}{border_fg}╰{}╯{RST}",
            "─".repeat(box_w.saturating_sub(2))
        )
    };

    let mut out = rendered_view.to_vec();
    for (r, overlay_str) in [top_border, mid_row, bot_border].into_iter().enumerate() {
        if r >= out.len() {
            break;
        }
        let left_clip = fit_ansi(&out[r], box_x, "");
        let r_shadow = if r > 0 && box_x + box_w < cols {
            format!("{shadow_bg} {RST}")
        } else {
            String::new()
        };
        out[r] = format!("{left_clip}{overlay_str}{r_shadow}");
    }
    if out.len() > 3 && box_x + 1 < cols {
        let sh_x = box_x + 1;
        let sh_w = box_w.min(cols.saturating_sub(sh_x));
        let left_clip = fit_ansi(&out[3], sh_x, "");
        out[3] = format!("{left_clip}{shadow_bg}{}{RST}", " ".repeat(sh_w));
    }
    out
}

/// Centered floating Linked Issues & PRs picker modal (`l`).
pub(super) fn compose_links_modal(
    bg_lines: &[String],
    bg_top: usize,
    cols: usize,
    body_rows: usize,
    items: &[LinkedItem],
    selected_idx: usize,
) -> (Vec<String>, String) {
    let modal_bg = bg_rgb(30, 36, 48);
    let sel_bg = bg_rgb(56, 70, 96);
    let sel = selected_idx.min(items.len().saturating_sub(1));

    let mut content: Vec<(String, bool)> = Vec::new();
    if items.is_empty() {
        content.push((
            format!("{modal_bg}  {DIM}{C_MUTED}(None found){RST}{modal_bg}"),
            false,
        ));
    } else {
        for (i, it) in items.iter().enumerate() {
            let is_sel = i == sel;
            let row_bg = if is_sel { &sel_bg } else { &modal_bg };
            let mark = if is_sel {
                format!("{BOLD}{C_CYAN}▸{RST}{row_bg}")
            } else {
                " ".to_owned()
            };
            let badge = tag_pill(&it.tag);
            let row = format!(
                "{row_bg}{mark} {badge}{row_bg} {BOLD}{}{RST}{row_bg}",
                it.label
            );
            content.push((row, is_sel));
        }
    }

    let inner_h = body_rows.saturating_sub(4).max(2);
    let scroll_top = if sel >= inner_h {
        (sel + 1).saturating_sub(inner_h)
    } else {
        0
    };
    let pct = if items.is_empty() {
        String::new()
    } else {
        format!(" {}/{} ", sel + 1, items.len())
    };
    let title = format!(" Linked Issues & PRs ({}) ", items.len());
    let spec = ModalSpec {
        title: &title,
        title_right: "",
        footer_left: " j/k:Select  Enter:Open  o:Browser  Esc/q:Close ",
        footer_right: &pct,
        border_rgb: (136, 192, 208),
        max_w: 80,
        min_w: 36,
        align: ModalAlign::Center,
    };
    let out = composite_floating_modal(
        bg_lines, bg_top, cols, body_rows, &spec, &content, scroll_top,
    );
    (out, pct.trim().to_owned())
}

/// Visual 5-block GitHub-style diffstat bar (`■■■□□`) colored green/red/muted.
fn diffstat_bar(added: usize, removed: usize, row_bg: &str) -> String {
    let total = added + removed;
    if total == 0 {
        return format!("{DIM}{C_MUTED}□□□□□{RST}{row_bg}");
    }
    let blocks = 5usize;
    let mut add_b = (added * blocks + total / 2) / total;
    let mut rem_b = (removed * blocks + total / 2) / total;
    if added > 0 && add_b == 0 {
        add_b = 1;
    }
    if removed > 0 && rem_b == 0 {
        rem_b = 1;
    }
    while add_b + rem_b > blocks {
        if add_b >= rem_b && add_b > 0 {
            add_b -= 1;
        } else {
            rem_b = rem_b.saturating_sub(1);
        }
    }
    let empty_b = blocks.saturating_sub(add_b + rem_b);
    format!(
        "{C_GREEN}{}{C_RED}{}{DIM}{C_MUTED}{}{RST}{row_bg}",
        "■".repeat(add_b),
        "■".repeat(rem_b),
        "□".repeat(empty_b)
    )
}

/// Centered floating Changed Files modal (`f`) with diffstat bars and per-file review badges.
#[allow(clippy::too_many_arguments)]
pub(super) fn compose_diff_files_modal(
    bg_lines: &[String],
    bg_top: usize,
    cols: usize,
    body_rows: usize,
    items: &[DiffFile],
    selected_idx: usize,
    threads_by_file: &BTreeMap<String, usize>,
    drafts_by_file: &BTreeMap<String, usize>,
) -> (Vec<String>, String) {
    let modal_bg = bg_rgb(30, 36, 48);
    let sel_bg = bg_rgb(56, 70, 96);
    let sel = selected_idx.min(items.len().saturating_sub(1));

    let total_add: usize = items.iter().map(|f| f.added).sum();
    let total_del: usize = items.iter().map(|f| f.removed).sum();

    let mut content: Vec<(String, bool)> = Vec::new();
    if items.is_empty() {
        content.push((
            format!("{modal_bg}  {DIM}{C_MUTED}(No changed files){RST}{modal_bg}"),
            false,
        ));
    } else {
        for (i, f) in items.iter().enumerate() {
            let is_sel = i == sel;
            let row_bg = if is_sel { &sel_bg } else { &modal_bg };
            let mark = if is_sel {
                format!("{BOLD}{C_CYAN}▸{RST}{row_bg}")
            } else {
                " ".to_owned()
            };
            let bar = diffstat_bar(f.added, f.removed, row_bg);
            let mut badges = String::new();
            match classify_diff_file(&f.path).badge() {
                Some("gen") => badges.push_str(&format!("  {DIM}{C_MUTED}[gen]{RST}{row_bg}")),
                Some("test") => badges.push_str(&format!("  {DIM}{C_CYAN}[test]{RST}{row_bg}")),
                _ => {}
            }
            if let Some(&tc) = threads_by_file.get(&f.path)
                && tc > 0
            {
                badges.push_str(&format!("  {C_PURPLE}💬{tc}{RST}{row_bg}"));
            }
            if let Some(&dc) = drafts_by_file.get(&f.path)
                && dc > 0
            {
                badges.push_str(&format!("  {C_YELLOW}✎{dc}{RST}{row_bg}"));
            }
            let row = format!(
                "{row_bg}{mark} {bar} {C_GREEN}+{:<4}{RST}{row_bg} {C_RED}-{:<4}{RST}{row_bg} {BOLD}{}{RST}{row_bg}{badges}",
                f.added, f.removed, f.path
            );
            content.push((row, is_sel));
        }
    }

    let inner_h = body_rows.saturating_sub(4).max(2);
    let scroll_top = if sel >= inner_h {
        (sel + 1).saturating_sub(inner_h)
    } else {
        0
    };
    let pct = if items.is_empty() {
        String::new()
    } else {
        format!(" {}/{} ", sel + 1, items.len())
    };
    let title = format!(" Changed Files ({}) ", items.len());
    let title_right = format!(" {C_GREEN}+{total_add}{RST} {C_RED}-{total_del}{RST} ");
    let spec = ModalSpec {
        title: &title,
        title_right: &title_right,
        footer_left: " j/k:Select  Enter:Jump  Esc/q:Close ",
        footer_right: &pct,
        border_rgb: (163, 190, 140),
        max_w: 82,
        min_w: 38,
        align: ModalAlign::Center,
    };
    let out = composite_floating_modal(
        bg_lines, bg_top, cols, body_rows, &spec, &content, scroll_top,
    );
    (out, pct.trim().to_owned())
}

/// Composite a centered floating rounded-box PR Review modal (with drop shadow) over the
/// dimmed underlying document lines.
pub(super) fn compose_review_modal(
    bg_lines: &[String],
    bg_top: usize,
    cols: usize,
    body_rows: usize,
    review: &PendingReview,
    selected_idx: usize,
    status_msg: &str,
) -> (Vec<String>, String) {
    let modal_bg = bg_rgb(30, 36, 48);
    let sel_bg = bg_rgb(56, 70, 96);

    let box_w = cols.saturating_sub(6).clamp(36.min(cols), 78.min(cols));
    let inner_w = box_w.saturating_sub(4).max(12);

    let total_items = 3 + review.comments.len();
    let sel = selected_idx.min(total_items.saturating_sub(1));

    let mut content: Vec<(String, bool)> = Vec::new();

    // Row 0: Verdict selector
    let verdict_row = {
        let row_bg = if sel == 0 { &sel_bg } else { &modal_bg };
        let mk = |v: ReviewVerdict, hex: &str, rgb: (u8, u8, u8)| {
            if review.verdict == v {
                format!("{}{row_bg}", pill(v.label(), Some(hex), rgb))
            } else {
                format!("{row_bg}{C_MUTED} {} {RST}{row_bg}", v.label())
            }
        };
        format!(
            "{row_bg}{BOLD}Verdict:{RST}{row_bg}  {}  {}  {}{RST}{row_bg}",
            mk(ReviewVerdict::Comment, "#5e81ac", (94, 129, 172)),
            mk(ReviewVerdict::Approve, "#a3be8c", (163, 190, 140)),
            mk(ReviewVerdict::RequestChanges, "#bf616a", (191, 97, 106)),
        )
    };
    content.push((verdict_row, sel == 0));

    // Row 1: Summary body
    let summary_preview = if review.summary.trim().is_empty() {
        format!("{DIM}{C_MUTED}(empty — press e or Enter to write in $EDITOR){RST}")
    } else {
        let first = review.summary.lines().next().unwrap_or("");
        let more = review.summary.lines().count().saturating_sub(1);
        if more > 0 {
            format!("{first} {C_MUTED}(+{more} lines){RST}")
        } else {
            first.to_owned()
        }
    };
    let sum_bg = if sel == 1 { &sel_bg } else { &modal_bg };
    content.push((
        format!("{sum_bg}{BOLD}Summary:{RST}{sum_bg}  {summary_preview}{RST}{sum_bg}"),
        sel == 1,
    ));

    content.push((
        format!("{modal_bg}{C_BORDER}{}{RST}{modal_bg}", "─".repeat(inner_w)),
        false,
    ));

    // Header for pending comments
    let inline_n = review.inline_count();
    let reply_n = review.reply_count();
    content.push((
        format!(
            "{modal_bg}{BOLD}{C_CYAN}Pending Drafts ({}){RST}{modal_bg}  {C_MUTED}({inline_n} inline, {reply_n} replies){RST}{modal_bg}",
            review.comments.len()
        ),
        false,
    ));

    if review.comments.is_empty() {
        content.push((
            format!(
                "{modal_bg}  {DIM}{C_MUTED}(None yet — switch to Diff tab and press c on any line){RST}{modal_bg}"
            ),
            false,
        ));
    } else {
        for (i, c) in review.comments.iter().enumerate() {
            let is_sel = sel == 2 + i;
            let row_bg = if is_sel { &sel_bg } else { &modal_bg };
            let kind_lbl = match c.target {
                PendingCommentTarget::Inline { .. } => format!("{C_YELLOW}[INLINE]{RST}{row_bg}"),
                PendingCommentTarget::ThreadReply { .. } => {
                    format!("{C_CYAN}[REPLY ]{RST}{row_bg}")
                }
            };
            let loc = c.location_label();
            let preview = c.body.lines().next().unwrap_or("");
            let mark = if is_sel { "▸" } else { " " };
            content.push((
                format!(
                    "{row_bg}{BOLD}{C_CYAN}{mark}{RST}{row_bg} {kind_lbl} {BOLD}{loc}{RST}{row_bg}  {C_MUTED}{preview}{RST}{row_bg}"
                ),
                is_sel,
            ));
        }
    }

    content.push((String::new(), false));

    // Submit button row
    let submit_idx = 2 + review.comments.len();
    let is_submit = sel == submit_idx;
    let sub_bg = if is_submit { &sel_bg } else { &modal_bg };
    let btn_color = match review.verdict {
        ReviewVerdict::Approve => (C_GREEN, "#a3be8c", (163, 190, 140)),
        ReviewVerdict::RequestChanges => (C_RED, "#bf616a", (191, 97, 106)),
        ReviewVerdict::Comment => (C_CYAN, "#88c0d0", (136, 192, 208)),
    };
    let btn = if is_submit {
        pill(
            &format!("Submit Review ({})", review.verdict.label()),
            Some(btn_color.1),
            btn_color.2,
        )
    } else {
        format!(
            "{}{BOLD}[ Submit Review ({}) ]{RST}",
            btn_color.0,
            review.verdict.label()
        )
    };
    content.push((
        format!("{sub_bg}  {btn}  {C_MUTED}(or press S){RST}{sub_bg}"),
        is_submit,
    ));

    if !status_msg.is_empty() {
        content.push((
            format!("{modal_bg}  {C_YELLOW}{status_msg}{RST}{modal_bg}"),
            false,
        ));
    }

    let inner_h = body_rows.saturating_sub(4).max(4);
    let sel_content_row = content.iter().position(|(_, s)| *s).unwrap_or(0);
    let scroll_top = if sel_content_row >= inner_h {
        (sel_content_row + 1).saturating_sub(inner_h)
    } else {
        0
    };
    let pct = format!(" {}/{} ", sel + 1, total_items);
    let spec = ModalSpec {
        title: " Pull Request Review ",
        title_right: "",
        footer_left: " 1/2/3:Verdict  e:Edit  d:Del  S:Submit  Esc:Close ",
        footer_right: &pct,
        border_rgb: (235, 203, 139),
        max_w: 78,
        min_w: 36,
        align: ModalAlign::Center,
    };
    let out = composite_floating_modal(
        bg_lines, bg_top, cols, body_rows, &spec, &content, scroll_top,
    );
    (out, pct.trim().to_owned())
}

/// Composite a centered floating rounded-box help modal (with drop shadow) over the
/// dimmed underlying document lines.
pub(super) fn compose_help_modal(
    bg_lines: &[String],
    bg_top: usize,
    cols: usize,
    body_rows: usize,
    scroll: &mut usize,
) -> (Vec<String>, String) {
    let modal_bg = bg_rgb(30, 36, 48);
    let desc_fg = fg_rgb(216, 222, 233);
    let box_w = cols.saturating_sub(6).clamp(32.min(cols), 76.min(cols));
    let inner_w = box_w.saturating_sub(4).max(10);
    let content: Vec<(String, bool)> = build_help_content(inner_w, &modal_bg, &desc_fg)
        .into_iter()
        .map(|s| (s, false))
        .collect();

    let max_box_h = body_rows.saturating_sub(2).max(4.min(body_rows));
    let box_h = (content.len() + 2).min(max_box_h).max(4.min(body_rows));
    let inner_h = box_h.saturating_sub(2);

    let max_scroll = content.len().saturating_sub(inner_h);
    let top = (*scroll).min(max_scroll);
    *scroll = top;
    let pct = if content.len() <= inner_h {
        "ALL".to_owned()
    } else {
        format!("{}%", (top + inner_h) * 100 / content.len().max(1))
    };
    let fr = format!(" {pct} ");
    let spec = ModalSpec {
        title: " Keyboard Shortcuts ",
        title_right: "",
        footer_left: " j/k:Scroll  ?/Esc/q:Close ",
        footer_right: &fr,
        border_rgb: (136, 192, 208),
        max_w: 76,
        min_w: 32,
        align: ModalAlign::Center,
    };
    let out = composite_floating_modal(bg_lines, bg_top, cols, body_rows, &spec, &content, top);
    (out, pct)
}

fn build_help_content(inner_w: usize, modal_bg: &str, desc_fg: &str) -> Vec<String> {
    const SECTIONS: &[(&str, &[(&str, &str)])] = &[
        (
            "Navigation",
            &[
                ("j/k / ↑/↓ / wheel", "Scroll line by line"),
                ("Space/b / PgDn/PgUp", "Scroll full page down / up"),
                ("Ctrl-d / Ctrl-u", "Scroll half-page down / up"),
                ("g/G / Home/End", "Jump to top / bottom"),
                ("] / [", "Next / previous comment"),
            ],
        ),
        (
            "Jump & Links",
            &[
                (
                    "O / : / Ctrl-k",
                    "Quick Jump palette (ID, URL, or fuzzy filter)",
                ),
                ("l", "Floating Linked PRs / Issues picker"),
                ("Backspace", "Go back in navigation history"),
            ],
        ),
        (
            "PR Tabs, Diff & Review",
            &[
                ("1 / 2 (d) / 3", "PR tabs: Overview / Diff / Checks"),
                ("f", "Changed files overlay (PR Diff)"),
                ("z", "Fold / unfold current file (PR Diff)"),
                ("j/k / click", "Move diff line cursor"),
                ("V", "Toggle multi-line range selection (Diff)"),
                ("c / x", "Add/reply/edit inline draft / delete draft"),
                ("a", "Send diff selection / review notes to Agent pane"),
                ("C", "Post top-level PR comment (from Diff)"),
                ("R", "Open Review modal (Approve/ReqChg/Submit)"),
                ("] / [ / t", "Jump review threads / toggle resolved"),
            ],
        ),
        (
            "Search & View",
            &[
                ("/ / n / N", "Live floating search / next / previous match"),
                ("Esc", "Clear search (or quit)"),
                ("t", "Toggle collapsed bot comments"),
                ("i", "Toggle inline Kitty images"),
                ("m", "Toggle mouse wheel (off to select)"),
            ],
        ),
        (
            "Actions",
            &[
                ("c / e", "Comment via $EDITOR / edit local .md"),
                ("y", "Copy URL or path to clipboard (OSC 52)"),
                ("o", "Open in browser or default Markdown app"),
                ("r", "Refresh now (local .md live-reloads every 2s)"),
                ("?", "Toggle this shortcuts overlay"),
                ("q / Ctrl-c", "Quit"),
            ],
        ),
    ];

    let key_w = if inner_w >= 54 { 20 } else { 15 };
    let desc_w = inner_w.saturating_sub(2 + key_w + 1).max(12);
    let cont_pad = " ".repeat(2 + key_w + 1);
    let mut lines = Vec::new();
    for (si, (section, entries)) in SECTIONS.iter().enumerate() {
        if si > 0 {
            lines.push(String::new());
        }
        lines.push(format!("{modal_bg}{BOLD}{C_H3}{section}{RST}{modal_bg}"));
        for (keys, desc) in *entries {
            let wrapped = wrap_ansi_line(desc, desc_w);
            for (wi, seg) in wrapped.into_iter().enumerate() {
                if wi == 0 {
                    lines.push(format!(
                        "{modal_bg}  {BOLD}{C_CYAN}{keys:<key_w$}{RST}{modal_bg} {desc_fg}{seg}{RST}{modal_bg}"
                    ));
                } else {
                    lines.push(format!("{modal_bg}{cont_pad}{desc_fg}{seg}{RST}{modal_bg}"));
                }
            }
        }
    }
    lines
}
