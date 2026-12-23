//! Structured domain models for GitHub PRs, GitHub Issues, Linear Issues,
//! GraphQL queries/mutations, diff file indexing, and linked-item extraction.

use crate::ansi::strip_ansi;
use crate::diff::{ParsedDiffFile, ReviewThread};
use crate::target::{
    Target, TargetKind, extract_branch_linear_ids, extract_targets, parse_target_ws_hint,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};

/// Active tab inside the TUI viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tab {
    Overview,
    Diff,
    Checks,
}

impl Tab {
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Overview => 0,
            Self::Diff => 1,
            Self::Checks => 2,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Diff => "Diff",
            Self::Checks => "Checks",
        }
    }
}

/// Normalized Linear issue domain model (produced by either GraphQL API or `@schpet/linear-cli`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearIssue {
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub url: String,
    pub state_name: String,
    pub state_color: String,
    pub project: String,
    pub cycle: String,
    pub branch_name: String,
    pub description: String,
    #[serde(default)]
    pub labels: Vec<LinearLabel>,
    pub parent: Option<LinearRef>,
    #[serde(default)]
    pub blocked_by: Vec<LinearRelation>,
    #[serde(default)]
    pub blocking: Vec<LinearRelation>,
    pub children: Vec<LinearSubIssue>,
    pub attachments: Vec<LinearAttachment>,
    pub comments: Vec<LinearComment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearLabel {
    pub name: String,
    pub color: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearRef {
    pub identifier: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearRelation {
    pub identifier: String,
    pub title: String,
    pub state_name: String,
    pub state_color: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearSubIssue {
    pub identifier: String,
    pub title: String,
    pub state_name: String,
    pub state_color: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearAttachment {
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearComment {
    pub id: String,
    pub parent_id: Option<String>,
    pub author: String,
    pub created_at: String,
    pub body: String,
}

/// Normalized GitHub PR or Issue domain model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubItem {
    pub kind: TargetKind,
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub is_draft: bool,
    pub author: String,
    pub created_at: String,
    pub review_decision: String,
    pub base_ref: String,
    pub head_ref: String,
    pub additions: u64,
    pub deletions: u64,
    pub changed_files: u64,
    pub labels: Vec<GitHubLabel>,
    pub body: String,
    pub timeline: Vec<GitHubTimelineEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubLabel {
    pub name: String,
    pub color: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubTimelineEntry {
    pub author: String,
    pub created_at: String,
    pub body: String,
    pub review_state: String,
}

/// Aggregated status counts parsed from `gh pr checks` output.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CheckSummary {
    pub passed: usize,
    pub failed: usize,
    pub pending: usize,
    pub skipped: usize,
    pub failed_names: Vec<String>,
}

impl CheckSummary {
    #[must_use]
    pub const fn total(&self) -> usize {
        self.passed + self.failed + self.pending + self.skipped
    }
}

/// Parse `gh pr checks` output (either ANSI TTY table or TSV lines) into a `CheckSummary`.
///
/// Returns `None` when no check rows are detected (e.g. `(No checks reported)`).
#[must_use]
pub fn summarize_pr_checks(raw: &str) -> Option<CheckSummary> {
    let mut summary = CheckSummary::default();
    for raw_line in raw.lines() {
        let plain = strip_ansi(raw_line);
        let trimmed = plain.trim();
        if trimmed.is_empty() || trimmed.starts_with('(') {
            continue;
        }
        // 1. TSV output from non-TTY `gh pr checks`: `name\tstatus\tduration\turl`
        if trimmed.contains('\t') {
            let cols: Vec<&str> = trimmed.split('\t').collect();
            if cols.len() >= 2 {
                let name = cols[0].trim();
                let status = cols[1].trim().to_ascii_lowercase();
                match status.as_str() {
                    "pass" | "passed" | "success" | "successful" => {
                        summary.passed += 1;
                        continue;
                    }
                    "fail" | "failed" | "failure" | "error" | "cancel" | "cancelled"
                    | "canceled" | "timed_out" | "startup_failure" | "action_required" => {
                        summary.failed += 1;
                        if !name.is_empty() {
                            summary.failed_names.push(name.to_owned());
                        }
                        continue;
                    }
                    "pending" | "in_progress" | "queued" | "expected" | "waiting" | "requested" => {
                        summary.pending += 1;
                        continue;
                    }
                    "skipping" | "skipped" | "neutral" | "stale" => {
                        summary.skipped += 1;
                        continue;
                    }
                    _ => {}
                }
            }
        }

        // 2. TTY glyph output from `gh pr checks` (`✓  Name  12s  https://...`)
        if let Some(rest) = trimmed
            .strip_prefix("✓ ")
            .or_else(|| trimmed.strip_prefix("✓\t"))
            .or_else(|| trimmed.strip_prefix("✔ "))
        {
            if !rest.trim().is_empty() {
                summary.passed += 1;
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("X ")
            .or_else(|| trimmed.strip_prefix("X\t"))
            .or_else(|| trimmed.strip_prefix("✗ "))
            .or_else(|| trimmed.strip_prefix("✘ "))
            .or_else(|| trimmed.strip_prefix("! "))
        {
            let rest = rest.trim();
            if !rest.is_empty() {
                summary.failed += 1;
                let name = extract_tty_check_name(rest);
                if !name.is_empty() {
                    summary.failed_names.push(name.to_owned());
                }
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("* ")
            .or_else(|| trimmed.strip_prefix("*\t"))
            .or_else(|| trimmed.strip_prefix("○ "))
            .or_else(|| trimmed.strip_prefix("◌ "))
        {
            if !rest.trim().is_empty() {
                summary.pending += 1;
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("-\t"))
            && (rest.contains("  ") || rest.contains("http://") || rest.contains("https://"))
        {
            summary.skipped += 1;
        }
    }

    (summary.total() > 0).then_some(summary)
}

fn extract_tty_check_name(rest: &str) -> &str {
    let before_url = rest
        .find("https://")
        .or_else(|| rest.find("http://"))
        .map_or(rest, |i| &rest[..i]);
    before_url.split("  ").next().unwrap_or(before_url).trim()
}

/// Metadata for a changed file in a GitHub PR diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffFile {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub line: usize,
}

/// Payload cached per tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabPayload {
    Linear(Box<LinearIssue>),
    GitHub(Box<GitHubItem>),
    Markdown(Box<MarkdownDoc>),
    Diff {
        rendered: String,
        files: Vec<DiffFile>,
        parsed_files: Vec<ParsedDiffFile>,
        head_sha: String,
        threads: Vec<ReviewThread>,
    },
    Text(String),
}

/// Normalized local or GitHub Markdown document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkdownDoc {
    pub title: String,
    pub subtitle: String,
    pub url: String,
    pub base_dir: String,
    pub content: String,
}

/// Item shown in the `l` linked-issues/PRs overlay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedItem {
    pub target: String,
    pub label: String,
    pub tag: String,
}

/// Exact `--json` field list requested from `gh pr view`.
pub const GH_PR_FIELDS: &str = "number,title,state,isDraft,url,author,baseRefName,headRefName,additions,deletions,changedFiles,labels,reviewDecision,body,comments,reviews,createdAt";
/// Exact `--json` field list requested from `gh issue view`.
pub const GH_ISSUE_FIELDS: &str = "number,title,state,url,author,labels,body,comments,createdAt";

/// Build the GraphQL request body for fetching a Linear issue by identifier (e.g. `DEV-123`).
#[must_use]
pub fn linear_issue_graphql_body(identifier: &str) -> Value {
    const QUERY: &str = r#"
query SukimaIssue($id: String!) {
  issue(id: $id) {
    id
    identifier
    title
    url
    branchName
    description
    state { name color }
    project { name }
    cycle { name }
    labels(first: 50) {
      nodes { name color }
    }
    parent { identifier title }
    relations(first: 50) {
      nodes {
        type
        relatedIssue { identifier title state { name color } }
      }
    }
    inverseRelations(first: 50) {
      nodes {
        type
        issue { identifier title state { name color } }
      }
    }
    children(first: 50) {
      nodes { identifier title state { name color } }
    }
    attachments(first: 50) {
      nodes { title url metadata }
    }
    comments(first: 100) {
      nodes {
        id
        body
        createdAt
        parent { id }
        user { displayName name }
        externalUser { displayName name }
      }
    }
  }
}
"#;
    json!({
        "query": QUERY,
        "variables": { "id": identifier }
    })
}

/// Build the GraphQL mutation body for posting a comment to a Linear issue UUID.
#[must_use]
pub fn linear_comment_graphql_body(issue_uuid: &str, body: &str) -> Value {
    const MUTATION: &str = r#"
mutation SukimaCommentCreate($issueId: String!, $body: String!) {
  commentCreate(input: { issueId: $issueId, body: $body }) {
    success
  }
}
"#;
    json!({
        "query": MUTATION,
        "variables": { "issueId": issue_uuid, "body": body }
    })
}

/// Parse a Linear GraphQL response (`{ "data": { "issue": ... } }`) into `LinearIssue`.
pub fn parse_linear_graphql_json(raw: &str) -> Result<LinearIssue, String> {
    let root: Value = serde_json::from_str(raw).map_err(|e| format!("invalid JSON: {e}"))?;
    if let Some(errs) = root.get("errors").and_then(Value::as_array)
        && !errs.is_empty()
    {
        let msg = errs[0]
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("GraphQL error");
        return Err(msg.to_owned());
    }
    let issue = root
        .pointer("/data/issue")
        .filter(|v| v.is_object())
        .ok_or_else(|| "Linear issue not found".to_owned())?;
    parse_linear_object(issue)
}

/// Parse `@schpet/linear-cli` `linear issue view <ID> --json` output into `LinearIssue`.
pub fn parse_linear_cli_json(raw: &str) -> Result<LinearIssue, String> {
    let val: Value = serde_json::from_str(raw).map_err(|e| format!("invalid JSON: {e}"))?;
    if !val.is_object() {
        return Err("expected JSON object from linear CLI".to_owned());
    }
    parse_linear_object(&val)
}

fn parse_linear_object(v: &Value) -> Result<LinearIssue, String> {
    let identifier = str_field(v, "identifier");
    if identifier.is_empty() {
        return Err("missing Linear issue identifier".to_owned());
    }
    let parent = v.get("parent").and_then(Value::as_object).and_then(|p| {
        let pid = p.get("identifier").and_then(Value::as_str).unwrap_or("");
        if pid.is_empty() {
            None
        } else {
            Some(LinearRef {
                identifier: pid.to_owned(),
                title: p
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            })
        }
    });

    let mut blocking: Vec<LinearRelation> = Vec::new();
    let mut blocked_by: Vec<LinearRelation> = Vec::new();
    let mut seen_blocking: HashSet<String> = HashSet::new();
    let mut seen_blocked_by: HashSet<String> = HashSet::new();

    for rel in extract_nodes(v.get("relations")) {
        let rel_type = str_field(rel, "type").to_ascii_lowercase();
        let target_issue = rel.get("relatedIssue").or_else(|| rel.get("issue"));
        if let Some(other) = target_issue {
            let rid = str_field(other, "identifier");
            if rid.is_empty() {
                continue;
            }
            let item = LinearRelation {
                identifier: rid.clone(),
                title: str_field(other, "title"),
                state_name: nested_str(other, "state", "name"),
                state_color: nested_str(other, "state", "color"),
            };
            match rel_type.as_str() {
                "blocks" if seen_blocking.insert(rid.to_ascii_uppercase()) => {
                    blocking.push(item);
                }
                "blocked_by" | "is_blocked_by"
                    if seen_blocked_by.insert(rid.to_ascii_uppercase()) =>
                {
                    blocked_by.push(item);
                }
                _ => {}
            }
        }
    }

    for rel in extract_nodes(v.get("inverseRelations")) {
        let rel_type = str_field(rel, "type").to_ascii_lowercase();
        let source_issue = rel.get("issue").or_else(|| rel.get("relatedIssue"));
        if let Some(other) = source_issue {
            let rid = str_field(other, "identifier");
            if rid.is_empty() {
                continue;
            }
            let item = LinearRelation {
                identifier: rid.clone(),
                title: str_field(other, "title"),
                state_name: nested_str(other, "state", "name"),
                state_color: nested_str(other, "state", "color"),
            };
            if rel_type == "blocks" && seen_blocked_by.insert(rid.to_ascii_uppercase()) {
                blocked_by.push(item);
            }
        }
    }

    let labels = extract_nodes(v.get("labels"))
        .into_iter()
        .filter_map(|lb| {
            let name = str_field(lb, "name");
            if name.is_empty() {
                None
            } else {
                Some(LinearLabel {
                    name,
                    color: str_field(lb, "color"),
                })
            }
        })
        .collect();

    let children = extract_nodes(v.get("children"))
        .into_iter()
        .map(|ch| LinearSubIssue {
            identifier: str_field(ch, "identifier"),
            title: str_field(ch, "title"),
            state_name: nested_str(ch, "state", "name"),
            state_color: nested_str(ch, "state", "color"),
        })
        .collect();

    let attachments = extract_nodes(v.get("attachments"))
        .into_iter()
        .map(|a| LinearAttachment {
            title: str_field(a, "title"),
            url: str_field(a, "url"),
            status: nested_str(a, "metadata", "status"),
        })
        .collect();

    let comments = extract_nodes(v.get("comments"))
        .into_iter()
        .map(|c| {
            let author = c
                .get("user")
                .or_else(|| c.get("externalUser"))
                .and_then(|u| {
                    u.get("displayName")
                        .or_else(|| u.get("name"))
                        .and_then(Value::as_str)
                })
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_owned();
            let parent_id = c
                .get("parent")
                .and_then(|p| p.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            LinearComment {
                id: str_field(c, "id"),
                parent_id,
                author,
                created_at: str_field(c, "createdAt"),
                body: str_field(c, "body"),
            }
        })
        .collect();

    Ok(LinearIssue {
        id: str_field(v, "id"),
        identifier,
        title: str_field(v, "title"),
        url: str_field(v, "url"),
        state_name: nested_str(v, "state", "name"),
        state_color: {
            let c = nested_str(v, "state", "color");
            if c.is_empty() {
                "#5e81ac".to_owned()
            } else {
                c
            }
        },
        project: nested_str(v, "project", "name"),
        cycle: nested_str(v, "cycle", "name"),
        branch_name: str_field(v, "branchName"),
        description: str_field(v, "description"),
        labels,
        parent,
        blocked_by,
        blocking,
        children,
        attachments,
        comments,
    })
}

/// Parse `gh pr view --json` or `gh issue view --json` output into `GitHubItem`.
pub fn parse_github_json(raw: &str, kind: TargetKind) -> Result<GitHubItem, String> {
    let v: Value = serde_json::from_str(raw).map_err(|e| format!("invalid JSON: {e}"))?;
    let number = v
        .get("number")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing GitHub number".to_owned())?;

    let labels = v
        .get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|lb| {
            let name = str_field(lb, "name");
            if name.is_empty() {
                None
            } else {
                Some(GitHubLabel {
                    name,
                    color: str_field(lb, "color"),
                })
            }
        })
        .collect();

    let mut timeline: Vec<GitHubTimelineEntry> = Vec::new();
    for c in v
        .get("comments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let author = nested_str(c, "author", "login");
        timeline.push(GitHubTimelineEntry {
            author: if author.is_empty() {
                "unknown".to_owned()
            } else {
                author
            },
            created_at: str_field(c, "createdAt"),
            body: str_field(c, "body"),
            review_state: String::new(),
        });
    }
    for rv in v
        .get("reviews")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let body = str_field(rv, "body");
        let state = str_field(rv, "state");
        if body.trim().is_empty() && state == "COMMENTED" {
            continue;
        }
        let author = nested_str(rv, "author", "login");
        let at = {
            let sub = str_field(rv, "submittedAt");
            if sub.is_empty() {
                str_field(rv, "createdAt")
            } else {
                sub
            }
        };
        timeline.push(GitHubTimelineEntry {
            author: if author.is_empty() {
                "unknown".to_owned()
            } else {
                author
            },
            created_at: at,
            body,
            review_state: state,
        });
    }
    timeline.sort_by(|a, b| a.created_at.cmp(&b.created_at));

    let author = nested_str(&v, "author", "login");
    Ok(GitHubItem {
        kind,
        number,
        title: str_field(&v, "title"),
        url: str_field(&v, "url"),
        state: str_field(&v, "state").to_ascii_uppercase(),
        is_draft: v.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        author: if author.is_empty() {
            "unknown".to_owned()
        } else {
            author
        },
        created_at: str_field(&v, "createdAt"),
        review_decision: str_field(&v, "reviewDecision"),
        base_ref: str_field(&v, "baseRefName"),
        head_ref: str_field(&v, "headRefName"),
        additions: v.get("additions").and_then(Value::as_u64).unwrap_or(0),
        deletions: v.get("deletions").and_then(Value::as_u64).unwrap_or(0),
        changed_files: v.get("changedFiles").and_then(Value::as_u64).unwrap_or(0),
        labels,
        body: str_field(&v, "body"),
        timeline,
    })
}

/// Parse unified git diff text into per-file insertion/deletion summaries.
#[must_use]
pub fn parse_diff_files(raw_diff: &str) -> Vec<DiffFile> {
    let mut files: Vec<DiffFile> = Vec::new();
    for line in raw_diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let path = rest
                .split_once(" b/")
                .map_or_else(|| rest.trim(), |(_, b)| b)
                .to_owned();
            files.push(DiffFile {
                path,
                added: 0,
                removed: 0,
                line: 0,
            });
        } else if let Some(cur) = files.last_mut() {
            if line.starts_with('+') && !line.starts_with("+++") {
                cur.added += 1;
            } else if line.starts_with('-') && !line.starts_with("---") {
                cur.removed += 1;
            }
        }
    }
    files
}

/// Locate each diff file's header line index inside wrapped rendered diff lines.
#[must_use]
pub fn index_diff_files(wrapped_lines: &[String], diff_files: &[DiffFile]) -> Vec<DiffFile> {
    let plain_lines: Vec<String> = wrapped_lines
        .iter()
        .map(|l| strip_ansi(l).trim().to_owned())
        .collect();
    let mut search_from = 0usize;
    let mut out = Vec::with_capacity(diff_files.len());

    for df in diff_files {
        let path = &df.path;
        let mut found = None;
        for (i, pl) in plain_lines.iter().enumerate().skip(search_from) {
            if pl == path
                || pl.ends_with(&format!(" {path}"))
                || pl.ends_with(&format!("→ {path}"))
                || pl == &format!("modified: {path}")
                || pl == &format!("added: {path}")
                || pl == &format!("deleted: {path}")
            {
                found = Some(i);
                search_from = i + 1;
                break;
            }
        }
        if found.is_none() {
            found = plain_lines.iter().position(|pl| pl.contains(path.as_str()));
        }
        out.push(DiffFile {
            path: df.path.clone(),
            added: df.added,
            removed: df.removed,
            line: found.unwrap_or(0),
        });
    }
    out
}

/// Extract linked GitHub PRs/Issues and Linear Issues from the current tab payload.
#[must_use]
pub fn extract_linked_items(
    payload: &TabPayload,
    current: &Target,
    ignored_prefixes: &BTreeSet<String>,
) -> Vec<LinkedItem> {
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(current.canonical_id());
    let mut seen_linear: HashSet<String> = HashSet::new();
    if current.kind == TargetKind::LinearIssue && !current.linear_id.is_empty() {
        seen_linear.insert(current.linear_id.to_ascii_uppercase());
    }
    let mut items: Vec<LinkedItem> = Vec::new();

    let mut add = |key: String, target: String, label: String, tag: &str| {
        if seen.insert(key) {
            items.push(LinkedItem {
                target,
                label,
                tag: tag.to_owned(),
            });
        }
    };

    let mut blobs: Vec<String> = Vec::new();
    let ws = if !current.linear_workspace.is_empty() {
        current.linear_workspace.clone()
    } else {
        parse_target_ws_hint(&current.url).unwrap_or_default()
    };

    match payload {
        TabPayload::Linear(issue) => {
            if let Some(p) = &issue.parent {
                let pid = p.identifier.to_ascii_uppercase();
                seen_linear.insert(pid.clone());
                let tstr = if ws.is_empty() {
                    pid.clone()
                } else {
                    format!("https://linear.app/{ws}/issue/{pid}")
                };
                add(
                    format!("lin:{pid}"),
                    tstr,
                    format!("↑ {pid}: {}", p.title),
                    "Parent",
                );
            }
            for rel in &issue.blocked_by {
                if !rel.identifier.is_empty() {
                    let rid = rel.identifier.to_ascii_uppercase();
                    seen_linear.insert(rid.clone());
                    let tstr = if ws.is_empty() {
                        rid.clone()
                    } else {
                        format!("https://linear.app/{ws}/issue/{rid}")
                    };
                    let label = if rel.state_name.is_empty() {
                        format!("{rid} {}", rel.title)
                    } else {
                        format!("{rid} [{}] {}", rel.state_name, rel.title)
                    };
                    add(format!("lin:{rid}"), tstr, label, "BlkdBy");
                }
            }
            for rel in &issue.blocking {
                if !rel.identifier.is_empty() {
                    let rid = rel.identifier.to_ascii_uppercase();
                    seen_linear.insert(rid.clone());
                    let tstr = if ws.is_empty() {
                        rid.clone()
                    } else {
                        format!("https://linear.app/{ws}/issue/{rid}")
                    };
                    let label = if rel.state_name.is_empty() {
                        format!("{rid} {}", rel.title)
                    } else {
                        format!("{rid} [{}] {}", rel.state_name, rel.title)
                    };
                    add(format!("lin:{rid}"), tstr, label, "Blocks");
                }
            }
            for ch in &issue.children {
                if !ch.identifier.is_empty() {
                    let cid = ch.identifier.to_ascii_uppercase();
                    seen_linear.insert(cid.clone());
                    let tstr = if ws.is_empty() {
                        cid.clone()
                    } else {
                        format!("https://linear.app/{ws}/issue/{cid}")
                    };
                    add(
                        format!("lin:{cid}"),
                        tstr,
                        format!("{cid} [{}] {}", ch.state_name, ch.title),
                        "Sub",
                    );
                }
            }
            for att in &issue.attachments {
                if att.url.is_empty() {
                    continue;
                }
                let parsed = Target::parse(&att.url, &ws);
                if parsed.kind == TargetKind::GitHubPr
                    && let Some(num) = parsed.number
                {
                    let base = format!("PR #{num} · {}/{}", parsed.owner, parsed.repo);
                    let title = att.title.trim();
                    let label = if title.is_empty()
                        || title.eq_ignore_ascii_case(&format!("PR #{num}"))
                        || title.eq_ignore_ascii_case(&format!("#{num}"))
                    {
                        base
                    } else {
                        format!("{base} — {title}")
                    };
                    add(parsed.canonical_id(), parsed.url, label, "PR");
                } else {
                    blobs.push(att.url.clone());
                }
            }
            blobs.push(issue.description.clone());
            for c in &issue.comments {
                blobs.push(c.body.clone());
            }
        }
        TabPayload::GitHub(gh) => {
            blobs.push(gh.title.clone());
            for lid in extract_branch_linear_ids(&gh.head_ref, ignored_prefixes) {
                if seen_linear.insert(lid.clone()) {
                    add(
                        format!("lin:{lid}"),
                        lid.clone(),
                        format!("Linear {lid} (from branch)"),
                        "Linear",
                    );
                }
            }
            blobs.push(gh.body.clone());
            for entry in &gh.timeline {
                blobs.push(entry.body.clone());
            }
        }
        TabPayload::Markdown(md) => {
            for rel in extract_markdown_doc_links(&md.content) {
                let resolved = if rel.starts_with("http://")
                    || rel.starts_with("https://")
                    || rel.starts_with("file://")
                    || rel.starts_with('/')
                {
                    rel.to_owned()
                } else if !md.base_dir.is_empty() {
                    crate::target::normalize_join_path(&md.base_dir, rel)
                } else if current.kind == TargetKind::GitHubMarkdown {
                    let parent = crate::target::parent_dir_of(&current.file_path).unwrap_or("");
                    let joined = crate::target::normalize_join_path(parent, rel);
                    let clean = joined.trim_start_matches('/');
                    format!(
                        "https://github.com/{}/{}/blob/{}/{clean}",
                        current.owner, current.repo, current.git_ref
                    )
                } else {
                    continue;
                };
                let parsed = Target::parse(&resolved, &ws);
                if parsed.is_supported() {
                    let tag = match parsed.kind {
                        TargetKind::GitHubPr => "PR",
                        TargetKind::GitHubIssue => "GH",
                        TargetKind::GitHubMarkdown | TargetKind::MarkdownFile => "MD",
                        TargetKind::LinearIssue => "Linear",
                        TargetKind::Unknown => "Link",
                    };
                    let target_str = if parsed.url.is_empty() {
                        parsed.file_path.clone()
                    } else {
                        parsed.url.clone()
                    };
                    add(parsed.canonical_id(), target_str, parsed.title, tag);
                }
            }
            blobs.push(md.content.clone());
        }
        TabPayload::Diff { rendered, .. } => blobs.push(strip_ansi(rendered)),
        TabPayload::Text(t) => blobs.push(strip_ansi(t)),
    }

    // Extract inline links in document order (reverse lines since extract_targets scans bottom-up).
    let combined = blobs.join("\n");
    let reversed_lines: String = combined.lines().rev().collect::<Vec<_>>().join("\n");
    for link in extract_targets(&reversed_lines, ignored_prefixes) {
        let parsed = Target::parse(&link.id, &ws);
        let tag = match link.kind {
            TargetKind::GitHubPr => "PR",
            TargetKind::GitHubIssue => "GH",
            TargetKind::GitHubMarkdown | TargetKind::MarkdownFile => "MD",
            TargetKind::LinearIssue => "Linear",
            TargetKind::Unknown => "Link",
        };
        if link.kind == TargetKind::LinearIssue && !seen_linear.insert(parsed.linear_id.clone()) {
            continue;
        }
        add(parsed.canonical_id(), link.id, link.title, tag);
    }

    items
}

fn extract_markdown_doc_links(md: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = md.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b']' && bytes[i + 1] == b'(' {
            let start = i + 2;
            if let Some(rel_end) = md[start..].find(')') {
                let raw = md[start..start + rel_end].trim();
                let dest = raw.split_whitespace().next().unwrap_or("");
                let dest = dest.trim_matches(|c| c == '<' || c == '>');
                if !dest.is_empty() && !dest.starts_with('#') {
                    out.push(dest);
                }
                i = start + rel_end + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn extract_nodes(val: Option<&Value>) -> Vec<&Value> {
    let Some(v) = val else {
        return Vec::new();
    };
    if let Some(arr) = v.as_array() {
        return arr.iter().collect();
    }
    if let Some(arr) = v.get("nodes").and_then(Value::as_array) {
        return arr.iter().collect();
    }
    Vec::new()
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_owned()
}

fn nested_str(v: &Value, obj_key: &str, field_key: &str) -> String {
    v.get(obj_key)
        .and_then(|o| o.get(field_key))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn parses_linear_graphql_and_cli_shapes() {
        let gql = r##"{
          "data": {
            "issue": {
              "id": "uuid-1",
              "identifier": "DEV-42",
              "title": "Fix race",
              "url": "https://linear.app/acme/issue/DEV-42/fix-race",
              "branchName": "dev-42-fix-race",
              "description": "See https://github.com/acme/app/pull/9",
              "state": { "name": "In Progress", "color": "#f2c94c" },
              "project": { "name": "Core" },
              "cycle": { "name": "Sprint 5" },
              "labels": { "nodes": [{ "name": "Bug", "color": "#eb5757" }, { "name": "TUI", "color": "#5e81ac" }] },
              "parent": { "identifier": "DEV-1", "title": "Epic" },
              "children": { "nodes": [{ "identifier": "DEV-43", "title": "Sub", "state": { "name": "Todo", "color": "#ccc" } }] },
              "attachments": { "nodes": [{ "title": "PR #9", "url": "https://github.com/acme/app/pull/9" }] },
              "comments": { "nodes": [{ "id": "c1", "body": "LGTM", "createdAt": "2026-01-01T00:00:00Z", "user": { "displayName": "Alice" } }] }
            }
          }
        }"##;
        let issue = parse_linear_graphql_json(gql).unwrap();
        assert_eq!(issue.identifier, "DEV-42");
        assert_eq!(issue.labels.len(), 2);
        assert_eq!(issue.labels[0].name, "Bug");
        assert_eq!(issue.labels[0].color, "#eb5757");
        assert_eq!(issue.labels[1].name, "TUI");
        assert_eq!(issue.children.len(), 1);
        assert_eq!(issue.comments.len(), 1);
        assert_eq!(issue.comments[0].author, "Alice");

        let current = Target::parse(&issue.url, "");
        let linked = extract_linked_items(
            &TabPayload::Linear(Box::new(issue)),
            &current,
            &Config::default().ignored_prefixes(),
        );
        assert_eq!(linked[0].tag, "Parent");
        assert_eq!(linked[1].tag, "Sub");
        assert!(linked.iter().any(|l| l.tag == "PR"));
    }

    #[test]
    fn parses_github_pr_merges_timeline_and_indexes_diff() {
        let raw = r#"{
          "number": 12,
          "title": "DEV-99 add viewer",
          "state": "OPEN",
          "isDraft": false,
          "url": "https://github.com/acme/app/pull/12",
          "author": { "login": "alice" },
          "baseRefName": "main",
          "headRefName": "feat/dev-99-viewer",
          "additions": 10,
          "deletions": 2,
          "changedFiles": 1,
          "labels": [{ "name": "bug", "color": "d73a4a" }],
          "reviewDecision": "APPROVED",
          "body": "Fixes DEV-99",
          "createdAt": "2026-01-01T00:00:00Z",
          "comments": [{ "author": { "login": "bob" }, "createdAt": "2026-01-01T01:00:00Z", "body": "nice" }],
          "reviews": [
            { "author": { "login": "carol" }, "submittedAt": "2026-01-01T00:30:00Z", "state": "COMMENTED", "body": "" },
            { "author": { "login": "carol" }, "submittedAt": "2026-01-01T02:00:00Z", "state": "APPROVED", "body": "ship it" }
          ]
        }"#;
        let gh = parse_github_json(raw, TargetKind::GitHubPr).unwrap();
        assert_eq!(gh.timeline.len(), 2);
        assert_eq!(gh.timeline[0].author, "bob");
        assert_eq!(gh.timeline[1].review_state, "APPROVED");

        let diff = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n+fn a() {}\n-fn b() {}\n";
        let files = parse_diff_files(diff);
        assert_eq!(files.len(), 1);
        assert_eq!((files[0].added, files[0].removed), (1, 1));
        let idx = index_diff_files(&["header".into(), "modified: src/lib.rs".into()], &files);
        assert_eq!(idx[0].line, 1);
    }

    #[test]
    fn parses_linear_attachment_status_and_extracts_pr_link_title() {
        let raw = r##"{
            "data": {
                "issue": {
                    "id": "u1",
                    "identifier": "DEV-10",
                    "title": "Demo",
                    "url": "https://linear.app/acme/issue/DEV-10",
                    "state": { "name": "In Progress", "color": "#f2c94c" },
                    "attachments": {
                        "nodes": [
                            {
                                "title": "Fix auth race",
                                "url": "https://github.com/acme/api/pull/42",
                                "metadata": { "status": "merged" }
                            },
                            {
                                "title": "Design doc",
                                "url": "https://docs.example.com/spec"
                            }
                        ]
                    }
                }
            }
        }"##;
        let issue = parse_linear_graphql_json(raw).unwrap();
        assert_eq!(issue.attachments.len(), 2);
        assert_eq!(issue.attachments[0].status, "merged");
        assert_eq!(issue.attachments[1].status, "");

        let cur = Target::parse("https://linear.app/acme/issue/DEV-10", "");
        let links =
            extract_linked_items(&TabPayload::Linear(Box::new(issue)), &cur, &BTreeSet::new());
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].tag, "PR");
        assert_eq!(links[0].label, "PR #42 · acme/api — Fix auth race");
        assert_eq!(links[0].target, "https://github.com/acme/api/pull/42");
    }

    #[test]
    fn parses_linear_blocking_and_blocked_by_relations() {
        let raw = r##"{
            "data": {
                "issue": {
                    "id": "u2",
                    "identifier": "DEV-20",
                    "title": "Ship feature",
                    "url": "https://linear.app/acme/issue/DEV-20",
                    "state": { "name": "Todo", "color": "#5e81ac" },
                    "relations": {
                        "nodes": [
                            {
                                "type": "blocks",
                                "relatedIssue": {
                                    "identifier": "DEV-25",
                                    "title": "Enable rollout",
                                    "state": { "name": "Backlog", "color": "#888888" }
                                }
                            },
                            {
                                "type": "related",
                                "relatedIssue": {
                                    "identifier": "DEV-99",
                                    "title": "Unrelated note",
                                    "state": { "name": "Done", "color": "#26b5ce" }
                                }
                            }
                        ]
                    },
                    "inverseRelations": {
                        "nodes": [
                            {
                                "type": "blocks",
                                "issue": {
                                    "identifier": "DEV-15",
                                    "title": "Migrate schema",
                                    "state": { "name": "In Progress", "color": "#f2c94c" }
                                }
                            },
                            {
                                "type": "duplicate",
                                "issue": {
                                    "identifier": "DEV-11",
                                    "title": "Old dupe",
                                    "state": { "name": "Canceled", "color": "#999999" }
                                }
                            }
                        ]
                    }
                }
            }
        }"##;
        let issue = parse_linear_graphql_json(raw).unwrap();
        assert_eq!(issue.blocked_by.len(), 1);
        assert_eq!(issue.blocked_by[0].identifier, "DEV-15");
        assert_eq!(issue.blocked_by[0].state_name, "In Progress");
        assert_eq!(issue.blocking.len(), 1);
        assert_eq!(issue.blocking[0].identifier, "DEV-25");
        assert_eq!(issue.blocking[0].state_name, "Backlog");

        let cur = Target::parse("https://linear.app/acme/issue/DEV-20", "");
        let links =
            extract_linked_items(&TabPayload::Linear(Box::new(issue)), &cur, &BTreeSet::new());
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].tag, "BlkdBy");
        assert_eq!(links[0].target, "https://linear.app/acme/issue/DEV-15");
        assert_eq!(links[1].tag, "Blocks");
        assert_eq!(links[1].target, "https://linear.app/acme/issue/DEV-25");
    }

    #[test]
    fn summarizes_pr_checks_in_tty_and_tsv_formats() {
        let tty = "\
Some checks were not successful
1 failing, 1 pending, 2 successful, and 1 skipped checks

✓  Verify (macos-latest)  45s  https://github.com/acme/repo/actions/runs/1
✓  Verify (ubuntu-latest)  38s  https://github.com/acme/repo/actions/runs/2
X  e2e  12s  https://github.com/acme/repo/actions/runs/3
*  Kani Proofs  0s  https://github.com/acme/repo/actions/runs/4
-  Optional Bench  0s  https://github.com/acme/repo/actions/runs/5
";
        let s = summarize_pr_checks(tty).expect("tty checks summary");
        assert_eq!(s.passed, 2);
        assert_eq!(s.failed, 1);
        assert_eq!(s.pending, 1);
        assert_eq!(s.skipped, 1);
        assert_eq!(s.total(), 5);
        assert_eq!(s.failed_names, vec!["e2e"]);

        let tsv = "clippy\tpass\t10s\thttps://example.com/1\nunit-tests\tfail\t5s\thttps://example.com/2\n";
        let s2 = summarize_pr_checks(tsv).expect("tsv checks summary");
        assert_eq!(s2.passed, 1);
        assert_eq!(s2.failed, 1);
        assert_eq!(s2.failed_names, vec!["unit-tests"]);

        assert_eq!(summarize_pr_checks("(No checks reported)"), None);
    }
}
