//! External data providers: GitHub (`gh` + optional `delta`), Linear (direct GraphQL
//! API when `LINEAR_API_KEY` is configured, with automatic `@schpet/linear-cli` fallback),
//! and cross-platform Kitty inline image fetching & decoding.

use crate::browser::find_bin;
use image::ImageReader;
use image::imageops::FilterType;
use std::io::{Cursor, Read};
use std::process::{Command, Stdio};
use std::time::Duration;
use sukima_core::ansi::clean_pty_text;
use sukima_core::config::Config;
use sukima_core::diff::{
    PendingCommentTarget, PendingReview, ReviewThread, build_github_review_rest_body,
    github_review_threads_graphql_query, parse_github_review_threads_json, parse_unified_diff,
};
use sukima_core::kitty::ImageDims;
use sukima_core::model::{
    GH_ISSUE_FIELDS, GH_PR_FIELDS, GitHubItem, MarkdownDoc, Tab, TabPayload,
    linear_comment_graphql_body, linear_issue_graphql_body, parse_diff_files, parse_github_json,
    parse_linear_cli_json, parse_linear_graphql_json,
};
use sukima_core::secret::AuthToken;
use sukima_core::target::{
    Target, TargetKind, is_github_pr_not_found_error, parse_github_remote_url,
    should_attach_linear_token,
};

const LINEAR_GRAPHQL_ENDPOINT: &str = "https://api.linear.app/graphql";
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DECODED_DIM: u32 = 1600;

/// Infer GitHub `(owner, repo)` from the current working directory's git remotes.
///
/// Checks `origin`, `upstream`, and all configured remotes locally first (~3ms, no network).
/// When `allow_gh_fallback` is true and the directory is a git repo whose remotes use a
/// custom SSH host alias, falls back to `gh repo view --json nameWithOwner`.
#[must_use]
pub fn infer_cwd_github_repo(allow_gh_fallback: bool) -> Option<(String, String)> {
    let git = find_bin("git")?;

    for remote in ["origin", "upstream"] {
        if let Ok(out) = Command::new(&git)
            .args(["remote", "get-url", remote])
            .stdin(Stdio::null())
            .output()
            && out.status.success()
            && let Some(repo) = parse_github_remote_url(&String::from_utf8_lossy(&out.stdout))
        {
            return Some(repo);
        }
    }

    if let Ok(out) = Command::new(&git)
        .args(["remote", "-v"])
        .stdin(Stdio::null())
        .output()
        && out.status.success()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(url) = line.split_whitespace().nth(1)
                && let Some(repo) = parse_github_remote_url(url)
            {
                return Some(repo);
            }
        }
    }

    if !allow_gh_fallback {
        return None;
    }

    let in_git = Command::new(&git)
        .args(["rev-parse", "--is-inside-work-tree"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !in_git {
        return None;
    }

    let gh = find_bin("gh")?;
    let out = Command::new(gh)
        .args(["repo", "view", "--json", "nameWithOwner"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let nwo = val.get("nameWithOwner")?.as_str()?;
    let (owner, repo) = nwo.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some((owner.to_owned(), repo.to_owned()))
}

/// Resolve a Linear `AuthToken` from `LINEAR_API_KEY` env var first, falling back to
/// `@schpet/linear-cli` `linear auth token` when available.
#[must_use]
pub fn resolve_linear_token(workspace: &str) -> Option<AuthToken> {
    if let Ok(raw) = std::env::var("LINEAR_API_KEY")
        && let Some(tok) = AuthToken::new(raw)
    {
        return Some(tok);
    }
    let linear = find_bin("linear")?;
    let mut cmd = Command::new(linear);
    if !workspace.is_empty() {
        cmd.args(["-w", workspace]);
    }
    cmd.args(["auth", "token"]).stdin(Stdio::null());
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let trimmed = raw.trim();
    // Guard against stub scripts in tests that ignore subcommands and print JSON/multi-word text.
    if trimmed.is_empty() || trimmed.starts_with('{') || trimmed.contains(char::is_whitespace) {
        return None;
    }
    AuthToken::new(trimmed.to_owned())
}

/// Fetch one tab's payload for `target`.
pub fn fetch_tab(
    target: &Target,
    tab: Tab,
    cols: u16,
    _rows: u16,
    _config: &Config,
) -> Result<TabPayload, String> {
    match target.kind {
        TargetKind::GitHubPr => fetch_github_pr(target, tab, cols),
        TargetKind::GitHubIssue => fetch_github_issue(target),
        TargetKind::GitHubMarkdown => fetch_github_markdown(target),
        TargetKind::LinearIssue => fetch_linear_issue(target),
        TargetKind::MarkdownFile => fetch_markdown_file(target),
        TargetKind::Unknown => Err(format!("Unsupported link: {}", target.raw)),
    }
}

fn fetch_markdown_file(target: &Target) -> Result<TabPayload, String> {
    let expanded = expand_tilde(&target.file_path);
    let path = std::path::PathBuf::from(&expanded);
    let abs = std::fs::canonicalize(&path).unwrap_or(path);
    let meta =
        std::fs::metadata(&abs).map_err(|e| format!("Failed to open {}: {e}", abs.display()))?;
    if meta.len() > 4 * 1024 * 1024 {
        return Err(format!(
            "Markdown file too large ({} bytes): {}",
            meta.len(),
            abs.display()
        ));
    }
    let content = std::fs::read_to_string(&abs)
        .map_err(|e| format!("Failed to read {}: {e}", abs.display()))?;
    let abs_str = abs.to_string_lossy().into_owned();
    let title = abs
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| target.title.clone());
    let base_dir = abs
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let url = format!("file://{abs_str}");
    Ok(TabPayload::Markdown(Box::new(MarkdownDoc {
        title,
        subtitle: abs_str,
        url,
        base_dir,
        content,
    })))
}

fn fetch_github_markdown(target: &Target) -> Result<TabPayload, String> {
    let gh = find_bin("gh").ok_or_else(|| "Error: `gh` CLI not found in PATH.".to_owned())?;
    let endpoint = format!(
        "repos/{}/{}/contents/{}?ref={}",
        target.owner, target.repo, target.file_path, target.git_ref
    );
    let out = Command::new(&gh)
        .args([
            "api",
            "-H",
            "Accept: application/vnd.github.raw+json",
            &endpoint,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("gh api failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "gh api failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let content = String::from_utf8_lossy(&out.stdout).into_owned();
    let parent = sukima_core::target::parent_dir_of(&target.file_path)
        .unwrap_or("")
        .trim_matches('/');
    let base_dir = if parent.is_empty() {
        format!(
            "https://raw.githubusercontent.com/{}/{}/{}",
            target.owner, target.repo, target.git_ref
        )
    } else {
        format!(
            "https://raw.githubusercontent.com/{}/{}/{}/{parent}",
            target.owner, target.repo, target.git_ref
        )
    };
    Ok(TabPayload::Markdown(Box::new(MarkdownDoc {
        title: target.title.clone(),
        subtitle: format!(
            "{}/{} @ {} · {}",
            target.owner, target.repo, target.git_ref, target.file_path
        ),
        url: target.url.clone(),
        base_dir,
        content,
    })))
}

pub fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return format!("{home}/{rest}");
    }
    path.to_owned()
}

fn fetch_github_pr_overview(gh: &str, url: &str) -> Result<GitHubItem, String> {
    let out = Command::new(gh)
        .args(["pr", "view", url, "--json", GH_PR_FIELDS])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("gh pr view failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "gh pr view failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    parse_github_json(&String::from_utf8_lossy(&out.stdout), TargetKind::GitHubPr)
}

fn fetch_github_issue_overview(gh: &str, url: &str) -> Result<GitHubItem, String> {
    let out = Command::new(gh)
        .args(["issue", "view", url, "--json", GH_ISSUE_FIELDS])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("gh issue view failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "gh issue view failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    parse_github_json(
        &String::from_utf8_lossy(&out.stdout),
        TargetKind::GitHubIssue,
    )
}

fn fetch_github_pr(target: &Target, tab: Tab, cols: u16) -> Result<TabPayload, String> {
    let gh = find_bin("gh").ok_or_else(|| "Error: `gh` CLI not found in PATH.".to_owned())?;
    match tab {
        Tab::Overview => match fetch_github_pr_overview(&gh, &target.url) {
            Ok(item) => Ok(TabPayload::GitHub(Box::new(item))),
            Err(pr_err) if is_github_pr_not_found_error(&pr_err) => {
                // GitHub Issues and PRs share one number space per repo, and `gh issue view`
                // accepts `/pull/<N>` URLs directly and returns the canonical `/issues/<N>` URL.
                fetch_github_issue_overview(&gh, &target.url)
                    .map(|item| TabPayload::GitHub(Box::new(item)))
            }
            Err(pr_err) => Err(pr_err),
        },
        Tab::Diff => {
            let out = Command::new(&gh)
                .args(["pr", "diff", &target.url])
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("gh pr diff failed: {e}"))?;
            if !out.status.success() && out.stdout.is_empty() {
                return Err(format!(
                    "gh pr diff failed:\n{}",
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
            let raw_diff = String::from_utf8_lossy(&out.stdout).into_owned();
            if raw_diff.trim().is_empty() {
                return Ok(TabPayload::Text("(Empty diff)".to_owned()));
            }
            let files = parse_diff_files(&raw_diff);
            let parsed_files = parse_unified_diff(&raw_diff);
            let (head_sha, threads) = fetch_github_review_threads(&gh, target).unwrap_or_default();
            Ok(TabPayload::Diff {
                rendered: raw_diff,
                files,
                parsed_files,
                head_sha,
                threads,
            })
        }
        Tab::Checks => {
            let out = Command::new(&gh)
                .args(["pr", "checks", &target.url])
                .env("GH_FORCE_TTY", cols.to_string())
                .env("CLICOLOR_FORCE", "1")
                .env("FORCE_COLOR", "1")
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("gh pr checks failed: {e}"))?;
            let combined = if out.stdout.is_empty() {
                String::from_utf8_lossy(&out.stderr).into_owned()
            } else {
                String::from_utf8_lossy(&out.stdout).into_owned()
            };
            let cleaned = clean_pty_text(&combined);
            Ok(TabPayload::Text(if cleaned.trim().is_empty() {
                "(No checks reported)".to_owned()
            } else {
                cleaned
            }))
        }
    }
}

fn fetch_github_review_threads(gh: &str, target: &Target) -> Option<(String, Vec<ReviewThread>)> {
    let number = target.number?;
    if target.owner.is_empty() || target.repo.is_empty() {
        return None;
    }
    let out = Command::new(gh)
        .args([
            "api",
            "graphql",
            "-f",
            &format!("query={}", github_review_threads_graphql_query()),
            "-f",
            &format!("owner={}", target.owner),
            "-f",
            &format!("repo={}", target.repo),
            "-F",
            &format!("number={number}"),
        ])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_github_review_threads_json(&String::from_utf8_lossy(&out.stdout)).ok()
}

/// Submit a batch GitHub Pull Request review (new inline comments + overall verdict/summary)
/// and any queued thread replies.
pub fn submit_github_review(
    target: &Target,
    head_sha: &str,
    review: &PendingReview,
) -> Result<String, String> {
    if target.kind != TargetKind::GitHubPr {
        return Err("Reviews are only supported on GitHub PRs".to_owned());
    }
    let number = target
        .number
        .ok_or_else(|| "Missing PR number".to_owned())?;
    if target.owner.is_empty() || target.repo.is_empty() {
        return Err("Missing PR owner/repo".to_owned());
    }
    let gh = find_bin("gh").ok_or_else(|| "gh CLI not found".to_owned())?;

    // 1. Post queued replies to existing review threads via GraphQL.
    const REPLY_MUTATION: &str = r#"
mutation SukimaReviewReply($threadId: ID!, $body: String!) {
  addPullRequestReviewThreadReply(input: { pullRequestReviewThreadId: $threadId, body: $body }) {
    comment { id }
  }
}
"#;
    let mut replies_posted = 0usize;
    for comment in &review.comments {
        if let PendingCommentTarget::ThreadReply { thread_id, .. } = &comment.target {
            let out = Command::new(&gh)
                .args([
                    "api",
                    "graphql",
                    "-f",
                    &format!("query={REPLY_MUTATION}"),
                    "-f",
                    &format!("threadId={thread_id}"),
                    "-f",
                    &format!("body={}", comment.body),
                ])
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("gh reply failed: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                return Err(format!("Reply failed: {err}"));
            }
            replies_posted += 1;
        }
    }

    // 2. Submit the review batch (verdict + summary + new inline comments) via REST.
    let inline_n = review.inline_count();
    if let Some(payload) = build_github_review_rest_body(head_sha, review) {
        let tmp = std::env::temp_dir().join(format!("sukima-review-{}.json", std::process::id()));
        let serialized = serde_json::to_string(&payload)
            .map_err(|e| format!("Failed to serialize review: {e}"))?;
        std::fs::write(&tmp, serialized)
            .map_err(|e| format!("Failed to write temp review: {e}"))?;
        let endpoint = format!(
            "repos/{}/{}/pulls/{number}/reviews",
            target.owner, target.repo
        );
        let out = Command::new(&gh)
            .args([
                "api",
                "--method",
                "POST",
                "-H",
                "Accept: application/vnd.github+json",
                "--input",
                &tmp.to_string_lossy(),
                &endpoint,
            ])
            .stdin(Stdio::null())
            .output();
        let _ = std::fs::remove_file(&tmp);
        let out = out.map_err(|e| format!("gh review submit failed: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            let detail = if stderr.is_empty() { stdout } else { stderr };
            return Err(format!("Review failed: {detail}"));
        }
        let mut parts = vec![review.verdict.label().to_owned()];
        if inline_n > 0 {
            parts.push(format!("{inline_n} inline"));
        }
        if replies_posted > 0 {
            parts.push(format!("{replies_posted} replies"));
        }
        Ok(format!("Review submitted ({})", parts.join(" · ")))
    } else if replies_posted > 0 {
        Ok(format!("Posted {replies_posted} review thread reply(s)"))
    } else {
        Err("Nothing to submit".to_owned())
    }
}

fn fetch_github_issue(target: &Target) -> Result<TabPayload, String> {
    let gh = find_bin("gh").ok_or_else(|| "Error: `gh` CLI not found in PATH.".to_owned())?;
    let item = fetch_github_issue_overview(&gh, &target.url)?;
    // `gh issue view` succeeds on PR numbers too, returning a `/pull/<N>` URL.
    // Upgrade to a full PR fetch so PR metadata, Diff, Checks, and Review tabs work.
    if Target::parse(&item.url, "").kind == TargetKind::GitHubPr {
        let pr_item = fetch_github_pr_overview(&gh, &item.url)?;
        return Ok(TabPayload::GitHub(Box::new(pr_item)));
    }
    Ok(TabPayload::GitHub(Box::new(item)))
}

fn fetch_linear_issue(target: &Target) -> Result<TabPayload, String> {
    // 1. Prefer direct GraphQL API (using `LINEAR_API_KEY` or `linear auth token`):
    //    faster than spawning Node/Deno CLI AND includes `relations` / `inverseRelations`
    //    (`blocking` / `blocked by`), which `@schpet/linear-cli --json` omits.
    if let Some(token) = resolve_linear_token(&target.linear_workspace) {
        match fetch_linear_graphql(&target.linear_id, &token) {
            Ok(payload) => return Ok(payload),
            Err(gql_err) => {
                // If `LINEAR_API_KEY` was explicitly set, surface the GraphQL error directly;
                // otherwise fall back to `linear issue view --json` if available.
                if std::env::var("LINEAR_API_KEY")
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty())
                {
                    return Err(gql_err);
                }
            }
        }
    }

    // 2. Fallback to `@schpet/linear-cli` (supports multi-workspace `-w`).
    let linear = find_bin("linear").ok_or_else(|| {
        "Linear auth not configured: set LINEAR_API_KEY or install @schpet/linear-cli.".to_owned()
    })?;
    let mut cmd = Command::new(linear);
    if !target.linear_workspace.is_empty() {
        cmd.args(["-w", &target.linear_workspace]);
    }
    cmd.args(["issue", "view", &target.linear_id, "--json"])
        .stdin(Stdio::null());
    let out = cmd
        .output()
        .map_err(|e| format!("linear issue view failed: {e}"))?;
    if !out.status.success() {
        let err = if out.stderr.is_empty() {
            String::from_utf8_lossy(&out.stdout)
        } else {
            String::from_utf8_lossy(&out.stderr)
        };
        return Err(format!("linear issue view failed:\n{err}"));
    }
    let issue = parse_linear_cli_json(&String::from_utf8_lossy(&out.stdout))?;
    Ok(TabPayload::Linear(Box::new(issue)))
}

fn fetch_linear_graphql(identifier: &str, token: &AuthToken) -> Result<TabPayload, String> {
    let endpoint = std::env::var("SUKIMA_LINEAR_ENDPOINT")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| LINEAR_GRAPHQL_ENDPOINT.to_owned());
    let body = serde_json::to_string(&linear_issue_graphql_body(identifier))
        .map_err(|e| format!("Linear GraphQL serialize failed: {e}"))?;
    let agent = http_agent();
    let mut resp = agent
        .post(&endpoint)
        .header("Authorization", &token.linear_auth_header())
        .header("Content-Type", "application/json")
        .header("User-Agent", "sukima/0.1")
        .send(body)
        .map_err(|e| format!("Linear GraphQL request failed: {e}"))?;
    let raw = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Linear GraphQL read failed: {e}"))?;
    let issue = parse_linear_graphql_json(&raw)?;
    Ok(TabPayload::Linear(Box::new(issue)))
}

/// Post a comment to a GitHub PR/Issue or Linear Issue.
pub fn post_comment(
    target: &Target,
    body: &str,
    linear_issue_uuid: Option<&str>,
) -> Result<(), String> {
    match target.kind {
        TargetKind::LinearIssue => {
            if let Ok(raw_key) = std::env::var("LINEAR_API_KEY")
                && let Some(token) = AuthToken::new(raw_key)
                && let Some(uuid) = linear_issue_uuid
                && !uuid.is_empty()
            {
                let endpoint = std::env::var("SUKIMA_LINEAR_ENDPOINT")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| LINEAR_GRAPHQL_ENDPOINT.to_owned());
                let gql = serde_json::to_string(&linear_comment_graphql_body(uuid, body))
                    .map_err(|e| format!("Linear comment serialize failed: {e}"))?;
                let agent = http_agent();
                let mut resp = agent
                    .post(&endpoint)
                    .header("Authorization", &token.linear_auth_header())
                    .header("Content-Type", "application/json")
                    .header("User-Agent", "sukima/0.1")
                    .send(gql)
                    .map_err(|e| format!("Linear comment failed: {e}"))?;
                let txt = resp.body_mut().read_to_string().unwrap_or_default();
                if txt.contains("\"errors\"") {
                    return Err("Linear GraphQL rejected comment".to_owned());
                }
                return Ok(());
            }

            let linear = find_bin("linear").ok_or_else(|| "linear CLI not found".to_owned())?;
            let tmp = write_temp_comment(body)?;
            let mut cmd = Command::new(linear);
            if !target.linear_workspace.is_empty() {
                cmd.args(["-w", &target.linear_workspace]);
            }
            cmd.args([
                "issue",
                "comment",
                "add",
                &target.linear_id,
                "--body-file",
                &tmp.to_string_lossy(),
            ])
            .stdin(Stdio::null());
            let out = cmd.output();
            let _ = std::fs::remove_file(&tmp);
            let out = out.map_err(|e| format!("linear comment failed: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "Failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Ok(())
        }
        TargetKind::GitHubPr | TargetKind::GitHubIssue => {
            let gh = find_bin("gh").ok_or_else(|| "gh CLI not found".to_owned())?;
            let tmp = write_temp_comment(body)?;
            let sub = if target.kind == TargetKind::GitHubPr {
                "pr"
            } else {
                "issue"
            };
            let out = Command::new(gh)
                .args([
                    sub,
                    "comment",
                    &target.url,
                    "--body-file",
                    &tmp.to_string_lossy(),
                ])
                .stdin(Stdio::null())
                .output();
            let _ = std::fs::remove_file(&tmp);
            let out = out.map_err(|e| format!("gh comment failed: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "Failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Ok(())
        }
        TargetKind::Unknown | TargetKind::MarkdownFile | TargetKind::GitHubMarkdown => {
            Err("Comments unsupported".to_owned())
        }
    }
}

fn write_temp_comment(body: &str) -> Result<std::path::PathBuf, String> {
    let path = std::env::temp_dir().join(format!("sukima-comment-{}.md", std::process::id()));
    std::fs::write(&path, format!("{body}\n")).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Download an inline image (attaching Linear auth ONLY when `should_attach_linear_token(url)`
/// proves the host is `https://[*.]linear.app`), decode PNG/JPEG/WebP/GIF cross-platform,
/// optionally downscale very large images, and return `(ImageDims, png_bytes)`.
pub fn fetch_image_png(url: &str, linear_workspace: &str) -> Result<(ImageDims, Vec<u8>), String> {
    if let Some(local_path) = url.strip_prefix("file://") {
        let mut raw = Vec::new();
        std::fs::File::open(local_path)
            .map_err(|e| format!("local image open failed: {e}"))?
            .take(MAX_IMAGE_BYTES)
            .read_to_end(&mut raw)
            .map_err(|e| format!("local image read failed: {e}"))?;
        return decode_to_png(&raw);
    }

    let agent = http_agent();
    let mut req = agent.get(url).header("User-Agent", "sukima/0.1");

    // Security invariant: NEVER attach Linear token unless `should_attach_linear_token` passes!
    if should_attach_linear_token(url)
        && let Some(token) = resolve_linear_token(linear_workspace)
    {
        req = req.header("Authorization", &token.linear_auth_header());
    }

    let resp = req.call().map_err(|e| format!("image fetch failed: {e}"))?;
    let mut raw = Vec::new();
    resp.into_body()
        .into_reader()
        .take(MAX_IMAGE_BYTES)
        .read_to_end(&mut raw)
        .map_err(|e| format!("image read failed: {e}"))?;

    decode_to_png(&raw)
}

/// Pure image decode + optional downscale + PNG re-encode (cross-platform, zero `sips`).
pub fn decode_to_png(raw: &[u8]) -> Result<(ImageDims, Vec<u8>), String> {
    let img = ImageReader::new(Cursor::new(raw))
        .with_guessed_format()
        .map_err(|e| format!("image format error: {e}"))?
        .decode()
        .map_err(|e| format!("image decode error: {e}"))?;

    let resized = if img.width() > MAX_DECODED_DIM || img.height() > MAX_DECODED_DIM {
        img.resize(MAX_DECODED_DIM, MAX_DECODED_DIM, FilterType::Triangle)
    } else {
        img
    };

    let dims = ImageDims {
        width: resized.width(),
        height: resized.height(),
    };
    let mut png_bytes = Vec::new();
    resized
        .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .map_err(|e| format!("png encode error: {e}"))?;
    Ok((dims, png_bytes))
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn fetch_image_never_sends_linear_auth_to_untrusted_host() {
        // Generate a valid 2x2 PNG in memory.
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]));
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let png_clone = png.clone();
        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                png_clone.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(&png_clone);
            req
        });

        // Adversarial URL containing "linear.app" in path on an untrusted HTTP host.
        let url = format!("http://{addr}/uploads.linear.app/test.png?linear.app");
        let (dims, out_png) = fetch_image_png(&url, "acme").unwrap();
        assert_eq!(
            dims,
            ImageDims {
                width: 2,
                height: 2
            }
        );
        assert!(out_png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let captured = srv.join().unwrap();
        assert!(
            !captured.to_ascii_lowercase().contains("authorization:"),
            "untrusted host received Authorization header:\n{captured}"
        );
    }
}
