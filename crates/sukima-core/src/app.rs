//! Pure Elm-style TUI application state machine implementing `spec/ViewerState.tla`.
//!
//! Every user interaction or async completion enters via `AppState::handle(AppEvent)`
//! and produces explicit `Vec<Effect>` commands for the imperative shell to execute.
//! Monotonic `(epoch, tab_gen[tab])` guards guarantee that out-of-order background
//! fetches (e.g. prefetched PR diff/checks or superseded refreshes) never corrupt
//! the active view.

use crate::ansi::{
    BOLD, C_BORDER, C_CYAN, C_GREEN, C_H3, C_MUTED, C_PURPLE, C_RED, C_YELLOW, DIM, RST, bg_rgb,
    fg_rgb, fit_ansi, highlight_ansi_line, is_valid_osc7501_app, osc2_title_seq,
    osc7501_status_seq, pill, slice_plain_cols, strip_ansi, styled_width, wrap_ansi_line,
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
    /// Completed opening a URL/file in the browser or external app.
    BrowserOpened {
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
    RenderMermaid {
        key: String,
        source: String,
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
    search_origin_scroll: usize,

    pub goto_mode: bool,
    pub goto_input: String,
    goto_selected: Option<usize>,
    cwd_github_repo: Option<(String, String)>,

    pub overlay: Option<Overlay>,
    pub status_msg: String,

    pub diff_cursor: usize,
    pub diff_visual_anchor: Option<usize>,
    pub pending_review: PendingReview,

    history: Vec<HistoryFrame>,
    persisted_history: Vec<PersistedHistoryEntry>,
    images: BTreeMap<String, ImageSlot>,
    mermaid_cache_dir: Option<String>,
    rendered_cache: [Option<RenderedDoc>; 3],
    rendered_diff: Option<RenderedDiff>,
    had_placed_images: bool,
    needs_clear: bool,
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
            search_origin_scroll: 0,
            goto_mode: false,
            goto_input: String::new(),
            goto_selected: None,
            cwd_github_repo: None,
            overlay: None,
            status_msg: String::new(),
            diff_cursor: 0,
            diff_visual_anchor: None,
            pending_review: PendingReview::default(),
            history,
            persisted_history: persisted,
            images: BTreeMap::new(),
            mermaid_cache_dir: None,
            rendered_cache: [None, None, None],
            rendered_diff: None,
            had_placed_images: false,
            needs_clear: false,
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

    pub fn set_mermaid_cache_dir(&mut self, dir: Option<String>) {
        self.mermaid_cache_dir = dir;
    }

    /// Build the dynamic OSC 7501 (Rex Program Status Protocol) sequence for the current
    /// target, active tab, and loading state. Returns `None` when disabled (`mode = "off"`)
    /// or when the configured `app` identifier is empty/invalid.
    #[must_use]
    pub fn rex_status_seq(&self) -> Option<String> {
        let mode = self.config.rex_icons.mode.trim();
        if mode.eq_ignore_ascii_case("off") || mode.eq_ignore_ascii_case("none") {
            return None;
        }
        let app_id = if mode.is_empty() || mode.eq_ignore_ascii_case("auto") {
            match self.target.kind {
                TargetKind::GitHubPr if self.active_tab == Tab::Diff => {
                    self.config.rex_icons.diff.trim()
                }
                TargetKind::GitHubPr | TargetKind::GitHubIssue => {
                    self.config.rex_icons.github.trim()
                }
                TargetKind::LinearIssue => self.config.rex_icons.linear.trim(),
                TargetKind::MarkdownFile | TargetKind::GitHubMarkdown => {
                    self.config.rex_icons.markdown.trim()
                }
                TargetKind::Unknown => self.config.rex_icons.fallback.trim(),
            }
        } else {
            mode
        };
        if !is_valid_osc7501_app(app_id) {
            return None;
        }
        let idx = self.active_tab.index();
        let state = if self.loading[idx] && self.cache[idx].is_none() {
            "working"
        } else {
            "idle"
        };
        Some(osc7501_status_seq(state, Some(app_id)))
    }

    /// Build a sanitized OSC 2 terminal window/tab title sequence for the current target.
    #[must_use]
    pub fn terminal_title_seq(&self) -> String {
        let title = match self.cache[Tab::Overview.index()].as_ref() {
            Some(TabPayload::GitHub(item)) => {
                if item.kind == TargetKind::GitHubPr {
                    format!("⎇ PR #{} · {}", item.number, item.title)
                } else {
                    format!("● #{} · {}", item.number, item.title)
                }
            }
            Some(TabPayload::Linear(issue)) => {
                format!("◈ {} · {}", issue.identifier, issue.title)
            }
            Some(TabPayload::Markdown(doc)) => format!("▤ {}", doc.title),
            _ => match self.target.kind {
                TargetKind::GitHubPr => format!("⎇ {}", self.target.title),
                TargetKind::GitHubIssue => format!("● {}", self.target.title),
                TargetKind::LinearIssue => {
                    if self.target.linear_id.is_empty() {
                        format!("◈ {}", self.target.title)
                    } else {
                        format!("◈ {}", self.target.linear_id)
                    }
                }
                TargetKind::MarkdownFile | TargetKind::GitHubMarkdown => {
                    format!("▤ {}", self.target.title)
                }
                TargetKind::Unknown => self.target.title.clone(),
            },
        };
        osc2_title_seq(&title)
    }

    /// Process a single event and emit all side effects to run in the shell.
    pub fn handle(&mut self, event: AppEvent) -> Vec<Effect> {
        match event {
            AppEvent::Resize { cols, rows, cell } => {
                self.on_resize(cols, rows, cell);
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
            AppEvent::BrowserOpened { message } => {
                self.status_msg = message;
                Vec::new()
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
        let is_local_md = self.target.kind == TargetKind::MarkdownFile;
        if (!is_local_md && self.config.refresh_interval_secs == 0)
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

        // Discover inline image URLs and Mermaid diagrams to fetch/render asynchronously.
        if self.show_images {
            self.enqueue_media_effects(tab, &mut effects);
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

    fn goto_candidates(&self) -> Vec<GotoCandidate> {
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
        self.goto_selected = None;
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
        self.goto_mode = false;
        self.goto_input.clear();
        self.goto_selected = None;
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

    fn on_resize(&mut self, cols: u16, rows: u16, cell: CellMetrics) {
        let new_cols = cols.max(30);
        let new_rows = rows.max(8);
        let tab = self.active_tab;
        let tab_idx = tab.index();

        // Capture semantic reading position before reflowing at the new width.
        let diff_anchor = if self.is_structured_diff_active() {
            self.rendered_diff
                .as_ref()
                .and_then(|rd| rd.row_meta.get(self.diff_cursor))
                .cloned()
        } else {
            None
        };
        let old_scroll = self.scroll_pos[tab_idx];
        let old_len = self.rendered_cache[tab_idx]
            .as_ref()
            .map_or(0, |d| d.lines.len());

        self.cols = new_cols;
        self.rows = new_rows;
        self.cell = cell;
        self.needs_clear = true;
        self.diff_visual_anchor = None;
        self.invalidate_render_cache();

        // Re-anchor Diff cursor onto the exact same code line / thread / draft after reflow.
        if let Some(anchor) = diff_anchor {
            let new_row = self
                .ensure_rendered_diff()
                .row_meta
                .iter()
                .position(|m| same_diff_anchor(m, &anchor));
            if let Some(r) = new_row {
                self.move_diff_cursor_to(r);
            } else {
                self.move_diff_cursor_to(self.diff_cursor);
            }
        } else if old_scroll > 0 && old_len > 0 && self.cache[tab_idx].is_some() {
            let new_len = self.ensure_rendered(tab).lines.len();
            self.scroll_pos[tab_idx] =
                remap_scroll_on_resize(old_scroll, old_len, new_len, self.body_rows());
        }

        if !self.search_query.is_empty() {
            self.recompute_search();
        }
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
            let body_rows = self.body_rows();
            let max_diagram_rows = body_rows.saturating_mul(2).clamp(48, 120) as u16;
            let ctx = RenderContext {
                width: cols,
                workspace: &self.target.linear_workspace,
                config: &self.config,
                ignored_prefixes: &self.ignored_prefixes,
                hide_collapsed: self.hide_collapsed,
                show_images: self.show_images,
                cell: self.cell,
                now_unix: self.now_unix,
                max_diagram_rows,
                mermaid_cache_dir: self.mermaid_cache_dir.as_deref(),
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
                            mermaid_blocks: Vec::new(),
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

    fn enqueue_media_effects(&mut self, tab: Tab, effects: &mut Vec<Effect>) {
        let doc = self.ensure_rendered(tab);
        let refs = doc.referenced_images.clone();
        let mermaid_blocks = doc.mermaid_blocks.clone();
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
        for (key, source) in mermaid_blocks {
            if !self.images.contains_key(&key) {
                self.images.insert(key.clone(), ImageSlot::Loading);
                effects.push(Effect::RenderMermaid { key, source });
            }
        }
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
        let modal_open = self.goto_mode || self.overlay.is_some();

        // Prepare underlying document lines first so every modal (Command Palette,
        // Live Search bar, Links, DiffFiles, Review, Help) composites seamlessly over it.
        let (doc_lines, doc_top, doc_pct, doc_placements, hidden_count) = if is_loading {
            (
                vec![
                    String::new(),
                    format!(
                        "  {C_CYAN}◌ Loading {} ({})…{RST}",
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

        // Pre-format visible document rows (including Diff cursor gutter and search highlights)
        // so both normal rendering and live-search overlay share identical crisp rendering.
        let visual_range = if diff_cursor_active {
            self.diff_visual_anchor
                .map(|a| (a.min(self.diff_cursor), a.max(self.diff_cursor)))
        } else {
            None
        };
        let mut rendered_view: Vec<String> = Vec::with_capacity(body_rows);
        for row in 0..body_rows {
            let li = doc_top + row;
            if let Some(ln) = doc_lines.get(li) {
                let mut line_buf = String::new();
                if !is_loading && !modal_open && diff_cursor_active {
                    if li == self.diff_cursor {
                        line_buf.push_str(&bg_rgb(67, 76, 94));
                        line_buf.push_str(BOLD);
                        line_buf.push_str(C_CYAN);
                        line_buf.push_str("▸ ");
                        line_buf.push_str(RST);
                    } else if visual_range.is_some_and(|(lo, hi)| li >= lo && li <= hi) {
                        line_buf.push_str(&bg_rgb(59, 66, 82));
                        line_buf.push_str(BOLD);
                        line_buf.push_str(C_YELLOW);
                        line_buf.push_str("┃ ");
                        line_buf.push_str(RST);
                    } else {
                        line_buf.push_str("  ");
                    }
                }
                if !is_loading && !modal_open && !self.search_query.is_empty() {
                    line_buf.push_str(&highlight_ansi_line(ln, &self.search_query));
                } else {
                    line_buf.push_str(ln);
                }
                rendered_view.push(line_buf);
            } else {
                rendered_view.push(String::new());
            }
        }

        // Composite floating modal or live search pill if active.
        let (final_rows, pct, placements) = if self.goto_mode {
            let cands = self.goto_candidates();
            let cwd_ref = self
                .cwd_github_repo
                .as_ref()
                .map(|(o, r)| (o.as_str(), r.as_str()));
            let preview_target = if self.goto_input.trim().is_empty() {
                None
            } else {
                Target::resolve_jump_with_repo(self.goto_input.trim(), &self.target, cwd_ref)
            };
            let (modal_rows, modal_pct) = compose_goto_palette(
                &doc_lines,
                doc_top,
                cols,
                body_rows,
                &self.target,
                &self.goto_input,
                self.goto_selected,
                preview_target.as_ref(),
                &cands,
            );
            (modal_rows, modal_pct, Vec::new())
        } else if self.overlay.is_some() {
            // Collect per-file thread/draft counts if DiffFiles modal is open.
            let (file_threads, file_drafts) =
                if matches!(self.overlay, Some(Overlay::DiffFiles { .. })) {
                    self.diff_file_review_counts()
                } else {
                    (BTreeMap::new(), BTreeMap::new())
                };
            match &mut self.overlay {
                Some(Overlay::Help { scroll }) => {
                    let (modal_rows, modal_pct) =
                        compose_help_modal(&doc_lines, doc_top, cols, body_rows, scroll);
                    (modal_rows, modal_pct, Vec::new())
                }
                Some(Overlay::Review { idx }) => {
                    let (modal_rows, modal_pct) = compose_review_modal(
                        &doc_lines,
                        doc_top,
                        cols,
                        body_rows,
                        &self.pending_review,
                        *idx,
                        &self.status_msg,
                    );
                    (modal_rows, modal_pct, Vec::new())
                }
                Some(Overlay::Links { items, idx }) => {
                    let (modal_rows, modal_pct) =
                        compose_links_modal(&doc_lines, doc_top, cols, body_rows, items, *idx);
                    (modal_rows, modal_pct, Vec::new())
                }
                Some(Overlay::DiffFiles { items, idx }) => {
                    let (modal_rows, modal_pct) = compose_diff_files_modal(
                        &doc_lines,
                        doc_top,
                        cols,
                        body_rows,
                        items,
                        *idx,
                        &file_threads,
                        &file_drafts,
                    );
                    (modal_rows, modal_pct, Vec::new())
                }
                None => unreachable!(),
            }
        } else if self.search_mode {
            let match_badge = if self.search_query.is_empty() {
                String::new()
            } else if self.search_matches.is_empty() {
                "0/0".to_owned()
            } else {
                let pos = self.search_match_pos.map_or(1, |p| p + 1);
                format!("{pos}/{}", self.search_matches.len())
            };
            let overlaid = compose_search_pill(
                &rendered_view,
                cols,
                body_rows,
                &self.search_input,
                &match_badge,
            );
            (overlaid, doc_pct, Vec::new())
        } else {
            (rendered_view, doc_pct, doc_placements)
        };

        let header_styled = render_header_bar(
            &self.target,
            tab,
            &self.loading,
            &self.cache,
            self.history.len(),
            &self.pending_review,
            hidden_count,
            self.hide_collapsed,
            cols,
        );

        let footer_styled = render_footer_bar(
            &self.target,
            diff_cursor_active,
            self.diff_visual_anchor.is_some(),
            self.goto_mode,
            self.search_mode,
            self.overlay.as_ref(),
            &self.search_query,
            &self.search_matches,
            self.search_match_pos,
            &self.status_msg,
            &pct,
            cols,
        );

        let clear_imgs = if self.had_placed_images {
            CLEAR_PLACEMENTS_SEQ
        } else {
            ""
        };
        let clear_screen = if self.needs_clear { "\x1b[2J" } else { "" };
        self.needs_clear = false;
        let mut buf = String::with_capacity(cols * (body_rows + 4) * 2);
        buf.push_str(SYNC_BEGIN);
        buf.push_str("\x1b[?25l");
        buf.push_str(clear_imgs);
        buf.push_str(clear_screen);
        buf.push_str("\x1b[H");
        self.had_placed_images = false;

        // Modern styled Top Header Bar
        buf.push_str("\x1b[2K");
        buf.push_str(&header_styled);
        buf.push_str("\r\n");

        for row in 0..body_rows {
            buf.push_str("\x1b[2K");
            if let Some(ln) = final_rows.get(row) {
                if styled_width(ln) > cols {
                    buf.push_str(&fit_ansi(ln, cols, ""));
                } else {
                    buf.push_str(ln);
                    buf.push_str(RST);
                }
            }
            buf.push_str("\r\n");
        }

        // Modern styled Bottom Status Bar
        buf.push_str("\x1b[2K");
        buf.push_str(&footer_styled);
        buf.push_str("\x1b[J");

        // Place visible Kitty Graphics images
        if !is_loading
            && !modal_open
            && !self.search_mode
            && self.show_images
            && !placements.is_empty()
        {
            for sp in visible_placements(&placements, doc_top, body_rows as u16, self.cols) {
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

    fn diff_file_review_counts(&self) -> (BTreeMap<String, usize>, BTreeMap<String, usize>) {
        let mut threads_by_file: BTreeMap<String, usize> = BTreeMap::new();
        if let Some(TabPayload::Diff { threads, .. }) = &self.cache[Tab::Diff.index()] {
            for th in threads {
                if !(self.hide_collapsed && th.is_resolved) {
                    *threads_by_file.entry(th.path.clone()).or_default() += 1;
                }
            }
        }
        let mut drafts_by_file: BTreeMap<String, usize> = BTreeMap::new();
        for c in &self.pending_review.comments {
            let p = match &c.target {
                PendingCommentTarget::Inline { path, .. }
                | PendingCommentTarget::ThreadReply { path, .. } => path,
            };
            *drafts_by_file.entry(p.clone()).or_default() += 1;
        }
        (threads_by_file, drafts_by_file)
    }
}

/// Proportionally remap a vertical scroll offset when document line count changes on resize.
///
/// Proved with Kani: overflow-free across the full `usize` range, preserves top (`0 => 0`),
/// strictly bounded by `new_len.saturating_sub(body_rows.max(1))`, and monotonic in `old_scroll`.
#[must_use]
pub const fn remap_scroll_on_resize(
    old_scroll: usize,
    old_len: usize,
    new_len: usize,
    body_rows: usize,
) -> usize {
    if old_scroll == 0 || old_len == 0 || new_len == 0 {
        return 0;
    }
    let eff_rows = if body_rows == 0 { 1 } else { body_rows };
    let max_top = new_len.saturating_sub(eff_rows);
    let mapped = match old_scroll.checked_mul(new_len) {
        Some(prod) => prod / old_len,
        None => {
            let m = (old_scroll as u128) * (new_len as u128) / (old_len as u128);
            if m > max_top as u128 {
                return max_top;
            }
            m as usize
        }
    };
    if mapped > max_top { max_top } else { mapped }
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

fn same_diff_anchor(a: &DiffRowMeta, b: &DiffRowMeta) -> bool {
    match (a, b) {
        (
            DiffRowMeta::CodeLine {
                path: pa,
                side: sa,
                line: la,
                ..
            },
            DiffRowMeta::CodeLine {
                path: pb,
                side: sb,
                line: lb,
                ..
            },
        ) => pa == pb && sa == sb && la == lb,
        (DiffRowMeta::FileHeader { path: pa }, DiffRowMeta::FileHeader { path: pb }) => pa == pb,
        (
            DiffRowMeta::HunkHeader {
                path: pa,
                hunk_idx: ha,
            },
            DiffRowMeta::HunkHeader {
                path: pb,
                hunk_idx: hb,
            },
        ) => pa == pb && ha == hb,
        (
            DiffRowMeta::ReviewThread { thread_id: ta, .. },
            DiffRowMeta::ReviewThread { thread_id: tb, .. },
        ) => ta == tb,
        (
            DiffRowMeta::PendingDraft { draft_id: da },
            DiffRowMeta::PendingDraft { draft_id: db },
        ) => da == db,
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

struct GotoCandidate {
    tag: String,
    label: String,
    display_id: String,
    target: String,
}

/// Case-insensitive fuzzy scorer: exact/prefix/substring matches rank highest,
/// followed by compact ordered subsequence matches.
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
fn compose_goto_palette(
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
fn compose_search_pill(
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
fn compose_links_modal(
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
fn compose_diff_files_modal(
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
fn compose_review_modal(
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
fn compose_help_modal(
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

/// Render the modern styled top header bar with target glyph, back-stack pill,
/// PR pill tabs, and pending-review counter badge.
#[allow(clippy::too_many_arguments)]
fn render_header_bar(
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
                "◌"
            } else {
                ""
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
fn render_footer_bar(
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
                ("S", "Submit"),
                ("Esc", "Close"),
            ]),
        }
    } else if target.kind == TargetKind::GitHubPr && diff_cursor_active {
        if visual_active {
            format!(
                "{bar_bg} {}  {}",
                pill("VISUAL", Some("#ebcb8b"), (235, 203, 139)),
                keycaps(&[("j/k", "Extend"), ("c", "Comment range"), ("Esc", "Cancel")])
            )
        } else {
            keycaps(&[
                ("c", "Inline/Reply"),
                ("V", "Range"),
                ("x", "Del"),
                ("R", "Review"),
                ("f", "Files"),
                ("O", "Jump"),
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

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn kani_remap_scroll_on_resize_bounded_and_monotonic() {
        let s1: usize = kani::any();
        let s2: usize = kani::any();
        let old_len: usize = kani::any();
        let new_len: usize = kani::any();
        let body_rows: usize = kani::any();
        kani::assume(
            s1 <= s2 && s2 <= 4_096 && old_len <= 4_096 && new_len <= 4_096 && body_rows <= 256,
        );

        let r1 = remap_scroll_on_resize(s1, old_len, new_len, body_rows);
        let r2 = remap_scroll_on_resize(s2, old_len, new_len, body_rows);

        let eff_rows = if body_rows == 0 { 1 } else { body_rows };
        let max_top = new_len.saturating_sub(eff_rows);
        assert!(r1 <= max_top);
        assert!(r2 <= max_top);
        assert!(r1 <= r2);
        if s1 == 0 || old_len == 0 || new_len == 0 {
            assert_eq!(r1, 0);
        }
    }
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
}
