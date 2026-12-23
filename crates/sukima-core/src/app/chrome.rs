//! Top pill-tab header bar and bottom keycap footer bar rendering.

use super::Overlay;
use crate::ansi::{
    BOLD, C_CYAN, C_GREEN, C_MUTED, C_PURPLE, C_RED, C_YELLOW, RST, bg_rgb, fg_rgb, fit_ansi, pill,
    styled_width,
};
use crate::diff::PendingReview;
use crate::model::{Tab, TabPayload, summarize_pr_checks};
use crate::target::{Target, TargetKind};

#[allow(clippy::too_many_arguments)]
pub(super) fn render_header_bar(
    target: &Target,
    active_tab: Tab,
    loading: &[bool; 3],
    cache: &[Option<TabPayload>; 3],
    history_len: usize,
    pending_review: &PendingReview,
    hidden_count: usize,
    hide_collapsed: bool,
    cols: usize,
) -> String {
    let bar_bg = bg_rgb(30, 38, 52);
    let title_fg = fg_rgb(245, 247, 250);
    let pill_idle_bg = bg_rgb(46, 54, 70);
    let pill_active_bg = bg_rgb(136, 192, 208);
    let pill_active_fg = fg_rgb(20, 24, 32);

    let glyph = match target.kind {
        TargetKind::GitHubPr => format!("{C_CYAN}⎇{RST}{bar_bg}"),
        TargetKind::GitHubIssue => format!("{C_GREEN}⊙{RST}{bar_bg}"),
        TargetKind::LinearIssue => format!("{}◈{RST}{bar_bg}", fg_rgb(129, 161, 193)),
        TargetKind::MarkdownFile | TargetKind::GitHubMarkdown => {
            format!("{C_PURPLE}▤{RST}{bar_bg}")
        }
        TargetKind::Unknown => format!("{C_MUTED}◆{RST}{bar_bg}"),
    };

    let mut line = format!(
        "{bar_bg} {glyph} {BOLD}{title_fg}{}{RST}{bar_bg}",
        target.title
    );
    if history_len > 0 {
        line.push_str(&format!(
            " {pill_idle_bg}{C_MUTED} ⌫ {history_len} {RST}{bar_bg}"
        ));
    }

    if target.kind == TargetKind::GitHubPr {
        line.push_str("  ");
        for (k, t) in [("1", Tab::Overview), ("2", Tab::Diff), ("3", Tab::Checks)] {
            let mark = if loading[t.index()] && cache[t.index()].is_none() {
                " ◌".to_owned()
            } else if t == Tab::Checks {
                match &cache[Tab::Checks.index()] {
                    Some(TabPayload::Text(raw)) => match summarize_pr_checks(raw) {
                        Some(cs) if cs.failed > 0 => {
                            if t == active_tab {
                                format!(" ✗{}", cs.failed)
                            } else {
                                format!(" {C_RED}✗{}{C_MUTED}", cs.failed)
                            }
                        }
                        Some(cs) if cs.pending > 0 => {
                            if t == active_tab {
                                format!(" ◌{}", cs.pending)
                            } else {
                                format!(" {C_YELLOW}◌{}{C_MUTED}", cs.pending)
                            }
                        }
                        Some(_) => {
                            if t == active_tab {
                                " ✓".to_owned()
                            } else {
                                format!(" {C_GREEN}✓{C_MUTED}")
                            }
                        }
                        None => String::new(),
                    },
                    _ => String::new(),
                }
            } else {
                String::new()
            };
            if t == active_tab {
                line.push_str(&format!(
                    "{pill_active_bg}{pill_active_fg}{BOLD} {k} {}{mark} {RST}{bar_bg} ",
                    t.label()
                ));
            } else {
                line.push_str(&format!(
                    "{pill_idle_bg}{C_MUTED} {k} {}{mark} {RST}{bar_bg} ",
                    t.label()
                ));
            }
        }
        if pending_review.has_unsaved_work() {
            let n = pending_review.comments.len();
            let badge_txt = if n > 0 {
                format!("[R:Review {n}]")
            } else {
                "[R:Review*]".to_owned()
            };
            line.push_str(&format!(
                " {}{bar_bg}",
                pill(&badge_txt, Some("#ebcb8b"), (235, 203, 139))
            ));
        }
        if active_tab == Tab::Diff && hidden_count > 0 {
            let st = if hide_collapsed { "hidden" } else { "shown" };
            line.push_str(&format!(
                " {pill_idle_bg}{C_MUTED} t:{st} {hidden_count} {RST}{bar_bg}"
            ));
        }
    } else if hidden_count > 0 {
        let st = if hide_collapsed { "hidden" } else { "shown" };
        line.push_str(&format!(
            "  {pill_idle_bg}{C_MUTED} t:{st} {hidden_count} {RST}{bar_bg}"
        ));
    }

    fit_ansi(&line, cols, &bar_bg)
}

/// Render keycap-styled shortcuts + semantic status toast pill + scroll indicator in the bottom bar.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_footer_bar(
    target: &Target,
    diff_cursor_active: bool,
    visual_active: bool,
    goto_mode: bool,
    search_mode: bool,
    overlay: Option<&Overlay>,
    search_query: &str,
    search_matches: &[usize],
    search_match_pos: Option<usize>,
    status_msg: &str,
    pct: &str,
    cols: usize,
) -> String {
    let bar_bg = bg_rgb(28, 33, 43);
    let key_bg = bg_rgb(46, 54, 68);
    let lbl_fg = fg_rgb(176, 186, 204);

    let keycaps = |pairs: &[(&str, &str)]| -> String {
        let mut s = format!("{bar_bg} ");
        for (i, (k, lbl)) in pairs.iter().enumerate() {
            if i > 0 {
                s.push_str("  ");
            }
            s.push_str(&format!(
                "{key_bg}{BOLD}{C_CYAN} {k} {RST}{bar_bg} {lbl_fg}{lbl}{RST}{bar_bg}"
            ));
        }
        s
    };

    let left = if goto_mode {
        keycaps(&[
            ("↑/↓", "Select"),
            ("Tab", "Fill"),
            ("↵", "Jump"),
            ("Esc", "Close"),
        ])
    } else if search_mode {
        keycaps(&[
            ("↑/↓", "Match"),
            ("↵", "Lock"),
            ("Ctrl-u", "Clear"),
            ("Esc", "Cancel"),
        ])
    } else if let Some(ov) = overlay {
        match ov {
            Overlay::Help { .. } => keycaps(&[("j/k", "Scroll"), ("?/Esc", "Close")]),
            Overlay::Links { .. } => keycaps(&[
                ("j/k", "Select"),
                ("↵", "Open"),
                ("o", "Web"),
                ("Esc", "Close"),
            ]),
            Overlay::DiffFiles { .. } => {
                keycaps(&[("j/k", "Select"), ("↵", "Jump"), ("Esc", "Close")])
            }
            Overlay::Review { .. } => keycaps(&[
                ("1/2/3", "Verdict"),
                ("e", "Edit"),
                ("d", "Del"),
                ("a", "Agent"),
                ("S", "Submit"),
                ("Esc", "Close"),
            ]),
        }
    } else if target.kind == TargetKind::GitHubPr && diff_cursor_active {
        if visual_active {
            format!(
                "{bar_bg} {}  {}",
                pill("VISUAL", Some("#ebcb8b"), (235, 203, 139)),
                keycaps(&[
                    ("j/k", "Extend"),
                    ("c", "Comment"),
                    ("a", "Agent"),
                    ("Esc", "Cancel"),
                ])
            )
        } else {
            keycaps(&[
                ("c", "Inline"),
                ("V", "Range"),
                ("a", "Agent"),
                ("z", "Fold"),
                ("R", "Review"),
                ("f", "Files"),
                ("o", "Web"),
                ("?", "Help"),
            ])
        }
    } else {
        match target.kind {
            TargetKind::GitHubPr => keycaps(&[
                ("1-3", "Tabs"),
                ("R", "Review"),
                ("f", "Files"),
                ("l", "Links"),
                ("O", "Jump"),
                ("c", "Cmt"),
                ("o", "Web"),
                ("?", "Help"),
            ]),
            TargetKind::LinearIssue => keycaps(&[
                ("l", "Links"),
                ("O", "Jump"),
                ("c", "Cmt"),
                ("/", "Find"),
                ("t", "Fold"),
                ("o", "Web"),
                ("?", "Help"),
            ]),
            TargetKind::MarkdownFile => keycaps(&[
                ("e", "Edit"),
                ("l", "Links"),
                ("O", "Jump"),
                ("/", "Find"),
                ("o", "Open"),
                ("?", "Help"),
            ]),
            _ => keycaps(&[
                ("l", "Links"),
                ("O", "Jump"),
                ("/", "Find"),
                ("o", "Web"),
                ("?", "Help"),
            ]),
        }
    };

    let mut right_parts: Vec<String> = Vec::new();
    if !search_mode && !search_query.is_empty() {
        let badge = if search_matches.is_empty() {
            format!("{C_RED}/{search_query} 0/0{RST}{bar_bg}")
        } else {
            let pos = search_match_pos.map_or(1, |p| p + 1);
            format!(
                "{C_YELLOW}/{search_query} {pos}/{}{RST}{bar_bg}",
                search_matches.len()
            )
        };
        right_parts.push(badge);
    }
    if !status_msg.is_empty() && !matches!(overlay, Some(Overlay::Review { .. })) {
        let low = status_msg.to_ascii_lowercase();
        let toast = if low.contains("fail") || low.contains("invalid") || low.contains("error") {
            pill(status_msg, Some("#bf616a"), (191, 97, 106))
        } else if low.contains("pending") || low.contains("unsaved") || low.contains("visual") {
            pill(status_msg, Some("#ebcb8b"), (235, 203, 139))
        } else if low.contains("submitted")
            || low.contains("posted")
            || low.contains("updated")
            || low.contains("copied")
            || low.contains("reloaded")
        {
            pill(status_msg, Some("#a3be8c"), (163, 190, 140))
        } else {
            format!("{C_CYAN}{status_msg}{RST}{bar_bg}")
        };
        right_parts.push(toast);
    }
    if !pct.is_empty() {
        right_parts.push(format!("{key_bg}{C_CYAN} {pct} {RST}{bar_bg}"));
    }

    let right = if right_parts.is_empty() {
        String::new()
    } else {
        format!(" {} ", right_parts.join(&format!("{bar_bg}  ")))
    };

    let rw = styled_width(&right);
    let lw = styled_width(&left);
    let full = if lw + rw < cols {
        format!("{left}{bar_bg}{}{right}", " ".repeat(cols - lw - rw))
    } else if rw < cols {
        let avail_l = cols.saturating_sub(rw);
        format!("{}{right}", fit_ansi(&left, avail_l, &bar_bg))
    } else {
        right
    };

    fit_ansi(&full, cols, &bar_bg)
}
