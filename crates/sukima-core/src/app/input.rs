//! Keyboard & mouse input routing, command palette, search, diff cursor, and review drafting.

use super::{AppState, Effect, GotoCandidate, Overlay};
use crate::ansi::strip_ansi;
use crate::diff::{
    DiffFileCategory, DiffRowMeta, PendingCommentTarget, ReviewVerdict, clamp_cursor_and_scroll,
    classify_diff_file, format_agent_prompt_for_review, format_agent_prompt_for_selection,
    normalize_diff_selection,
};
use crate::input::{InputEvent, KeyEvent};
use crate::model::{Tab, TabPayload, extract_linked_items, index_diff_files};
use crate::target::{Target, TargetKind};
use std::collections::BTreeSet;

impl AppState {
    pub(super) fn on_input(&mut self, ev: InputEvent) -> Vec<Effect> {
        let body_rows = self.body_rows();
        let half = (body_rows / 2).max(1);

        if self.goto_mode {
            return self.on_goto_input(ev);
        }
        if self.search_mode {
            return self.on_search_input(ev);
        }
        if self.overlay.is_some() {
            return self.on_overlay_input(ev);
        }

        match ev {
            InputEvent::WheelDown(n) => {
                self.scroll_by((n as isize).saturating_mul(2));
                self.clamp_diff_cursor_into_viewport();
                Vec::new()
            }
            InputEvent::WheelUp(n) => {
                self.scroll_by(-((n as isize).saturating_mul(2)));
                self.clamp_diff_cursor_into_viewport();
                Vec::new()
            }
            InputEvent::Click { row, .. } => {
                if self.is_structured_diff_active() && row >= 2 {
                    let body_row = usize::from(row.saturating_sub(2));
                    if body_row < body_rows {
                        let target_line = self.scroll_pos[Tab::Diff.index()] + body_row;
                        self.move_diff_cursor_to(target_line);
                    }
                }
                Vec::new()
            }
            InputEvent::Key(key) => match key {
                KeyEvent::Char('Q') | KeyEvent::CtrlC => vec![Effect::Quit],
                KeyEvent::Char('q') => {
                    if self.pending_review.has_unsaved_work() {
                        let n = self.pending_review.comments.len();
                        self.status_msg = if n > 0 {
                            format!("{n} pending review draft(s) — R:submit or Q:discard & quit")
                        } else {
                            "Unsaved review summary — R:submit or Q:discard & quit".to_owned()
                        };
                        Vec::new()
                    } else {
                        vec![Effect::Quit]
                    }
                }
                KeyEvent::Esc => {
                    if self.diff_visual_anchor.is_some() {
                        self.diff_visual_anchor = None;
                        self.status_msg = "Selection cleared".to_owned();
                        Vec::new()
                    } else if !self.search_query.is_empty() {
                        self.search_query.clear();
                        self.search_matches.clear();
                        self.search_match_pos = None;
                        self.status_msg = "Search cleared".to_owned();
                        Vec::new()
                    } else if self.pending_review.has_unsaved_work() {
                        self.status_msg =
                            "Pending review drafts — R:submit or Q:discard & quit".to_owned();
                        Vec::new()
                    } else {
                        vec![Effect::Quit]
                    }
                }
                KeyEvent::Char('j') | KeyEvent::Down => {
                    if self.is_structured_diff_active() {
                        self.move_diff_cursor_by(1);
                    } else {
                        self.scroll_by(1);
                    }
                    Vec::new()
                }
                KeyEvent::Char('k') | KeyEvent::Up => {
                    if self.is_structured_diff_active() {
                        self.move_diff_cursor_by(-1);
                    } else {
                        self.scroll_by(-1);
                    }
                    Vec::new()
                }
                KeyEvent::Char(' ') | KeyEvent::PgDn => {
                    if self.is_structured_diff_active() {
                        self.move_diff_cursor_by(body_rows as isize);
                    } else {
                        self.scroll_by(body_rows as isize);
                    }
                    Vec::new()
                }
                KeyEvent::Char('b') | KeyEvent::PgUp => {
                    if self.is_structured_diff_active() {
                        self.move_diff_cursor_by(-(body_rows as isize));
                    } else {
                        self.scroll_by(-(body_rows as isize));
                    }
                    Vec::new()
                }
                KeyEvent::CtrlD => {
                    if self.is_structured_diff_active() {
                        self.move_diff_cursor_by(half as isize);
                    } else {
                        self.scroll_by(half as isize);
                    }
                    Vec::new()
                }
                KeyEvent::CtrlU => {
                    if self.is_structured_diff_active() {
                        self.move_diff_cursor_by(-(half as isize));
                    } else {
                        self.scroll_by(-(half as isize));
                    }
                    Vec::new()
                }
                KeyEvent::Char('g') | KeyEvent::Home => {
                    if self.is_structured_diff_active() {
                        self.move_diff_cursor_to(0);
                    } else {
                        self.scroll_pos[self.active_tab.index()] = 0;
                    }
                    self.status_msg.clear();
                    Vec::new()
                }
                KeyEvent::Char('G') | KeyEvent::End => {
                    if self.is_structured_diff_active() {
                        self.move_diff_cursor_to(usize::MAX / 2);
                    } else {
                        self.scroll_pos[self.active_tab.index()] = usize::MAX / 2;
                    }
                    self.status_msg.clear();
                    Vec::new()
                }
                KeyEvent::Char(']') => {
                    self.jump_comment(true);
                    Vec::new()
                }
                KeyEvent::Char('[') => {
                    self.jump_comment(false);
                    Vec::new()
                }
                KeyEvent::Char('V') if self.is_structured_diff_active() => {
                    if self.diff_visual_anchor.is_some() {
                        self.diff_visual_anchor = None;
                        self.status_msg = "Selection cleared".to_owned();
                    } else {
                        let cursor = self.diff_cursor;
                        let is_code = matches!(
                            self.ensure_rendered_diff().row_meta.get(cursor),
                            Some(DiffRowMeta::CodeLine { .. })
                        );
                        if is_code {
                            self.diff_visual_anchor = Some(cursor);
                            self.status_msg =
                                "Visual select: j/k to extend, c:comment, Esc:cancel".to_owned();
                        } else {
                            self.status_msg =
                                "Move cursor onto a diff code line to select range".to_owned();
                        }
                    }
                    Vec::new()
                }
                KeyEvent::Char('x') if self.is_structured_diff_active() => {
                    let cursor = self.diff_cursor;
                    let draft_id = match self.ensure_rendered_diff().row_meta.get(cursor) {
                        Some(DiffRowMeta::PendingDraft { draft_id }) => Some(*draft_id),
                        _ => None,
                    };
                    if let Some(id) = draft_id {
                        self.pending_review.remove_comment(id);
                        self.invalidate_diff_cache();
                        self.status_msg = "Draft removed".to_owned();
                    } else {
                        self.status_msg = "Move cursor onto a pending draft to delete".to_owned();
                    }
                    Vec::new()
                }
                KeyEvent::Char('R') if self.target.kind == TargetKind::GitHubPr => {
                    self.diff_visual_anchor = None;
                    self.overlay = Some(Overlay::Review { idx: 0 });
                    self.status_msg.clear();
                    Vec::new()
                }
                KeyEvent::Char('a') if self.is_structured_diff_active() => {
                    self.send_diff_to_agent()
                }
                KeyEvent::Char('z') if self.is_structured_diff_active() => {
                    let cursor = self.diff_cursor;
                    let path =
                        self.ensure_rendered_diff()
                            .row_meta
                            .get(cursor)
                            .and_then(|m| match m {
                                DiffRowMeta::FileHeader { path }
                                | DiffRowMeta::HunkHeader { path, .. }
                                | DiffRowMeta::CodeLine { path, .. }
                                | DiffRowMeta::ReviewThread { path, .. } => Some(path.clone()),
                                _ => None,
                            });
                    if let Some(path) = path {
                        let currently_folded = match self.diff_fold_overrides.get(&path).copied() {
                            Some(v) => v,
                            None => {
                                self.hide_collapsed
                                    && classify_diff_file(&path) == DiffFileCategory::Generated
                            }
                        };
                        let next_folded = !currently_folded;
                        self.diff_fold_overrides.insert(path.clone(), next_folded);
                        self.diff_visual_anchor = None;
                        self.invalidate_diff_cache();
                        if let Some(&header_row) = self.ensure_rendered_diff().file_lines.get(&path)
                        {
                            self.move_diff_cursor_to(header_row);
                        }
                        self.status_msg = if next_folded {
                            format!("Folded {path}")
                        } else {
                            format!("Expanded {path}")
                        };
                    }
                    Vec::new()
                }
                KeyEvent::Char('t') => {
                    self.hide_collapsed = !self.hide_collapsed;
                    self.diff_fold_overrides.clear();
                    self.invalidate_render_cache();
                    if !self.search_query.is_empty() {
                        self.recompute_search();
                    }
                    self.status_msg = if self.is_structured_diff_active() {
                        if self.hide_collapsed {
                            "Resolved threads & generated files hidden".to_owned()
                        } else {
                            "Resolved threads & generated files shown".to_owned()
                        }
                    } else if self.hide_collapsed {
                        "Collapsed comments hidden".to_owned()
                    } else {
                        "Collapsed comments shown".to_owned()
                    };
                    Vec::new()
                }
                KeyEvent::Char('i') => {
                    self.show_images = !self.show_images;
                    self.invalidate_render_cache();
                    self.status_msg = if self.show_images {
                        "Images ON".to_owned()
                    } else {
                        "Images OFF".to_owned()
                    };
                    if self.show_images {
                        let tab = self.active_tab;
                        let mut effects = Vec::new();
                        self.enqueue_media_effects(tab, &mut effects);
                        effects
                    } else {
                        Vec::new()
                    }
                }
                KeyEvent::Char('m') => {
                    self.mouse_enabled = !self.mouse_enabled;
                    self.status_msg = if self.mouse_enabled {
                        "Mouse wheel ON".to_owned()
                    } else {
                        "Mouse wheel OFF (select text)".to_owned()
                    };
                    vec![Effect::SetMouse(self.mouse_enabled)]
                }
                KeyEvent::Char('y') => {
                    let copy = if self.target.url.is_empty() {
                        self.target.title.clone()
                    } else {
                        self.target.url.clone()
                    };
                    self.status_msg = "Copied URL (OSC 52)".to_owned();
                    vec![Effect::CopyClipboard(copy)]
                }
                KeyEvent::Char('/') => {
                    self.search_origin_scroll = self.scroll_pos[self.active_tab.index()];
                    self.search_mode = true;
                    self.search_input.clear();
                    self.status_msg.clear();
                    Vec::new()
                }
                KeyEvent::Char('n') => {
                    self.jump_search(true);
                    Vec::new()
                }
                KeyEvent::Char('N') => {
                    self.jump_search(false);
                    Vec::new()
                }
                KeyEvent::Char('l') => {
                    let items = self.cache[self.active_tab.index()]
                        .as_ref()
                        .map(|p| extract_linked_items(p, &self.target, &self.ignored_prefixes))
                        .unwrap_or_default();
                    if items.is_empty() {
                        self.status_msg = "No linked issues/PRs".to_owned();
                    } else {
                        self.overlay = Some(Overlay::Links { items, idx: 0 });
                    }
                    Vec::new()
                }
                KeyEvent::Backspace => self.go_back(),
                KeyEvent::Char('C')
                    if matches!(
                        self.target.kind,
                        TargetKind::GitHubPr | TargetKind::GitHubIssue | TargetKind::LinearIssue
                    ) =>
                {
                    vec![Effect::LaunchEditor(self.target.clone())]
                }
                KeyEvent::Char('c')
                    if matches!(
                        self.target.kind,
                        TargetKind::GitHubPr | TargetKind::GitHubIssue | TargetKind::LinearIssue
                    ) =>
                {
                    if self.is_structured_diff_active() {
                        self.start_diff_comment()
                    } else {
                        vec![Effect::LaunchEditor(self.target.clone())]
                    }
                }
                KeyEvent::Char('e')
                    if self.target.kind == TargetKind::MarkdownFile
                        && !self.target.file_path.is_empty() =>
                {
                    vec![Effect::EditFile(self.target.file_path.clone())]
                }
                KeyEvent::Char('f') if self.target.kind == TargetKind::GitHubPr => {
                    self.active_tab = Tab::Diff;
                    let mut effects = Vec::new();
                    if self.cache[Tab::Diff.index()].is_none() && !self.loading[Tab::Diff.index()] {
                        effects.extend(self.refresh_tab(Tab::Diff));
                    }
                    let files = match &self.cache[Tab::Diff.index()] {
                        Some(TabPayload::Diff { files, .. }) => files.clone(),
                        _ => Vec::new(),
                    };
                    let indexed = if self.is_structured_diff_active() {
                        let fl = self.ensure_rendered_diff().file_lines.clone();
                        files
                            .into_iter()
                            .map(|mut df| {
                                df.line = fl.get(&df.path).copied().unwrap_or(0);
                                df
                            })
                            .collect::<Vec<_>>()
                    } else {
                        let doc = self.ensure_rendered(Tab::Diff);
                        index_diff_files(&doc.lines, &files)
                    };
                    if indexed.is_empty() {
                        self.status_msg = if self.loading[Tab::Diff.index()] {
                            "Diff still loading…".to_owned()
                        } else {
                            "No changed files".to_owned()
                        };
                    } else {
                        self.overlay = Some(Overlay::DiffFiles {
                            items: indexed,
                            idx: 0,
                        });
                    }
                    effects
                }
                KeyEvent::Char('r') => {
                    self.status_msg = "Refreshing…".to_owned();
                    self.refresh_tab(self.active_tab)
                }
                KeyEvent::Char('?') => {
                    self.overlay = Some(Overlay::Help { scroll: 0 });
                    self.status_msg.clear();
                    Vec::new()
                }
                KeyEvent::Char('O' | ':') | KeyEvent::CtrlK => {
                    self.goto_mode = true;
                    self.goto_input.clear();
                    self.goto_selected = None;
                    self.status_msg.clear();
                    Vec::new()
                }
                KeyEvent::Char('o') => {
                    if self.target.url.is_empty() {
                        self.status_msg = "No URL available".to_owned();
                        Vec::new()
                    } else {
                        self.status_msg = "Opening in browser…".to_owned();
                        vec![Effect::OpenBrowser(self.target.url.clone())]
                    }
                }
                KeyEvent::Char('1') if self.target.kind == TargetKind::GitHubPr => {
                    self.select_tab(Tab::Overview)
                }
                KeyEvent::Char('2' | 'd') if self.target.kind == TargetKind::GitHubPr => {
                    self.select_tab(Tab::Diff)
                }
                KeyEvent::Char('3') if self.target.kind == TargetKind::GitHubPr => {
                    self.select_tab(Tab::Checks)
                }
                _ => Vec::new(),
            },
        }
    }

    fn on_goto_input(&mut self, ev: InputEvent) -> Vec<Effect> {
        let cands = self.goto_candidates();
        match ev {
            InputEvent::WheelDown(_) | InputEvent::Key(KeyEvent::Down | KeyEvent::CtrlN) => {
                if !cands.is_empty() {
                    self.goto_selected = Some(match self.goto_selected {
                        None => 0,
                        Some(i) => (i + 1) % cands.len(),
                    });
                }
                return Vec::new();
            }
            InputEvent::WheelUp(_) | InputEvent::Key(KeyEvent::Up | KeyEvent::CtrlP) => {
                if !cands.is_empty() {
                    self.goto_selected = Some(match self.goto_selected {
                        None => cands.len() - 1,
                        Some(i) => (i + cands.len() - 1) % cands.len(),
                    });
                }
                return Vec::new();
            }
            InputEvent::Key(key) => match key {
                KeyEvent::Esc | KeyEvent::CtrlC => {
                    self.goto_mode = false;
                    self.goto_input.clear();
                    self.goto_selected = None;
                }
                KeyEvent::Tab => {
                    let pick = self.goto_selected.unwrap_or(0);
                    if let Some(c) = cands.get(pick) {
                        self.goto_input = c.display_id.clone();
                        self.goto_selected = None;
                    }
                }
                KeyEvent::Enter => {
                    self.goto_mode = false;
                    let sel = self.goto_selected.take();
                    let raw = core::mem::take(&mut self.goto_input);
                    let trimmed = raw.trim();

                    // 1. Explicit selection from the suggestion list takes priority.
                    if let Some(idx) = sel
                        && let Some(chosen) = cands.get(idx)
                    {
                        let next = Target::parse(&chosen.target, &self.target.linear_workspace);
                        if next.canonical_id() == self.target.canonical_id() {
                            self.status_msg = format!("Already viewing {}", self.target.title);
                            return Vec::new();
                        }
                        return self.switch_to_target(next);
                    }

                    if trimmed.is_empty() {
                        return Vec::new();
                    }

                    // 2. Direct target resolution (`DEV-123`, `123`, `PR#42`, `README.md`, URL).
                    let cwd_ref = self
                        .cwd_github_repo
                        .as_ref()
                        .map(|(o, r)| (o.as_str(), r.as_str()));
                    if let Some(next) =
                        Target::resolve_jump_with_repo(trimmed, &self.target, cwd_ref)
                    {
                        if next.canonical_id() == self.target.canonical_id() {
                            self.status_msg = format!("Already viewing {}", self.target.title);
                            return Vec::new();
                        }
                        return self.switch_to_target(next);
                    }

                    // 3. Fuzzy fallback: if the user typed a keyword matching a linked/recent item, jump!
                    if let Some(top_cand) = cands.first() {
                        let next = Target::parse(&top_cand.target, &self.target.linear_workspace);
                        if next.canonical_id() != self.target.canonical_id() {
                            return self.switch_to_target(next);
                        }
                    }

                    self.status_msg = "Invalid target (try DEV-123, #42, or URL)".to_owned();
                    return Vec::new();
                }
                KeyEvent::Backspace => {
                    self.goto_input.pop();
                    self.goto_selected = None;
                }
                KeyEvent::CtrlU => {
                    self.goto_input.clear();
                    self.goto_selected = None;
                }
                KeyEvent::CtrlW => {
                    pop_word(&mut self.goto_input);
                    self.goto_selected = None;
                }
                KeyEvent::Char(ch) if ch >= ' ' => {
                    self.goto_input.push(ch);
                    self.goto_selected = None;
                }
                _ => {}
            },
            _ => {}
        }
        Vec::new()
    }

    pub(super) fn goto_candidates(&self) -> Vec<GotoCandidate> {
        let mut out: Vec<GotoCandidate> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        seen.insert(self.target.canonical_id());

        // 1. Linked items from current page (PRs, blockers, sub-issues, parent, relative .md)
        if let Some(payload) = &self.cache[self.active_tab.index()] {
            for item in extract_linked_items(payload, &self.target, &self.ignored_prefixes) {
                let parsed = Target::parse(&item.target, &self.target.linear_workspace);
                let canon = parsed.canonical_id();
                if seen.insert(canon) {
                    out.push(GotoCandidate {
                        tag: item.tag,
                        label: item.label,
                        display_id: parsed.title,
                        target: item.target,
                    });
                }
            }
        }

        // 2. Recent history (in-memory first, then persisted)
        for frame in self.history.iter().rev() {
            let canon = frame.target.canonical_id();
            if seen.insert(canon) {
                let target_str = if frame.target.url.is_empty() {
                    frame.target.raw.clone()
                } else {
                    frame.target.url.clone()
                };
                out.push(GotoCandidate {
                    tag: "Recent".to_owned(),
                    label: frame.target.title.clone(),
                    display_id: frame.target.title.clone(),
                    target: target_str,
                });
            }
        }
        for entry in self.persisted_history.iter().rev() {
            if seen.insert(entry.canonical.clone()) {
                let parsed = Target::parse(&entry.raw, &entry.ws);
                out.push(GotoCandidate {
                    tag: "Recent".to_owned(),
                    label: parsed.title.clone(),
                    display_id: parsed.title,
                    target: entry.raw.clone(),
                });
            }
        }

        let q = self.goto_input.trim();
        if q.is_empty() {
            out.truncate(10);
            return out;
        }
        let mut scored: Vec<(usize, GotoCandidate)> = out
            .into_iter()
            .filter_map(|c| {
                let hay = format!("{} {} {} {}", c.tag, c.label, c.display_id, c.target);
                fuzzy_score(&hay, q).map(|sc| (sc, c))
            })
            .collect();
        scored.sort_by_key(|b| std::cmp::Reverse(b.0));
        scored.into_iter().take(8).map(|(_, c)| c).collect()
    }

    fn on_search_input(&mut self, ev: InputEvent) -> Vec<Effect> {
        let mut edited = false;
        match ev {
            InputEvent::Key(key) => match key {
                KeyEvent::Esc | KeyEvent::CtrlC => {
                    self.search_mode = false;
                    self.search_input.clear();
                    self.search_query.clear();
                    self.search_matches.clear();
                    self.search_match_pos = None;
                    self.scroll_pos[self.active_tab.index()] = self.search_origin_scroll;
                    self.status_msg.clear();
                    return Vec::new();
                }
                KeyEvent::Enter => {
                    self.search_mode = false;
                    self.search_query = self.search_input.trim().to_owned();
                    self.recompute_search();
                    if self.search_matches.is_empty() && !self.search_query.is_empty() {
                        self.status_msg = "No matches".to_owned();
                    } else {
                        self.status_msg.clear();
                    }
                    return Vec::new();
                }
                KeyEvent::Down | KeyEvent::CtrlN | KeyEvent::Tab => {
                    self.jump_search(true);
                    return Vec::new();
                }
                KeyEvent::Up | KeyEvent::CtrlP => {
                    self.jump_search(false);
                    return Vec::new();
                }
                KeyEvent::Backspace => {
                    self.search_input.pop();
                    edited = true;
                }
                KeyEvent::CtrlU => {
                    self.search_input.clear();
                    edited = true;
                }
                KeyEvent::CtrlW => {
                    pop_word(&mut self.search_input);
                    edited = true;
                }
                KeyEvent::Char(ch) if ch >= ' ' => {
                    self.search_input.push(ch);
                    edited = true;
                }
                _ => {}
            },
            InputEvent::WheelDown(_) => self.jump_search(true),
            InputEvent::WheelUp(_) => self.jump_search(false),
            InputEvent::Click { .. } => {}
        }

        if edited {
            self.search_query = self.search_input.trim().to_owned();
            self.recompute_search();
            if self.search_query.is_empty() {
                self.scroll_pos[self.active_tab.index()] = self.search_origin_scroll;
                self.search_match_pos = None;
            } else if !self.search_matches.is_empty() {
                let origin = self.search_origin_scroll;
                let pos = self
                    .search_matches
                    .iter()
                    .position(|&ln| ln >= origin)
                    .unwrap_or(0);
                self.search_match_pos = Some(pos);
                let target_ln = self.search_matches[pos];
                if self.is_structured_diff_active() {
                    self.move_diff_cursor_to(target_ln);
                } else {
                    self.scroll_pos[self.active_tab.index()] = target_ln.saturating_sub(1);
                }
            }
        }
        Vec::new()
    }

    fn on_overlay_input(&mut self, ev: InputEvent) -> Vec<Effect> {
        if matches!(self.overlay, Some(Overlay::Review { .. })) {
            return self.on_review_overlay_input(ev);
        }
        let body_rows = self.body_rows();
        match ev {
            InputEvent::Key(KeyEvent::Esc | KeyEvent::Char('q' | 'Q')) => {
                self.overlay = None;
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('?'))
                if matches!(self.overlay, Some(Overlay::Help { .. })) =>
            {
                self.overlay = None;
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('j') | KeyEvent::Down) | InputEvent::WheelDown(_) => {
                if let Some(ov) = &mut self.overlay {
                    match ov {
                        Overlay::Links { items, idx } if !items.is_empty() => {
                            *idx = (*idx + 1) % items.len();
                        }
                        Overlay::DiffFiles { items, idx } if !items.is_empty() => {
                            *idx = (*idx + 1) % items.len();
                        }
                        Overlay::Help { scroll } => {
                            *scroll = scroll.saturating_add(1);
                        }
                        _ => {}
                    }
                }
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('k') | KeyEvent::Up) | InputEvent::WheelUp(_) => {
                if let Some(ov) = &mut self.overlay {
                    match ov {
                        Overlay::Links { items, idx } if !items.is_empty() => {
                            *idx = (*idx + items.len() - 1) % items.len();
                        }
                        Overlay::DiffFiles { items, idx } if !items.is_empty() => {
                            *idx = (*idx + items.len() - 1) % items.len();
                        }
                        Overlay::Help { scroll } => {
                            *scroll = scroll.saturating_sub(1);
                        }
                        _ => {}
                    }
                }
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char(' ') | KeyEvent::PgDn) => {
                if let Some(Overlay::Help { scroll }) = &mut self.overlay {
                    *scroll = scroll.saturating_add(body_rows);
                }
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('b') | KeyEvent::PgUp) => {
                if let Some(Overlay::Help { scroll }) = &mut self.overlay {
                    *scroll = scroll.saturating_sub(body_rows);
                }
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('g') | KeyEvent::Home) => {
                if let Some(Overlay::Help { scroll }) = &mut self.overlay {
                    *scroll = 0;
                }
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('G') | KeyEvent::End) => {
                if let Some(Overlay::Help { scroll }) = &mut self.overlay {
                    *scroll = usize::MAX / 2;
                }
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Enter) => {
                let Some(ov) = self.overlay.take() else {
                    return Vec::new();
                };
                match ov {
                    Overlay::Links { items, idx } => {
                        if let Some(chosen) = items.get(idx) {
                            self.switch_target(&chosen.target)
                        } else {
                            Vec::new()
                        }
                    }
                    Overlay::DiffFiles { items, idx } => {
                        if let Some(chosen) = items.get(idx) {
                            self.scroll_pos[Tab::Diff.index()] = chosen.line;
                            self.diff_cursor = chosen.line;
                            self.diff_visual_anchor = None;
                            self.status_msg = chosen.path.clone();
                        }
                        Vec::new()
                    }
                    Overlay::Help { .. } | Overlay::Review { .. } => Vec::new(),
                }
            }
            InputEvent::Key(KeyEvent::Char('o'))
                if matches!(self.overlay, Some(Overlay::Links { .. })) =>
            {
                let url = match &self.overlay {
                    Some(Overlay::Links { items, idx }) => items.get(*idx).map(|it| {
                        let parsed = Target::parse(&it.target, &self.target.linear_workspace);
                        parsed.url
                    }),
                    _ => None,
                };
                self.overlay = None;
                match url {
                    Some(u) if !u.is_empty() => {
                        self.status_msg = "Opening in browser…".to_owned();
                        vec![Effect::OpenBrowser(u)]
                    }
                    _ => {
                        self.status_msg = "No URL available".to_owned();
                        Vec::new()
                    }
                }
            }
            _ => Vec::new(),
        }
    }

    fn on_review_overlay_input(&mut self, ev: InputEvent) -> Vec<Effect> {
        let total_rows = 3 + self.pending_review.comments.len(); // 0:Verdict, 1:Summary, 2..2+N:Comments, 2+N:Submit
        let cur_idx = match self.overlay {
            Some(Overlay::Review { idx }) => idx.min(total_rows - 1),
            _ => return Vec::new(),
        };
        let set_idx = |ov: &mut Option<Overlay>, next: usize| {
            *ov = Some(Overlay::Review {
                idx: next.min(total_rows - 1),
            });
        };

        match ev {
            InputEvent::Key(KeyEvent::Esc | KeyEvent::Char('q' | 'Q' | 'R')) => {
                self.overlay = None;
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('j') | KeyEvent::Down) | InputEvent::WheelDown(_) => {
                set_idx(&mut self.overlay, (cur_idx + 1) % total_rows);
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('k') | KeyEvent::Up) | InputEvent::WheelUp(_) => {
                set_idx(&mut self.overlay, (cur_idx + total_rows - 1) % total_rows);
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('1')) => {
                self.pending_review.verdict = ReviewVerdict::Comment;
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('2')) => {
                self.pending_review.verdict = ReviewVerdict::Approve;
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('3')) => {
                self.pending_review.verdict = ReviewVerdict::RequestChanges;
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('l') | KeyEvent::Right | KeyEvent::Tab) => {
                self.pending_review.verdict = self.pending_review.verdict.next();
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('h') | KeyEvent::Left) => {
                self.pending_review.verdict = self.pending_review.verdict.prev();
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char(' ')) if cur_idx == 0 => {
                self.pending_review.verdict = self.pending_review.verdict.next();
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('s')) => vec![Effect::LaunchReviewSummaryEditor {
                target: self.target.clone(),
                initial_summary: self.pending_review.summary.clone(),
                verdict: self.pending_review.verdict,
                pending_count: self.pending_review.comments.len(),
            }],
            InputEvent::Key(KeyEvent::Char('e')) => {
                if cur_idx == 1 {
                    vec![Effect::LaunchReviewSummaryEditor {
                        target: self.target.clone(),
                        initial_summary: self.pending_review.summary.clone(),
                        verdict: self.pending_review.verdict,
                        pending_count: self.pending_review.comments.len(),
                    }]
                } else if cur_idx >= 2 && cur_idx < 2 + self.pending_review.comments.len() {
                    let c = &self.pending_review.comments[cur_idx - 2];
                    vec![Effect::LaunchReviewCommentEditor {
                        target: self.target.clone(),
                        draft_id: Some(c.id),
                        comment_target: c.target.clone(),
                        initial_body: c.body.clone(),
                        context_snippet: c.context_snippet.clone(),
                    }]
                } else {
                    Vec::new()
                }
            }
            InputEvent::Key(KeyEvent::Char('d' | 'x')) => {
                if cur_idx >= 2 && cur_idx < 2 + self.pending_review.comments.len() {
                    let id = self.pending_review.comments[cur_idx - 2].id;
                    self.pending_review.remove_comment(id);
                    self.invalidate_diff_cache();
                    let next_total = 3 + self.pending_review.comments.len();
                    self.overlay = Some(Overlay::Review {
                        idx: cur_idx.min(next_total - 1),
                    });
                    self.status_msg = "Draft removed".to_owned();
                } else if cur_idx == 1 && !self.pending_review.summary.is_empty() {
                    self.pending_review.summary.clear();
                    self.status_msg = "Summary cleared".to_owned();
                }
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('D')) => {
                self.pending_review.clear();
                self.invalidate_diff_cache();
                self.overlay = Some(Overlay::Review { idx: 0 });
                self.status_msg = "Discarded all pending drafts".to_owned();
                Vec::new()
            }
            InputEvent::Key(KeyEvent::Char('a')) => {
                if let Some(prompt) =
                    format_agent_prompt_for_review(&self.target.title, &self.pending_review)
                {
                    self.overlay = None;
                    self.status_msg = "Sending review notes to agent…".to_owned();
                    vec![Effect::SendToAgent { prompt }]
                } else {
                    self.status_msg = "Nothing to send (add a summary or comment first)".to_owned();
                    Vec::new()
                }
            }
            InputEvent::Key(KeyEvent::Char('S')) => self.submit_review_effects(),
            InputEvent::Key(KeyEvent::Enter) => {
                if cur_idx == 0 {
                    self.pending_review.verdict = self.pending_review.verdict.next();
                    Vec::new()
                } else if cur_idx == 1 {
                    vec![Effect::LaunchReviewSummaryEditor {
                        target: self.target.clone(),
                        initial_summary: self.pending_review.summary.clone(),
                        verdict: self.pending_review.verdict,
                        pending_count: self.pending_review.comments.len(),
                    }]
                } else if cur_idx >= 2 && cur_idx < 2 + self.pending_review.comments.len() {
                    let id = self.pending_review.comments[cur_idx - 2].id;
                    self.overlay = None;
                    self.active_tab = Tab::Diff;
                    if let Some(&row) = self.ensure_rendered_diff().draft_lines.get(&id) {
                        self.move_diff_cursor_to(row);
                    }
                    Vec::new()
                } else {
                    self.submit_review_effects()
                }
            }
            _ => Vec::new(),
        }
    }

    fn submit_review_effects(&mut self) -> Vec<Effect> {
        if self.pending_review.verdict == ReviewVerdict::Comment
            && self.pending_review.summary.trim().is_empty()
            && self.pending_review.comments.is_empty()
        {
            self.status_msg = "Add a summary/comment or select APPROVE".to_owned();
            return Vec::new();
        }
        let head_sha = match &self.cache[Tab::Diff.index()] {
            Some(TabPayload::Diff { head_sha, .. }) => head_sha.clone(),
            _ => String::new(),
        };
        self.status_msg = "Submitting review…".to_owned();
        vec![Effect::SubmitReview {
            target: self.target.clone(),
            head_sha,
            review: self.pending_review.clone(),
        }]
    }

    fn move_diff_cursor_by(&mut self, delta: isize) {
        let next = (self.diff_cursor as isize).saturating_add(delta).max(0) as usize;
        self.move_diff_cursor_to(next);
    }

    pub(super) fn move_diff_cursor_to(&mut self, target_row: usize) {
        let total = self.ensure_rendered_diff().lines.len();
        let body_rows = self.body_rows();
        let (c, top) = clamp_cursor_and_scroll(
            target_row,
            self.scroll_pos[Tab::Diff.index()],
            total,
            body_rows,
        );
        self.diff_cursor = c;
        self.scroll_pos[Tab::Diff.index()] = top;
        if self.diff_visual_anchor.is_none() {
            self.status_msg.clear();
        }
    }

    fn clamp_diff_cursor_into_viewport(&mut self) {
        if !self.is_structured_diff_active() {
            return;
        }
        let total = self.ensure_rendered_diff().lines.len();
        if total == 0 {
            self.diff_cursor = 0;
            self.scroll_pos[Tab::Diff.index()] = 0;
            return;
        }
        let body_rows = self.body_rows();
        let max_top = total.saturating_sub(body_rows);
        let top = self.scroll_pos[Tab::Diff.index()].min(max_top);
        self.scroll_pos[Tab::Diff.index()] = top;
        let max_vis = (top + body_rows.saturating_sub(1)).min(total - 1);
        if self.diff_cursor < top {
            self.diff_cursor = top;
        } else if self.diff_cursor > max_vis {
            self.diff_cursor = max_vis;
        }
    }

    fn start_diff_comment(&mut self) -> Vec<Effect> {
        let cursor = self.diff_cursor;
        let anchor = self.diff_visual_anchor;
        let row_meta = self.ensure_rendered_diff().row_meta.clone();

        if anchor.is_none()
            && let Some(meta) = row_meta.get(cursor)
        {
            match meta {
                DiffRowMeta::PendingDraft { draft_id } => {
                    if let Some(existing) = self
                        .pending_review
                        .comments
                        .iter()
                        .find(|c| c.id == *draft_id)
                        .cloned()
                    {
                        return vec![Effect::LaunchReviewCommentEditor {
                            target: self.target.clone(),
                            draft_id: Some(existing.id),
                            comment_target: existing.target,
                            initial_body: existing.body,
                            context_snippet: existing.context_snippet,
                        }];
                    }
                }
                DiffRowMeta::ReviewThread {
                    thread_id,
                    path,
                    side,
                    line,
                    reply_to_author,
                } => {
                    let snippet = match &self.cache[Tab::Diff.index()] {
                        Some(TabPayload::Diff { threads, .. }) => threads
                            .iter()
                            .find(|t| t.id == *thread_id)
                            .and_then(|t| t.comments.last())
                            .map(|c| {
                                c.body
                                    .lines()
                                    .take(6)
                                    .map(|l| format!("@{}: {l}", c.author))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        _ => Vec::new(),
                    };
                    return vec![Effect::LaunchReviewCommentEditor {
                        target: self.target.clone(),
                        draft_id: None,
                        comment_target: PendingCommentTarget::ThreadReply {
                            thread_id: thread_id.clone(),
                            path: path.clone(),
                            side: *side,
                            line: *line,
                            reply_to_author: reply_to_author.clone(),
                        },
                        initial_body: String::new(),
                        context_snippet: snippet,
                    }];
                }
                _ => {}
            }
        }

        match normalize_diff_selection(&row_meta, anchor, cursor) {
            Ok(sel) => vec![Effect::LaunchReviewCommentEditor {
                target: self.target.clone(),
                draft_id: None,
                comment_target: PendingCommentTarget::Inline {
                    path: sel.path,
                    side: sel.side,
                    line: sel.line,
                    start_line: sel.start_line,
                    start_side: sel.start_side,
                },
                initial_body: String::new(),
                context_snippet: sel.context_snippet,
            }],
            Err(msg) => {
                self.status_msg = msg;
                Vec::new()
            }
        }
    }

    fn send_diff_to_agent(&mut self) -> Vec<Effect> {
        let cursor = self.diff_cursor;
        let anchor = self.diff_visual_anchor;
        let row_meta = self.ensure_rendered_diff().row_meta.clone();

        if anchor.is_none()
            && let Some(DiffRowMeta::PendingDraft { draft_id }) = row_meta.get(cursor)
            && let Some(draft) = self
                .pending_review
                .comments
                .iter()
                .find(|c| c.id == *draft_id)
        {
            let mut prompt = format!(
                "Please address this review note on {} — `{}`:\n",
                self.target.title,
                draft.location_label()
            );
            if !draft.context_snippet.is_empty() {
                prompt.push_str("```diff\n");
                for line in &draft.context_snippet {
                    prompt.push_str(line);
                    prompt.push('\n');
                }
                prompt.push_str("```\n");
            }
            prompt.push_str(draft.body.trim());
            prompt.push('\n');
            self.status_msg = "Sending draft to agent…".to_owned();
            return vec![Effect::SendToAgent { prompt }];
        }

        match normalize_diff_selection(&row_meta, anchor, cursor) {
            Ok(sel) => {
                self.diff_visual_anchor = None;
                let prompt = format_agent_prompt_for_selection(&self.target.title, &sel);
                self.status_msg = "Sending selection to agent…".to_owned();
                vec![Effect::SendToAgent { prompt }]
            }
            Err(msg) => {
                self.status_msg = msg;
                Vec::new()
            }
        }
    }

    pub(super) fn recompute_search(&mut self) {
        self.search_matches.clear();
        self.search_match_pos = None;
        if self.search_query.is_empty() {
            return;
        }
        let low_q = self.search_query.to_ascii_lowercase();
        let tab = self.active_tab;
        let doc = self.ensure_rendered(tab);
        self.search_matches = doc
            .lines
            .iter()
            .enumerate()
            .filter_map(|(i, ln)| {
                strip_ansi(ln)
                    .to_ascii_lowercase()
                    .contains(&low_q)
                    .then_some(i)
            })
            .collect();
    }

    fn jump_search(&mut self, forward: bool) {
        if self.search_query.is_empty() {
            self.status_msg = "No active search (press /)".to_owned();
            return;
        }
        if self.search_matches.is_empty() {
            self.recompute_search();
        }
        if self.search_matches.is_empty() {
            self.status_msg = "No matches".to_owned();
            return;
        }
        let cur = self.scroll_pos[self.active_tab.index()];
        let next_pos = if forward {
            match self.search_matches.iter().position(|&ln| ln > cur) {
                Some(i) => {
                    self.status_msg.clear();
                    i
                }
                None => {
                    self.status_msg = "Wrapped to top".to_owned();
                    0
                }
            }
        } else {
            match self.search_matches.iter().rposition(|&ln| ln < cur) {
                Some(i) => {
                    self.status_msg.clear();
                    i
                }
                None => {
                    self.status_msg = "Wrapped to bottom".to_owned();
                    self.search_matches.len() - 1
                }
            }
        };
        self.search_match_pos = Some(next_pos);
        self.scroll_pos[self.active_tab.index()] = self.search_matches[next_pos].saturating_sub(1);
    }

    fn jump_comment(&mut self, forward: bool) {
        let tab = self.active_tab;
        let clines = self.ensure_rendered(tab).comment_lines.clone();
        if clines.is_empty() {
            self.status_msg = "No comments".to_owned();
            return;
        }
        if self.is_structured_diff_active() {
            let cur = self.diff_cursor;
            if forward {
                if let Some((i, &ln)) = clines.iter().enumerate().find(|(_, ln)| **ln > cur) {
                    self.move_diff_cursor_to(ln);
                    self.status_msg = format!("Thread {}/{}", i + 1, clines.len());
                } else {
                    self.status_msg = "Last thread".to_owned();
                }
            } else if let Some((i, &ln)) =
                clines.iter().enumerate().rev().find(|(_, ln)| **ln < cur)
            {
                self.move_diff_cursor_to(ln);
                self.status_msg = format!("Thread {}/{}", i + 1, clines.len());
            } else {
                self.move_diff_cursor_to(0);
                self.status_msg = "Top".to_owned();
            }
            return;
        }
        let cur = self.scroll_pos[tab.index()];
        if forward {
            if let Some((i, &ln)) = clines.iter().enumerate().find(|(_, ln)| **ln > cur + 1) {
                self.scroll_pos[tab.index()] = ln.saturating_sub(1);
                self.status_msg = format!("Comment {}/{}", i + 1, clines.len());
            } else {
                self.status_msg = "Last comment".to_owned();
            }
        } else if let Some((i, &ln)) = clines.iter().enumerate().rev().find(|(_, ln)| **ln < cur) {
            self.scroll_pos[tab.index()] = ln.saturating_sub(1);
            self.status_msg = format!("Comment {}/{}", i + 1, clines.len());
        } else {
            self.scroll_pos[tab.index()] = 0;
            self.status_msg = "Top".to_owned();
        }
    }
}

fn pop_word(buf: &mut String) {
    while buf.ends_with(|c: char| c.is_whitespace() || matches!(c, '/' | '-' | '#' | '!')) {
        buf.pop();
    }
    while buf.ends_with(|c: char| !c.is_whitespace() && !matches!(c, '/' | '-' | '#' | '!')) {
        buf.pop();
    }
}

fn fuzzy_score(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.to_ascii_lowercase();
    let n = needle.trim().to_ascii_lowercase();
    if n.is_empty() {
        return Some(1);
    }
    if let Some(pos) = h.find(&n) {
        return Some(1000usize.saturating_sub(pos));
    }
    let mut hi = h.chars();
    let mut matched = 0usize;
    let mut span = 0usize;
    let mut started = false;
    for nc in n.chars() {
        let mut found = false;
        for hc in hi.by_ref() {
            if started {
                span += 1;
            }
            if hc == nc {
                started = true;
                matched += 1;
                found = true;
                break;
            }
        }
        if !found {
            return None;
        }
    }
    Some(200usize.saturating_sub(span).saturating_add(matched))
}
