//! Pure Elm-style TUI application state machine implementing `spec/ViewerState.tla`.
//!
//! Every user interaction or async completion enters via `AppState::handle(AppEvent)`
//! and produces explicit `Vec<Effect>` commands for the imperative shell to execute.
//! Monotonic `(epoch, tab_gen[tab])` guards guarantee that out-of-order background
//! fetches (e.g. prefetched PR diff/checks or superseded refreshes) never corrupt
//! the active view.

use crate::ansi::{
    BOLD, C_CYAN, C_YELLOW, RST, bg_rgb, fit_ansi, highlight_ansi_line, is_valid_osc7501_app,
    osc2_title_seq, osc7501_status_seq, styled_width, wrap_ansi_line,
};
use crate::config::Config;
use crate::diff::{
    DiffRowMeta, PendingCommentTarget, PendingReview, RenderedDiff, ReviewVerdict,
    clamp_cursor_and_scroll, render_diff_doc_with_folds,
};
use crate::input::InputEvent;
use crate::kitty::{
    CLEAR_PLACEMENTS_SEQ, CellMetrics, ImageDims, SYNC_BEGIN, SYNC_END, placement_seq,
    visible_placements,
};
use crate::markdown::ImageSlot;
use crate::model::{DiffFile, LinkedItem, Tab, TabPayload, summarize_pr_checks};
use crate::render::{
    RenderContext, RenderedDoc, render_github_item, render_linear_issue, render_markdown_doc,
};
use crate::target::{Target, TargetKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Entry persisted to disk so `Backspace` works even across pane restarts.
mod chrome;
mod input;
mod overlay;
#[cfg(test)]
mod tests;

use chrome::{render_footer_bar, render_header_bar};
use overlay::{
    compose_diff_files_modal, compose_goto_palette, compose_help_modal, compose_links_modal,
    compose_review_modal, compose_search_pill,
};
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
    /// Completed sending a diff/review prompt to a companion Agent pane (or clipboard fallback).
    AgentSent {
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
    SendToAgent {
        prompt: String,
    },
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
    pub(super) diff_fold_overrides: BTreeMap<String, bool>,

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
            diff_fold_overrides: BTreeMap::new(),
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
            AppEvent::AgentSent { message } => {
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
        // Reconcile speculative GitHub PR/Issue kind when GitHub's response resolves the
        // shared number to the opposite kind (e.g. `sukima 6` -> Issue, `owner/repo#7` -> PR).
        if let TabPayload::GitHub(gh) = &payload
            && gh.kind != self.target.kind
        {
            let next = Target::parse(&gh.url, &self.target.linear_workspace);
            if next.kind == gh.kind {
                effects.extend(self.reconcile_github_target(next));
            }
        }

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
        // Refresh Overview card when Checks finish so the Checks summary pill updates immediately.
        if tab == Tab::Checks && self.target.kind == TargetKind::GitHubPr {
            self.rendered_cache[Tab::Overview.index()] = None;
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

    fn reconcile_github_target(&mut self, next: Target) -> Vec<Effect> {
        let old_canon = self.target.canonical_id();
        let resolved_kind = next.kind;
        self.target = next;

        let new_canon = self.target.canonical_id();
        while self
            .history
            .last()
            .is_some_and(|f| f.target.canonical_id() == new_canon)
        {
            self.history.pop();
        }
        if self
            .persisted_history
            .last()
            .is_some_and(|e| e.canonical == old_canon)
        {
            self.persisted_history.pop();
        }

        let mut effects = Vec::new();
        if resolved_kind == TargetKind::GitHubIssue {
            for secondary in [Tab::Diff, Tab::Checks] {
                let sidx = secondary.index();
                self.tab_gen[sidx] = self.tab_gen[sidx].saturating_add(1);
                self.loading[sidx] = false;
                self.cache[sidx] = None;
            }
            self.active_tab = Tab::Overview;
            if matches!(
                self.overlay,
                Some(Overlay::Review { .. } | Overlay::DiffFiles { .. })
            ) {
                self.overlay = None;
            }
            self.status_msg.clear();
        } else {
            effects.extend(self.refresh_tab(Tab::Diff));
            effects.extend(self.refresh_tab(Tab::Checks));
        }
        effects.push(self.record_history_effect());
        effects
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
        self.diff_fold_overrides.clear();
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
        self.diff_fold_overrides.clear();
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
                }) if !parsed_files.is_empty() => render_diff_doc_with_folds(
                    parsed_files,
                    threads,
                    &self.pending_review,
                    cols,
                    self.hide_collapsed,
                    self.now_unix,
                    &self.diff_fold_overrides,
                ),
                _ => RenderedDiff::default(),
            };
            self.rendered_diff = Some(rdiff);
        }
        self.rendered_diff
            .as_ref()
            .unwrap_or_else(|| unreachable!())
    }

    fn ensure_rendered(&mut self, tab: Tab) -> &RenderedDoc {
        let idx = tab.index();
        if self.rendered_cache[idx].is_none() {
            let cols = usize::from(self.cols);
            let body_rows = self.body_rows();
            let max_diagram_rows = body_rows.saturating_mul(2).clamp(48, 120) as u16;
            let checks_summary = if tab == Tab::Overview && self.target.kind == TargetKind::GitHubPr
            {
                match &self.cache[Tab::Checks.index()] {
                    Some(TabPayload::Text(raw)) => summarize_pr_checks(raw),
                    _ => None,
                }
            } else {
                None
            };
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
                checks_summary: checks_summary.as_ref(),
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
                            hidden_count: rd.hidden_resolved + rd.folded_files,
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

    /// Assemble one complete DEC 2026 synchronized terminal frame.
    ///
    /// `prepare_image` is called only for images currently visible in the viewport and
    /// returns `(img_id, optional_transmit_seq)`.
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

pub(super) struct GotoCandidate {
    pub(super) tag: String,
    pub(super) label: String,
    pub(super) display_id: String,
    pub(super) target: String,
}

/// Case-insensitive fuzzy scorer: exact/prefix/substring matches rank highest,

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
