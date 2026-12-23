//! Structured Linear & GitHub document renderers, relative time formatting,
//! and cycle-safe threaded comment ordering.

use crate::ansi::{
    BOLD, C_BORDER, C_CYAN, C_GREEN, C_H2, C_H3, C_MUTED, C_PURPLE, C_RED, DIM, ITALIC, RST,
    fg_rgb, fit_ansi, osc8, pill, styled_width, ul_curly_rgb, wrap_ansi_line,
};
use crate::config::Config;
use crate::kitty::{CellMetrics, ImagePlacement};
use crate::markdown::{ImageSlot, MarkdownOpts, render_markdown};
use crate::model::{CheckSummary, GitHubItem, LinearComment, LinearIssue, MarkdownDoc};
use crate::target::{Target, TargetKind};
use std::collections::BTreeSet;

/// Rendered lines + structural jump anchors + Kitty image placements.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RenderedDoc {
    pub lines: Vec<String>,
    pub comment_lines: Vec<usize>,
    pub hidden_count: usize,
    pub placements: Vec<ImagePlacement>,
    pub referenced_images: Vec<String>,
    pub mermaid_blocks: Vec<(String, String)>,
}

/// Format an ISO-8601 UTC timestamp relative to `now_unix` (seconds since epoch).
#[must_use]
pub fn rel_time(iso: &str, now_unix: i64) -> String {
    if iso.is_empty() {
        return String::new();
    }
    let Some(ts) = parse_iso8601_utc(iso) else {
        return iso.chars().take(10).collect();
    };
    let delta = now_unix.saturating_sub(ts).max(0);
    if delta < 60 {
        "just now".to_owned()
    } else if delta < 3600 {
        format!("{}m ago", delta / 60)
    } else if delta < 86_400 {
        format!("{}h ago", delta / 3600)
    } else if delta < 86_400 * 30 {
        format!("{}d ago", delta / 86_400)
    } else {
        iso.chars().take(10).collect()
    }
}

/// Minimal pure ISO-8601 UTC timestamp parser (`YYYY-MM-DDTHH:MM:SS[...][Z|+00:00]`).
#[must_use]
pub fn parse_iso8601_utc(iso: &str) -> Option<i64> {
    let b = iso.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return None;
    }
    let year: i64 = iso[0..4].parse().ok()?;
    let month: i64 = iso[5..7].parse().ok()?;
    let day: i64 = iso[8..10].parse().ok()?;
    let hour: i64 = iso[11..13].parse().ok()?;
    let min: i64 = iso[14..16].parse().ok()?;
    let sec: i64 = iso[17..19].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + min * 60 + sec)
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Zero-allocation cycle-safe iterative tree-threading kernel.
///
/// Writes `(node_idx, depth)` into `out[..n]` and returns `n`, visiting every node
/// `0..n` **exactly once** with depth clamped to `0..=2`, even under arbitrary cycles.
pub fn order_threaded_into(
    sorted_indices: &[usize],
    parent_of: &[Option<usize>],
    visited: &mut [bool],
    stack: &mut [(usize, usize)],
    out: &mut [(usize, usize)],
) -> usize {
    let n = parent_of
        .len()
        .min(sorted_indices.len())
        .min(visited.len())
        .min(out.len());
    let mut out_len = 0usize;
    let mut sp = 0usize;

    let drain = |sp: &mut usize,
                 stack: &mut [(usize, usize)],
                 visited: &mut [bool],
                 out: &mut [(usize, usize)],
                 out_len: &mut usize| {
        while *sp > 0 {
            *sp -= 1;
            let (node, depth) = stack[*sp];
            if visited[node] {
                continue;
            }
            visited[node] = true;
            out[*out_len] = (node, depth.min(2));
            *out_len += 1;
            let next_depth = (depth + 1).min(2);
            let mut k = n;
            while k > 0 {
                k -= 1;
                let child = sorted_indices[k];
                if !visited[child] && parent_of[child] == Some(node) && *sp < stack.len() {
                    stack[*sp] = (child, next_depth);
                    *sp += 1;
                }
            }
        }
    };

    // Phase 1: push true roots in reverse chronological order so DFS pops chronologically.
    let mut k = n;
    while k > 0 {
        k -= 1;
        let idx = sorted_indices[k];
        if parent_of[idx].is_none() && sp < stack.len() {
            stack[sp] = (idx, 0);
            sp += 1;
        }
    }
    drain(&mut sp, stack, visited, out, &mut out_len);

    // Phase 2: break any remaining parent cycles in chronological order at depth 0.
    for &idx in sorted_indices.iter().take(n) {
        if !visited[idx] && sp < stack.len() {
            stack[sp] = (idx, 0);
            sp += 1;
            drain(&mut sp, stack, visited, out, &mut out_len);
        }
    }

    out_len
}

/// Pure cycle-safe iterative tree-threading kernel over pre-sorted indices and optional parent indices.
#[must_use]
pub fn order_threaded_indices(
    sorted_indices: &[usize],
    parent_of: &[Option<usize>],
) -> Vec<(usize, usize)> {
    let n = parent_of.len();
    let mut visited = vec![false; n];
    // Stack capacity `n * n.max(1)` guarantees every edge push fits without dynamic allocation.
    let mut stack = vec![(0usize, 0usize); n.saturating_mul(n).max(1)];
    let mut out = vec![(0usize, 0usize); n];
    let len = order_threaded_into(
        sorted_indices,
        parent_of,
        &mut visited,
        &mut stack,
        &mut out,
    );
    out.truncate(len);
    out
}

/// Order comments chronologically while indenting replies under their parent.
///
/// Guaranteed total and cycle-safe: even if `parent_id` references form a cycle
/// or point to missing/self IDs, every input comment appears **exactly once**
/// with indentation depth strictly clamped to `0..=2`.
#[must_use]
pub fn order_threaded_comments(comments: &[LinearComment]) -> Vec<(usize, usize)> {
    let n = comments.len();
    let mut sorted_indices: Vec<usize> = (0..n).collect();
    sorted_indices.sort_by(|&a, &b| {
        comments[a]
            .created_at
            .cmp(&comments[b].created_at)
            .then_with(|| comments[a].id.cmp(&comments[b].id))
            .then_with(|| a.cmp(&b))
    });

    let mut parent_of: Vec<Option<usize>> = vec![None; n];
    for &idx in &sorted_indices {
        if let Some(pid) = comments[idx].parent_id.as_deref()
            && !pid.is_empty()
        {
            parent_of[idx] = sorted_indices
                .iter()
                .copied()
                .find(|&cand| comments[cand].id == pid);
        }
    }

    order_threaded_indices(&sorted_indices, &parent_of)
}

/// Shared rendering options for `render_linear_issue` and `render_github_item`.
#[derive(Debug, Clone, Copy)]
pub struct RenderContext<'a> {
    pub width: usize,
    pub workspace: &'a str,
    pub config: &'a Config,
    pub ignored_prefixes: &'a BTreeSet<String>,
    pub hide_collapsed: bool,
    pub show_images: bool,
    pub cell: CellMetrics,
    pub now_unix: i64,
    pub max_diagram_rows: u16,
    pub mermaid_cache_dir: Option<&'a str>,
    pub checks_summary: Option<&'a CheckSummary>,
}

/// Render a local or GitHub Markdown document with a compact header card.
#[must_use]
pub fn render_markdown_doc<F>(
    doc_in: &MarkdownDoc,
    ctx: RenderContext<'_>,
    image_lookup: F,
) -> RenderedDoc
where
    F: Fn(&str) -> ImageSlot,
{
    let width = ctx.width.max(28);
    let inner_w = width.saturating_sub(4).max(24);
    let mut doc = RenderedDoc::default();

    doc.lines
        .push(format!("{C_BORDER}╭{}╮{RST}", "─".repeat(width - 2)));
    let title_styled = if doc_in.url.is_empty() {
        format!("{BOLD}{C_CYAN}{}{RST}", doc_in.title)
    } else {
        osc8(&doc_in.url, &doc_in.title, Some(&format!("{BOLD}{C_CYAN}")))
    };
    push_card_lines(&mut doc.lines, &title_styled, inner_w);
    if !doc_in.subtitle.is_empty() && doc_in.subtitle != doc_in.title {
        push_card_lines(
            &mut doc.lines,
            &format!("{C_MUTED}{}{RST}", doc_in.subtitle),
            inner_w,
        );
    }
    doc.lines
        .push(format!("{C_BORDER}╰{}╯{RST}", "─".repeat(width - 2)));
    doc.lines.push(String::new());

    if !doc_in.content.trim().is_empty() {
        let md = render_markdown(
            &doc_in.content,
            MarkdownOpts {
                width,
                linear_workspace: ctx.workspace,
                indent: "",
                ignored_prefixes: ctx.ignored_prefixes,
                show_images: ctx.show_images,
                cell: ctx.cell,
                image_base_dir: (!doc_in.base_dir.is_empty()).then_some(doc_in.base_dir.as_str()),
                max_diagram_rows: ctx.max_diagram_rows,
                mermaid_cache_dir: ctx.mermaid_cache_dir,
            },
            &image_lookup,
        );
        append_md(&mut doc, md);
    }

    doc
}

/// Render a Linear issue into TrueColor cards, sub-issues, attachments, and threaded comments.
#[must_use]
pub fn render_linear_issue<F>(
    issue: &LinearIssue,
    ctx: RenderContext<'_>,
    image_lookup: F,
) -> RenderedDoc
where
    F: Fn(&str) -> ImageSlot,
{
    let width = ctx.width.max(28);
    let inner_w = width.saturating_sub(4).max(24);
    let workspace = ctx.workspace;
    let config = ctx.config;
    let ignored_prefixes = ctx.ignored_prefixes;
    let hide_collapsed = ctx.hide_collapsed;
    let show_images = ctx.show_images;
    let cell = ctx.cell;
    let now_unix = ctx.now_unix;
    let mut doc = RenderedDoc::default();

    // Top metadata card
    doc.lines
        .push(format!("{C_BORDER}╭{}╮{RST}", "─".repeat(width - 2)));

    let id_link = osc8(
        &issue.url,
        &issue.identifier,
        Some(&format!("{BOLD}{C_CYAN}")),
    );
    let badge = if issue.state_name.is_empty() {
        String::new()
    } else {
        pill(&issue.state_name, Some(&issue.state_color), (94, 129, 172))
    };
    let mut hdr = format!("{id_link}  {badge}");
    if !issue.project.is_empty() {
        hdr.push_str(&format!(
            "  {C_MUTED}Project:{RST} {}{}{RST}",
            fg_rgb(216, 222, 233),
            issue.project
        ));
    }
    if !issue.cycle.is_empty() {
        hdr.push_str(&format!("  {C_MUTED}Cycle:{RST} {}", issue.cycle));
    }
    push_card_lines(&mut doc.lines, &hdr, inner_w);
    push_card_lines(
        &mut doc.lines,
        &format!("{BOLD}{}{}{RST}", fg_rgb(245, 247, 250), issue.title),
        inner_w,
    );

    if let Some(p) = &issue.parent {
        let purl = if workspace.is_empty() {
            String::new()
        } else {
            format!("https://linear.app/{workspace}/issue/{}", p.identifier)
        };
        let pline = format!(
            "{C_MUTED}Parent:{RST} {} {}",
            osc8(&purl, &p.identifier, None),
            p.title
        );
        push_card_lines(&mut doc.lines, &pline, inner_w);
    }

    if !issue.branch_name.is_empty() {
        let bline = format!(
            "{C_MUTED}Branch:{RST} {}{}{RST}",
            fg_rgb(163, 190, 140),
            issue.branch_name
        );
        push_card_lines(&mut doc.lines, &bline, inner_w);
    }

    if !issue.labels.is_empty() {
        let pills = issue
            .labels
            .iter()
            .map(|lb| pill(&lb.name, Some(&lb.color), (94, 129, 172)))
            .collect::<Vec<_>>()
            .join(" ");
        push_card_lines(&mut doc.lines, &pills, inner_w);
    }

    doc.lines
        .push(format!("{C_BORDER}╰{}╯{RST}", "─".repeat(width - 2)));
    doc.lines.push(String::new());

    if !issue.blocked_by.is_empty() {
        doc.lines.push(format!(
            "{BOLD}{C_RED}Blocked by ({}){RST}",
            issue.blocked_by.len()
        ));
        for rel in &issue.blocked_by {
            let rpill = if rel.state_name.is_empty() {
                String::new()
            } else {
                pill(&rel.state_name, Some(&rel.state_color), (94, 129, 172))
            };
            let rurl = if workspace.is_empty() || rel.identifier.is_empty() {
                String::new()
            } else {
                format!("https://linear.app/{workspace}/issue/{}", rel.identifier)
            };
            let row = format!(
                "  {} {rpill} {}",
                osc8(&rurl, &rel.identifier, Some(&format!("{BOLD}{C_CYAN}"))),
                rel.title
            );
            doc.lines.extend(wrap_ansi_line(&row, width));
        }
        doc.lines.push(String::new());
    }

    if !issue.blocking.is_empty() {
        doc.lines.push(format!(
            "{BOLD}{C_H2}Blocking ({}){RST}",
            issue.blocking.len()
        ));
        for rel in &issue.blocking {
            let rpill = if rel.state_name.is_empty() {
                String::new()
            } else {
                pill(&rel.state_name, Some(&rel.state_color), (94, 129, 172))
            };
            let rurl = if workspace.is_empty() || rel.identifier.is_empty() {
                String::new()
            } else {
                format!("https://linear.app/{workspace}/issue/{}", rel.identifier)
            };
            let row = format!(
                "  {} {rpill} {}",
                osc8(&rurl, &rel.identifier, Some(&format!("{BOLD}{C_CYAN}"))),
                rel.title
            );
            doc.lines.extend(wrap_ansi_line(&row, width));
        }
        doc.lines.push(String::new());
    }

    if !issue.children.is_empty() {
        doc.lines
            .push(format!("{C_H3}Sub-issues ({}){RST}", issue.children.len()));
        for ch in &issue.children {
            let cpill = if ch.state_name.is_empty() {
                String::new()
            } else {
                pill(&ch.state_name, Some(&ch.state_color), (94, 129, 172))
            };
            let curl = if workspace.is_empty() || ch.identifier.is_empty() {
                String::new()
            } else {
                format!("https://linear.app/{workspace}/issue/{}", ch.identifier)
            };
            let row = format!(
                "  {} {cpill} {}",
                osc8(&curl, &ch.identifier, Some(&format!("{BOLD}{C_CYAN}"))),
                ch.title
            );
            doc.lines.extend(wrap_ansi_line(&row, width));
        }
        doc.lines.push(String::new());
    }

    if !issue.attachments.is_empty() {
        let mut prs = Vec::new();
        let mut other_atts = Vec::new();
        for att in &issue.attachments {
            let parsed = Target::parse(&att.url, workspace);
            if parsed.kind == TargetKind::GitHubPr
                && let Some(num) = parsed.number
            {
                prs.push((att, parsed, num));
            } else {
                other_atts.push((att, parsed));
            }
        }

        if !prs.is_empty() {
            doc.lines
                .push(format!("{C_H3}Pull Requests ({}){RST}", prs.len()));
            for (att, parsed, num) in prs {
                let pr_ref = format!("{}/{}#{num}", parsed.owner, parsed.repo);
                let pr_link = osc8(&att.url, &pr_ref, Some(&format!("{BOLD}{C_CYAN}")));
                let status_pill = pr_status_pill(&att.status);
                let title = clean_attachment_title(&att.title, num, &pr_ref);
                let mut row = format!("  {pr_link}");
                if !status_pill.is_empty() {
                    row.push(' ');
                    row.push_str(&status_pill);
                }
                if !title.is_empty() {
                    row.push(' ');
                    if status_pill.is_empty() {
                        row.push(' ');
                    }
                    row.push_str(title);
                }
                doc.lines.extend(wrap_ansi_line(&row, width));
            }
            doc.lines.push(String::new());
        }

        if !other_atts.is_empty() {
            doc.lines
                .push(format!("{C_H3}Attachments ({}){RST}", other_atts.len()));
            for (att, parsed) in other_atts {
                if parsed.kind == TargetKind::GitHubIssue
                    && let Some(num) = parsed.number
                {
                    let gh_ref = format!("{}/{}#{num}", parsed.owner, parsed.repo);
                    let gh_link = osc8(&att.url, &gh_ref, Some(&format!("{BOLD}{C_CYAN}")));
                    let title = clean_attachment_title(&att.title, num, &gh_ref);
                    let row = if title.is_empty() {
                        format!("  🔗 {gh_link}")
                    } else {
                        format!("  🔗 {gh_link}  {title}")
                    };
                    doc.lines.extend(wrap_ansi_line(&row, width));
                } else {
                    let lbl = if att.title.is_empty() {
                        att.url.as_str()
                    } else {
                        att.title.as_str()
                    };
                    doc.lines.extend(wrap_ansi_line(
                        &format!("  🔗 {}", osc8(&att.url, lbl, None)),
                        width,
                    ));
                }
            }
            doc.lines.push(String::new());
        }
    }

    if !issue.description.trim().is_empty() {
        let md = render_markdown(
            &issue.description,
            MarkdownOpts {
                width,
                linear_workspace: workspace,
                indent: "",
                ignored_prefixes,
                show_images,
                cell,
                image_base_dir: None,
                max_diagram_rows: ctx.max_diagram_rows,
                mermaid_cache_dir: ctx.mermaid_cache_dir,
            },
            &image_lookup,
        );
        append_md(&mut doc, md);
        doc.lines.push(String::new());
    }

    if !issue.comments.is_empty() {
        let ordered = order_threaded_comments(&issue.comments);
        let div_prefix = format!(
            "{C_BORDER}─── {BOLD}{}Comments ({}){RST} ",
            fg_rgb(216, 222, 233),
            ordered.len(),
        );
        let tail_len = width.saturating_sub(styled_width(&div_prefix)).max(3);
        doc.lines.push(format!(
            "{div_prefix}{C_BORDER}{}{RST}",
            "─".repeat(tail_len)
        ));
        doc.lines.push(String::new());

        for (idx, depth) in ordered {
            let c = &issue.comments[idx];
            let age = rel_time(&c.created_at, now_unix);
            let indent = format!("{C_BORDER}  │ {RST}").repeat(depth);

            doc.comment_lines.push(doc.lines.len());
            if let Some(collapse_lbl) = config.match_collapse_rule(&c.author, &c.body)
                && hide_collapsed
            {
                doc.hidden_count += 1;
                let line = format!(
                    "{indent}{DIM}{C_MUTED}▸ @{} · {age}  [{collapse_lbl} — press t to show]{RST}",
                    c.author
                );
                doc.lines.extend(wrap_ansi_line(&line, width));
                doc.lines.push(String::new());
                continue;
            }

            let author_color = if config.is_bot_author(&c.author) {
                C_PURPLE
            } else {
                C_GREEN
            };
            let hdr_line = format!(
                "{indent}{BOLD}{author_color}@{}{RST}  {DIM}{ITALIC}{C_MUTED}{age}{RST}",
                c.author
            );
            doc.lines.extend(wrap_ansi_line(&hdr_line, width));
            let body_indent = format!("{indent}  ");
            let md = render_markdown(
                &c.body,
                MarkdownOpts {
                    width,
                    linear_workspace: workspace,
                    indent: &body_indent,
                    ignored_prefixes,
                    show_images,
                    cell,
                    image_base_dir: None,
                    max_diagram_rows: ctx.max_diagram_rows,
                    mermaid_cache_dir: ctx.mermaid_cache_dir,
                },
                &image_lookup,
            );
            append_md(&mut doc, md);
            doc.lines.push(String::new());
        }
    }

    doc
}

/// Render a GitHub PR or Issue into TrueColor header card, body, and merged activity timeline.
#[must_use]
pub fn render_github_item<F>(
    item: &GitHubItem,
    ctx: RenderContext<'_>,
    image_lookup: F,
) -> RenderedDoc
where
    F: Fn(&str) -> ImageSlot,
{
    let width = ctx.width.max(28);
    let inner_w = width.saturating_sub(4).max(24);
    let config = ctx.config;
    let ignored_prefixes = ctx.ignored_prefixes;
    let hide_collapsed = ctx.hide_collapsed;
    let show_images = ctx.show_images;
    let cell = ctx.cell;
    let now_unix = ctx.now_unix;
    let mut doc = RenderedDoc::default();

    let badge_text = if item.is_draft {
        "DRAFT"
    } else {
        item.state.as_str()
    };
    let badge_hex = if item.is_draft {
        "#6e7781"
    } else {
        match item.state.as_str() {
            "OPEN" => "#2da44e",
            "MERGED" => "#8250df",
            "CLOSED" => "#cf222e",
            _ => "#5e81ac",
        }
    };

    doc.lines
        .push(format!("{C_BORDER}╭{}╮{RST}", "─".repeat(width - 2)));

    let prefix_lbl = if item.kind == TargetKind::GitHubPr {
        format!("PR #{}", item.number)
    } else {
        format!("Issue #{}", item.number)
    };
    let created = rel_time(&item.created_at, now_unix);
    let mut hdr1 = format!(
        "{}  {}  {C_MUTED}by{RST} {C_GREEN}@{}{RST}  {DIM}{ITALIC}{C_MUTED}{created}{RST}",
        osc8(&item.url, &prefix_lbl, Some(&format!("{BOLD}{C_CYAN}"))),
        pill(badge_text, Some(badge_hex), (94, 129, 172)),
        item.author
    );
    if item.kind == TargetKind::GitHubPr {
        if item.review_decision == "APPROVED" {
            hdr1.push_str("  ");
            hdr1.push_str(&pill("APPROVED", Some("#2da44e"), (45, 164, 78)));
        } else if item.review_decision == "CHANGES_REQUESTED" {
            hdr1.push_str(&format!(
                "  {C_RED}{BOLD}{}CHANGES REQUESTED{RST}",
                ul_curly_rgb(248, 81, 73)
            ));
        }
    }
    push_card_lines(&mut doc.lines, &hdr1, inner_w);
    push_card_lines(
        &mut doc.lines,
        &format!("{BOLD}{}{}{RST}", fg_rgb(245, 247, 250), item.title),
        inner_w,
    );

    if item.kind == TargetKind::GitHubPr {
        let meta = format!(
            "{C_CYAN}{}{RST} {C_MUTED}→{RST} {C_CYAN}{}{RST}   {C_GREEN}+{}{RST} {C_RED}-{}{RST} {C_MUTED}({} files){RST}",
            item.head_ref, item.base_ref, item.additions, item.deletions, item.changed_files
        );
        push_card_lines(&mut doc.lines, &meta, inner_w);

        if let Some(cs) = ctx.checks_summary
            && cs.total() > 0
        {
            let total = cs.total();
            let checks_line = if cs.failed > 0 {
                let badge = pill(
                    &format!("✗ {}/{total} checks failed", cs.failed),
                    Some("#f07178"),
                    (240, 113, 120),
                );
                if cs.failed_names.is_empty() {
                    badge
                } else {
                    let preview: Vec<&str> =
                        cs.failed_names.iter().take(2).map(String::as_str).collect();
                    let extra = cs.failed_names.len().saturating_sub(preview.len());
                    let suffix = if extra > 0 {
                        format!(" (+{extra} more)")
                    } else {
                        String::new()
                    };
                    format!("{badge}  {C_MUTED}{}{suffix}{RST}", preview.join(", "))
                }
            } else if cs.pending > 0 {
                pill(
                    &format!("◌ {}/{total} passed · {} pending", cs.passed, cs.pending),
                    Some("#ebcb8b"),
                    (235, 203, 139),
                )
            } else if cs.skipped > 0 {
                pill(
                    &format!("✓ {}/{total} passed · {} skipped", cs.passed, cs.skipped),
                    Some("#2da44e"),
                    (45, 164, 78),
                )
            } else {
                pill(
                    &format!("✓ {}/{total} checks passed", cs.passed),
                    Some("#2da44e"),
                    (45, 164, 78),
                )
            };
            push_card_lines(&mut doc.lines, &checks_line, inner_w);
        }
    }

    if !item.labels.is_empty() {
        let pills = item
            .labels
            .iter()
            .map(|lb| pill(&lb.name, Some(&lb.color), (94, 129, 172)))
            .collect::<Vec<_>>()
            .join(" ");
        push_card_lines(&mut doc.lines, &pills, inner_w);
    }

    doc.lines
        .push(format!("{C_BORDER}╰{}╯{RST}", "─".repeat(width - 2)));
    doc.lines.push(String::new());

    if !item.body.trim().is_empty() {
        let md = render_markdown(
            &item.body,
            MarkdownOpts {
                width,
                linear_workspace: &config.default_linear_workspace,
                indent: "",
                ignored_prefixes,
                show_images,
                cell,
                image_base_dir: None,
                max_diagram_rows: ctx.max_diagram_rows,
                mermaid_cache_dir: ctx.mermaid_cache_dir,
            },
            &image_lookup,
        );
        append_md(&mut doc, md);
        doc.lines.push(String::new());
    }

    if !item.timeline.is_empty() {
        let div_prefix = format!(
            "{C_BORDER}─── {BOLD}{}Activity ({}){RST} ",
            fg_rgb(216, 222, 233),
            item.timeline.len(),
        );
        let tail_len = width.saturating_sub(styled_width(&div_prefix)).max(3);
        doc.lines.push(format!(
            "{div_prefix}{C_BORDER}{}{RST}",
            "─".repeat(tail_len)
        ));
        doc.lines.push(String::new());

        for entry in &item.timeline {
            let age = rel_time(&entry.created_at, now_unix);
            doc.comment_lines.push(doc.lines.len());
            if let Some(collapse_lbl) = config.match_collapse_rule(&entry.author, &entry.body)
                && hide_collapsed
            {
                doc.hidden_count += 1;
                let line = format!(
                    "{DIM}{C_MUTED}▸ @{} · {age}  [{collapse_lbl} — press t to show]{RST}",
                    entry.author
                );
                doc.lines.extend(wrap_ansi_line(&line, width));
                doc.lines.push(String::new());
                continue;
            }
            let author_color = if config.is_bot_author(&entry.author) {
                C_PURPLE
            } else {
                C_GREEN
            };
            let mut hdr = format!("{BOLD}{author_color}@{}{RST}", entry.author);
            if entry.review_state == "APPROVED" {
                hdr.push_str("  ");
                hdr.push_str(&pill("APPROVED", Some("#2da44e"), (45, 164, 78)));
            } else if entry.review_state == "CHANGES_REQUESTED" {
                hdr.push_str(&format!(
                    "  {C_RED}{BOLD}{}CHANGES REQUESTED{RST}",
                    ul_curly_rgb(248, 81, 73)
                ));
            } else if !entry.review_state.is_empty() {
                hdr.push_str(&format!("  {C_MUTED}[{}]{RST}", entry.review_state));
            }
            hdr.push_str(&format!("  {DIM}{ITALIC}{C_MUTED}{age}{RST}"));
            doc.lines.extend(wrap_ansi_line(&hdr, width));
            if !entry.body.trim().is_empty() {
                let md = render_markdown(
                    &entry.body,
                    MarkdownOpts {
                        width,
                        linear_workspace: &config.default_linear_workspace,
                        indent: "  ",
                        ignored_prefixes,
                        show_images,
                        cell,
                        image_base_dir: None,
                        max_diagram_rows: ctx.max_diagram_rows,
                        mermaid_cache_dir: ctx.mermaid_cache_dir,
                    },
                    &image_lookup,
                );
                append_md(&mut doc, md);
            }
            doc.lines.push(String::new());
        }
    }

    doc
}

fn pr_status_pill(status: &str) -> String {
    match status.trim().to_ascii_lowercase().as_str() {
        "" => String::new(),
        "merged" => pill("MERGED", Some("#8957e5"), (137, 87, 229)),
        "closed" => pill("CLOSED", Some("#cf222e"), (207, 34, 46)),
        "draft" => pill("DRAFT", Some("#656d76"), (101, 109, 118)),
        "open" | "inreview" | "in_review" => pill("OPEN", Some("#2da44e"), (45, 164, 78)),
        other => pill(&other.to_ascii_uppercase(), None, (94, 129, 172)),
    }
}

fn clean_attachment_title<'a>(raw_title: &'a str, num: u64, gh_ref: &str) -> &'a str {
    let t = raw_title.trim();
    if t.is_empty()
        || t.eq_ignore_ascii_case(gh_ref)
        || t.eq_ignore_ascii_case(&format!("#{num}"))
        || t.eq_ignore_ascii_case(&format!("PR #{num}"))
    {
        ""
    } else {
        t
    }
}

fn push_card_lines(lines: &mut Vec<String>, content: &str, inner_w: usize) {
    for wl in wrap_ansi_line(content, inner_w) {
        lines.push(format!(
            "{C_BORDER}│ {RST}{}{C_BORDER} │{RST}",
            fit_ansi(&wl, inner_w, "")
        ));
    }
}

fn append_md(doc: &mut RenderedDoc, md: crate::markdown::RenderedMarkdown) {
    let base = doc.lines.len();
    for mut im in md.placements {
        im.start_line += base;
        doc.placements.push(im);
    }
    for u in md.referenced_images {
        if !doc.referenced_images.contains(&u) {
            doc.referenced_images.push(u);
        }
    }
    for (key, source) in md.mermaid_blocks {
        if !doc.mermaid_blocks.iter().any(|(k, _)| k == &key) {
            doc.mermaid_blocks.push((key, source));
        }
    }
    doc.lines.extend(md.lines);
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Exhaustively prove over ALL possible parent graphs of up to 4 comments
    /// (including self-loops `0 -> 0` and cycles `0 -> 1 -> 2 -> 0`) that
    /// `order_threaded_indices` terminates, visits every comment **exactly once**,
    /// and clamps indentation depth to `0..=2`.
    #[kani::proof]
    #[kani::unwind(8)]
    fn threaded_comments_visit_every_node_once_even_with_cycles() {
        let sorted = [0usize, 1, 2];
        let p0: usize = kani::any();
        let p1: usize = kani::any();
        let p2: usize = kani::any();
        kani::assume(p0 <= 3 && p1 <= 3 && p2 <= 3);
        let parent_of = [
            (p0 < 3).then_some(p0),
            (p1 < 3).then_some(p1),
            (p2 < 3).then_some(p2),
        ];

        let mut visited = [false; 3];
        let mut stack = [(0usize, 0usize); 9];
        let mut out = [(0usize, 0usize); 3];
        let len = order_threaded_into(&sorted, &parent_of, &mut visited, &mut stack, &mut out);
        assert_eq!(len, 3);

        let mut seen = [false; 3];
        for &(idx, depth) in &out[..len] {
            assert!(idx < 3);
            assert!(depth <= 2);
            assert!(!seen[idx], "comment visited twice");
            seen[idx] = true;
        }
        assert!(seen[0] && seen[1] && seen[2]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rel_time_formats_buckets() {
        let now = parse_iso8601_utc("2026-06-15T12:00:00Z").unwrap();
        assert_eq!(rel_time("2026-06-15T11:59:30Z", now), "just now");
        assert_eq!(rel_time("2026-06-15T11:50:00Z", now), "10m ago");
        assert_eq!(rel_time("2026-06-15T09:00:00Z", now), "3h ago");
        assert_eq!(rel_time("2026-06-10T12:00:00Z", now), "5d ago");
        assert_eq!(rel_time("2025-01-01T00:00:00Z", now), "2025-01-01");
    }

    #[test]
    fn order_threaded_comments_handles_cycles_and_nesting() {
        let comments = vec![
            LinearComment {
                id: "a".into(),
                parent_id: Some("b".into()),
                author: "x".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                body: "cycle a".into(),
            },
            LinearComment {
                id: "b".into(),
                parent_id: Some("a".into()),
                author: "y".into(),
                created_at: "2026-01-02T00:00:00Z".into(),
                body: "cycle b".into(),
            },
            LinearComment {
                id: "root".into(),
                parent_id: None,
                author: "z".into(),
                created_at: "2026-01-03T00:00:00Z".into(),
                body: "root".into(),
            },
            LinearComment {
                id: "child".into(),
                parent_id: Some("root".into()),
                author: "w".into(),
                created_at: "2026-01-04T00:00:00Z".into(),
                body: "child".into(),
            },
        ];
        let ordered = order_threaded_comments(&comments);
        assert_eq!(ordered.len(), 4);
        assert_eq!(ordered[0], (2, 0));
        assert_eq!(ordered[1], (3, 1));
    }

    #[test]
    fn render_linear_issue_displays_label_pills() {
        let cfg = Config::default();
        let ignored = cfg.ignored_prefixes();
        let issue = LinearIssue {
            id: "uuid-1".into(),
            identifier: "DEV-99".into(),
            title: "Show Linear labels".into(),
            url: "https://linear.app/acme/issue/DEV-99".into(),
            state_name: "In Progress".into(),
            state_color: "#f2c94c".into(),
            project: String::new(),
            cycle: String::new(),
            branch_name: String::new(),
            description: String::new(),
            labels: vec![
                crate::model::LinearLabel {
                    name: "Bug".into(),
                    color: "#eb5757".into(),
                },
                crate::model::LinearLabel {
                    name: "High Priority".into(),
                    color: "#f2994a".into(),
                },
            ],
            parent: None,
            blocked_by: Vec::new(),
            blocking: Vec::new(),
            children: Vec::new(),
            attachments: Vec::new(),
            comments: Vec::new(),
        };
        let ctx = RenderContext {
            width: 80,
            workspace: "acme",
            config: &cfg,
            ignored_prefixes: &ignored,
            hide_collapsed: true,
            show_images: false,
            cell: CellMetrics::default(),
            now_unix: 0,
            max_diagram_rows: 36,
            mermaid_cache_dir: None,
            checks_summary: None,
        };
        let doc = render_linear_issue(&issue, ctx, |_| ImageSlot::Failed);
        let plain: String = doc
            .lines
            .iter()
            .map(|l| crate::ansi::strip_ansi(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("Bug"));
        assert!(plain.contains("High Priority"));
    }
}
