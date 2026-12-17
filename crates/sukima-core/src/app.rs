//! Pure Elm-style TUI application state machine implementing `spec/ViewerState.tla`.
//!
//! Every user interaction or async completion enters via `AppState::handle(AppEvent)`
//! and produces explicit `Vec<Effect>` commands for the imperative shell to execute.
//! Monotonic `(epoch, tab_gen[tab])` guards guarantee that out-of-order background
//! fetches (e.g. prefetched PR diff/checks or superseded refreshes) never corrupt
//! the active view.

use crate::ansi::{
    BOLD, C_BORDER, C_CYAN, C_GREEN, C_H3, C_MUTED, C_RED, C_YELLOW, DIM, RST, bg_rgb, clip_plain,
    fg_rgb, highlight_ansi_line, pad_ansi, pill, slice_plain_cols, strip_ansi, visible_width,
    wrap_ansi_line,
};
use crate::config::Config;
use crate::diff::{
    DiffRowMeta, PendingCommentTarget, PendingReview, RenderedDiff, ReviewVerdict,
    clamp_cursor_and_scroll, normalize_diff_selection, render_diff_doc,
};
use crate::input::{InputEvent, KeyEvent};
use crate::kitty::{
    CLEAR_PLACEMENTS_SEQ, CellMetrics, ImageDims, SYNC_BEGIN, SYNC_END, placement_seq,
    visible_placements,
};
use crate::markdown::ImageSlot;
use crate::model::{DiffFile, LinkedItem, Tab, TabPayload, extract_linked_items, index_diff_files};
use crate::render::{
    RenderContext, RenderedDoc, render_github_item, render_linear_issue, render_markdown_doc,
};
use crate::target::{Target, TargetKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Entry persisted to disk so `Backspace` works even across pane restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedHistoryEntry {
    pub raw: String,
    pub canonical: String,
    pub ws: String,
    pub tab: Tab,
}

/// Active overlay dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    Links { items: Vec<LinkedItem>, idx: usize },
    DiffFiles { items: Vec<DiffFile>, idx: usize },
    Review { idx: usize },
    Help { scroll: usize },
}

/// External event delivered by the shell crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEvent {
    Input(InputEvent),
    Resize {
        cols: u16,
        rows: u16,
        cell: CellMetrics,
    },
    FetchCompleted {
        epoch: u64,
        generation: u64,
        tab: Tab,
        result: Result<TabPayload, String>,
    },
    ImageLoaded {
        url: String,
        result: Result<ImageDims, String>,
    },
    CommentPosted {
        ok: bool,
        message: String,
    },
    /// Completed editing a local Markdown file in `$EDITOR`.
    FileEdited {
        ok: bool,
        message: String,
    },
    /// Completed drafting/editing a PR inline comment or thread reply in `$EDITOR`.
    ReviewCommentDrafted {
        draft_id: Option<u64>,
        comment_target: PendingCommentTarget,
        context_snippet: Vec<String>,
        body: Option<String>,
        cancelled: bool,
    },
    /// Completed editing the overall PR review summary in `$EDITOR`.
    ReviewSummaryEdited {
        summary: Option<String>,
        cancelled: bool,
    },
    /// Completed submitting the batch PR review to GitHub.
    ReviewSubmitted {
        ok: bool,
        message: String,
    },
    /// Periodic background tick requesting a silent stale-while-revalidate refresh.
    PollTick,
}

/// Side effects requested by the pure state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    FetchTab {
        epoch: u64,
        generation: u64,
        target: Target,
        tab: Tab,
        cols: u16,
        rows: u16,
    },
    FetchImage {
        url: String,
        linear_workspace: String,
    },
    CopyClipboard(String),
    OpenBrowser(String),
    LaunchEditor(Target),
    LaunchReviewCommentEditor {
        target: Target,
        draft_id: Option<u64>,
        comment_target: PendingCommentTarget,
        initial_body: String,
        context_snippet: Vec<String>,
    },
    LaunchReviewSummaryEditor {
        target: Target,
        initial_summary: String,
        verdict: ReviewVerdict,
        pending_count: usize,
    },
    SubmitReview {
        target: Target,
        head_sha: String,
        review: PendingReview,
    },
    EditFile(String),
    PersistHistory(Vec<PersistedHistoryEntry>),
    SetMouse(bool),
    Quit,
}

#[derive(Debug, Clone)]
struct HistoryFrame {
    target: Target,
    tab: Tab,
    scroll_pos: [usize; 3],
}

/// Pure TUI state machine.
#[derive(Debug)]
pub struct AppState {
    pub config: Config,
    ignored_prefixes: BTreeSet<String>,

    pub target: Target,
    pub active_tab: Tab,
    pub epoch: u64,
    pub tab_gen: [u64; 3],
    pub cache: [Option<TabPayload>; 3],
    pub loading: [bool; 3],
    pub scroll_pos: [usize; 3],

    pub cols: u16,
    pub rows: u16,
    pub cell: CellMetrics,
    pub now_unix: i64,

    pub hide_collapsed: bool,
    pub show_images: bool,
    pub mouse_enabled: bool,

    pub search_mode: bool,
    pub search_input: String,
    pub search_query: String,
    pub search_matches: Vec<usize>,
    pub search_match_pos: Option<usize>,

    pub goto_mode: bool,
    pub goto_input: String,
    cwd_github_repo: Option<(String, String)>,

    pub overlay: Option<Overlay>,
    pub status_msg: String,

    pub diff_cursor: usize,
    pub diff_visual_anchor: Option<usize>,
    pub pending_review: PendingReview,

    history: Vec<HistoryFrame>,
    persisted_history: Vec<PersistedHistoryEntry>,
    images: BTreeMap<String, ImageSlot>,
    rendered_cache: [Option<RenderedDoc>; 3],
    rendered_diff: Option<RenderedDiff>,
    had_placed_images: bool,
}

impl AppState {
    /// Initialize viewer state and return the initial batch of effects (fetch active tab +
    /// background prefetch PR Diff/Checks + persist history).
    #[must_use]
    pub fn new(
        initial_target: Target,
        config: Config,
        prior_history: Vec<PersistedHistoryEntry>,
        cols: u16,
        rows: u16,
        cell: CellMetrics,
        now_unix: i64,
    ) -> (Self, Vec<Effect>) {
        let ignored_prefixes = config.ignored_prefixes();
        let show_images = config.show_images;
        let mouse_enabled = config.mouse_wheel;

        let cur_canon = initial_target.canonical_id();
        let mut persisted = prior_history;
        while persisted.last().is_some_and(|e| e.canonical == cur_canon) {
            persisted.pop();
        }
        let history: Vec<HistoryFrame> = persisted
            .iter()
            .rev()
            .take(20)
            .rev()
            .map(|e| HistoryFrame {
                target: Target::parse(&e.raw, &e.ws),
                tab: e.tab,
                scroll_pos: [0; 3],
            })
            .collect();

        let mut app = Self {
            config,
            ignored_prefixes,
            target: initial_target,
            active_tab: Tab::Overview,
            epoch: 1,
            tab_gen: [1, 1, 1],
            cache: [None, None, None],
            loading: [false, false, false],
            scroll_pos: [0, 0, 0],
            cols: cols.max(30),
            rows: rows.max(8),
            cell,
            now_unix,
            hide_collapsed: true,
            show_images,
            mouse_enabled,
            search_mode: false,
            search_input: String::new(),
            search_query: String::new(),
            search_matches: Vec::new(),
            search_match_pos: None,
            goto_mode: false,
            goto_input: String::new(),
            cwd_github_repo: None,
            overlay: None,
            status_msg: String::new(),
            diff_cursor: 0,
            diff_visual_anchor: None,
            pending_review: PendingReview::default(),
            history,
            persisted_history: persisted,
            images: BTreeMap::new(),
            rendered_cache: [None, None, None],
            rendered_diff: None,
            had_placed_images: false,
        };

        let mut effects = app.start_initial_fetches();
        effects.push(app.record_history_effect());
        (app, effects)
    }

    /// Number of entries in the in-memory back navigation stack.
    #[must_use]
    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    /// Advance the logical clock used for relative timestamps.
    pub fn set_now_unix(&mut self, now_unix: i64) {
        self.now_unix = now_unix;
    }

    /// Record the inferred GitHub `(owner, repo)` for the working directory so explicit
    /// `PR#123` / `issue#123` jumps work even while viewing a Linear issue.
    pub fn set_cwd_github_repo(&mut self, repo: Option<(String, String)>) {
        self.cwd_github_repo = repo;
    }

    /// Process a single event and emit all side effects to run in the shell.
    pub fn handle(&mut self, event: AppEvent) -> Vec<Effect> {
        match event {
            AppEvent::Resize { cols, rows, cell } => {
                self.cols = cols.max(30);
                self.rows = rows.max(8);
                self.cell = cell;
                self.invalidate_render_cache();
                if !self.search_query.is_empty() {
                    self.recompute_search();
                }
                Vec::new()
            }
            AppEvent::FetchCompleted {
                epoch,
                generation,
                tab,
                result,
            } => self.on_fetch_completed(epoch, generation, tab, result),
            AppEvent::ImageLoaded { url, result } => {
                let slot = match result {
                    Ok(dims) => ImageSlot::Ready(dims),
                    Err(_) => ImageSlot::Failed,
                };
                self.images.insert(url, slot);
                self.invalidate_render_cache();
                Vec::new()
            }
            AppEvent::CommentPosted { ok, message } => {
                self.status_msg = message;
                if ok {
                    self.active_tab = Tab::Overview;
                    self.refresh_tab(Tab::Overview)
                } else {
                    Vec::new()
                }
            }
            AppEvent::FileEdited { ok, message } => {
                self.status_msg = message;
                if ok {
                    self.refresh_tab(Tab::Overview)
                } else {
                    Vec::new()
                }
            }
            AppEvent::ReviewCommentDrafted {
                draft_id,
                comment_target,
                context_snippet,
                body,
                cancelled,
            } => {
                self.diff_visual_anchor = None;
                if cancelled {
                    self.status_msg = "Draft cancelled".to_owned();
                    return Vec::new();
                }
                let trimmed = body.unwrap_or_default().trim().to_owned();
                if trimmed.is_empty() {
                    if let Some(id) = draft_id {
                        self.pending_review.remove_comment(id);
                        self.invalidate_diff_cache();
                        self.status_msg = "Draft removed".to_owned();
                    } else {
                        self.status_msg = "Draft cancelled".to_owned();
                    }
                    return Vec::new();
                }
                if let Some(id) = draft_id {
                    self.pending_review.update_comment(id, trimmed);
                    self.invalidate_diff_cache();
                    self.status_msg = "Draft updated".to_owned();
                } else {
                    let id =
                        self.pending_review
                            .add_comment(comment_target, trimmed, context_snippet);
                    self.invalidate_diff_cache();
                    let n = self.pending_review.comments.len();
                    self.status_msg = format!("Pending review ({n}) · press R to submit");
                    if self.active_tab == Tab::Diff
                        && let Some(&row) = self.ensure_rendered_diff().draft_lines.get(&id)
                    {
                        self.move_diff_cursor_to(row);
                    }
                }
                Vec::new()
            }
            AppEvent::ReviewSummaryEdited { summary, cancelled } => {
                if !cancelled {
                    self.pending_review.summary = summary.unwrap_or_default().trim().to_owned();
                    self.status_msg = if self.pending_review.summary.is_empty() {
                        "Review summary cleared".to_owned()
                    } else {
                        "Review summary updated".to_owned()
                    };
                }
                Vec::new()
            }
            AppEvent::ReviewSubmitted { ok, message } => {
                self.status_msg = message;
                if ok {
                    self.pending_review.clear();
                    self.diff_visual_anchor = None;
                    if matches!(self.overlay, Some(Overlay::Review { .. })) {
                        self.overlay = None;
                    }
                    self.invalidate_diff_cache();
                    let mut effs = self.refresh_tab(Tab::Overview);
                    effs.extend(self.refresh_tab(Tab::Diff));
                    effs
                } else {
                    Vec::new()
                }
            }
            AppEvent::PollTick => self.on_poll_tick(),
            AppEvent::Input(ev) => self.on_input(ev),
        }
    }

    fn start_initial_fetches(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        let tabs: &[Tab] = if self.target.kind == TargetKind::GitHubPr {
            &[Tab::Overview, Tab::Diff, Tab::Checks]
        } else {
            &[Tab::Overview]
        };
        for &tab in tabs {
            self.loading[tab.index()] = true;
            effects.push(Effect::FetchTab {
                epoch: self.epoch,
                generation: self.tab_gen[tab.index()],
                target: self.target.clone(),
                tab,
                cols: self.cols,
                rows: self.rows,
            });
        }
        effects
    }

    fn refresh_tab(&mut self, tab: Tab) -> Vec<Effect> {
        let idx = tab.index();
        self.tab_gen[idx] = self.tab_gen[idx].saturating_add(1);
        self.loading[idx] = true;
        vec![Effect::FetchTab {
            epoch: self.epoch,
            generation: self.tab_gen[idx],
            target: self.target.clone(),
            tab,
            cols: self.cols,
            rows: self.rows,
        }]
    }

    fn poll_refresh_tab(&mut self, tab: Tab) -> Vec<Effect> {
        let idx = tab.index();
        if self.loading[idx] {
            return Vec::new();
        }
        self.refresh_tab(tab)
    }

    fn on_poll_tick(&mut self) -> Vec<Effect> {
        if self.config.refresh_interval_secs == 0
            || !self.target.is_supported()
            || self.goto_mode
            || self.search_mode
            || self.overlay.is_some()
        {
            return Vec::new();
        }
        let tab = self.active_tab;
        if self.cache[tab.index()].is_none() {
            return Vec::new();
        }
        self.poll_refresh_tab(tab)
    }

    fn on_fetch_completed(
        &mut self,
        epoch: u64,
        generation: u64,
        tab: Tab,
        result: Result<TabPayload, String>,
    ) -> Vec<Effect> {
        let idx = tab.index();
        // Exact guard verified by `spec/ViewerState.tla` (`Fixed.cfg`).
        if epoch != self.epoch || generation != self.tab_gen[idx] {
            return Vec::new();
        }
        let had_cache = self.cache[idx].is_some();
        let payload = match result {
            Ok(p) => {
                // Enrich target URL/workspace from fetched payload when opened via bare ID.
                match &p {
                    TabPayload::Linear(issue) if !issue.url.is_empty() => {
                        self.target.url = issue.url.clone();
                        if self.target.linear_workspace.is_empty()
                            && let Some(ws) = crate::target::parse_target_ws_hint(&issue.url)
                        {
                            self.target.linear_workspace = ws;
                        }
                    }
                    TabPayload::GitHub(gh) if !gh.url.is_empty() => {
                        self.target.url = gh.url.clone();
                    }
                    TabPayload::Markdown(md) if !md.url.is_empty() => {
                        self.target.url = md.url.clone();
                    }
                    _ => {}
                }
                p
            }
            Err(err) => {
                self.loading[idx] = false;
                if had_cache {
                    // Preserve already-rendered content on transient refresh failures.
                    if tab == self.active_tab && self.status_msg == "Refreshing…" {
                        self.status_msg = "Refresh failed".to_owned();
                    }
                } else {
                    self.status_msg = "Load error".to_owned();
                    self.cache[idx] = Some(TabPayload::Text(err));
                    self.rendered_cache[idx] = None;
                }
                return Vec::new();
            }
        };

        self.loading[idx] = false;
        if self.cache[idx].as_ref() == Some(&payload) {
            if tab == self.active_tab && self.status_msg == "Refreshing…" {
                self.status_msg = "Up to date".to_owned();
            }
            return Vec::new();
        }

        let mut effects = Vec::new();
        // When a PR's Overview code or state changes during a live refresh,
        // also silently revalidate Diff and Checks so switching tabs stays fresh.
        if had_cache
            && self.target.kind == TargetKind::GitHubPr
            && tab == Tab::Overview
            && pr_code_or_state_changed(self.cache[idx].as_ref(), &payload)
        {
            effects.extend(self.poll_refresh_tab(Tab::Diff));
            effects.extend(self.poll_refresh_tab(Tab::Checks));
        }

        self.cache[idx] = Some(payload);
        self.rendered_cache[idx] = None;
        if tab == Tab::Diff {
            self.rendered_diff = None;
        }
        if had_cache && tab == self.active_tab {
            self.status_msg = "Updated".to_owned();
        } else if !had_cache
            && tab == Tab::Overview
            && let Some(ln) = self.target.line_hint
        {
            self.scroll_pos[idx] = ln.saturating_sub(1);
        }

        // Discover inline image URLs to download asynchronously.
        if self.show_images {
            let doc = self.ensure_rendered(tab);
            let refs = doc.referenced_images.clone();
            let ws = self.target.linear_workspace.clone();
            for url in refs {
                if !self.images.contains_key(&url) {
                    self.images.insert(url.clone(), ImageSlot::Loading);
                    effects.push(Effect::FetchImage {
                        url,
                        linear_workspace: ws.clone(),
                    });
                }
            }
        }
        if tab == self.active_tab && !self.search_query.is_empty() {
            self.recompute_search();
        }
        effects
    }

    fn on_input(&mut self, ev: InputEvent) -> Vec<Effect> {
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
                KeyEvent::Char('t') => {
                    self.hide_collapsed = !self.hide_collapsed;
                    self.invalidate_render_cache();
                    if !self.search_query.is_empty() {
                        self.recompute_search();
                    }
                    self.status_msg = if self.is_structured_diff_active() {
                        if self.hide_collapsed {
                            "Resolved threads hidden".to_owned()
                        } else {
                            "Resolved threads shown".to_owned()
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
                        let doc = self.ensure_rendered(tab);
                        let refs = doc.referenced_images.clone();
                        let ws = self.target.linear_workspace.clone();
                        let mut effects = Vec::new();
                        for url in refs {
                            if !self.images.contains_key(&url) {
                                self.images.insert(url.clone(), ImageSlot::Loading);
                                effects.push(Effect::FetchImage {
                                    url,
                                    linear_workspace: ws.clone(),
                                });
                            }
                        }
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
                    self.search_mode = true;
                    self.search_input.clear();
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
        if let InputEvent::Key(key) = ev {
            match key {
                KeyEvent::Esc | KeyEvent::CtrlC => {
                    self.goto_mode = false;
                    self.goto_input.clear();
                }
                KeyEvent::Enter => {
                    self.goto_mode = false;
                    let raw = core::mem::take(&mut self.goto_input);
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return Vec::new();
                    }
                    let cwd_ref = self
                        .cwd_github_repo
                        .as_ref()
                        .map(|(o, r)| (o.as_str(), r.as_str()));
                    let Some(next) = Target::resolve_jump_with_repo(trimmed, &self.target, cwd_ref)
                    else {
                        self.status_msg = "Invalid target (try DEV-123, #42, or URL)".to_owned();
                        return Vec::new();
                    };
                    if next.canonical_id() == self.target.canonical_id() {
                        self.status_msg = format!("Already viewing {}", self.target.title);
                        return Vec::new();
                    }
                    return self.switch_to_target(next);
                }
                KeyEvent::Backspace => {
                    self.goto_input.pop();
                }
                KeyEvent::CtrlU => {
                    self.goto_input.clear();
                }
                KeyEvent::CtrlW => {
                    pop_word(&mut self.goto_input);
                }
                KeyEvent::Char(ch) if ch >= ' ' => {
                    self.goto_input.push(ch);
                }
                _ => {}
            }
        }
        Vec::new()
    }

    fn on_search_input(&mut self, ev: InputEvent) -> Vec<Effect> {
        if let InputEvent::Key(key) = ev {
            match key {
                KeyEvent::Esc | KeyEvent::CtrlC => {
                    self.search_mode = false;
                    self.search_input.clear();
                }
                KeyEvent::Enter => {
                    self.search_mode = false;
                    self.search_query = self.search_input.trim().to_owned();
                    self.recompute_search();
                    if !self.search_matches.is_empty() {
                        let cur = self.scroll_pos[self.active_tab.index()];
                        let pos = self
                            .search_matches
                            .iter()
                            .position(|&ln| ln >= cur)
                            .unwrap_or(0);
                        self.search_match_pos = Some(pos);
                        self.scroll_pos[self.active_tab.index()] =
                            self.search_matches[pos].saturating_sub(1);
                        self.status_msg.clear();
                    } else if !self.search_query.is_empty() {
                        self.status_msg = "No matches".to_owned();
                    }
                }
                KeyEvent::Backspace => {
                    self.search_input.pop();
                }
                KeyEvent::CtrlU => {
                    self.search_input.clear();
                }
                KeyEvent::CtrlW => {
                    pop_word(&mut self.search_input);
                }
                KeyEvent::Char(ch) if ch >= ' ' => {
                    self.search_input.push(ch);
                }
                _ => {}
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

    fn select_tab(&mut self, tab: Tab) -> Vec<Effect> {
        self.active_tab = tab;
        if !self.search_query.is_empty() {
            self.recompute_search();
        }
        if self.cache[tab.index()].is_none() && !self.loading[tab.index()] {
            self.refresh_tab(tab)
        } else {
            Vec::new()
        }
    }

    fn switch_target(&mut self, new_raw: &str) -> Vec<Effect> {
        let ws = self.target.linear_workspace.clone();
        let next = Target::parse(new_raw, &ws);
        self.switch_to_target(next)
    }

    fn switch_to_target(&mut self, next: Target) -> Vec<Effect> {
        self.history.push(HistoryFrame {
            target: self.target.clone(),
            tab: self.active_tab,
            scroll_pos: self.scroll_pos,
        });
        self.target = next;
        self.active_tab = Tab::Overview;
        self.epoch = self.epoch.saturating_add(1);
        self.tab_gen = [1, 1, 1];
        self.cache = [None, None, None];
        self.loading = [false, false, false];
        self.rendered_cache = [None, None, None];
        self.rendered_diff = None;
        self.diff_cursor = 0;
        self.diff_visual_anchor = None;
        self.pending_review.clear();
        self.scroll_pos = [0, 0, 0];
        self.search_query.clear();
        self.search_matches.clear();
        self.search_match_pos = None;
        self.goto_mode = false;
        self.goto_input.clear();
        self.overlay = None;
        self.status_msg.clear();

        let mut effects = self.start_initial_fetches();
        effects.push(self.record_history_effect());
        effects
    }

    fn go_back(&mut self) -> Vec<Effect> {
        let Some(prev) = self.history.pop() else {
            self.status_msg = "No history".to_owned();
            return Vec::new();
        };
        let cur_canon = self.target.canonical_id();
        if self
            .persisted_history
            .last()
            .is_some_and(|e| e.canonical == cur_canon)
        {
            self.persisted_history.pop();
        }

        self.target = prev.target;
        self.active_tab = prev.tab;
        self.scroll_pos = prev.scroll_pos;
        self.epoch = self.epoch.saturating_add(1);
        self.tab_gen = [1, 1, 1];
        self.cache = [None, None, None];
        self.loading = [false, false, false];
        self.rendered_cache = [None, None, None];
        self.rendered_diff = None;
        self.diff_cursor = 0;
        self.diff_visual_anchor = None;
        self.pending_review.clear();
        self.search_query.clear();
        self.search_matches.clear();
        self.search_match_pos = None;
        self.status_msg = format!("Back to {}", self.target.title);

        let mut effects = self.start_initial_fetches();
        effects.push(Effect::PersistHistory(self.persisted_history.clone()));
        effects
    }

    fn record_history_effect(&mut self) -> Effect {
        let canon = self.target.canonical_id();
        let entry = PersistedHistoryEntry {
            raw: if self.target.url.is_empty() {
                self.target.raw.clone()
            } else {
                self.target.url.clone()
            },
            canonical: canon.clone(),
            ws: self.target.linear_workspace.clone(),
            tab: self.active_tab,
        };
        if self
            .persisted_history
            .last()
            .is_some_and(|e| e.canonical == canon)
        {
            if let Some(last) = self.persisted_history.last_mut() {
                *last = entry;
            }
        } else {
            self.persisted_history.push(entry);
        }
        if self.persisted_history.len() > 25 {
            let drain = self.persisted_history.len() - 25;
            self.persisted_history.drain(..drain);
        }
        Effect::PersistHistory(self.persisted_history.clone())
    }

    fn scroll_by(&mut self, delta: isize) {
        let idx = self.active_tab.index();
        let cur = self.scroll_pos[idx] as isize;
        self.scroll_pos[idx] = cur.saturating_add(delta).max(0) as usize;
        self.status_msg.clear();
    }

    fn body_rows(&self) -> usize {
        usize::from(self.rows.saturating_sub(2).max(1))
    }

    fn invalidate_render_cache(&mut self) {
        self.rendered_cache = [None, None, None];
        self.rendered_diff = None;
    }

    fn invalidate_diff_cache(&mut self) {
        self.rendered_cache[Tab::Diff.index()] = None;
        self.rendered_diff = None;
    }

    fn is_structured_diff_active(&self) -> bool {
        self.target.kind == TargetKind::GitHubPr
            && self.active_tab == Tab::Diff
            && matches!(
                &self.cache[Tab::Diff.index()],
                Some(TabPayload::Diff { parsed_files, .. }) if !parsed_files.is_empty()
            )
    }

    fn ensure_rendered_diff(&mut self) -> &RenderedDiff {
        if self.rendered_diff.is_none() {
            let cols = usize::from(self.cols);
            let rdiff = match &self.cache[Tab::Diff.index()] {
                Some(TabPayload::Diff {
                    parsed_files,
                    threads,
                    ..
                }) if !parsed_files.is_empty() => render_diff_doc(
                    parsed_files,
                    threads,
                    &self.pending_review,
                    cols,
                    self.hide_collapsed,
                    self.now_unix,
                ),
                _ => RenderedDiff::default(),
            };
            self.rendered_diff = Some(rdiff);
        }
        self.rendered_diff
            .as_ref()
            .unwrap_or_else(|| unreachable!())
    }

    fn move_diff_cursor_by(&mut self, delta: isize) {
        let next = (self.diff_cursor as isize).saturating_add(delta).max(0) as usize;
        self.move_diff_cursor_to(next);
    }

    fn move_diff_cursor_to(&mut self, target_row: usize) {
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

    fn ensure_rendered(&mut self, tab: Tab) -> &RenderedDoc {
        let idx = tab.index();
        if self.rendered_cache[idx].is_none() {
            let cols = usize::from(self.cols);
            let ctx = RenderContext {
                width: cols,
                workspace: &self.target.linear_workspace,
                config: &self.config,
                ignored_prefixes: &self.ignored_prefixes,
                hide_collapsed: self.hide_collapsed,
                show_images: self.show_images,
                cell: self.cell,
                now_unix: self.now_unix,
            };
            let doc = match &self.cache[idx] {
                Some(TabPayload::Linear(issue)) => render_linear_issue(issue, ctx, |u| {
                    self.images.get(u).copied().unwrap_or(ImageSlot::Loading)
                }),
                Some(TabPayload::GitHub(item)) => render_github_item(item, ctx, |u| {
                    self.images.get(u).copied().unwrap_or(ImageSlot::Loading)
                }),
                Some(TabPayload::Markdown(md)) => render_markdown_doc(md, ctx, |u| {
                    self.images.get(u).copied().unwrap_or(ImageSlot::Loading)
                }),
                Some(TabPayload::Diff {
                    rendered,
                    parsed_files,
                    ..
                }) => {
                    if !parsed_files.is_empty() {
                        let rd = self.ensure_rendered_diff().clone();
                        RenderedDoc {
                            lines: rd.lines,
                            comment_lines: rd.comment_lines,
                            hidden_count: rd.hidden_resolved,
                            placements: Vec::new(),
                            referenced_images: Vec::new(),
                        }
                    } else {
                        wrap_text_doc(rendered, cols)
                    }
                }
                Some(TabPayload::Text(text)) => wrap_text_doc(text, cols),
                None => RenderedDoc::default(),
            };
            self.rendered_cache[idx] = Some(doc);
        }
        // Safe: populated immediately above.
        self.rendered_cache[idx]
            .as_ref()
            .unwrap_or_else(|| unreachable!())
    }

    fn recompute_search(&mut self) {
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

    /// Assemble one complete DEC 2026 synchronized terminal frame.
    ///
    /// `prepare_image` is called only for images currently visible in the viewport and
    /// returns `(gpu_img_id, optional_one_time_transmit_seq)`.
    pub fn render_frame<F>(&mut self, mut prepare_image: F) -> String
    where
        F: FnMut(&str) -> Option<(u32, String)>,
    {
        let cols = usize::from(self.cols);
        let body_rows = self.body_rows();
        let tab = self.active_tab;
        let tab_idx = tab.index();

        let is_loading = self.loading[tab_idx] && self.cache[tab_idx].is_none();
        let diff_cursor_active = self.is_structured_diff_active();

        let (lines, top, pct, placements, hidden_count) = if matches!(
            self.overlay,
            Some(Overlay::Help { .. } | Overlay::Review { .. })
        ) {
            // Keep the underlying page visible (dimmed) behind floating Help / Review modals.
            let (bg_lines, bg_top, hidden_count) = if is_loading {
                (
                    vec![
                        String::new(),
                        format!(
                            "  {C_CYAN}Loading {} ({})…{RST}",
                            self.target.title,
                            tab.label()
                        ),
                    ],
                    0usize,
                    0usize,
                )
            } else {
                let doc = self.ensure_rendered(tab).clone();
                let max_top = doc.lines.len().saturating_sub(body_rows);
                let t = self.scroll_pos[tab_idx].min(max_top);
                self.scroll_pos[tab_idx] = t;
                (doc.lines, t, doc.hidden_count)
            };
            match &mut self.overlay {
                Some(Overlay::Help { scroll }) => {
                    let (modal_frame, pct) =
                        compose_help_modal(&bg_lines, bg_top, cols, body_rows, scroll);
                    (modal_frame, 0usize, pct, Vec::new(), hidden_count)
                }
                Some(Overlay::Review { idx }) => {
                    let (modal_frame, pct) = compose_review_modal(
                        &bg_lines,
                        bg_top,
                        cols,
                        body_rows,
                        &self.pending_review,
                        *idx,
                        &self.status_msg,
                    );
                    (modal_frame, 0usize, pct, Vec::new(), hidden_count)
                }
                _ => unreachable!(),
            }
        } else if let Some(ov) = &mut self.overlay {
            let (ov_lines, sel_idx, total) = render_overlay(ov, cols);
            let sel_line = sel_idx + 2;
            let top = if sel_line >= body_rows {
                (sel_line + 3).saturating_sub(body_rows)
            } else {
                0
            };
            let pct = if total > 0 {
                format!("{}/{total}", sel_idx + 1)
            } else {
                String::new()
            };
            (ov_lines, top, pct, Vec::new(), 0usize)
        } else if is_loading {
            (
                vec![
                    String::new(),
                    format!(
                        "  {C_CYAN}Loading {} ({})…{RST}",
                        self.target.title,
                        tab.label()
                    ),
                ],
                0usize,
                String::new(),
                Vec::new(),
                0usize,
            )
        } else {
            let doc = self.ensure_rendered(tab).clone();
            let (top, pct) = if diff_cursor_active {
                let (c, t) = clamp_cursor_and_scroll(
                    self.diff_cursor,
                    self.scroll_pos[tab_idx],
                    doc.lines.len(),
                    body_rows,
                );
                self.diff_cursor = c;
                self.scroll_pos[tab_idx] = t;
                let pct = if doc.lines.len() <= body_rows {
                    "ALL".to_owned()
                } else {
                    format!("{}%", (t + body_rows) * 100 / doc.lines.len().max(1))
                };
                (t, pct)
            } else {
                let max_top = doc.lines.len().saturating_sub(body_rows);
                let top = self.scroll_pos[tab_idx].min(max_top);
                self.scroll_pos[tab_idx] = top;
                let pct = if doc.lines.len() <= body_rows {
                    "ALL".to_owned()
                } else {
                    format!("{}%", (top + body_rows) * 100 / doc.lines.len().max(1))
                };
                (top, pct)
            };
            (doc.lines, top, pct, doc.placements, doc.hidden_count)
        };

        let back_hint = if self.history.is_empty() {
            String::new()
        } else {
            format!(" [⌫:{}]", self.history.len())
        };
        let header_text = if self.target.kind == TargetKind::GitHubPr {
            let tabs_lbl: Vec<String> =
                [("1", Tab::Overview), ("2", Tab::Diff), ("3", Tab::Checks)]
                    .into_iter()
                    .map(|(k, t)| {
                        let mark = if self.loading[t.index()] && self.cache[t.index()].is_none() {
                            "…"
                        } else {
                            ""
                        };
                        if t == tab {
                            format!("[{k}:{}{mark}*]", t.label())
                        } else {
                            format!(" {k}:{}{mark} ", t.label())
                        }
                    })
                    .collect();
            let rev_badge = if self.pending_review.has_unsaved_work() {
                let n = self.pending_review.comments.len();
                if n > 0 {
                    format!("  [R:Review {n}]")
                } else {
                    "  [R:Review*]".to_owned()
                }
            } else {
                String::new()
            };
            let res_hint = if tab == Tab::Diff && hidden_count > 0 {
                format!(
                    "  [t:{} {hidden_count}]",
                    if self.hide_collapsed {
                        "hidden"
                    } else {
                        "shown"
                    }
                )
            } else {
                String::new()
            };
            format!(
                " {}{back_hint}   {}{rev_badge}{res_hint}",
                self.target.title,
                tabs_lbl.join(" ")
            )
        } else {
            let col_hint = if hidden_count > 0 {
                format!(
                    "  [t:{} {hidden_count}]",
                    if self.hide_collapsed {
                        "hidden"
                    } else {
                        "shown"
                    }
                )
            } else {
                String::new()
            };
            format!(" {}{back_hint}{col_hint}", self.target.title)
        };

        let footer_text = if self.goto_mode {
            if self.goto_input.is_empty() {
                match self.target.kind {
                    TargetKind::LinearIssue => {
                        let team = self.target.linear_team_prefix().unwrap_or("DEV");
                        format!(" Goto: █   ({team}-123, 123, URL · Enter:Go  Esc:Cancel)")
                    }
                    TargetKind::GitHubPr => {
                        " Goto: █   (#42, issue#42, DEV-123, URL · Enter:Go  Esc:Cancel)".to_owned()
                    }
                    TargetKind::GitHubIssue => {
                        " Goto: █   (#42, pr#42, DEV-123, URL · Enter:Go  Esc:Cancel)".to_owned()
                    }
                    TargetKind::MarkdownFile | TargetKind::GitHubMarkdown => {
                        " Goto: █   (README.md, DEV-123, PR#42, URL · Enter:Go  Esc:Cancel)"
                            .to_owned()
                    }
                    TargetKind::Unknown => {
                        " Goto: █   (DEV-123, owner/repo#42, URL · Enter:Go  Esc:Cancel)".to_owned()
                    }
                }
            } else {
                format!(" Goto: {}█   (Enter:Go  Esc:Cancel)", self.goto_input)
            }
        } else if self.search_mode {
            format!(" /{}█   (Enter:Search  Esc:Cancel)", self.search_input)
        } else if let Some(ov) = &self.overlay {
            match ov {
                Overlay::Help { .. } => {
                    let left = " j/k/Space:Scroll  ?/Esc/q:Close";
                    let right = format!(" {pct} ");
                    let gap = cols
                        .saturating_sub(visible_width(left) + visible_width(&right))
                        .max(1);
                    format!("{left}{}{right}", " ".repeat(gap))
                }
                Overlay::Links { .. } => {
                    " j/k:Select  Enter:Open  o:Browser  Esc/q:Cancel".to_owned()
                }
                Overlay::DiffFiles { .. } => " j/k:Select  Enter:Jump  Esc/q:Cancel".to_owned(),
                Overlay::Review { .. } => {
                    " j/k:Nav  1/2/3/h/l:Verdict  e:Edit  d:Del  S:Submit  D:Discard  Esc:Close"
                        .to_owned()
                }
            }
        } else {
            let left = match self.target.kind {
                TargetKind::GitHubPr if diff_cursor_active => {
                    if self.diff_visual_anchor.is_some() {
                        " VISUAL: j/k:Extend  c:Comment range  Esc/V:Cancel"
                    } else {
                        " j/k:Line c:Inline/Reply V:Range x:Del R:Review f:Files [/]:Thread t:Res ?:Help"
                    }
                }
                TargetKind::GitHubPr => {
                    " 1:View 2:Diff 3:Chk R:Review f:Files /:Find l:Links O:Go c:Cmt o:Web ?:Help"
                }
                TargetKind::LinearIssue => {
                    " [/]:Cmt t:Fold /:Find l:Links O:Go c:Cmt i:Img m:Mouse o:Web ?:Help q:Quit"
                }
                TargetKind::MarkdownFile => {
                    " /:Find l:Links O:Go e:Edit y:Copy i:Img m:Mouse o:Open ?:Help q:Quit"
                }
                TargetKind::GitHubMarkdown => {
                    " /:Find l:Links O:Go y:Copy i:Img m:Mouse o:Web ?:Help q:Quit"
                }
                _ => " [/]:Cmt /:Find l:Links O:Go c:Cmt y:Copy i:Img o:Web ?:Help q:Quit",
            };
            let mut hints = Vec::new();
            if !self.search_query.is_empty() {
                if self.search_matches.is_empty() {
                    hints.push(format!("/{} [0/0]", self.search_query));
                } else {
                    let pos = self.search_match_pos.map_or(1, |p| p + 1);
                    hints.push(format!(
                        "/{} [{pos}/{}]",
                        self.search_query,
                        self.search_matches.len()
                    ));
                }
            }
            if !self.status_msg.is_empty() {
                hints.push(self.status_msg.clone());
            }
            if !pct.is_empty() {
                hints.push(pct);
            }
            let right = format!(" {} ", hints.join("  "));
            let gap = cols
                .saturating_sub(visible_width(left) + visible_width(&right))
                .max(1);
            format!("{left}{}{right}", " ".repeat(gap))
        };

        let clear_imgs = if self.had_placed_images {
            CLEAR_PLACEMENTS_SEQ
        } else {
            ""
        };
        let mut buf = String::with_capacity(cols * (body_rows + 4) * 2);
        buf.push_str(SYNC_BEGIN);
        buf.push_str("\x1b[?25l");
        buf.push_str(clear_imgs);
        buf.push_str("\x1b[H");
        self.had_placed_images = false;

        // Top bar (Nord Frost blue)
        buf.push_str(&bg_rgb(46, 64, 96));
        buf.push_str(&fg_rgb(245, 247, 250));
        buf.push_str(BOLD);
        buf.push_str(&clip_plain(&header_text, cols));
        buf.push_str(RST);
        buf.push_str("\r\n");

        let visual_range = if diff_cursor_active {
            self.diff_visual_anchor
                .map(|a| (a.min(self.diff_cursor), a.max(self.diff_cursor)))
        } else {
            None
        };

        for row in 0..body_rows {
            let li = top + row;
            buf.push_str("\x1b[2K");
            if let Some(ln) = lines.get(li) {
                if !is_loading && self.overlay.is_none() && diff_cursor_active {
                    if li == self.diff_cursor {
                        buf.push_str(&bg_rgb(67, 76, 94));
                        buf.push_str(BOLD);
                        buf.push_str(C_CYAN);
                        buf.push_str("▸ ");
                        buf.push_str(RST);
                    } else if visual_range.is_some_and(|(lo, hi)| li >= lo && li <= hi) {
                        buf.push_str(&bg_rgb(59, 66, 82));
                        buf.push_str(BOLD);
                        buf.push_str(C_YELLOW);
                        buf.push_str("┃ ");
                        buf.push_str(RST);
                    } else {
                        buf.push_str("  ");
                    }
                }
                if !is_loading && self.overlay.is_none() && !self.search_query.is_empty() {
                    buf.push_str(&highlight_ansi_line(ln, &self.search_query));
                } else {
                    buf.push_str(ln);
                }
                buf.push_str(RST);
            }
            buf.push_str("\r\n");
        }

        // Bottom status bar
        buf.push_str(&bg_rgb(46, 52, 64));
        buf.push_str(&fg_rgb(216, 222, 233));
        buf.push_str(&clip_plain(&footer_text, cols));
        buf.push_str(RST);

        // Place visible Kitty Graphics images
        if !is_loading && self.overlay.is_none() && self.show_images && !placements.is_empty() {
            for sp in visible_placements(&placements, top, body_rows as u16, self.cols) {
                if let Some((img_id, tx_seq)) = prepare_image(sp.url) {
                    if !tx_seq.is_empty() {
                        buf.push_str(&tx_seq);
                    }
                    buf.push_str(&placement_seq(img_id, &sp));
                    self.had_placed_images = true;
                }
            }
        }

        buf.push_str(SYNC_END);
        buf
    }
}

fn pr_code_or_state_changed(prev: Option<&TabPayload>, next: &TabPayload) -> bool {
    match (prev, next) {
        (Some(TabPayload::GitHub(a)), TabPayload::GitHub(b)) => {
            a.additions != b.additions
                || a.deletions != b.deletions
                || a.changed_files != b.changed_files
                || a.head_ref != b.head_ref
                || a.base_ref != b.base_ref
                || a.state != b.state
                || a.is_draft != b.is_draft
                || a.review_decision != b.review_decision
        }
        _ => false,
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

fn wrap_text_doc(text: &str, cols: usize) -> RenderedDoc {
    let mut lines = Vec::new();
    for raw in text.replace("\r\n", "\n").split('\n') {
        lines.extend(wrap_ansi_line(raw, cols));
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    RenderedDoc {
        lines,
        ..RenderedDoc::default()
    }
}

fn render_overlay(ov: &Overlay, cols: usize) -> (Vec<String>, usize, usize) {
    let mut lines = Vec::new();
    let (title, sel_idx, total) = match ov {
        Overlay::Links { items, idx } => (
            " Linked Issues & PRs  (Enter:Open  o:Browser  Esc:Cancel)",
            *idx,
            items.len(),
        ),
        Overlay::DiffFiles { items, idx } => (
            " Changed Files in Diff  (Enter:Jump  Esc:Cancel)",
            *idx,
            items.len(),
        ),
        Overlay::Help { .. } => (" Keyboard Shortcuts  (?/Esc/q:Close)", 0, 0),
        Overlay::Review { .. } => (" Submit Pull Request Review", 0, 0),
    };
    lines.push(format!("{BOLD}{C_CYAN}{title}{RST}"));
    lines.push(format!("{C_BORDER}{}{RST}", "─".repeat(cols)));

    match ov {
        Overlay::Links { items, idx } => {
            if items.is_empty() {
                lines.push(format!("  {C_MUTED}(None found){RST}"));
            } else {
                for (i, it) in items.iter().enumerate() {
                    let row = format!("  [{:<6}]  {}", it.tag, it.label);
                    if i == *idx {
                        lines.push(format!(
                            "{}{}{BOLD}{}{RST}",
                            bg_rgb(136, 192, 208),
                            fg_rgb(20, 24, 30),
                            clip_plain(&row, cols)
                        ));
                    } else {
                        lines.push(row);
                    }
                }
            }
        }
        Overlay::DiffFiles { items, idx } => {
            if items.is_empty() {
                lines.push(format!("  {C_MUTED}(None found){RST}"));
            } else {
                for (i, it) in items.iter().enumerate() {
                    let row = format!("  +{:<4} -{:<4}  {}", it.added, it.removed, it.path);
                    if i == *idx {
                        lines.push(format!(
                            "{}{}{BOLD}{}{RST}",
                            bg_rgb(136, 192, 208),
                            fg_rgb(20, 24, 30),
                            clip_plain(&row, cols)
                        ));
                    } else {
                        lines.push(row);
                    }
                }
            }
        }
        Overlay::Help { .. } | Overlay::Review { .. } => {}
    }
    (lines, sel_idx, total)
}

/// Composite a centered floating rounded-box PR Review modal (with drop shadow) over the
/// dimmed underlying document lines.
fn compose_review_modal(
    bg_lines: &[String],
    bg_top: usize,
    cols: usize,
    body_rows: usize,
    review: &PendingReview,
    selected_idx: usize,
    status_msg: &str,
) -> (Vec<String>, String) {
    let modal_bg = bg_rgb(32, 38, 50);
    let sel_bg = bg_rgb(59, 72, 96);
    let shadow_bg = bg_rgb(14, 17, 23);
    let border_fg = fg_rgb(235, 203, 139);
    let title_fg = fg_rgb(245, 247, 250);
    let dim_bg_fg = fg_rgb(76, 86, 106);

    let box_w = cols.saturating_sub(6).clamp(36.min(cols), 78.min(cols));
    let inner_w = box_w.saturating_sub(4).max(12);

    let total_items = 3 + review.comments.len();
    let sel = selected_idx.min(total_items.saturating_sub(1));

    let mut content: Vec<(String, bool)> = Vec::new();

    // Row 0: Verdict selector
    let verdict_row = {
        let mk = |v: ReviewVerdict, hex: &str, rgb: (u8, u8, u8)| {
            if review.verdict == v {
                pill(v.label(), Some(hex), rgb)
            } else {
                format!("{C_MUTED} {} {RST}", v.label())
            }
        };
        let row_bg = if sel == 0 { &sel_bg } else { &modal_bg };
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

    let max_box_h = body_rows.saturating_sub(2).max(6.min(body_rows));
    let box_h = (content.len() + 2).min(max_box_h).max(6.min(body_rows));
    let inner_h = box_h.saturating_sub(2);

    // Ensure selected row stays visible inside modal scroll window.
    let sel_content_row = content.iter().position(|(_, s)| *s).unwrap_or(0);
    let top = if sel_content_row >= inner_h {
        (sel_content_row + 1).saturating_sub(inner_h)
    } else {
        0
    };

    let box_x = cols.saturating_sub(box_w) / 2;
    let box_y = body_rows.saturating_sub(box_h) / 2;

    let title_lbl = " Pull Request Review ";
    let top_fill = box_w.saturating_sub(3 + visible_width(title_lbl));
    let top_border = format!(
        "{modal_bg}{border_fg}╭─{BOLD}{title_fg}{title_lbl}{RST}{modal_bg}{border_fg}{}╮{RST}",
        "─".repeat(top_fill)
    );

    let left_hint = " 1/2/3:Verdict  e:Edit  d:Del  S:Submit  Esc:Close ";
    let bot_border = if box_w >= 5 + visible_width(left_hint) {
        let mid = box_w - 4 - visible_width(left_hint);
        format!(
            "{modal_bg}{border_fg}╰─{C_MUTED}{left_hint}{border_fg}{}─╯{RST}",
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
                    .get(top + local_r - 1)
                    .map(|(s, b)| (s.as_str(), *b))
                    .unwrap_or(("", false));
                let fill_bg = if is_sel { &sel_bg } else { &modal_bg };
                let padded = pad_ansi(line, inner_w, fill_bg);
                format!("{modal_bg}{border_fg}│ {RST}{fill_bg}{padded}{modal_bg}{border_fg} │{RST}")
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

    (out, format!("{}/{}", sel + 1, total_items))
}

/// Composite a centered floating rounded-box help modal (with drop shadow) over the
/// dimmed underlying document lines.
fn compose_help_modal(
    bg_lines: &[String],
    bg_top: usize,
    cols: usize,
    body_rows: usize,
    scroll: &mut usize,
) -> (Vec<String>, String) {
    let modal_bg = bg_rgb(32, 38, 50);
    let shadow_bg = bg_rgb(14, 17, 23);
    let border_fg = fg_rgb(136, 192, 208);
    let title_fg = fg_rgb(245, 247, 250);
    let desc_fg = fg_rgb(216, 222, 233);
    let dim_bg_fg = fg_rgb(76, 86, 106);

    let box_w = cols.saturating_sub(6).clamp(32.min(cols), 76.min(cols));
    let inner_w = box_w.saturating_sub(4).max(10);
    let content = build_help_content(inner_w, &modal_bg, &desc_fg);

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

    let box_x = cols.saturating_sub(box_w) / 2;
    let box_y = body_rows.saturating_sub(box_h) / 2;

    // Build top border: `╭─ Keyboard Shortcuts ─────────╮`
    let title_lbl = " Keyboard Shortcuts ";
    let top_fill = box_w.saturating_sub(3 + visible_width(title_lbl));
    let top_border = format!(
        "{modal_bg}{border_fg}╭─{BOLD}{title_fg}{title_lbl}{RST}{modal_bg}{border_fg}{}╮{RST}",
        "─".repeat(top_fill)
    );

    // Build bottom border: `╰─ j/k:Scroll  ?/Esc/q:Close ─── ALL ─╯`
    let left_hint = " j/k:Scroll  ?/Esc/q:Close ";
    let right_hint = format!(" {pct} ");
    let bot_border = if box_w >= 6 + visible_width(left_hint) + visible_width(&right_hint) {
        let mid = box_w - 5 - visible_width(left_hint) - visible_width(&right_hint);
        format!(
            "{modal_bg}{border_fg}╰─{C_MUTED}{left_hint}{border_fg}{}{C_CYAN}{right_hint}{border_fg}─╯{RST}",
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
                let line = content
                    .get(top + local_r - 1)
                    .map(String::as_str)
                    .unwrap_or("");
                let padded = pad_ansi(line, inner_w, &modal_bg);
                format!(
                    "{modal_bg}{border_fg}│ {RST}{modal_bg}{padded}{modal_bg}{border_fg} │{RST}"
                )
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
            // Subtle 1-row bottom drop shadow shifted +1 col right.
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
                ("O / : / Ctrl-k", "Jump to DEV-123, PR#42, #42, or URL"),
                ("l", "Open linked PRs / Issues in-place"),
                ("Backspace", "Go back in navigation history"),
            ],
        ),
        (
            "PR Tabs, Diff & Review",
            &[
                ("1 / 2 (d) / 3", "PR tabs: Overview / Diff / Checks"),
                ("f", "Changed files overlay (PR Diff)"),
                ("j/k / click", "Move diff line cursor"),
                ("V", "Toggle multi-line range selection (Diff)"),
                ("c / x", "Add/reply/edit inline draft / delete draft"),
                ("C", "Post top-level PR comment (from Diff)"),
                ("R", "Open Review modal (Approve/ReqChg/Submit)"),
                ("] / [ / t", "Jump review threads / toggle resolved"),
            ],
        ),
        (
            "Search & View",
            &[
                ("/ / n / N", "Search / next / previous match"),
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
                ("r", "Refresh now (auto-refreshes live)"),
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let (mut app, _) = AppState::new(
            t1,
            Config::default(),
            vec![],
            100,
            30,
            CellMetrics::default(),
            0,
        );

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

        // Poll Overview and deliver updated additions -> should automatically revalidate Diff & Checks.
        let _ = app.handle(AppEvent::PollTick);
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
}
