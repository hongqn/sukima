//! Interactive terminal UI runtime (and static ANSI non-TTY fallback).
//!
//! Drives `sukima_core::app::AppState` via `crossterm` raw mode, background
//! worker threads for async tab prefetches & image decoding, and DEC 2026
//! synchronized output + Kitty Graphics Protocol.

use crate::browser::{find_bin, open_in_browser};
use crate::provider::{fetch_image_png, fetch_tab, post_comment, submit_github_review};
use crate::tty_size::{install_sigwinch_handler, take_sigwinch, terminal_geometry};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sukima_core::ansi::{OSC7501_CLEAR_SEQ, osc52_copy_seq};
use sukima_core::app::{AppEvent, AppState, Effect, PersistedHistoryEntry};
use sukima_core::config::Config;
use sukima_core::diff::{DiffSide, PendingCommentTarget, ReviewVerdict};
use sukima_core::input::InputParser;
use sukima_core::kitty::{
    CLEAR_ALL_IMAGES_SEQ, CLEAR_PLACEMENTS_SEQ, CellMetrics, encode_transmit_png,
};
use sukima_core::markdown::ImageSlot;
use sukima_core::model::{Tab, TabPayload};
use sukima_core::render::{
    RenderContext, render_github_item, render_linear_issue, render_markdown_doc,
};
use sukima_core::target::{Target, TargetKind};

/// Run the viewer: static ANSI if stdout/stdin is not a TTY, interactive TUI otherwise.
pub fn run_viewer(
    target: Target,
    config: Config,
    cwd_github_repo: Option<(String, String)>,
) -> Result<(), String> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return run_static(target, config);
    }
    run_interactive(target, config, cwd_github_repo)
}

/// Render a single full headless TUI frame (top bar + rendered doc + bottom bar) to stdout.
///
/// Useful for automated UI verification and visual inspection without spawning a Rex pane.
pub fn run_dump_frame(
    target: Target,
    config: Config,
    cwd_github_repo: Option<(String, String)>,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    let cols = cols.max(40);
    let rows = rows.max(12);
    let (mut app, init_effects) = AppState::new(
        target,
        config.clone(),
        Vec::new(),
        cols,
        rows,
        CellMetrics::default(),
        now_unix(),
    );
    app.set_cwd_github_repo(cwd_github_repo);
    app.set_mermaid_cache_dir(
        crate::mermaid::mermaid_cache_dir()
            .to_str()
            .map(str::to_owned),
    );

    // Execute Overview and (for PRs) Checks fetches synchronously so the dumped frame
    // includes the full card and Checks summary pill (including after Issue -> PR upgrades).
    let mut queue: std::collections::VecDeque<Effect> = init_effects.into();
    while let Some(eff) = queue.pop_front() {
        if let Effect::FetchTab {
            epoch,
            generation,
            target,
            tab,
            cols,
            rows,
        } = eff
            && matches!(tab, Tab::Overview | Tab::Checks)
            && generation == app.tab_gen[tab.index()]
        {
            let result = fetch_tab(&target, tab, cols, rows, &config);
            queue.extend(app.handle(AppEvent::FetchCompleted {
                epoch,
                generation,
                tab,
                result,
            }));
        }
    }

    let frame = app.render_frame(|_| None);
    let cleaned = sukima_core::ansi::clean_pty_text(&frame);
    println!("{cleaned}");
    Ok(())
}

fn run_static(target: Target, config: Config) -> Result<(), String> {
    let payload = fetch_tab(&target, Tab::Overview, 100, 40, &config)?;
    let ignored = config.ignored_prefixes();
    let ctx = RenderContext {
        width: 100,
        workspace: &target.linear_workspace,
        config: &config,
        ignored_prefixes: &ignored,
        hide_collapsed: true,
        show_images: false,
        cell: CellMetrics::default(),
        now_unix: now_unix(),
        max_diagram_rows: 36,
        mermaid_cache_dir: None,
        checks_summary: None,
    };
    match payload {
        TabPayload::Linear(issue) => {
            let doc = render_linear_issue(&issue, ctx, |_| ImageSlot::Failed);
            println!("{}", doc.lines.join("\n"));
        }
        TabPayload::GitHub(item) => {
            let doc = render_github_item(&item, ctx, |_| ImageSlot::Failed);
            println!("{}", doc.lines.join("\n"));
        }
        TabPayload::Markdown(md) => {
            let doc = render_markdown_doc(&md, ctx, |_| ImageSlot::Failed);
            println!("{}", doc.lines.join("\n"));
        }
        TabPayload::Diff { rendered, .. } => println!("{rendered}"),
        TabPayload::Text(t) => println!("{t}"),
    }
    Ok(())
}

struct ImageGpuCache {
    next_id: u32,
    entries: BTreeMap<String, (u32, Option<Vec<u8>>)>,
}

impl ImageGpuCache {
    fn new() -> Self {
        Self {
            next_id: 1,
            entries: BTreeMap::new(),
        }
    }

    fn insert_ready(&mut self, url: String, png: Vec<u8>) {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.entries.insert(url, (id, Some(png)));
    }

    fn prepare_for_frame(&mut self, url: &str) -> Option<(u32, String)> {
        let (id, pending_png) = self.entries.get_mut(url)?;
        let tx = if let Some(png) = pending_png.take() {
            encode_transmit_png(*id, &png)
        } else {
            String::new()
        };
        Some((*id, tx))
    }
}

enum RuntimeMsg {
    App(AppEvent),
    ImageBytes { url: String, png: Vec<u8> },
    InputBytes(Vec<u8>),
    InputClosed,
}

fn run_interactive(
    target: Target,
    config: Config,
    cwd_github_repo: Option<(String, String)>,
) -> Result<(), String> {
    install_sigwinch_handler();
    let (cols, rows, cell) = terminal_geometry();
    let prior_history = load_persisted_history();
    let (mut app, init_effects) =
        AppState::new(target, config, prior_history, cols, rows, cell, now_unix());
    app.set_cwd_github_repo(cwd_github_repo);
    app.set_mermaid_cache_dir(
        crate::mermaid::mermaid_cache_dir()
            .to_str()
            .map(str::to_owned),
    );

    crossterm::terminal::enable_raw_mode().map_err(|e| format!("raw mode failed: {e}"))?;
    let _guard = TerminalGuard {
        clear_osc7501: !matches!(
            app.config
                .rex_icons
                .mode
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "off" | "none"
        ),
    };

    let mut stdout = std::io::stdout();
    let mouse_init = if app.mouse_enabled {
        "\x1b[?1000h\x1b[?1006h"
    } else {
        ""
    };
    write!(stdout, "\x1b[?1049h\x1b[2J{mouse_init}")
        .and_then(|()| stdout.flush())
        .map_err(|e| e.to_string())?;

    let (tx, rx) = mpsc::channel::<RuntimeMsg>();

    // Dedicated stdin reader thread so key/mouse events never block async fetch completions.
    let input_tx = tx.clone();
    thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => {
                    let _ = input_tx.send(RuntimeMsg::InputClosed);
                    break;
                }
                Ok(n) => {
                    if input_tx
                        .send(RuntimeMsg::InputBytes(buf[..n].to_vec()))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    let _ = input_tx.send(RuntimeMsg::InputClosed);
                    break;
                }
            }
        }
    });

    let mut parser = InputParser::new();
    let mut gpu_cache = ImageGpuCache::new();
    let mut meta = TerminalMeta::default();
    let mut last_size = (cols, rows, cell);
    let mut last_frame = String::new();
    let poll_interval = (app.config.refresh_interval_secs > 0)
        .then(|| Duration::from_secs(app.config.refresh_interval_secs));
    let mut last_poll = Instant::now();

    // Dispatch initial effects (Overview + background PR Diff/Checks prefetch).
    if dispatch_effects(
        init_effects,
        &app,
        &tx,
        &mut stdout,
        &mut last_frame,
        &mut meta,
    )? {
        return Ok(());
    }
    meta.sync(&app, &mut stdout)?;
    draw_frame(&mut app, &mut gpu_cache, &mut stdout, &mut last_frame)?;

    loop {
        let msg = rx.recv_timeout(Duration::from_millis(20));
        let mut need_redraw = false;
        let mut pending_effects = Vec::new();

        // Check for terminal resize immediately on SIGWINCH or every tick.
        let winch = take_sigwinch();
        let cur_size = terminal_geometry();
        if winch || cur_size != last_size {
            last_size = cur_size;
            last_frame.clear();
            pending_effects.extend(app.handle(AppEvent::Resize {
                cols: cur_size.0,
                rows: cur_size.1,
                cell: cur_size.2,
            }));
            need_redraw = true;
        }

        // Trigger silent background refresh: local `.md` files always live-reload every 2s
        // (zero network/server load); remote GitHub/Linear targets only poll when opted in
        // via `refresh_interval_secs > 0`.
        let active_interval = if app.target.kind == TargetKind::MarkdownFile {
            Some(poll_interval.map_or(Duration::from_secs(2), |iv| iv.min(Duration::from_secs(2))))
        } else {
            poll_interval
        };
        if active_interval.is_some_and(|iv| last_poll.elapsed() >= iv) {
            last_poll = Instant::now();
            app.set_now_unix(now_unix());
            pending_effects.extend(app.handle(AppEvent::PollTick));
        }

        match msg {
            Ok(RuntimeMsg::InputBytes(bytes)) => {
                for ev in parser.feed(&bytes) {
                    pending_effects.extend(app.handle(AppEvent::Input(ev)));
                    need_redraw = true;
                }
            }
            Ok(RuntimeMsg::InputClosed) => break,
            Ok(RuntimeMsg::ImageBytes { url, png }) => {
                gpu_cache.insert_ready(url, png);
                need_redraw = true;
            }
            Ok(RuntimeMsg::App(ev)) => {
                app.set_now_unix(now_unix());
                pending_effects.extend(app.handle(ev));
                need_redraw = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(esc) = parser.flush_pending_esc() {
                    pending_effects.extend(app.handle(AppEvent::Input(esc)));
                    need_redraw = true;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        // Drain any immediately queued messages before rendering so bursts coalesce cleanly.
        while let Ok(more) = rx.try_recv() {
            match more {
                RuntimeMsg::InputBytes(bytes) => {
                    for ev in parser.feed(&bytes) {
                        pending_effects.extend(app.handle(AppEvent::Input(ev)));
                        need_redraw = true;
                    }
                }
                RuntimeMsg::InputClosed => return Ok(()),
                RuntimeMsg::ImageBytes { url, png } => {
                    gpu_cache.insert_ready(url, png);
                    need_redraw = true;
                }
                RuntimeMsg::App(ev) => {
                    app.set_now_unix(now_unix());
                    pending_effects.extend(app.handle(ev));
                    need_redraw = true;
                }
            }
        }

        if !pending_effects.is_empty() {
            if pending_effects
                .iter()
                .any(|e| matches!(e, Effect::FetchTab { .. }))
            {
                last_poll = Instant::now();
            }
            if dispatch_effects(
                pending_effects,
                &app,
                &tx,
                &mut stdout,
                &mut last_frame,
                &mut meta,
            )? {
                break;
            }
        }
        if need_redraw {
            meta.sync(&app, &mut stdout)?;
            draw_frame(&mut app, &mut gpu_cache, &mut stdout, &mut last_frame)?;
        }
    }

    Ok(())
}

#[derive(Default)]
struct TerminalMeta {
    last_status: Option<String>,
    last_title: Option<String>,
}

impl TerminalMeta {
    fn sync(&mut self, app: &AppState, stdout: &mut std::io::Stdout) -> Result<(), String> {
        let desired_status = app.rex_status_seq();
        let desired_title = Some(app.terminal_title_seq());
        let mut buf = String::new();
        if desired_status != self.last_status {
            match &desired_status {
                Some(seq) => buf.push_str(seq),
                None if self.last_status.is_some() => buf.push_str(OSC7501_CLEAR_SEQ),
                None => {}
            }
            self.last_status = desired_status;
        }
        if desired_title != self.last_title {
            if let Some(seq) = &desired_title {
                buf.push_str(seq);
            }
            self.last_title = desired_title;
        }
        if !buf.is_empty() {
            stdout
                .write_all(buf.as_bytes())
                .and_then(|()| stdout.flush())
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.last_status = None;
        self.last_title = None;
    }
}

fn draw_frame(
    app: &mut AppState,
    gpu_cache: &mut ImageGpuCache,
    stdout: &mut std::io::Stdout,
    last_frame: &mut String,
) -> Result<(), String> {
    let frame = app.render_frame(|url| gpu_cache.prepare_for_frame(url));
    if frame == *last_frame {
        return Ok(());
    }
    stdout
        .write_all(frame.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|e| e.to_string())?;
    *last_frame = frame;
    Ok(())
}

fn dispatch_effects(
    effects: Vec<Effect>,
    app: &AppState,
    tx: &mpsc::Sender<RuntimeMsg>,
    stdout: &mut std::io::Stdout,
    last_frame: &mut String,
    meta: &mut TerminalMeta,
) -> Result<bool, String> {
    for eff in effects {
        match eff {
            Effect::Quit => return Ok(true),
            Effect::FetchTab {
                epoch,
                generation,
                target,
                tab,
                cols,
                rows,
            } => {
                let tx_clone = tx.clone();
                let cfg = app.config.clone();
                thread::spawn(move || {
                    let result = fetch_tab(&target, tab, cols, rows, &cfg);
                    let _ = tx_clone.send(RuntimeMsg::App(AppEvent::FetchCompleted {
                        epoch,
                        generation,
                        tab,
                        result,
                    }));
                });
            }
            Effect::FetchImage {
                url,
                linear_workspace,
            } => {
                let tx_clone = tx.clone();
                thread::spawn(move || match fetch_image_png(&url, &linear_workspace) {
                    Ok((dims, png)) => {
                        let _ = tx_clone.send(RuntimeMsg::ImageBytes {
                            url: url.clone(),
                            png,
                        });
                        let _ = tx_clone.send(RuntimeMsg::App(AppEvent::ImageLoaded {
                            url,
                            result: Ok(dims),
                        }));
                    }
                    Err(e) => {
                        let _ = tx_clone.send(RuntimeMsg::App(AppEvent::ImageLoaded {
                            url,
                            result: Err(e),
                        }));
                    }
                });
            }
            Effect::RenderMermaid { key, source } => {
                let tx_clone = tx.clone();
                thread::spawn(
                    move || match crate::mermaid::render_mermaid_png(&key, &source) {
                        Ok((dims, png)) => {
                            let _ = tx_clone.send(RuntimeMsg::ImageBytes {
                                url: key.clone(),
                                png,
                            });
                            let _ = tx_clone.send(RuntimeMsg::App(AppEvent::ImageLoaded {
                                url: key,
                                result: Ok(dims),
                            }));
                        }
                        Err(e) => {
                            let _ = tx_clone.send(RuntimeMsg::App(AppEvent::ImageLoaded {
                                url: key,
                                result: Err(e),
                            }));
                        }
                    },
                );
            }
            Effect::CopyClipboard(text) => {
                let seq = osc52_copy_seq(&text);
                let _ = stdout
                    .write_all(seq.as_bytes())
                    .and_then(|()| stdout.flush());
            }
            Effect::SendToAgent { prompt } => {
                // Always also place the prompt in clipboard (OSC 52) if no companion Rex
                // pane is available, or send straight into the sibling Rex pane.
                match crate::mux::send_to_companion_pane(&prompt, &app.config) {
                    Ok(message) => {
                        let _ = tx.send(RuntimeMsg::App(AppEvent::AgentSent { message }));
                    }
                    Err(_) => {
                        let seq = osc52_copy_seq(&prompt);
                        let _ = stdout
                            .write_all(seq.as_bytes())
                            .and_then(|()| stdout.flush());
                        let _ = tx.send(RuntimeMsg::App(AppEvent::AgentSent {
                            message: "Copied agent prompt to clipboard".to_owned(),
                        }));
                    }
                }
            }
            Effect::OpenBrowser(url) => {
                let tx_clone = tx.clone();
                let cfg = app.config.clone();
                thread::spawn(move || {
                    let message = match open_in_browser(&url, &cfg) {
                        Ok(msg) => msg,
                        Err(err) => err.chars().take(64).collect(),
                    };
                    let _ = tx_clone.send(RuntimeMsg::App(AppEvent::BrowserOpened { message }));
                });
            }
            Effect::SetMouse(on) => {
                let seq = if on {
                    "\x1b[?1000h\x1b[?1006h"
                } else {
                    "\x1b[?1000l\x1b[?1006l"
                };
                let _ = stdout
                    .write_all(seq.as_bytes())
                    .and_then(|()| stdout.flush());
            }
            Effect::PersistHistory(items) => {
                save_persisted_history(&items);
            }
            Effect::LaunchEditor(target) => {
                let linear_uuid = match &app.cache[Tab::Overview.index()] {
                    Some(TabPayload::Linear(issue)) => Some(issue.id.clone()),
                    _ => None,
                };
                let (ok, message) =
                    run_editor_comment(&target, linear_uuid.as_deref(), app.mouse_enabled, stdout);
                last_frame.clear();
                meta.reset();
                let _ = tx.send(RuntimeMsg::App(AppEvent::CommentPosted { ok, message }));
            }
            Effect::LaunchReviewCommentEditor {
                target,
                draft_id,
                comment_target,
                initial_body,
                context_snippet,
            } => {
                let (body, cancelled) = run_editor_review_comment(
                    &target,
                    &comment_target,
                    &initial_body,
                    &context_snippet,
                    app.mouse_enabled,
                    stdout,
                );
                last_frame.clear();
                meta.reset();
                let _ = tx.send(RuntimeMsg::App(AppEvent::ReviewCommentDrafted {
                    draft_id,
                    comment_target,
                    context_snippet,
                    body,
                    cancelled,
                }));
            }
            Effect::LaunchReviewSummaryEditor {
                target,
                initial_summary,
                verdict,
                pending_count,
            } => {
                let (summary, cancelled) = run_editor_review_summary(
                    &target,
                    &initial_summary,
                    verdict,
                    pending_count,
                    app.mouse_enabled,
                    stdout,
                );
                last_frame.clear();
                meta.reset();
                let _ = tx.send(RuntimeMsg::App(AppEvent::ReviewSummaryEdited {
                    summary,
                    cancelled,
                }));
            }
            Effect::SubmitReview {
                target,
                head_sha,
                review,
            } => {
                let tx_clone = tx.clone();
                thread::spawn(move || {
                    let (ok, message) = match submit_github_review(&target, &head_sha, &review) {
                        Ok(msg) => (true, msg),
                        Err(err) => (false, err.chars().take(80).collect()),
                    };
                    let _ =
                        tx_clone.send(RuntimeMsg::App(AppEvent::ReviewSubmitted { ok, message }));
                });
            }
            Effect::EditFile(path) => {
                let (ok, message) = run_editor_file(&path, app.mouse_enabled, stdout);
                last_frame.clear();
                meta.reset();
                let _ = tx.send(RuntimeMsg::App(AppEvent::FileEdited { ok, message }));
            }
        }
    }
    Ok(false)
}

fn run_editor_file(
    path: &str,
    mouse_enabled: bool,
    stdout: &mut std::io::Stdout,
) -> (bool, String) {
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.is_empty()))
        .or_else(|| find_bin("nvim"))
        .or_else(|| find_bin("vim"))
        .or_else(|| find_bin("vi"));
    let Some(editor) = editor else {
        return (false, "No editor found ($EDITOR/nvim/vim)".to_owned());
    };

    let expanded = crate::provider::expand_tilde(path);
    let _ = crossterm::terminal::disable_raw_mode();
    let _ = write!(
        stdout,
        "\x1b[?1000l\x1b[?1006l{CLEAR_PLACEMENTS_SEQ}{OSC7501_CLEAR_SEQ}\x1b[?25h\x1b[?1049l"
    )
    .and_then(|()| stdout.flush());

    let status = Command::new(&editor).arg(&expanded).status();

    let _ = crossterm::terminal::enable_raw_mode();
    let mouse_seq = if mouse_enabled {
        "\x1b[?1000h\x1b[?1006h"
    } else {
        ""
    };
    let _ = write!(stdout, "\x1b[?1049h\x1b[2J{mouse_seq}").and_then(|()| stdout.flush());

    match status {
        Ok(s) if s.success() => (true, "Reloaded file".to_owned()),
        Ok(_) => (true, "Editor exited".to_owned()),
        Err(e) => (false, format!("Editor failed: {e}")),
    }
}

fn run_editor_comment(
    target: &Target,
    linear_uuid: Option<&str>,
    mouse_enabled: bool,
    stdout: &mut std::io::Stdout,
) -> (bool, String) {
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.is_empty()))
        .or_else(|| find_bin("nvim"))
        .or_else(|| find_bin("vim"))
        .or_else(|| find_bin("vi"));
    let Some(editor) = editor else {
        return (false, "No editor found ($EDITOR/nvim/vim)".to_owned());
    };

    let tmp_path = std::env::temp_dir().join(format!("sukima-edit-{}.md", std::process::id()));
    let template = format!(
        "\n<!-- Comment on {} -->\n<!-- Lines starting with <!-- are stripped. Leave empty to cancel. -->\n",
        target.title
    );
    if std::fs::write(&tmp_path, template).is_err() {
        return (false, "Failed to create temp file".to_owned());
    }

    // Leave alt-screen & raw mode cleanly for $EDITOR.
    let _ = crossterm::terminal::disable_raw_mode();
    let _ = write!(
        stdout,
        "\x1b[?1000l\x1b[?1006l{CLEAR_PLACEMENTS_SEQ}{OSC7501_CLEAR_SEQ}\x1b[?25h\x1b[?1049l"
    )
    .and_then(|()| stdout.flush());

    let _ = Command::new(&editor).arg(&tmp_path).status();

    // Restore raw mode & alt-screen.
    let _ = crossterm::terminal::enable_raw_mode();
    let mouse_seq = if mouse_enabled {
        "\x1b[?1000h\x1b[?1006h"
    } else {
        ""
    };
    let _ = write!(stdout, "\x1b[?1049h\x1b[2J{mouse_seq}").and_then(|()| stdout.flush());

    let raw = std::fs::read_to_string(&tmp_path).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp_path);
    let body: String = raw
        .lines()
        .filter(|l| !l.trim_start().starts_with("<!--"))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned();
    if body.is_empty() {
        return (false, "Comment cancelled".to_owned());
    }

    match post_comment(target, &body, linear_uuid) {
        Ok(()) => (true, "Comment posted!".to_owned()),
        Err(e) => (false, e.chars().take(60).collect()),
    }
}

fn run_editor_template(
    initial: &str,
    header_comments: &[String],
    mouse_enabled: bool,
    stdout: &mut std::io::Stdout,
) -> (Option<String>, bool) {
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.is_empty()))
        .or_else(|| find_bin("nvim"))
        .or_else(|| find_bin("vim"))
        .or_else(|| find_bin("vi"));
    let Some(editor) = editor else {
        return (None, true);
    };

    let tmp_path = std::env::temp_dir().join(format!("sukima-review-{}.md", std::process::id()));
    let mut template = String::new();
    if !initial.is_empty() {
        template.push_str(initial);
        if !template.ends_with('\n') {
            template.push('\n');
        }
    }
    template.push('\n');
    for line in header_comments {
        let safe = line.replace("-->", "-- >");
        template.push_str(&format!("<!-- {safe} -->\n"));
    }
    template.push_str(
        "<!-- Lines starting with <!-- are stripped. Leave empty to cancel/remove. -->\n",
    );

    if std::fs::write(&tmp_path, template).is_err() {
        return (None, true);
    }

    let _ = crossterm::terminal::disable_raw_mode();
    let _ = write!(
        stdout,
        "\x1b[?1000l\x1b[?1006l{CLEAR_PLACEMENTS_SEQ}{OSC7501_CLEAR_SEQ}\x1b[?25h\x1b[?1049l"
    )
    .and_then(|()| stdout.flush());

    let status = Command::new(&editor).arg(&tmp_path).status();

    let _ = crossterm::terminal::enable_raw_mode();
    let mouse_seq = if mouse_enabled {
        "\x1b[?1000h\x1b[?1006h"
    } else {
        ""
    };
    let _ = write!(stdout, "\x1b[?1049h\x1b[2J{mouse_seq}").and_then(|()| stdout.flush());

    let raw = std::fs::read_to_string(&tmp_path).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp_path);
    if !status.is_ok_and(|s| s.success()) {
        return (None, true);
    }
    let body: String = raw
        .lines()
        .filter(|l| !l.trim_start().starts_with("<!--"))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned();
    (Some(body), false)
}

fn run_editor_review_comment(
    target: &Target,
    comment_target: &PendingCommentTarget,
    initial_body: &str,
    context_snippet: &[String],
    mouse_enabled: bool,
    stdout: &mut std::io::Stdout,
) -> (Option<String>, bool) {
    let mut header = Vec::new();
    match comment_target {
        PendingCommentTarget::Inline {
            path,
            side,
            line,
            start_line,
            ..
        } => {
            let range = match start_line {
                Some(s) if *s != *line => format!("L{s}-L{line}"),
                _ => format!("L{line}"),
            };
            let side_s = if *side == DiffSide::Left {
                "LEFT/OLD"
            } else {
                "RIGHT/NEW"
            };
            header.push(format!(
                "Pending inline comment on {} · {path}:{range} ({side_s})",
                target.title
            ));
        }
        PendingCommentTarget::ThreadReply {
            path,
            line,
            reply_to_author,
            ..
        } => {
            let ln = line.map_or_else(String::new, |l| format!(":L{l}"));
            header.push(format!(
                "Pending reply to @{reply_to_author} on {} · {path}{ln}",
                target.title
            ));
        }
    }
    if !context_snippet.is_empty() {
        header.push("Context:".to_owned());
        for s in context_snippet {
            header.push(format!("  {s}"));
        }
    }
    run_editor_template(initial_body, &header, mouse_enabled, stdout)
}

fn run_editor_review_summary(
    target: &Target,
    initial_summary: &str,
    verdict: ReviewVerdict,
    pending_count: usize,
    mouse_enabled: bool,
    stdout: &mut std::io::Stdout,
) -> (Option<String>, bool) {
    let header = vec![
        format!("Overall PR review summary for {}", target.title),
        format!(
            "Verdict: {} · {pending_count} pending inline draft(s)",
            verdict.label()
        ),
    ];
    run_editor_template(initial_summary, &header, mouse_enabled, stdout)
}

struct TerminalGuard {
    clear_osc7501: bool,
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
        let mut stdout = std::io::stdout();
        let clear_status = if self.clear_osc7501 {
            OSC7501_CLEAR_SEQ
        } else {
            ""
        };
        let _ = write!(
            stdout,
            "\x1b[?1000l\x1b[?1006l{CLEAR_ALL_IMAGES_SEQ}{clear_status}\x1b[?25h\x1b[?1049l"
        );
        let _ = stdout.flush();
    }
}

fn history_file_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("sukima/history.json"));
    }
    let home = PathBuf::from(std::env::var("HOME").ok()?);
    #[cfg(target_os = "macos")]
    {
        Some(home.join("Library/Caches/sukima/history.json"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(home.join(".cache/sukima/history.json"))
    }
}

fn load_persisted_history() -> Vec<PersistedHistoryEntry> {
    let Some(path) = history_file_path() else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_persisted_history(items: &[PersistedHistoryEntry]) {
    let Some(path) = history_file_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string(items) {
        let _ = std::fs::write(path, json);
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}
