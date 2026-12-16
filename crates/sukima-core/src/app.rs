//! Pure Elm-style TUI application state machine implementing `spec/ViewerState.tla`.
//!
//! Every user interaction or async completion enters via `AppState::handle(AppEvent)`
//! and produces explicit `Vec<Effect>` commands for the imperative shell to execute.
//! Monotonic `(epoch, tab_gen[tab])` guards guarantee that out-of-order background
//! fetches (e.g. prefetched PR diff/checks or superseded refreshes) never corrupt
//! the active view.

use crate::ansi::{
    BOLD, C_BORDER, C_CYAN, C_H3, C_MUTED, DIM, RST, bg_rgb, clip_plain, fg_rgb,
    highlight_ansi_line, pad_ansi, slice_plain_cols, strip_ansi, visible_width, wrap_ansi_line,
};
use crate::config::Config;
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

    history: Vec<HistoryFrame>,
    persisted_history: Vec<PersistedHistoryEntry>,
    images: BTreeMap<String, ImageSlot>,
    rendered_cache: [Option<RenderedDoc>; 3],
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
            history,
            persisted_history: persisted,
            images: BTreeMap::new(),
            rendered_cache: [None, None, None],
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
                Vec::new()
            }
            InputEvent::WheelUp(n) => {
                self.scroll_by(-((n as isize).saturating_mul(2)));
                Vec::new()
            }
            InputEvent::Key(key) => match key {
                KeyEvent::Char('q' | 'Q') | KeyEvent::CtrlC => vec![Effect::Quit],
                KeyEvent::Esc => {
                    if !self.search_query.is_empty() {
                        self.search_query.clear();
                        self.search_matches.clear();
                        self.search_match_pos = None;
                        self.status_msg = "Search cleared".to_owned();
                        Vec::new()
                    } else {
                        vec![Effect::Quit]
                    }
                }
                KeyEvent::Char('j') | KeyEvent::Down => {
                    self.scroll_by(1);
                    Vec::new()
                }
                KeyEvent::Char('k') | KeyEvent::Up => {
                    self.scroll_by(-1);
                    Vec::new()
                }
                KeyEvent::Char(' ') | KeyEvent::PgDn => {
                    self.scroll_by(body_rows as isize);
                    Vec::new()
                }
                KeyEvent::Char('b') | KeyEvent::PgUp => {
                    self.scroll_by(-(body_rows as isize));
                    Vec::new()
                }
                KeyEvent::CtrlD => {
                    self.scroll_by(half as isize);
                    Vec::new()
                }
                KeyEvent::CtrlU => {
                    self.scroll_by(-(half as isize));
                    Vec::new()
                }
                KeyEvent::Char('g') | KeyEvent::Home => {
                    self.scroll_pos[self.active_tab.index()] = 0;
                    self.status_msg.clear();
                    Vec::new()
                }
                KeyEvent::Char('G') | KeyEvent::End => {
                    self.scroll_pos[self.active_tab.index()] = usize::MAX / 2;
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
                KeyEvent::Char('t') => {
                    self.hide_collapsed = !self.hide_collapsed;
                    self.invalidate_render_cache();
                    if !self.search_query.is_empty() {
                        self.recompute_search();
                    }
                    self.status_msg = if self.hide_collapsed {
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
                KeyEvent::Char('c')
                    if matches!(
                        self.target.kind,
                        TargetKind::GitHubPr | TargetKind::GitHubIssue | TargetKind::LinearIssue
                    ) =>
                {
                    vec![Effect::LaunchEditor(self.target.clone())]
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
                    let doc = self.ensure_rendered(Tab::Diff);
                    let indexed = index_diff_files(&doc.lines, &files);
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
                            self.scroll_pos[Tab::Diff.index()] = chosen.line.saturating_sub(1);
                            self.status_msg = chosen.path.clone();
                        }
                        Vec::new()
                    }
                    Overlay::Help { .. } => Vec::new(),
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
                Some(TabPayload::Diff { rendered, .. }) => wrap_text_doc(rendered, cols),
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

        let (lines, top, pct, placements, hidden_count) =
            if matches!(self.overlay, Some(Overlay::Help { .. })) {
                // Keep the underlying page visible (dimmed) behind the floating help modal.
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
                let scroll = match &mut self.overlay {
                    Some(Overlay::Help { scroll }) => scroll,
                    _ => unreachable!(),
                };
                let (modal_frame, pct) =
                    compose_help_modal(&bg_lines, bg_top, cols, body_rows, scroll);
                (modal_frame, 0usize, pct, Vec::new(), hidden_count)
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
                let max_top = doc.lines.len().saturating_sub(body_rows);
                let top = self.scroll_pos[tab_idx].min(max_top);
                self.scroll_pos[tab_idx] = top;
                let pct = if doc.lines.len() <= body_rows {
                    "ALL".to_owned()
                } else {
                    format!("{}%", (top + body_rows) * 100 / doc.lines.len().max(1))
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
            format!(" {}{back_hint}   {}", self.target.title, tabs_lbl.join(" "))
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
            }
        } else {
            let left = match self.target.kind {
                TargetKind::GitHubPr => {
                    " 1:View 2:Diff 3:Chk f:Files /:Find l:Links O:Go c:Cmt o:Web ?:Help q:Quit"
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

        for row in 0..body_rows {
            let li = top + row;
            buf.push_str("\x1b[2K");
            if let Some(ln) = lines.get(li) {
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
        Overlay::Help { .. } => {}
    }
    (lines, sel_idx, total)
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
            "PR Tabs & Diff",
            &[
                ("1 / 2 (d) / 3", "PR tabs: Overview / Diff / Checks"),
                ("f", "Changed files overlay (PR Diff)"),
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
}
