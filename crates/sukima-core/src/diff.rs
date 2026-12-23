//! Structured unified diff parser, GitHub PR review-thread model, pending
//! batch-review drafts, and Nord TrueColor inline-comment diff renderer.
//!
//! Pure functional core (no IO, `#![forbid(unsafe_code)]`). Every rendered
//! terminal row carries deterministic `DiffRowMeta` so the TUI can move a line
//! cursor, select multi-line hunk ranges, attach inline review comments or
//! thread replies, and submit an atomic GitHub Pull Request Review.

use crate::ansi::{
    BOLD, C_BORDER, C_CYAN, C_GREEN, C_H2, C_MUTED, C_PURPLE, C_RED, C_YELLOW, DIM, ITALIC, RST,
    bg_rgb, fg_rgb, fit_ansi, pill, styled_width, wrap_ansi_line,
};
use crate::render::rel_time;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

/// Side of a unified diff line (matches GitHub REST/GraphQL `DiffSide`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DiffSide {
    Left,
    Right,
}

impl DiffSide {
    #[must_use]
    pub const fn as_github_str(self) -> &'static str {
        match self {
            Self::Left => "LEFT",
            Self::Right => "RIGHT",
        }
    }

    #[must_use]
    pub fn from_github_str(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("LEFT") {
            Self::Left
        } else {
            Self::Right
        }
    }
}

/// Classification of one line inside a unified diff hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffLineKind {
    Context,
    Add,
    Del,
}

/// One source line inside a parsed diff hunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedDiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
}

impl ParsedDiffLine {
    /// Canonical GitHub `(side, line)` anchor for commenting on this diff line.
    #[must_use]
    pub const fn comment_anchor(&self) -> Option<(DiffSide, u32)> {
        match self.kind {
            DiffLineKind::Del => match self.old_line {
                Some(ln) if ln > 0 => Some((DiffSide::Left, ln)),
                _ => None,
            },
            DiffLineKind::Add | DiffLineKind::Context => match self.new_line {
                Some(ln) if ln > 0 => Some((DiffSide::Right, ln)),
                _ => None,
            },
        }
    }
}

/// One `@@ -a,b +c,d @@` hunk within a changed file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedDiffHunk {
    pub header: String,
    pub old_start: u32,
    pub new_start: u32,
    pub lines: Vec<ParsedDiffLine>,
}

/// One changed file in a unified git diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedDiffFile {
    pub path: String,
    pub old_path: String,
    pub added: usize,
    pub removed: usize,
    pub is_binary: bool,
    pub hunks: Vec<ParsedDiffHunk>,
}

/// A single comment inside a GitHub Pull Request review thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewComment {
    pub author: String,
    pub body: String,
    pub created_at: String,
}

/// An existing GitHub Pull Request inline review thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewThread {
    pub id: String,
    pub path: String,
    pub side: DiffSide,
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    pub start_side: Option<DiffSide>,
    pub is_resolved: bool,
    pub is_outdated: bool,
    pub comments: Vec<ReviewComment>,
}

/// Verdict selected when submitting a batch GitHub PR review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ReviewVerdict {
    #[default]
    Comment,
    Approve,
    RequestChanges,
}

impl ReviewVerdict {
    #[must_use]
    pub const fn as_github_event(self) -> &'static str {
        match self {
            Self::Comment => "COMMENT",
            Self::Approve => "APPROVE",
            Self::RequestChanges => "REQUEST_CHANGES",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Comment => "COMMENT",
            Self::Approve => "APPROVE",
            Self::RequestChanges => "REQUEST CHANGES",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Comment => Self::Approve,
            Self::Approve => Self::RequestChanges,
            Self::RequestChanges => Self::Comment,
        }
    }

    #[must_use]
    pub const fn prev(self) -> Self {
        match self {
            Self::Comment => Self::RequestChanges,
            Self::Approve => Self::Comment,
            Self::RequestChanges => Self::Approve,
        }
    }
}

/// Target of a pending review draft: either a new inline comment or a reply to an existing thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PendingCommentTarget {
    Inline {
        path: String,
        side: DiffSide,
        line: u32,
        start_line: Option<u32>,
        start_side: Option<DiffSide>,
    },
    ThreadReply {
        thread_id: String,
        path: String,
        side: DiffSide,
        line: Option<u32>,
        reply_to_author: String,
    },
}

/// One queued local draft inside an unsubmitted PR review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingComment {
    pub id: u64,
    pub target: PendingCommentTarget,
    pub body: String,
    pub context_snippet: Vec<String>,
}

impl PendingComment {
    #[must_use]
    pub fn location_label(&self) -> String {
        match &self.target {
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
                let side_tag = if *side == DiffSide::Left {
                    " [OLD]"
                } else {
                    ""
                };
                format!("{path}:{range}{side_tag}")
            }
            PendingCommentTarget::ThreadReply {
                path,
                line,
                reply_to_author,
                ..
            } => {
                let ln = line.map_or_else(String::new, |l| format!(":L{l}"));
                if reply_to_author.is_empty() {
                    format!("Reply on {path}{ln}")
                } else {
                    format!("Reply to @{reply_to_author} on {path}{ln}")
                }
            }
        }
    }
}

/// Full pending batch review state for the currently open GitHub PR.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PendingReview {
    pub verdict: ReviewVerdict,
    pub summary: String,
    pub comments: Vec<PendingComment>,
    next_id: u64,
}

impl PendingReview {
    pub fn add_comment(
        &mut self,
        target: PendingCommentTarget,
        body: String,
        context_snippet: Vec<String>,
    ) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.comments.push(PendingComment {
            id,
            target,
            body,
            context_snippet,
        });
        id
    }

    pub fn update_comment(&mut self, id: u64, body: String) -> bool {
        if let Some(c) = self.comments.iter_mut().find(|c| c.id == id) {
            c.body = body;
            true
        } else {
            false
        }
    }

    pub fn remove_comment(&mut self, id: u64) -> bool {
        let before = self.comments.len();
        self.comments.retain(|c| c.id != id);
        self.comments.len() != before
    }

    #[must_use]
    pub fn has_unsaved_work(&self) -> bool {
        !self.comments.is_empty() || !self.summary.trim().is_empty()
    }

    #[must_use]
    pub fn inline_count(&self) -> usize {
        self.comments
            .iter()
            .filter(|c| matches!(c.target, PendingCommentTarget::Inline { .. }))
            .count()
    }

    #[must_use]
    pub fn reply_count(&self) -> usize {
        self.comments
            .iter()
            .filter(|c| matches!(c.target, PendingCommentTarget::ThreadReply { .. }))
            .count()
    }

    pub fn clear(&mut self) {
        self.verdict = ReviewVerdict::Comment;
        self.summary.clear();
        self.comments.clear();
    }
}

/// Semantic metadata attached to each rendered line of the PR Diff tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffRowMeta {
    FileHeader {
        path: String,
    },
    HunkHeader {
        path: String,
        hunk_idx: usize,
    },
    CodeLine {
        path: String,
        hunk_idx: usize,
        side: DiffSide,
        line: u32,
        kind: DiffLineKind,
        text: String,
    },
    ReviewThread {
        thread_id: String,
        path: String,
        side: DiffSide,
        line: Option<u32>,
        reply_to_author: String,
    },
    PendingDraft {
        draft_id: u64,
    },
    Other,
}

/// Normalized single-line or multi-line diff range validated for GitHub PR reviews.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSelection {
    pub path: String,
    pub side: DiffSide,
    pub line: u32,
    pub start_line: Option<u32>,
    pub start_side: Option<DiffSide>,
    pub context_snippet: Vec<String>,
}

/// High-level review category for a changed file in a PR diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiffFileCategory {
    Code,
    Test,
    Generated,
}

impl DiffFileCategory {
    #[must_use]
    pub const fn badge(self) -> Option<&'static str> {
        match self {
            Self::Code => None,
            Self::Test => Some("test"),
            Self::Generated => Some("gen"),
        }
    }
}

/// Classify a diff path into core code, test, or generated/lockfile noise.
#[must_use]
pub fn classify_diff_file(path: &str) -> DiffFileCategory {
    let lower = path.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);

    let is_lockfile = matches!(
        file_name,
        "cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lock"
            | "bun.lockb"
            | "poetry.lock"
            | "uv.lock"
            | "gemfile.lock"
            | "composer.lock"
            | "go.sum"
            | "flake.lock"
            | "podfile.lock"
            | "package.resolved"
    );
    let is_generated = is_lockfile
        || lower.ends_with(".snap")
        || lower.ends_with(".snap.new")
        || lower.ends_with(".min.js")
        || lower.ends_with(".min.css")
        || lower.ends_with(".pb.go")
        || lower.ends_with(".pb.rs")
        || lower.contains(".generated.")
        || lower.ends_with(".gen.go")
        || lower.starts_with("vendor/")
        || lower.contains("/vendor/")
        || lower.contains("/snapshots/")
        || lower.contains("/__snapshots__/");
    if is_generated {
        return DiffFileCategory::Generated;
    }

    let is_test = lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.contains("/tests/")
        || lower.contains("/test/")
        || lower.contains("/__tests__/")
        || file_name == "tests.rs"
        || file_name.starts_with("test_")
        || file_name.contains("_test.")
        || file_name.contains(".test.")
        || file_name.contains(".spec.");
    if is_test {
        return DiffFileCategory::Test;
    }

    DiffFileCategory::Code
}

/// Rendered structured diff view ready for viewport slicing and cursor interaction.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RenderedDiff {
    pub lines: Vec<String>,
    pub row_meta: Vec<DiffRowMeta>,
    /// Start row index per file path (aligned with `DiffFile` jump overlay).
    pub file_lines: BTreeMap<String, usize>,
    /// Start row indices of existing review threads and pending drafts (`[`/`]` navigation).
    pub comment_lines: Vec<usize>,
    /// Start row index per pending draft ID (for jumping from Review modal).
    pub draft_lines: BTreeMap<u64, usize>,
    /// Number of hidden resolved threads when `hide_resolved` is enabled.
    pub hidden_resolved: usize,
    /// Number of folded files (auto-folded generated/lockfiles or manually folded via `z`).
    pub folded_files: usize,
}

/// Parse a unified `git diff` / `gh pr diff` string into structured files, hunks, and numbered lines.
///
/// Total and panic-free on arbitrary input.
#[must_use]
pub fn parse_unified_diff(raw_diff: &str) -> Vec<ParsedDiffFile> {
    let mut files: Vec<ParsedDiffFile> = Vec::new();
    let mut cur_old: u32 = 0;
    let mut cur_new: u32 = 0;

    for raw_line in raw_diff.replace("\r\n", "\n").split('\n') {
        if let Some(rest) = raw_line.strip_prefix("diff --git ") {
            let (old_p, new_p) = parse_diff_git_paths(rest);
            files.push(ParsedDiffFile {
                path: new_p,
                old_path: old_p,
                added: 0,
                removed: 0,
                is_binary: false,
                hunks: Vec::new(),
            });
            cur_old = 0;
            cur_new = 0;
            continue;
        }

        let Some(file) = files.last_mut() else {
            continue;
        };

        if let Some(p) = raw_line.strip_prefix("rename to ") {
            let trimmed = unquote_git_path(p.trim());
            if !trimmed.is_empty() {
                file.path = trimmed;
            }
            continue;
        }
        if let Some(p) = raw_line.strip_prefix("rename from ") {
            let trimmed = unquote_git_path(p.trim());
            if !trimmed.is_empty() {
                file.old_path = trimmed;
            }
            continue;
        }
        if raw_line.starts_with("Binary files ") || raw_line == "GIT binary patch" {
            file.is_binary = true;
            continue;
        }
        if let Some(p) = raw_line.strip_prefix("+++ ") {
            let clean = strip_diff_prefix(p.trim(), "b/");
            if clean != "/dev/null" && !clean.is_empty() {
                file.path = clean;
            }
            continue;
        }
        if let Some(p) = raw_line.strip_prefix("--- ") {
            let clean = strip_diff_prefix(p.trim(), "a/");
            if clean != "/dev/null" && !clean.is_empty() {
                file.old_path = clean;
            }
            continue;
        }

        if raw_line.starts_with("@@ ")
            && let Some((old_start, new_start)) = parse_hunk_header(raw_line)
        {
            cur_old = old_start;
            cur_new = new_start;
            file.hunks.push(ParsedDiffHunk {
                header: raw_line.to_owned(),
                old_start,
                new_start,
                lines: Vec::new(),
            });
            continue;
        }

        let Some(hunk) = file.hunks.last_mut() else {
            continue;
        };

        if let Some(body) = raw_line.strip_prefix('+') {
            let ln = cur_new.max(1);
            cur_new = cur_new.saturating_add(1);
            file.added += 1;
            hunk.lines.push(ParsedDiffLine {
                kind: DiffLineKind::Add,
                old_line: None,
                new_line: Some(ln),
                text: body.to_owned(),
            });
        } else if let Some(body) = raw_line.strip_prefix('-') {
            let ln = cur_old.max(1);
            cur_old = cur_old.saturating_add(1);
            file.removed += 1;
            hunk.lines.push(ParsedDiffLine {
                kind: DiffLineKind::Del,
                old_line: Some(ln),
                new_line: None,
                text: body.to_owned(),
            });
        } else if let Some(body) = raw_line.strip_prefix(' ') {
            let ol = cur_old.max(1);
            let nl = cur_new.max(1);
            cur_old = cur_old.saturating_add(1);
            cur_new = cur_new.saturating_add(1);
            hunk.lines.push(ParsedDiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(ol),
                new_line: Some(nl),
                text: body.to_owned(),
            });
        } else if raw_line.starts_with('\\') {
            // `\ No newline at end of file` — metadata, does not advance line counters.
        }
    }

    files
}

fn parse_diff_git_paths(rest: &str) -> (String, String) {
    if let Some((a, b)) = rest.split_once(" b/") {
        let old_p = strip_diff_prefix(a.trim(), "a/");
        let new_p = unquote_git_path(b.trim());
        (old_p, new_p)
    } else {
        let p = unquote_git_path(rest.trim());
        (p.clone(), p)
    }
}

fn strip_diff_prefix(raw: &str, prefix: &str) -> String {
    let unquoted = unquote_git_path(raw);
    unquoted
        .strip_prefix(prefix)
        .unwrap_or(&unquoted)
        .to_owned()
}

fn unquote_git_path(s: &str) -> String {
    let trimmed = s.split('\t').next().unwrap_or(s).trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Parse `@@ -old_start[,old_count] +new_start[,new_count] @@ ...` returning `(old_start, new_start)`.
#[must_use]
pub fn parse_hunk_header(line: &str) -> Option<(u32, u32)> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let range_part = &rest[..end];
    let mut parts = range_part.split_whitespace();
    let old_tok = parts.next()?.strip_prefix('-')?;
    let new_tok = parts.next()?.strip_prefix('+')?;
    let old_start = old_tok.split(',').next()?.parse::<u32>().ok()?;
    let new_start = new_tok.split(',').next()?.parse::<u32>().ok()?;
    Some((old_start, new_start))
}

/// Normalize a single-row or visual multi-line selection into a valid GitHub PR comment range.
///
/// Enforces GitHub's constraints:
/// - Both endpoints must be `DiffRowMeta::CodeLine` within the **same file and same hunk**.
/// - Multi-line ranges must have `start_line < end_line` (collapsing identical lines to single-line).
pub fn normalize_diff_selection(
    row_meta: &[DiffRowMeta],
    anchor: Option<usize>,
    cursor: usize,
) -> Result<DiffSelection, String> {
    if row_meta.is_empty() || cursor >= row_meta.len() {
        return Err("Move cursor onto a diff line first".to_owned());
    }
    let a = anchor.unwrap_or(cursor).min(row_meta.len() - 1);
    let lo = a.min(cursor);
    let hi = a.max(cursor);

    let mut code_rows: Vec<(&str, usize, DiffSide, u32, &str)> = Vec::new();
    for meta in &row_meta[lo..=hi] {
        if let DiffRowMeta::CodeLine {
            path,
            hunk_idx,
            side,
            line,
            text,
            ..
        } = meta
        {
            code_rows.push((path.as_str(), *hunk_idx, *side, *line, text.as_str()));
        }
    }

    let Some(first) = code_rows.first().copied() else {
        return Err("Move cursor onto a diff code line to comment".to_owned());
    };
    let Some(last) = code_rows.last().copied() else {
        return Err("Move cursor onto a diff code line to comment".to_owned());
    };

    // Verify all selected code lines stay inside one file and one hunk.
    if code_rows
        .iter()
        .any(|(p, h, _, _, _)| *p != first.0 || *h != first.1)
    {
        return Err("Selection must stay within a single diff hunk".to_owned());
    }

    let snippet: Vec<String> = code_rows
        .iter()
        .take(12)
        .map(|(_, _, side, ln, txt)| {
            let tag = if *side == DiffSide::Left { "-" } else { "+" };
            format!("{tag}L{ln}: {txt}")
        })
        .collect();

    let (start_side, start_line, end_side, end_line) =
        normalize_line_endpoints(first.2, first.3, last.2, last.3);

    Ok(DiffSelection {
        path: first.0.to_owned(),
        side: end_side,
        line: end_line,
        start_line,
        start_side,
        context_snippet: snippet,
    })
}

/// Pure endpoint normalizer proved with Kani: guarantees `start_line < end_line`
/// whenever `start_line.is_some()` and `end_line >= 1`.
#[must_use]
pub const fn normalize_line_endpoints(
    first_side: DiffSide,
    first_line: u32,
    last_side: DiffSide,
    last_line: u32,
) -> (Option<DiffSide>, Option<u32>, DiffSide, u32) {
    let f = if first_line == 0 { 1 } else { first_line };
    let l = if last_line == 0 { 1 } else { last_line };
    if f == l
        && matches!(
            (first_side, last_side),
            (DiffSide::Left, DiffSide::Left) | (DiffSide::Right, DiffSide::Right)
        )
    {
        return (None, None, last_side, l);
    }
    if f < l {
        (Some(first_side), Some(f), last_side, l)
    } else if l < f {
        (Some(last_side), Some(l), first_side, f)
    } else {
        // Same numeric line across Left/Right sides: anchor cleanly on the end side alone.
        (None, None, last_side, l)
    }
}

/// Compute clamped `(cursor, scroll_top)` after a cursor move or resize.
///
/// Guarantees:
/// - `cursor < total_lines` (when `total_lines > 0`)
/// - `scroll_top <= cursor < scroll_top + body_rows` (when `total_lines > 0 && body_rows > 0`)
#[must_use]
pub const fn clamp_cursor_and_scroll(
    cursor: usize,
    scroll_top: usize,
    total_lines: usize,
    body_rows: usize,
) -> (usize, usize) {
    if total_lines == 0 {
        return (0, 0);
    }
    let eff_rows = if body_rows == 0 { 1 } else { body_rows };
    let max_idx = total_lines - 1;
    let c = if cursor > max_idx { max_idx } else { cursor };
    let max_top = total_lines.saturating_sub(eff_rows);
    let mut top = if scroll_top > max_top {
        max_top
    } else {
        scroll_top
    };
    if c < top {
        top = c;
    } else if c >= top.saturating_add(eff_rows) {
        top = c.saturating_add(1).saturating_sub(eff_rows);
        if top > max_top {
            top = max_top;
        }
    }
    (c, top)
}

/// Build the GitHub GraphQL query string for fetching PR `headRefOid` + `reviewThreads`.
#[must_use]
pub const fn github_review_threads_graphql_query() -> &'static str {
    r#"
query SukimaPrReviewThreads($owner: String!, $repo: String!, $number: Int!) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      headRefOid
      reviewThreads(first: 100) {
        nodes {
          id
          isResolved
          isOutdated
          path
          line
          originalLine
          startLine
          originalStartLine
          diffSide
          startDiffSide
          comments(first: 50) {
            nodes {
              author { login }
              body
              createdAt
            }
          }
        }
      }
    }
  }
}
"#
}

/// Parse `gh api graphql` output from `github_review_threads_graphql_query()` into
/// `(head_sha, Vec<ReviewThread>)`.
pub fn parse_github_review_threads_json(raw: &str) -> Result<(String, Vec<ReviewThread>), String> {
    let root: Value = serde_json::from_str(raw).map_err(|e| format!("invalid JSON: {e}"))?;
    let Some(pr) = root.pointer("/data/repository/pullRequest") else {
        return Err("missing pullRequest in GraphQL response".to_owned());
    };
    let head_sha = pr
        .get("headRefOid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let mut threads = Vec::new();
    let nodes = pr
        .pointer("/reviewThreads/nodes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    for node in nodes {
        let id = node
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let path = node
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if path.is_empty() {
            continue;
        }
        let line = node
            .get("line")
            .and_then(Value::as_u64)
            .or_else(|| node.get("originalLine").and_then(Value::as_u64))
            .and_then(|v| u32::try_from(v).ok());
        let start_line = node
            .get("startLine")
            .and_then(Value::as_u64)
            .or_else(|| node.get("originalStartLine").and_then(Value::as_u64))
            .and_then(|v| u32::try_from(v).ok());
        let side = node
            .get("diffSide")
            .and_then(Value::as_str)
            .map_or(DiffSide::Right, DiffSide::from_github_str);
        let start_side = node
            .get("startDiffSide")
            .and_then(Value::as_str)
            .map(DiffSide::from_github_str);
        let is_resolved = node
            .get("isResolved")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_outdated = node
            .get("isOutdated")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let comments = node
            .pointer("/comments/nodes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|c| ReviewComment {
                author: c
                    .pointer("/author/login")
                    .and_then(Value::as_str)
                    .unwrap_or("ghost")
                    .to_owned(),
                body: c
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                created_at: c
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            })
            .collect::<Vec<_>>();

        if !comments.is_empty() {
            threads.push(ReviewThread {
                id,
                path,
                side,
                line,
                start_line,
                start_side,
                is_resolved,
                is_outdated,
                comments,
            });
        }
    }

    Ok((head_sha, threads))
}

/// Build the GitHub REST `POST /repos/{owner}/{repo}/pulls/{number}/reviews` JSON payload.
///
/// Returns `None` if there is nothing to submit in the review object itself (e.g. `COMMENT`
/// verdict with empty summary and zero new inline comments — when only thread replies were queued).
#[must_use]
pub fn build_github_review_rest_body(head_sha: &str, review: &PendingReview) -> Option<Value> {
    let inline_comments: Vec<Value> = review
        .comments
        .iter()
        .filter_map(|c| match &c.target {
            PendingCommentTarget::Inline {
                path,
                side,
                line,
                start_line,
                start_side,
            } => {
                let mut obj = json!({
                    "path": path,
                    "line": line,
                    "side": side.as_github_str(),
                    "body": c.body,
                });
                if let Some(sl) = start_line
                    && *sl < *line
                {
                    obj["start_line"] = json!(sl);
                    obj["start_side"] = json!(start_side.unwrap_or(*side).as_github_str());
                }
                Some(obj)
            }
            PendingCommentTarget::ThreadReply { .. } => None,
        })
        .collect();

    let summary = review.summary.trim();
    if review.verdict == ReviewVerdict::Comment && summary.is_empty() && inline_comments.is_empty()
    {
        return None;
    }

    let mut payload = json!({
        "event": review.verdict.as_github_event(),
        "body": summary,
    });
    if !head_sha.is_empty() {
        payload["commit_id"] = json!(head_sha);
    }
    if !inline_comments.is_empty() {
        payload["comments"] = Value::Array(inline_comments);
    }
    Some(payload)
}

/// Render parsed diff files together with existing GitHub review threads and local pending drafts.
#[must_use]
pub fn render_diff_doc(
    files: &[ParsedDiffFile],
    threads: &[ReviewThread],
    pending: &PendingReview,
    width: usize,
    hide_resolved: bool,
    now_unix: i64,
) -> RenderedDiff {
    render_diff_doc_with_folds(
        files,
        threads,
        pending,
        width,
        hide_resolved,
        now_unix,
        &BTreeMap::new(),
    )
}

/// Format a diff selection (single line or multi-line visual range) as a concise,
/// self-contained prompt snippet for sending to a companion coding agent.
#[must_use]
pub fn format_agent_prompt_for_selection(pr_title: &str, sel: &DiffSelection) -> String {
    let range = match sel.start_line {
        Some(s) if s != sel.line => format!("L{s}-L{}", sel.line),
        _ => format!("L{}", sel.line),
    };
    let side_tag = if sel.side == DiffSide::Left {
        " (old)"
    } else {
        ""
    };
    let mut out = format!("Regarding {pr_title} — `{}:{range}`{side_tag}:\n", sel.path);
    if !sel.context_snippet.is_empty() {
        out.push_str("```diff\n");
        for line in &sel.context_snippet {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str("```\n");
    }
    out
}

/// Format all queued pending review drafts (and optional summary) as an actionable
/// prompt for a companion coding agent.
#[must_use]
pub fn format_agent_prompt_for_review(pr_title: &str, review: &PendingReview) -> Option<String> {
    if !review.has_unsaved_work() {
        return None;
    }
    let mut out = format!("Please address these review notes on {pr_title}:\n");
    let summary = review.summary.trim();
    if !summary.is_empty() {
        out.push_str("\nSummary:\n");
        out.push_str(summary);
        out.push('\n');
    }
    for (idx, c) in review.comments.iter().enumerate() {
        out.push_str(&format!("\n{}. `{}`\n", idx + 1, c.location_label()));
        if !c.context_snippet.is_empty() {
            out.push_str("```diff\n");
            for line in &c.context_snippet {
                out.push_str(line);
                out.push('\n');
            }
            out.push_str("```\n");
        }
        out.push_str(c.body.trim());
        out.push('\n');
    }
    Some(out)
}

/// Render a structured diff with optional per-file fold overrides (`path -> folded`).
///
/// Generated/lockfile diffs (`DiffFileCategory::Generated`) are auto-folded when
/// `hide_resolved` is enabled unless they carry active review threads/drafts or
/// have been explicitly expanded in `fold_overrides`.
#[must_use]
pub fn render_diff_doc_with_folds(
    files: &[ParsedDiffFile],
    threads: &[ReviewThread],
    pending: &PendingReview,
    width: usize,
    hide_resolved: bool,
    now_unix: i64,
    fold_overrides: &BTreeMap<String, bool>,
) -> RenderedDiff {
    let width = width.saturating_sub(2).max(28);
    let mut out = RenderedDiff::default();

    // Index visible threads and pending drafts by `(path, side, line)` for O(1) interleaving.
    let mut threads_by_anchor: HashMap<(String, DiffSide, u32), Vec<&ReviewThread>> =
        HashMap::new();
    let mut file_unanchored_threads: HashMap<String, Vec<&ReviewThread>> = HashMap::new();
    let mut seen_thread_ids: HashMap<String, bool> = HashMap::new();

    for th in threads {
        if hide_resolved && th.is_resolved {
            out.hidden_resolved += 1;
            continue;
        }
        seen_thread_ids.insert(th.id.clone(), false);
        if let Some(ln) = th.line
            && !th.is_outdated
        {
            threads_by_anchor
                .entry((th.path.clone(), th.side, ln))
                .or_default()
                .push(th);
        } else {
            file_unanchored_threads
                .entry(th.path.clone())
                .or_default()
                .push(th);
        }
    }

    let mut drafts_by_anchor: HashMap<(String, DiffSide, u32), Vec<&PendingComment>> =
        HashMap::new();
    let mut replies_by_thread: HashMap<String, Vec<&PendingComment>> = HashMap::new();
    let mut unattached_drafts: Vec<&PendingComment> = Vec::new();

    for draft in &pending.comments {
        match &draft.target {
            PendingCommentTarget::Inline {
                path, side, line, ..
            } => {
                drafts_by_anchor
                    .entry((path.clone(), *side, *line))
                    .or_default()
                    .push(draft);
            }
            PendingCommentTarget::ThreadReply { thread_id, .. } => {
                replies_by_thread
                    .entry(thread_id.clone())
                    .or_default()
                    .push(draft);
            }
        }
    }

    if files.is_empty() {
        out.lines.push(format!("  {C_MUTED}(Empty diff){RST}"));
        out.row_meta.push(DiffRowMeta::Other);
        return out;
    }

    let add_bg = bg_rgb(24, 46, 36);
    let del_bg = bg_rgb(56, 26, 32);
    let hunk_bg = bg_rgb(36, 44, 58);
    let gutter_fg = fg_rgb(108, 120, 142);

    for (fi, file) in files.iter().enumerate() {
        if fi > 0 {
            out.lines.push(String::new());
            out.row_meta.push(DiffRowMeta::Other);
        }

        let start_row = out.lines.len();
        out.file_lines.insert(file.path.clone(), start_row);

        let category = classify_diff_file(&file.path);
        let has_active_annotations = threads
            .iter()
            .any(|t| t.path == file.path && !(hide_resolved && t.is_resolved))
            || pending.comments.iter().any(|c| match &c.target {
                PendingCommentTarget::Inline { path, .. }
                | PendingCommentTarget::ThreadReply { path, .. } => path == &file.path,
            });
        let is_folded = match fold_overrides.get(&file.path).copied() {
            Some(v) => v,
            None => {
                hide_resolved && category == DiffFileCategory::Generated && !has_active_annotations
            }
        };

        // File header bar
        let stats = format!(
            "{C_GREEN}+{}{RST} {C_RED}-{}{RST}",
            file.added, file.removed
        );
        let title_str = if file.old_path != file.path && !file.old_path.is_empty() {
            format!("{} → {}", file.old_path, file.path)
        } else {
            file.path.clone()
        };
        let cat_tag = match category.badge() {
            Some("gen") => format!("  {DIM}{C_MUTED}[gen]{RST}"),
            Some("test") => format!("  {DIM}{C_CYAN}[test]{RST}"),
            _ => String::new(),
        };
        let fold_tag = if is_folded {
            format!("  {DIM}{C_YELLOW}▸ folded — press z to expand{RST}")
        } else {
            String::new()
        };
        let header_inner = format!("{BOLD}{C_CYAN}{title_str}{RST}  {stats}{cat_tag}{fold_tag}");
        let rule_len = width.saturating_sub(2);
        out.lines
            .push(format!("{C_BORDER}╭{}╮{RST}", "─".repeat(rule_len)));
        out.row_meta.push(DiffRowMeta::FileHeader {
            path: file.path.clone(),
        });
        for seg in wrap_ansi_line(&header_inner, width.saturating_sub(4).max(16)) {
            let fitted = fit_ansi(&seg, width.saturating_sub(4).max(16), "");
            out.lines
                .push(format!("{C_BORDER}│ {RST}{fitted}{C_BORDER} │{RST}"));
            out.row_meta.push(DiffRowMeta::FileHeader {
                path: file.path.clone(),
            });
        }
        out.lines
            .push(format!("{C_BORDER}╰{}╯{RST}", "─".repeat(rule_len)));
        out.row_meta.push(DiffRowMeta::FileHeader {
            path: file.path.clone(),
        });

        if is_folded {
            out.folded_files += 1;
            continue;
        }

        if file.is_binary {
            out.lines
                .push(format!("  {DIM}{C_MUTED}(Binary file changed){RST}"));
            out.row_meta.push(DiffRowMeta::Other);
            continue;
        }

        for (hi, hunk) in file.hunks.iter().enumerate() {
            let htext = fit_ansi(
                &format!("{hunk_bg}{C_CYAN}  {}{RST}", hunk.header),
                width,
                &hunk_bg,
            );
            out.lines.push(htext);
            out.row_meta.push(DiffRowMeta::HunkHeader {
                path: file.path.clone(),
                hunk_idx: hi,
            });

            for dl in &hunk.lines {
                let old_s = dl
                    .old_line
                    .map_or_else(|| "    ".to_owned(), |n| format!("{n:>4}"));
                let new_s = dl
                    .new_line
                    .map_or_else(|| "    ".to_owned(), |n| format!("{n:>4}"));
                let (sign, row_bg, code_fg) = match dl.kind {
                    DiffLineKind::Add => ("+", add_bg.as_str(), C_GREEN),
                    DiffLineKind::Del => ("-", del_bg.as_str(), C_RED),
                    DiffLineKind::Context => (" ", "", ""),
                };
                // Reserve 13 cols for `old4 new4 ± ` gutter.
                let code_w = width.saturating_sub(13).max(8);
                let wrapped_code = wrap_plain_code(&dl.text, code_w);
                let (side, line_no) = dl.comment_anchor().unwrap_or((DiffSide::Right, 1));

                for (wi, seg) in wrapped_code.into_iter().enumerate() {
                    let gutter = if wi == 0 {
                        format!("{gutter_fg}{old_s} {new_s} {RST}{row_bg}{code_fg}{sign} ")
                    } else {
                        format!("{gutter_fg}          {RST}{row_bg}{code_fg}  ")
                    };
                    let body_line = format!("{row_bg}{gutter}{seg}{RST}");
                    let padded = if row_bg.is_empty() {
                        if styled_width(&body_line) > width {
                            fit_ansi(&body_line, width, "")
                        } else {
                            body_line
                        }
                    } else {
                        fit_ansi(&body_line, width, row_bg)
                    };
                    out.lines.push(padded);
                    out.row_meta.push(DiffRowMeta::CodeLine {
                        path: file.path.clone(),
                        hunk_idx: hi,
                        side,
                        line: line_no,
                        kind: dl.kind,
                        text: dl.text.clone(),
                    });
                }

                // Render any existing review threads anchored right on this `(path, side, line)`.
                let key = (file.path.clone(), side, line_no);
                if let Some(th_list) = threads_by_anchor.remove(&key) {
                    for th in th_list {
                        seen_thread_ids.insert(th.id.clone(), true);
                        render_thread_box(
                            &mut out,
                            th,
                            replies_by_thread.remove(&th.id).unwrap_or_default(),
                            width,
                            now_unix,
                        );
                    }
                }
                // Render any pending inline drafts anchored on this `(path, side, line)`.
                if let Some(dr_list) = drafts_by_anchor.remove(&key) {
                    for dr in dr_list {
                        render_pending_draft_box(&mut out, dr, width);
                    }
                }
            }
        }

        // Render outdated / unanchored threads belonging to this file.
        if let Some(extra) = file_unanchored_threads.remove(&file.path) {
            for th in extra {
                seen_thread_ids.insert(th.id.clone(), true);
                render_thread_box(
                    &mut out,
                    th,
                    replies_by_thread.remove(&th.id).unwrap_or_default(),
                    width,
                    now_unix,
                );
            }
        }
    }

    // Surface any remaining threads (e.g. on renamed/deleted files not matched above).
    for (_, rem_list) in threads_by_anchor {
        for th in rem_list {
            render_thread_box(
                &mut out,
                th,
                replies_by_thread.remove(&th.id).unwrap_or_default(),
                width,
                now_unix,
            );
        }
    }
    for (_, rem_list) in file_unanchored_threads {
        for th in rem_list {
            render_thread_box(
                &mut out,
                th,
                replies_by_thread.remove(&th.id).unwrap_or_default(),
                width,
                now_unix,
            );
        }
    }

    // Surface any remaining drafts that couldn't match a rendered hunk line (e.g. after force-push).
    for (_, rem_dr) in drafts_by_anchor {
        unattached_drafts.extend(rem_dr);
    }
    for (_, rem_rp) in replies_by_thread {
        unattached_drafts.extend(rem_rp);
    }
    for dr in unattached_drafts {
        render_pending_draft_box(&mut out, dr, width);
    }

    out
}

fn render_thread_box(
    out: &mut RenderedDiff,
    th: &ReviewThread,
    pending_replies: Vec<&PendingComment>,
    width: usize,
    now_unix: i64,
) {
    let start_row = out.lines.len();
    out.comment_lines.push(start_row);

    let box_w = width.saturating_sub(6).max(20);
    let inner_w = box_w.saturating_sub(4).max(14);
    let border_c = if th.is_resolved { C_MUTED } else { C_PURPLE };
    let reply_to_author = th
        .comments
        .first()
        .map_or_else(String::new, |c| c.author.clone());
    let meta = DiffRowMeta::ReviewThread {
        thread_id: th.id.clone(),
        path: th.path.clone(),
        side: th.side,
        line: th.line,
        reply_to_author,
    };

    let range_lbl = match (th.start_line, th.line) {
        (Some(s), Some(e)) if s != e => format!("L{s}-L{e}"),
        (_, Some(e)) => format!("L{e}"),
        _ => String::new(),
    };
    let mut badges = Vec::new();
    if th.is_resolved {
        badges.push(pill("RESOLVED", Some("#4c566a"), (76, 86, 106)));
    }
    if th.is_outdated {
        badges.push(pill("OUTDATED", Some("#b48ead"), (180, 142, 173)));
    }
    let badge_str = if badges.is_empty() {
        String::new()
    } else {
        format!(" {}", badges.join(" "))
    };
    let top_lbl = if range_lbl.is_empty() {
        format!(" Review thread{badge_str} ")
    } else {
        format!(" Review thread ({range_lbl}){badge_str} ")
    };
    let max_top_lbl = box_w.saturating_sub(4);
    let top_lbl = if styled_width(&top_lbl) > max_top_lbl {
        fit_ansi(&top_lbl, max_top_lbl, "")
    } else {
        top_lbl
    };
    let top_fill = box_w.saturating_sub(3 + styled_width(&top_lbl));
    out.lines.push(format!(
        "  {border_c}╭─{BOLD}{top_lbl}{RST}{border_c}{}╮{RST}",
        "─".repeat(top_fill)
    ));
    out.row_meta.push(meta.clone());

    for (ci, c) in th.comments.iter().enumerate() {
        if ci > 0 {
            out.lines.push(format!(
                "  {border_c}├{}┤{RST}",
                "─".repeat(box_w.saturating_sub(2))
            ));
            out.row_meta.push(meta.clone());
        }
        let ts = rel_time(&c.created_at, now_unix);
        let hdr = format!("{BOLD}{C_CYAN}@{}{RST}  {C_MUTED}{ts}{RST}", c.author);
        for seg in wrap_ansi_line(&hdr, inner_w) {
            let p = fit_ansi(&seg, inner_w, "");
            out.lines
                .push(format!("  {border_c}│ {RST}{p}{border_c} │{RST}"));
            out.row_meta.push(meta.clone());
        }
        for raw_ln in c.body.replace("\r\n", "\n").lines() {
            for seg in wrap_ansi_line(raw_ln, inner_w) {
                let p = fit_ansi(&seg, inner_w, "");
                out.lines
                    .push(format!("  {border_c}│ {RST}{p}{border_c} │{RST}"));
                out.row_meta.push(meta.clone());
            }
        }
    }

    for rep in pending_replies {
        let rep_start = out.lines.len();
        out.draft_lines.insert(rep.id, rep_start);
        out.lines.push(format!(
            "  {C_YELLOW}├{}┤{RST}",
            "─".repeat(box_w.saturating_sub(2))
        ));
        out.row_meta
            .push(DiffRowMeta::PendingDraft { draft_id: rep.id });
        let hdr = format!(
            "{}  {DIM}{C_MUTED}(c:edit  x:delete){RST}",
            pill("PENDING REPLY", Some("#ebcb8b"), (235, 203, 139))
        );
        for seg in wrap_ansi_line(&hdr, inner_w) {
            let p = fit_ansi(&seg, inner_w, "");
            out.lines
                .push(format!("  {C_YELLOW}│ {RST}{p}{C_YELLOW} │{RST}"));
            out.row_meta
                .push(DiffRowMeta::PendingDraft { draft_id: rep.id });
        }
        for raw_ln in rep.body.replace("\r\n", "\n").lines() {
            for seg in wrap_ansi_line(raw_ln, inner_w) {
                let p = fit_ansi(&seg, inner_w, "");
                out.lines
                    .push(format!("  {C_YELLOW}│ {RST}{p}{C_YELLOW} │{RST}"));
                out.row_meta
                    .push(DiffRowMeta::PendingDraft { draft_id: rep.id });
            }
        }
    }

    let hint = " c:reply ";
    let bot_fill = box_w.saturating_sub(3 + styled_width(hint));
    out.lines.push(format!(
        "  {border_c}╰─{DIM}{C_MUTED}{hint}{RST}{border_c}{}╯{RST}",
        "─".repeat(bot_fill)
    ));
    out.row_meta.push(meta);
}

fn render_pending_draft_box(out: &mut RenderedDiff, draft: &PendingComment, width: usize) {
    let start_row = out.lines.len();
    out.comment_lines.push(start_row);
    out.draft_lines.insert(draft.id, start_row);

    let box_w = width.saturating_sub(6).max(20);
    let inner_w = box_w.saturating_sub(4).max(14);
    let meta = DiffRowMeta::PendingDraft { draft_id: draft.id };

    let badge = pill("PENDING", Some("#ebcb8b"), (235, 203, 139));
    let loc = draft.location_label();
    let raw_top = format!(" {badge} {C_H2}{loc}{RST} ");
    let max_top = box_w.saturating_sub(4);
    let top_lbl = if styled_width(&raw_top) > max_top {
        fit_ansi(&raw_top, max_top, "")
    } else {
        raw_top
    };
    let top_fill = box_w.saturating_sub(3 + styled_width(&top_lbl));
    out.lines.push(format!(
        "  {C_YELLOW}╭─{top_lbl}{C_YELLOW}{}╮{RST}",
        "─".repeat(top_fill)
    ));
    out.row_meta.push(meta.clone());

    for raw_ln in draft.body.replace("\r\n", "\n").lines() {
        for seg in wrap_ansi_line(raw_ln, inner_w) {
            let p = fit_ansi(&seg, inner_w, "");
            out.lines
                .push(format!("  {C_YELLOW}│ {RST}{p}{C_YELLOW} │{RST}"));
            out.row_meta.push(meta.clone());
        }
    }

    let raw_hint = format!(" {ITALIC}c:edit  x:delete  R:submit review{RST} ");
    let hint = if styled_width(&raw_hint) > max_top {
        fit_ansi(&raw_hint, max_top, "")
    } else {
        raw_hint
    };
    let bot_fill = box_w.saturating_sub(3 + styled_width(&hint));
    out.lines.push(format!(
        "  {C_YELLOW}╰─{DIM}{C_MUTED}{hint}{RST}{C_YELLOW}{}╯{RST}",
        "─".repeat(bot_fill)
    ));
    out.row_meta.push(meta);
}

fn wrap_plain_code(text: &str, max_cols: usize) -> Vec<String> {
    let expanded = text.replace('\t', "    ");
    if expanded.is_empty() {
        return vec![String::new()];
    }
    wrap_ansi_line(&expanded, max_cols.max(8))
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn kani_normalize_line_endpoints_valid() {
        let s1 = if kani::any() {
            DiffSide::Left
        } else {
            DiffSide::Right
        };
        let s2 = if kani::any() {
            DiffSide::Left
        } else {
            DiffSide::Right
        };
        let l1: u32 = kani::any();
        let l2: u32 = kani::any();
        let (start_side, start_line, _end_side, end_line) =
            normalize_line_endpoints(s1, l1, s2, l2);
        assert!(end_line >= 1);
        if let Some(sl) = start_line {
            assert!(start_side.is_some());
            assert!(sl >= 1);
            assert!(sl < end_line);
        } else {
            assert!(start_side.is_none());
        }
    }

    #[kani::proof]
    fn kani_clamp_cursor_and_scroll_in_bounds() {
        let cursor: usize = kani::any();
        let scroll: usize = kani::any();
        let total: usize = kani::any();
        let rows: usize = kani::any();
        kani::assume(total <= 10_000 && rows <= 1_000);
        let (c, top) = clamp_cursor_and_scroll(cursor, scroll, total, rows);
        if total == 0 {
            assert_eq!(c, 0);
            assert_eq!(top, 0);
        } else {
            let eff_rows = if rows == 0 { 1 } else { rows };
            assert!(c < total);
            assert!(c >= top);
            assert!(c < top.saturating_add(eff_rows));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_DIFF: &str = "\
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

    #[test]
    fn parses_unified_diff_line_numbers_accurately() {
        let files = parse_unified_diff(SAMPLE_DIFF);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/lib.rs");
        assert_eq!((files[0].added, files[0].removed), (2, 1));
        assert_eq!(files[0].hunks.len(), 1);
        let lines = &files[0].hunks[0].lines;
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[0].comment_anchor(), Some((DiffSide::Right, 10)));
        assert_eq!(lines[1].comment_anchor(), Some((DiffSide::Left, 11)));
        assert_eq!(lines[2].comment_anchor(), Some((DiffSide::Right, 11)));
        assert_eq!(lines[3].comment_anchor(), Some((DiffSide::Right, 12)));
        assert_eq!(lines[4].comment_anchor(), Some((DiffSide::Right, 13)));
    }

    #[test]
    fn parses_review_threads_and_builds_rest_review_payload() {
        let gql = r#"{
          "data": {
            "repository": {
              "pullRequest": {
                "headRefOid": "abc123def",
                "reviewThreads": {
                  "nodes": [
                    {
                      "id": "PRRT_1",
                      "isResolved": false,
                      "isOutdated": false,
                      "path": "src/lib.rs",
                      "line": 12,
                      "startLine": 11,
                      "diffSide": "RIGHT",
                      "startDiffSide": "RIGHT",
                      "comments": {
                        "nodes": [
                          { "author": { "login": "alice" }, "body": "Extract helper?", "createdAt": "2026-01-01T00:00:00Z" }
                        ]
                      }
                    }
                  ]
                }
              }
            }
          }
        }"#;
        let (sha, threads) = parse_github_review_threads_json(gql).unwrap();
        assert_eq!(sha, "abc123def");
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].id, "PRRT_1");
        assert_eq!(threads[0].start_line, Some(11));
        assert_eq!(threads[0].line, Some(12));

        let mut rev = PendingReview::default();
        assert!(build_github_review_rest_body(&sha, &rev).is_none());

        rev.verdict = ReviewVerdict::RequestChanges;
        rev.summary = "Two nits".to_owned();
        rev.add_comment(
            PendingCommentTarget::Inline {
                path: "src/lib.rs".to_owned(),
                side: DiffSide::Right,
                line: 12,
                start_line: Some(11),
                start_side: Some(DiffSide::Right),
            },
            "Use saturating_add".to_owned(),
            vec![],
        );
        let body = build_github_review_rest_body(&sha, &rev).unwrap();
        assert_eq!(body["commit_id"], "abc123def");
        assert_eq!(body["event"], "REQUEST_CHANGES");
        assert_eq!(body["comments"][0]["start_line"], 11);
        assert_eq!(body["comments"][0]["line"], 12);
    }

    #[test]
    fn renders_threads_and_pending_drafts_inline_and_validates_selection() {
        let files = parse_unified_diff(SAMPLE_DIFF);
        let threads = vec![ReviewThread {
            id: "PRRT_1".to_owned(),
            path: "src/lib.rs".to_owned(),
            side: DiffSide::Right,
            line: Some(12),
            start_line: None,
            start_side: None,
            is_resolved: false,
            is_outdated: false,
            comments: vec![ReviewComment {
                author: "alice".to_owned(),
                body: "Looks good!".to_owned(),
                created_at: "2026-01-01T00:00:00Z".to_owned(),
            }],
        }];
        let mut pending = PendingReview::default();
        let did = pending.add_comment(
            PendingCommentTarget::Inline {
                path: "src/lib.rs".to_owned(),
                side: DiffSide::Right,
                line: 11,
                start_line: None,
                start_side: None,
            },
            "Why 3 instead of 2?".to_owned(),
            vec![],
        );

        let rendered = render_diff_doc(&files, &threads, &pending, 80, true, 1_767_225_660);
        assert_eq!(rendered.lines.len(), rendered.row_meta.len());
        assert!(rendered.draft_lines.contains_key(&did));
        assert_eq!(rendered.comment_lines.len(), 2);

        // Select from line 11 (+) to line 12 (+) in the same hunk.
        let r11 = rendered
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
        let r12 = rendered
            .row_meta
            .iter()
            .position(|m| {
                matches!(
                    m,
                    DiffRowMeta::CodeLine {
                        side: DiffSide::Right,
                        line: 12,
                        ..
                    }
                )
            })
            .unwrap();
        let sel = normalize_diff_selection(&rendered.row_meta, Some(r11), r12).unwrap();
        assert_eq!(sel.path, "src/lib.rs");
        assert_eq!(sel.start_line, Some(11));
        assert_eq!(sel.line, 12);
    }
}
