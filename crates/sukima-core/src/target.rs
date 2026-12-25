//! Target parsing, canonicalization, screen link extraction, and URL auth policy.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};

/// Supported link/item kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    GitHubPr,
    GitHubIssue,
    GitHubMarkdown,
    LinearIssue,
    MarkdownFile,
    Unknown,
}

/// Canonical deduplication key used for browser tab matching, history, and link extraction.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CanonicalKey {
    GitHubPr {
        owner: String,
        repo: String,
        number: u64,
    },
    GitHubIssue {
        owner: String,
        repo: String,
        number: u64,
    },
    GitHubMarkdown {
        owner: String,
        repo: String,
        git_ref: String,
        path: String,
    },
    LinearIssue {
        identifier: String,
    },
    MarkdownFile {
        path: String,
    },
    Raw(String),
}

/// Parsed target displayed by `sukima`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub raw: String,
    pub kind: TargetKind,
    pub title: String,
    pub url: String,
    pub owner: String,
    pub repo: String,
    pub number: Option<u64>,
    pub linear_id: String,
    pub linear_workspace: String,
    #[serde(default)]
    pub file_path: String,
    #[serde(default)]
    pub git_ref: String,
    #[serde(default)]
    pub line_hint: Option<usize>,
}

impl Target {
    /// Parse a GitHub PR URL, GitHub Issue URL, Linear URL, or bare Linear ID.
    #[must_use]
    pub fn parse(raw: &str, default_linear_ws: &str) -> Self {
        let trimmed = strip_browser_marker(raw.trim());

        if let Some((owner, repo, number)) = parse_github_url(trimmed, "pull") {
            let url = format!("https://github.com/{owner}/{repo}/pull/{number}");
            return Self {
                raw: trimmed.to_owned(),
                kind: TargetKind::GitHubPr,
                title: format!("PR #{number} · {owner}/{repo}"),
                url,
                owner: owner.to_owned(),
                repo: repo.to_owned(),
                number: Some(number),
                linear_id: String::new(),
                linear_workspace: default_linear_ws.to_owned(),
                file_path: String::new(),
                git_ref: String::new(),
                line_hint: None,
            };
        }

        if let Some((owner, repo, number)) = parse_github_url(trimmed, "issues") {
            let url = format!("https://github.com/{owner}/{repo}/issues/{number}");
            return Self {
                raw: trimmed.to_owned(),
                kind: TargetKind::GitHubIssue,
                title: format!("Issue #{number} · {owner}/{repo}"),
                url,
                owner: owner.to_owned(),
                repo: repo.to_owned(),
                number: Some(number),
                linear_id: String::new(),
                linear_workspace: default_linear_ws.to_owned(),
                file_path: String::new(),
                git_ref: String::new(),
                line_hint: None,
            };
        }

        if let Some((owner, repo, git_ref, path, line_hint)) = parse_github_markdown_url(trimmed) {
            let url = format!("https://github.com/{owner}/{repo}/blob/{git_ref}/{path}");
            let fname = path.rsplit('/').next().unwrap_or(&path);
            return Self {
                raw: trimmed.to_owned(),
                kind: TargetKind::GitHubMarkdown,
                title: format!("{fname} · {owner}/{repo}"),
                url,
                owner: owner.to_owned(),
                repo: repo.to_owned(),
                number: None,
                linear_id: String::new(),
                linear_workspace: default_linear_ws.to_owned(),
                file_path: path,
                git_ref: git_ref.to_owned(),
                line_hint,
            };
        }

        if let Some((ws, id)) = parse_linear_url(trimmed) {
            let up = id.to_ascii_uppercase();
            return Self {
                raw: trimmed.to_owned(),
                kind: TargetKind::LinearIssue,
                title: format!("Linear {up}"),
                url: trimmed.to_owned(),
                owner: String::new(),
                repo: String::new(),
                number: None,
                linear_id: up,
                linear_workspace: ws.to_owned(),
                file_path: String::new(),
                git_ref: String::new(),
                line_hint: None,
            };
        }

        if is_linear_id(trimmed) {
            let up = trimmed.to_ascii_uppercase();
            let url = if default_linear_ws.is_empty() {
                String::new()
            } else {
                format!("https://linear.app/{default_linear_ws}/issue/{up}")
            };
            return Self {
                raw: trimmed.to_owned(),
                kind: TargetKind::LinearIssue,
                title: format!("Linear {up}"),
                url,
                owner: String::new(),
                repo: String::new(),
                number: None,
                linear_id: up,
                linear_workspace: default_linear_ws.to_owned(),
                file_path: String::new(),
                git_ref: String::new(),
                line_hint: None,
            };
        }

        if let Some((file_path, line_hint)) = parse_markdown_file_target(trimmed) {
            let fname = file_path.rsplit('/').next().unwrap_or(&file_path);
            let url = if file_path.starts_with('/') {
                format!("file://{file_path}")
            } else {
                String::new()
            };
            return Self {
                raw: trimmed.to_owned(),
                kind: TargetKind::MarkdownFile,
                title: fname.to_owned(),
                url,
                owner: String::new(),
                repo: String::new(),
                number: None,
                linear_id: String::new(),
                linear_workspace: default_linear_ws.to_owned(),
                file_path,
                git_ref: String::new(),
                line_hint,
            };
        }

        Self {
            raw: trimmed.to_owned(),
            kind: TargetKind::Unknown,
            title: trimmed.to_owned(),
            url: if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                trimmed.to_owned()
            } else {
                String::new()
            },
            owner: String::new(),
            repo: String::new(),
            number: None,
            linear_id: String::new(),
            linear_workspace: default_linear_ws.to_owned(),
            file_path: String::new(),
            git_ref: String::new(),
            line_hint: None,
        }
    }

    /// Canonical deduplication key for this target.
    #[must_use]
    pub fn canonical_key(&self) -> CanonicalKey {
        match (self.kind, self.number) {
            (TargetKind::GitHubPr, Some(number)) => CanonicalKey::GitHubPr {
                owner: self.owner.to_ascii_lowercase(),
                repo: self.repo.to_ascii_lowercase(),
                number,
            },
            (TargetKind::GitHubIssue, Some(number)) => CanonicalKey::GitHubIssue {
                owner: self.owner.to_ascii_lowercase(),
                repo: self.repo.to_ascii_lowercase(),
                number,
            },
            (TargetKind::GitHubMarkdown, _) => CanonicalKey::GitHubMarkdown {
                owner: self.owner.to_ascii_lowercase(),
                repo: self.repo.to_ascii_lowercase(),
                git_ref: self.git_ref.clone(),
                path: self.file_path.clone(),
            },
            (TargetKind::LinearIssue, _) => CanonicalKey::LinearIssue {
                identifier: self.linear_id.to_ascii_uppercase(),
            },
            (TargetKind::MarkdownFile, _) => CanonicalKey::MarkdownFile {
                path: self.file_path.clone(),
            },
            _ => CanonicalKey::Raw(self.raw.clone()),
        }
    }

    /// Canonical string identifier (e.g. `pr:owner/repo#42`, `lin:DEV-123`).
    #[must_use]
    pub fn canonical_id(&self) -> String {
        match self.canonical_key() {
            CanonicalKey::GitHubPr {
                owner,
                repo,
                number,
            } => format!("pr:{owner}/{repo}#{number}"),
            CanonicalKey::GitHubIssue {
                owner,
                repo,
                number,
            } => format!("ghi:{owner}/{repo}#{number}"),
            CanonicalKey::GitHubMarkdown {
                owner,
                repo,
                git_ref,
                path,
            } => format!("ghmd:{owner}/{repo}@{git_ref}:{path}"),
            CanonicalKey::LinearIssue { identifier } => format!("lin:{identifier}"),
            CanonicalKey::MarkdownFile { path } => format!("md:{path}"),
            CanonicalKey::Raw(r) => r,
        }
    }

    /// Whether this target is a supported GitHub/Linear item.
    #[must_use]
    pub fn is_supported(&self) -> bool {
        self.kind != TargetKind::Unknown
    }

    /// Team prefix of a Linear issue target (e.g. `"DEV"` from `"DEV-123"`).
    #[must_use]
    pub fn linear_team_prefix(&self) -> Option<&str> {
        if self.kind != TargetKind::LinearIssue {
            return None;
        }
        let (prefix, rest) = self.linear_id.split_once('-')?;
        if prefix.is_empty() || rest.is_empty() {
            return None;
        }
        Some(prefix)
    }

    /// Parse a CLI argument, extending `Target::parse` with cross-repo GitHub
    /// shorthands (`owner/repo!42`, `owner/repo#42`, `owner/repo/pull/42`) and
    /// repo-relative shorthands (`PR#42`, `pr/42`, `!42`, `#42`, `42`, `issue#42`)
    /// resolved against an optional inferred `(owner, repo)` from the current git directory.
    #[must_use]
    pub fn parse_cli(
        raw: &str,
        default_linear_ws: &str,
        cwd_github_repo: Option<(&str, &str)>,
    ) -> Self {
        let direct = Self::parse(raw, default_linear_ws);
        if direct.is_supported() {
            return direct;
        }
        let trimmed = strip_browser_marker(raw.trim());
        if let Some(cross) = parse_cross_repo_shorthand(trimmed, default_linear_ws) {
            return cross;
        }
        if let Some((owner, repo)) = cwd_github_repo
            && let Some((kind_seg, num)) =
                parse_same_repo_github_shorthand(trimmed, TargetKind::GitHubPr)
        {
            let url = format!("https://github.com/{owner}/{repo}/{kind_seg}/{num}");
            let parsed = Self::parse(&url, default_linear_ws);
            if parsed.is_supported() {
                return parsed;
            }
        }
        direct
    }

    /// Resolve a user-typed jump query relative to `current` target.
    #[must_use]
    pub fn resolve_jump(input: &str, current: &Self) -> Option<Self> {
        Self::resolve_jump_with_repo(input, current, None)
    }

    /// Resolve a user-typed jump query (full URL, `DEV-1234`, bare number `1234`
    /// inheriting the current Linear team or GitHub repo, `#42`, `PR#42`, `issue#42`,
    /// `owner/repo#42`, `owner/repo!42`) relative to `current` and an optional
    /// working-directory GitHub `(owner, repo)`.
    ///
    /// Returns `None` if the input cannot be resolved into a supported target.
    #[must_use]
    pub fn resolve_jump_with_repo(
        input: &str,
        current: &Self,
        cwd_github_repo: Option<(&str, &str)>,
    ) -> Option<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return None;
        }

        // 1. Direct full URL, explicit Linear issue ID (`DEV-1234`), or Markdown file path.
        let direct = Self::parse(trimmed, &current.linear_workspace);
        if direct.is_supported() {
            // When jumping to a relative `.md` path while viewing a local `.md` file,
            // resolve it against the current file's parent directory.
            if direct.kind == TargetKind::MarkdownFile
                && current.kind == TargetKind::MarkdownFile
                && !direct.file_path.starts_with('/')
                && !direct.file_path.starts_with("~/")
                && let Some(dir) = parent_dir_of(&current.file_path)
            {
                let resolved = normalize_join_path(dir, &direct.file_path);
                let mut rebuilt = Self::parse(&resolved, &current.linear_workspace);
                rebuilt.line_hint = direct.line_hint;
                return Some(rebuilt);
            }
            return Some(direct);
        }

        // 2. Cross-repo GitHub shorthands:
        //    - `owner/repo/pull/42` or `owner/repo/issues/42`
        //    - `owner/repo!42` (PR) or `owner/repo#42` (Issue)
        if let Some(target) = parse_cross_repo_shorthand(trimmed, &current.linear_workspace) {
            return Some(target);
        }

        // 3. Context-relative shorthands using `current`.
        match current.kind {
            TargetKind::LinearIssue => {
                let digits = trimmed.strip_prefix('#').unwrap_or(trimmed);
                if parse_positive_number(digits).is_some()
                    && let Some(team) = current.linear_team_prefix()
                {
                    let candidate = format!("{team}-{digits}");
                    let parsed = Self::parse(&candidate, &current.linear_workspace);
                    if parsed.is_supported() {
                        return Some(parsed);
                    }
                }
            }
            TargetKind::GitHubPr | TargetKind::GitHubIssue => {
                if let Some((kind_seg, num)) =
                    parse_same_repo_github_shorthand(trimmed, current.kind)
                {
                    let url = format!(
                        "https://github.com/{}/{}/{kind_seg}/{num}",
                        current.owner, current.repo
                    );
                    let parsed = Self::parse(&url, &current.linear_workspace);
                    if parsed.is_supported() {
                        return Some(parsed);
                    }
                }
            }
            TargetKind::Unknown | TargetKind::GitHubMarkdown | TargetKind::MarkdownFile => {}
        }

        // 4. Explicit `PR#42` / `issue#42` / `!42` using the working directory's GitHub repo
        //    (e.g. jumping from a Linear issue to a PR in the current repo).
        if let Some((owner, repo)) = cwd_github_repo
            && let Some((kind_seg, num)) = parse_explicit_github_shorthand(trimmed)
        {
            let url = format!("https://github.com/{owner}/{repo}/{kind_seg}/{num}");
            let parsed = Self::parse(&url, &current.linear_workspace);
            if parsed.is_supported() {
                return Some(parsed);
            }
        }

        None
    }
}

/// Returns `true` when `raw` looks like a repo-relative GitHub PR/Issue shorthand
/// (e.g. `PR#123`, `pr/123`, `!123`, `#123`, `123`, `issue#123`) that needs a git repo context.
#[must_use]
pub fn is_repo_relative_github_shorthand(raw: &str) -> bool {
    let trimmed = strip_browser_marker(raw.trim());
    parse_same_repo_github_shorthand(trimmed, TargetKind::GitHubPr).is_some()
}

/// Parse a GitHub git remote URL (SSH, HTTPS, or git protocol) into `(owner, repo)`.
///
/// Accepts:
/// - `git@github.com:owner/repo.git`
/// - `ssh://git@github.com/owner/repo.git` (with optional `:port`)
/// - `https://github.com/owner/repo.git` (with optional `user@` / `:port`)
/// - `git://github.com/owner/repo.git`
#[must_use]
pub fn parse_github_remote_url(remote: &str) -> Option<(String, String)> {
    let trimmed = remote.trim();
    if trimmed.is_empty() {
        return None;
    }

    let path = if let Some(scheme_pos) = trimmed.find("://") {
        let scheme = &trimmed[..scheme_pos];
        if !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "https" | "http" | "ssh" | "git"
        ) {
            return None;
        }
        let rest = &trimmed[scheme_pos + 3..];
        let (authority, path_part) = rest.split_once('/')?;
        let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
        let host = strip_valid_port(host_port)?;
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        path_part
    } else if let Some((left, right)) = trimmed.split_once(':') {
        let host = left.rsplit_once('@').map_or(left, |(_, h)| h);
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        right
    } else {
        return None;
    };

    let clean = path.trim_start_matches('/').trim_end_matches('/');
    let clean = clean.strip_suffix(".git").unwrap_or(clean);
    let (owner, repo) = clean.split_once('/')?;
    if repo.contains('/') {
        return None;
    }
    if !is_valid_github_segment(owner) || !is_valid_github_segment(repo) {
        return None;
    }
    Some((owner.to_owned(), repo.to_owned()))
}

fn strip_valid_port(host_port: &str) -> Option<&str> {
    if let Some((host, port)) = host_port.split_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(host)
    } else {
        Some(host_port)
    }
}

fn parse_positive_number(s: &str) -> Option<u64> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = s.parse::<u64>().ok()?;
    (n > 0).then_some(n)
}

fn is_valid_github_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn parse_cross_repo_shorthand(s: &str, default_linear_ws: &str) -> Option<Target> {
    // `owner/repo/pull/42` or `owner/repo/issues/42` (without scheme/host)
    if !s.contains("://") {
        let mut parts = s.split('/');
        if let (Some(owner), Some(repo), Some(kind), Some(num_str), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) && is_valid_github_segment(owner)
            && is_valid_github_segment(repo)
            && (kind == "pull" || kind == "issues")
            && let Some(num) = parse_positive_number(num_str)
        {
            let url = format!("https://github.com/{owner}/{repo}/{kind}/{num}");
            let parsed = Target::parse(&url, default_linear_ws);
            if parsed.is_supported() {
                return Some(parsed);
            }
        }
    }

    // `owner/repo!42` (PR) or `owner/repo#42` (Issue)
    let (repo_part, kind_seg, num_part) = if let Some((l, r)) = s.split_once('!') {
        (l, "pull", r)
    } else if let Some((l, r)) = s.split_once('#') {
        (l, "issues", r)
    } else {
        return None;
    };

    let (owner, repo) = repo_part.split_once('/')?;
    if !is_valid_github_segment(owner) || !is_valid_github_segment(repo) {
        return None;
    }
    let num = parse_positive_number(num_part)?;
    let url = format!("https://github.com/{owner}/{repo}/{kind_seg}/{num}");
    let parsed = Target::parse(&url, default_linear_ws);
    parsed.is_supported().then_some(parsed)
}

fn parse_explicit_github_shorthand(s: &str) -> Option<(&'static str, u64)> {
    let low = s.to_ascii_lowercase();

    // Explicit PR prefixes: `!42`, `pr 42`, `pr #42`, `pr#42`, `pr/42`, `pull/42`
    if let Some(rest) = low
        .strip_prefix('!')
        .or_else(|| low.strip_prefix("pr#"))
        .or_else(|| low.strip_prefix("pr/"))
        .or_else(|| low.strip_prefix("pr "))
        .or_else(|| low.strip_prefix("pull/"))
        .or_else(|| low.strip_prefix("pull "))
    {
        let cleaned = rest.trim();
        let digits = cleaned.strip_prefix('#').unwrap_or(cleaned);
        let num = parse_positive_number(digits)?;
        return Some(("pull", num));
    }

    // Explicit Issue prefixes: `issue 42`, `issue #42`, `issue#42`, `issues/42`, `i#42`
    if let Some(rest) = low
        .strip_prefix("issue#")
        .or_else(|| low.strip_prefix("issue/"))
        .or_else(|| low.strip_prefix("issue "))
        .or_else(|| low.strip_prefix("issues/"))
        .or_else(|| low.strip_prefix("issues "))
        .or_else(|| low.strip_prefix("i#"))
    {
        let cleaned = rest.trim();
        let digits = cleaned.strip_prefix('#').unwrap_or(cleaned);
        let num = parse_positive_number(digits)?;
        return Some(("issues", num));
    }

    None
}

fn parse_same_repo_github_shorthand(
    s: &str,
    current_kind: TargetKind,
) -> Option<(&'static str, u64)> {
    if let Some(explicit) = parse_explicit_github_shorthand(s) {
        return Some(explicit);
    }

    // Bare number or `#42` inherits current kind (PR -> PR, Issue -> Issue)
    let low = s.to_ascii_lowercase();
    let digits = low.strip_prefix('#').unwrap_or(&low);
    let num = parse_positive_number(digits)?;
    let kind_seg = if current_kind == TargetKind::GitHubPr {
        "pull"
    } else {
        "issues"
    };
    Some((kind_seg, num))
}

/// Strip optional `#sukima-browser` or legacy `#rex-chrome` suffix used by remote URL dispatch.
#[must_use]
pub fn strip_browser_marker(url: &str) -> &str {
    url.strip_suffix("#sukima-browser")
        .or_else(|| url.strip_suffix("#rex-chrome"))
        .unwrap_or(url)
}

/// Returns `true` when `gh pr view` stderr indicates the requested number is not a Pull Request
/// (so callers can fall back to `gh issue view` in GitHub's shared numbering space).
#[must_use]
pub fn is_github_pr_not_found_error(stderr: &str) -> bool {
    stderr
        .to_ascii_lowercase()
        .contains("could not resolve to a pullrequest")
}

/// Compute canonical key for browser tab deduplication; returns `None` for non-tracked URLs.
#[must_use]
pub fn canonical_browser_key(url: &str) -> Option<CanonicalKey> {
    let clean = strip_browser_marker(url.trim());
    if !clean.starts_with("http://") && !clean.starts_with("https://") {
        return None;
    }
    let t = Target::parse(clean, "");
    if t.is_supported() {
        Some(t.canonical_key())
    } else {
        None
    }
}

/// Byte-level HTTPS host extractor (called directly by `extract_https_host`).
///
/// Rejects non-`https://` schemes, userinfo (`@`), backslashes (`\`), IPv6 brackets,
/// whitespace/control characters, empty or non-numeric ports, and leading/trailing/double dots.
#[must_use]
pub fn extract_https_host_bytes(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 9 || !bytes[..8].eq_ignore_ascii_case(b"https://") {
        return None;
    }
    let rest = &bytes[8..];
    let mut i = 0usize;
    let mut colon_pos: Option<usize> = None;
    let mut prev_dot = false;
    while i < rest.len() {
        let b = rest[i];
        if b == b'/' || b == b'?' || b == b'#' {
            break;
        }
        if colon_pos.is_some() {
            if !b.is_ascii_digit() {
                return None;
            }
        } else if b == b':' {
            colon_pos = Some(i);
        } else {
            if !(b.is_ascii_alphanumeric() || b == b'-' || b == b'.') {
                return None;
            }
            if b == b'.' {
                if i == 0 || prev_dot {
                    return None;
                }
                prev_dot = true;
            } else {
                prev_dot = false;
            }
        }
        i += 1;
    }
    let host_end = match colon_pos {
        Some(cp) => {
            if cp + 1 >= i {
                return None;
            }
            cp
        }
        None => i,
    };
    if host_end == 0 || rest[host_end - 1] == b'.' {
        return None;
    }
    Some(&rest[..host_end])
}

/// Strict HTTPS host extractor used for credential-attachment security checks.
///
/// Rejects non-`https://` schemes, userinfo (`@`), backslashes (`\`), whitespace,
/// control characters, IPv6 brackets, empty hosts, and invalid ports.
#[must_use]
pub fn extract_https_host(url: &str) -> Option<&str> {
    let hb = extract_https_host_bytes(url.as_bytes())?;
    core::str::from_utf8(hb).ok()
}

/// Byte-level Linear token host policy (called directly by `should_attach_linear_token`).
#[must_use]
pub fn should_attach_linear_token_bytes(url: &[u8]) -> bool {
    let Some(host) = extract_https_host_bytes(url) else {
        return false;
    };
    if host.eq_ignore_ascii_case(b"linear.app") {
        return true;
    }
    host.last_chunk::<11>()
        .is_some_and(|tail| tail.eq_ignore_ascii_case(b".linear.app"))
}

/// Security policy: returns `true` ONLY when `url` is an `https://` URL whose
/// exact authority host is `linear.app` or a proper subdomain `*.linear.app`.
///
/// Prevents leaking the user's Linear API token to third-party hosts via
/// substring tricks (`https://evil.com/?linear.app`), suffix tricks
/// (`https://evillinear.app`), userinfo tricks (`https://linear.app@evil.com`),
/// or plaintext `http://`.
#[must_use]
pub fn should_attach_linear_token(url: &str) -> bool {
    should_attach_linear_token_bytes(url.as_bytes())
}

/// Item emitted by `sukima extract` (suitable for Rex `rex.ui.pick`, fzf, or scripts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedLink {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub icon: String,
    pub detail: String,
    pub kind: TargetKind,
}

/// Scan terminal output bottom-to-top (newest first) and extract deduplicated
/// GitHub PRs, GitHub Issues, Linear URLs, and bare Linear IDs.
#[must_use]
pub fn extract_targets(text: &str, ignored_prefixes: &BTreeSet<String>) -> Vec<ExtractedLink> {
    extract_targets_with_cwd(text, ignored_prefixes, None)
}

/// Extract GitHub PRs, GitHub Issues, GitHub Markdown blobs, Linear issues, and
/// Markdown file paths/links (newest-first, deduplicated). When `cwd` is provided,
/// relative `.md` paths found on screen are resolved against `cwd`.
#[must_use]
pub fn extract_targets_with_cwd(
    text: &str,
    ignored_prefixes: &BTreeSet<String>,
    cwd: Option<&str>,
) -> Vec<ExtractedLink> {
    let mut items = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut seen_linear: HashSet<String> = HashSet::new();

    let mut add = |key: String, link: ExtractedLink| {
        if seen_keys.insert(key) {
            items.push(link);
        }
    };

    for line in text.lines().rev() {
        // 1. Scan http(s) URLs on the line.
        for url in scan_urls(line) {
            if let Some((owner, repo, num)) = parse_github_url(url, "pull") {
                let canon = format!("https://github.com/{owner}/{repo}/pull/{num}");
                let key = format!(
                    "pr:{}/{}#{num}",
                    owner.to_ascii_lowercase(),
                    repo.to_ascii_lowercase()
                );
                add(
                    key,
                    ExtractedLink {
                        id: canon.clone(),
                        title: format!("PR #{num} · {owner}/{repo}"),
                        subtitle: canon,
                        icon: "branch".to_owned(),
                        detail: "GitHub PR".to_owned(),
                        kind: TargetKind::GitHubPr,
                    },
                );
            } else if let Some((owner, repo, num)) = parse_github_url(url, "issues") {
                let canon = format!("https://github.com/{owner}/{repo}/issues/{num}");
                let key = format!(
                    "ghi:{}/{}#{num}",
                    owner.to_ascii_lowercase(),
                    repo.to_ascii_lowercase()
                );
                add(
                    key,
                    ExtractedLink {
                        id: canon.clone(),
                        title: format!("Issue #{num} · {owner}/{repo}"),
                        subtitle: canon,
                        icon: "document".to_owned(),
                        detail: "GitHub Issue".to_owned(),
                        kind: TargetKind::GitHubIssue,
                    },
                );
            } else if let Some((owner, repo, git_ref, path, _line_hint)) =
                parse_github_markdown_url(url)
            {
                let canon = format!("https://github.com/{owner}/{repo}/blob/{git_ref}/{path}");
                let fname = path.rsplit('/').next().unwrap_or(&path);
                let key = format!(
                    "ghmd:{}/{}@{git_ref}:{path}",
                    owner.to_ascii_lowercase(),
                    repo.to_ascii_lowercase()
                );
                add(
                    key,
                    ExtractedLink {
                        id: canon.clone(),
                        title: format!("{fname} · {owner}/{repo}"),
                        subtitle: path,
                        icon: "document".to_owned(),
                        detail: "GitHub MD".to_owned(),
                        kind: TargetKind::GitHubMarkdown,
                    },
                );
            } else if let Some((_ws, lid)) = parse_linear_url(url) {
                let up = lid.to_ascii_uppercase();
                seen_linear.insert(up.clone());
                add(
                    format!("lin:{up}"),
                    ExtractedLink {
                        id: url.to_owned(),
                        title: format!("Linear {up}"),
                        subtitle: url.to_owned(),
                        icon: "tag".to_owned(),
                        detail: "Linear".to_owned(),
                        kind: TargetKind::LinearIssue,
                    },
                );
            }
        }

        // 2. Scan `file://.../*.md` URLs and `.md` file paths when `cwd` is supplied
        //    (or absolute / `file://` `.md` links even without `cwd`).
        for raw_md in scan_markdown_file_tokens(line) {
            if let Some((path, line_hint)) = parse_markdown_file_target(raw_md) {
                let resolved = if path.starts_with('/') || path.starts_with("~/") {
                    path
                } else if let Some(base) = cwd.filter(|c| !c.is_empty()) {
                    normalize_join_path(base, &path)
                } else {
                    continue;
                };
                let fname = resolved.rsplit('/').next().unwrap_or(&resolved);
                let id = match line_hint {
                    Some(ln) => format!("{resolved}#L{ln}"),
                    None => resolved.clone(),
                };
                add(
                    format!("md:{resolved}"),
                    ExtractedLink {
                        id,
                        title: fname.to_owned(),
                        subtitle: resolved,
                        icon: "document".to_owned(),
                        detail: "Markdown".to_owned(),
                        kind: TargetKind::MarkdownFile,
                    },
                );
            }
        }

        // 3. Scan bare Linear IDs (e.g. `DEV-123`) not already captured as a Linear URL.
        for (prefix, num) in scan_bare_linear_ids(line) {
            if ignored_prefixes.contains(prefix) {
                continue;
            }
            let up = format!("{prefix}-{num}");
            if seen_linear.insert(up.clone()) {
                add(
                    format!("lin:{up}"),
                    ExtractedLink {
                        id: up.clone(),
                        title: format!("Linear {up}"),
                        subtitle: "Issue ID detected on screen".to_owned(),
                        icon: "tag".to_owned(),
                        detail: "Linear".to_owned(),
                        kind: TargetKind::LinearIssue,
                    },
                );
            }
        }
    }

    items
}

/// Return the parent directory of a slash-separated path (pure, no OS IO).
#[must_use]
pub fn parent_dir_of(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches('/');
    let (parent, _) = trimmed.rsplit_once('/')?;
    if parent.is_empty() {
        Some("/")
    } else {
        Some(parent)
    }
}

/// Join `base` directory and `rel` path purely, collapsing `.` and `..` segments.
#[must_use]
pub fn normalize_join_path(base: &str, rel: &str) -> String {
    let raw = if rel.starts_with('/') || base.is_empty() {
        rel.to_owned()
    } else {
        format!("{}/{}", base.trim_end_matches('/'), rel)
    };
    let abs = raw.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = parts.last()
                && last != ".."
            {
                parts.pop();
                continue;
            }
            if !abs {
                parts.push("..");
            }
        } else {
            parts.push(seg);
        }
    }
    if abs {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

fn is_markdown_ext(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    low.ends_with(".md") || low.ends_with(".markdown")
}

fn parse_line_fragment(frag: &str) -> Option<usize> {
    let s = frag.trim_start_matches('#');
    let rest = s
        .strip_prefix('L')
        .or_else(|| s.strip_prefix('l'))
        .unwrap_or(s);
    let num_part = rest.split('-').next().unwrap_or("");
    parse_positive_number(num_part).and_then(|n| usize::try_from(n).ok())
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parse `https://github.com/<owner>/<repo>/blob/<ref>/<path>.md[#L10]`.
fn parse_github_markdown_url(url: &str) -> Option<(&str, &str, &str, String, Option<usize>)> {
    let rest = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("http://github.com/"))?;
    let (no_frag, frag) = match rest.split_once('#') {
        Some((l, r)) => (l, Some(r)),
        None => (rest, None),
    };
    let no_query = no_frag.split_once('?').map_or(no_frag, |(l, _)| l);
    let mut parts = no_query.splitn(5, '/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    let blob = parts.next()?;
    let git_ref = parts.next()?;
    let path_raw = parts.next()?;
    if blob != "blob"
        || !is_valid_github_segment(owner)
        || !is_valid_github_segment(repo)
        || git_ref.is_empty()
        || path_raw.is_empty()
    {
        return None;
    }
    let decoded_path = percent_decode(path_raw);
    if !is_markdown_ext(&decoded_path) {
        return None;
    }
    let line_hint = frag.and_then(parse_line_fragment);
    Some((owner, repo, git_ref, decoded_path, line_hint))
}

/// Parse a local `.md` / `.markdown` file path or `file:///.../*.md` URL (with optional `#L10` or `:10`).
fn parse_markdown_file_target(raw: &str) -> Option<(String, Option<usize>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(after_file) = trimmed
        .strip_prefix("file://")
        .or_else(|| trimmed.strip_prefix("FILE://"))
    {
        let (no_frag, frag) = match after_file.split_once('#') {
            Some((l, r)) => (l, Some(r)),
            None => (after_file, None),
        };
        let no_query = no_frag.split_once('?').map_or(no_frag, |(l, _)| l);
        // Strip optional `localhost` or hostname before the leading `/`.
        let path_part = if no_query.starts_with('/') {
            no_query
        } else {
            let slash = no_query.find('/')?;
            &no_query[slash..]
        };
        let decoded = percent_decode(path_part);
        if !is_markdown_ext(&decoded) {
            return None;
        }
        return Some((decoded, frag.and_then(parse_line_fragment)));
    }

    // Do not hijack arbitrary URL schemes (`https://example.com/a.md`, `ssh://...`, etc.).
    if trimmed.contains("://") {
        return None;
    }

    let (base, line_hint) = if let Some((l, r)) = trimmed.split_once('#') {
        (l, parse_line_fragment(r))
    } else if let Some((l, r)) = trimmed.rsplit_once(':')
        && let Some(ln) = parse_positive_number(r).and_then(|n| usize::try_from(n).ok())
    {
        (l, Some(ln))
    } else {
        (trimmed, None)
    };

    if base.is_empty() || base.contains(char::is_whitespace) || !is_markdown_ext(base) {
        return None;
    }
    Some((base.to_owned(), line_hint))
}

fn scan_markdown_file_tokens(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for raw in line.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '<' | '>' | '"' | '\'' | '(' | ')' | '[' | ']' | '`' | ',' | ';'
            )
    }) {
        let tok = raw.trim_end_matches(['.', ':', '!', '?']);
        if tok.is_empty() || tok.starts_with("http://") || tok.starts_with("https://") {
            continue;
        }
        if tok.contains(".md") || tok.contains(".markdown") || tok.contains(".MD") {
            out.push(tok);
        }
    }
    out
}

/// Extract bare Linear IDs embedded inside a git branch name (e.g. `feat/dev-123-fix`).
#[must_use]
pub fn extract_branch_linear_ids(branch: &str, ignored_prefixes: &BTreeSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for segment in branch.split(['/', '_']) {
        let parts: Vec<&str> = segment.split('-').collect();
        for pair in parts.windows(2) {
            let prefix = pair[0];
            let num = pair[1];
            if (2..=8).contains(&prefix.len())
                && prefix.bytes().all(|b| b.is_ascii_alphabetic())
                && (1..=6).contains(&num.len())
                && num.bytes().all(|b| b.is_ascii_digit())
                && num.parse::<u64>().is_ok_and(|n| n >= 1)
            {
                let up_prefix = prefix.to_ascii_uppercase();
                if !ignored_prefixes.contains(&up_prefix) {
                    let lid = format!("{up_prefix}-{num}");
                    if seen.insert(lid.clone()) {
                        out.push(lid);
                    }
                }
            }
        }
    }
    out
}

/// Scan `http://` and `https://` URLs inside arbitrary text.
#[must_use]
pub fn scan_urls(line: &str) -> Vec<&str> {
    let mut urls = Vec::new();
    let mut idx = 0;
    while idx < line.len() {
        let rest = &line[idx..];
        let pos_https = rest.find("https://");
        let pos_http = rest.find("http://");
        let next = match (pos_https, pos_http) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let start = idx + next;
        let tail = &line[start..];
        let mut end = tail.len();
        for (i, ch) in tail.char_indices() {
            if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'' | ')' | ']' | '`') {
                end = i;
                break;
            }
        }
        let raw = tail[..end].trim_end_matches(['.', ',', ';', ':']);
        if raw.len() > 8 {
            urls.push(raw);
        }
        idx = start + end.max(1);
    }
    urls
}

/// Scan uppercase bare Linear IDs (`[A-Z]{2,6}-[0-9]{1,6}`) bounded by non-word/non-hyphen chars.
#[must_use]
pub fn scan_bare_linear_ids(line: &str) -> Vec<(&str, &str)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;

    while i < len {
        if bytes[i].is_ascii_uppercase() {
            let start = i;
            while i < len && bytes[i].is_ascii_uppercase() {
                i += 1;
            }
            let prefix_len = i - start;
            if (2..=6).contains(&prefix_len) && i < len && bytes[i] == b'-' {
                let num_start = i + 1;
                let mut j = num_start;
                while j < len && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let num_len = j - num_start;
                let left_ok = start == 0 || !is_id_neighbor(bytes[start - 1]);
                let right_ok = j == len || !is_id_neighbor(bytes[j]);
                if left_ok && right_ok && (1..=6).contains(&num_len) {
                    let num_str = &line[num_start..j];
                    if num_str.parse::<u64>().is_ok_and(|n| n >= 1) {
                        out.push((&line[start..start + prefix_len], num_str));
                    }
                    i = j;
                    continue;
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

fn is_id_neighbor(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'/' || b == b'_'
}

fn strip_http_scheme(url: &str) -> Option<&str> {
    if url.len() >= 8 && url.as_bytes()[..8].eq_ignore_ascii_case(b"https://") {
        Some(&url[8..])
    } else if url.len() >= 7 && url.as_bytes()[..7].eq_ignore_ascii_case(b"http://") {
        Some(&url[7..])
    } else {
        None
    }
}

fn parse_github_url<'a>(url: &'a str, segment: &str) -> Option<(&'a str, &'a str, u64)> {
    let rest = strip_http_scheme(url)?;
    let rest = if rest.len() >= 11 && rest.as_bytes()[..11].eq_ignore_ascii_case(b"github.com/") {
        &rest[11..]
    } else {
        return None;
    };
    let path = rest.split(['?', '#']).next()?;
    let mut parts = path.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    let kind = parts.next()?;
    let num_str = parts.next()?;
    if !is_gh_slug(owner) || !is_gh_slug(repo) || !kind.eq_ignore_ascii_case(segment) {
        return None;
    }
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num = num_str.parse::<u64>().ok()?;
    if num == 0 {
        return None;
    }
    Some((owner, repo, num))
}

fn is_gh_slug(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Extract Linear workspace slug from a Linear issue URL if present.
#[must_use]
pub fn parse_target_ws_hint(url: &str) -> Option<String> {
    parse_linear_url(url).map(|(ws, _)| ws.to_owned())
}

fn parse_linear_url(url: &str) -> Option<(&str, &str)> {
    let rest = strip_http_scheme(url)?;
    let rest = if rest.len() >= 11 && rest.as_bytes()[..11].eq_ignore_ascii_case(b"linear.app/") {
        &rest[11..]
    } else {
        return None;
    };
    let path = rest.split(['?', '#']).next()?;
    let mut parts = path.split('/');
    let ws = parts.next()?;
    let issue_kw = parts.next()?;
    let id = parts.next()?;
    if !is_gh_slug(ws) || !issue_kw.eq_ignore_ascii_case("issue") || !is_linear_id(id) {
        return None;
    }
    Some((ws, id))
}

/// Returns true for valid Linear issue identifiers such as `DEV-123` or `ENG1-42`.
#[must_use]
pub fn is_linear_id(s: &str) -> bool {
    let Some((prefix, num)) = s.split_once('-') else {
        return false;
    };
    if prefix.is_empty()
        || prefix.len() > 12
        || !prefix.as_bytes()[0].is_ascii_alphabetic()
        || !prefix.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return false;
    }
    !num.is_empty()
        && num.len() <= 8
        && num.bytes().all(|b| b.is_ascii_digit())
        && num.parse::<u64>().is_ok_and(|n| n >= 1)
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Exhaustively verify that `should_attach_linear_token` rejects every hostile
    /// URL pattern (non-HTTPS, userinfo `@`, query/path spoofing, lookalike suffix,
    /// backslash normalization trick, bad port) and accepts trusted `linear.app` URLs.
    #[kani::proof]
    #[kani::unwind(36)]
    fn linear_token_never_attaches_to_untrusted_host() {
        assert!(!should_attach_linear_token_bytes(b"http://linear.app/a"));
        assert!(!should_attach_linear_token_bytes(
            b"http://uploads.linear.app/x"
        ));
        assert!(!should_attach_linear_token_bytes(
            b"https://evil.com/?linear.app"
        ));
        assert!(!should_attach_linear_token_bytes(
            b"https://evil.com/linear.app/x"
        ));
        assert!(!should_attach_linear_token_bytes(
            b"https://linear.app@evil.com/x"
        ));
        assert!(!should_attach_linear_token_bytes(
            b"https://evillinear.app/x"
        ));
        assert!(!should_attach_linear_token_bytes(
            b"https://linear.app.evil.com/x"
        ));
        assert!(!should_attach_linear_token_bytes(b"https://.linear.app/x"));
        assert!(!should_attach_linear_token_bytes(
            b"https://linear.app\\@evil.com"
        ));
        assert!(!should_attach_linear_token_bytes(
            b"https://uploads.linear.app:bad/x"
        ));
        assert!(should_attach_linear_token_bytes(
            b"https://linear.app:443/x"
        ));
        assert!(should_attach_linear_token_bytes(
            b"https://uploads.linear.app/x"
        ));
    }

    /// Symbolic proof over small-alphabet byte strings prefixed with `https://`
    /// covering every parser branch (`.`, `@`, `\`, `/`, `:`, `?`, `#`, letters, digits):
    /// whenever `should_attach_linear_token_bytes` returns true, the parsed authority host
    /// contains no `@` or `\`, and equals `linear.app` or ends with `.linear.app` preceded
    /// by a non-dot label character.
    #[kani::proof]
    #[kani::unwind(24)]
    fn linear_token_symbolic_host_property() {
        const ALPHABET: &[u8] = b"a.@\\/?:#0";
        let p0: usize = kani::any();
        let p1: usize = kani::any();
        let s0: usize = kani::any();
        let s1: usize = kani::any();
        kani::assume(p0 < ALPHABET.len() && p1 < ALPHABET.len());
        kani::assume(s0 < ALPHABET.len() && s1 < ALPHABET.len());

        let mut buf = [0u8; 22];
        buf[..8].copy_from_slice(b"https://");
        buf[8] = ALPHABET[p0];
        buf[9] = ALPHABET[p1];
        buf[10..20].copy_from_slice(b"linear.app");
        buf[20] = ALPHABET[s0];
        buf[21] = ALPHABET[s1];

        if should_attach_linear_token_bytes(&buf) {
            let hb = extract_https_host_bytes(&buf).expect("allowed URL has valid host");
            assert!(
                hb.eq_ignore_ascii_case(b"linear.app")
                    || (hb.len() > 11
                        && hb[hb.len() - 11..].eq_ignore_ascii_case(b".linear.app")
                        && hb[hb.len() - 12] != b'.')
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn parses_all_target_kinds() {
        let pr = Target::parse("https://github.com/acme/repo/pull/42/files#diff", "");
        assert_eq!(pr.kind, TargetKind::GitHubPr);
        assert_eq!(pr.url, "https://github.com/acme/repo/pull/42");
        assert_eq!(pr.canonical_id(), "pr:acme/repo#42");

        let issue = Target::parse("https://github.com/Acme/Repo/issues/7#rex-chrome", "");
        assert_eq!(issue.kind, TargetKind::GitHubIssue);
        assert_eq!(issue.canonical_id(), "ghi:acme/repo#7");

        let lin_url = Target::parse("https://linear.app/acme/issue/DEV-123/some-slug", "");
        assert_eq!(lin_url.kind, TargetKind::LinearIssue);
        assert_eq!(lin_url.linear_workspace, "acme");
        assert_eq!(lin_url.linear_id, "DEV-123");
        assert_eq!(lin_url.canonical_id(), "lin:DEV-123");

        let bare = Target::parse("dev-99", "acme");
        assert_eq!(bare.kind, TargetKind::LinearIssue);
        assert_eq!(bare.linear_id, "DEV-99");
        assert_eq!(bare.url, "https://linear.app/acme/issue/DEV-99");
    }

    #[test]
    fn browser_key_deduplicates_variants() {
        let a = canonical_browser_key("https://github.com/Acme/App/pull/10/files");
        let b = canonical_browser_key("https://github.com/acme/app/pull/10#sukima-browser");
        let c = canonical_browser_key("http://github.com/acme/app/pull/10");
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert!(a.is_some());
        assert_eq!(canonical_browser_key("https://example.com/pull/10"), None);
        assert_eq!(canonical_browser_key("DEV-10"), None);
    }

    #[test]
    fn linear_token_policy_blocks_host_spoofing() {
        assert_eq!(extract_https_host("https://a"), Some("a"));
        assert_eq!(extract_https_host("https://"), None);
        assert_eq!(extract_https_host("short"), None);
        assert_eq!(
            extract_https_host("https://linear.app?q=1"),
            Some("linear.app")
        );
        assert_eq!(
            extract_https_host("https://linear.app#top"),
            Some("linear.app")
        );
        assert_eq!(extract_https_host("https://linear.app:/x"), None);

        assert!(should_attach_linear_token(
            "https://uploads.linear.app/abc/img.png"
        ));
        assert!(should_attach_linear_token(
            "https://my-assets.linear.app/img.png"
        ));
        assert!(should_attach_linear_token("https://LINEAR.APP/graphql"));
        assert!(should_attach_linear_token("https://linear.app#frag"));
        assert!(should_attach_linear_token("https://linear.app?a=1"));
        assert!(should_attach_linear_token(
            "https://assets.uploads.linear.app:443/x.png"
        ));

        assert!(!should_attach_linear_token(
            "http://uploads.linear.app/abc/img.png"
        ));
        assert!(!should_attach_linear_token(
            "https://evil.com/?uploads.linear.app"
        ));
        assert!(!should_attach_linear_token(
            "https://evil.com/linear.app/img.png"
        ));
        assert!(!should_attach_linear_token(
            "https://linear.app@evil.com/img.png"
        ));
        assert!(!should_attach_linear_token(
            "https://evillinear.app/img.png"
        ));
        assert!(!should_attach_linear_token(
            "https://linear.app.evil.com/img.png"
        ));
        assert!(!should_attach_linear_token("https://.linear.app/img.png"));
        assert!(!should_attach_linear_token("https://a..linear.app/img.png"));
        assert!(!should_attach_linear_token("https://linear.app:/x.png"));
        assert!(!should_attach_linear_token("https://linear.app\\@evil.com"));
    }

    #[test]
    fn extracts_links_newest_first_and_filters_noise() {
        let ignored = Config::default().ignored_prefixes();
        let screen = "\
First: https://github.com/acme/repo/pull/1
Noise: UTF-8 SHA-256 HTTP-2 CVE-2026
Linear: https://linear.app/acme/issue/DEV-10/title
Duplicate bare: DEV-10 and new ENG-42
Latest: https://github.com/acme/repo/issues/99
";
        let links = extract_targets(screen, &ignored);
        let ids: Vec<&str> = links.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "https://github.com/acme/repo/issues/99",
                "DEV-10",
                "ENG-42",
                "https://github.com/acme/repo/pull/1",
            ]
        );
        // Note: on line 4 DEV-10 was bare before line 3's URL when scanning bottom-to-top;
        // deduplication ensures DEV-10 appears once.
    }

    #[test]
    fn extracts_linear_ids_from_branch_names() {
        let ignored = Config::default().ignored_prefixes();
        assert_eq!(
            extract_branch_linear_ids("feat/dev-108-fix-utf-8", &ignored),
            vec!["DEV-108"]
        );
    }

    #[test]
    fn resolves_jump_targets_from_linear_context() {
        let cur = Target::parse("https://linear.app/acme/issue/DEV-100/slug", "");
        assert_eq!(cur.linear_team_prefix(), Some("DEV"));

        // Explicit Linear ID (case-insensitive, inherits workspace)
        let t1 = Target::resolve_jump("  eng-42 ", &cur).unwrap();
        assert_eq!(t1.kind, TargetKind::LinearIssue);
        assert_eq!(t1.linear_id, "ENG-42");
        assert_eq!(t1.linear_workspace, "acme");
        assert_eq!(t1.url, "https://linear.app/acme/issue/ENG-42");

        // Bare digits inherit current Linear team prefix
        let t2 = Target::resolve_jump("5678", &cur).unwrap();
        assert_eq!(t2.linear_id, "DEV-5678");
        assert_eq!(t2.url, "https://linear.app/acme/issue/DEV-5678");

        let t3 = Target::resolve_jump("#99", &cur).unwrap();
        assert_eq!(t3.linear_id, "DEV-99");

        // Cross-repo GitHub shorthands & full URLs work from Linear too
        let t4 = Target::resolve_jump("octo/repo!12", &cur).unwrap();
        assert_eq!(t4.canonical_id(), "pr:octo/repo#12");

        let t5 = Target::resolve_jump("octo/repo#12", &cur).unwrap();
        assert_eq!(t5.canonical_id(), "ghi:octo/repo#12");

        let t6 = Target::resolve_jump("octo/repo/pull/77", &cur).unwrap();
        assert_eq!(t6.canonical_id(), "pr:octo/repo#77");

        let t7 = Target::resolve_jump("octo/repo/issues/88", &cur).unwrap();
        assert_eq!(t7.canonical_id(), "ghi:octo/repo#88");

        // Zero, invalid segments, and malformed targets rejected
        assert_eq!(parse_positive_number("0"), None);
        assert_eq!(Target::resolve_jump("0", &cur), None);
        assert_eq!(Target::resolve_jump("", &cur), None);
        assert_eq!(Target::resolve_jump("not-a-target", &cur), None);
        assert_eq!(Target::resolve_jump("bad?owner/repo#5", &cur), None);
        assert_eq!(Target::resolve_jump("owner/bad?repo#5", &cur), None);
        assert_eq!(Target::resolve_jump("bad@owner/repo#5", &cur), None);
        assert_eq!(Target::resolve_jump("owner/bad@repo#5", &cur), None);
        assert_eq!(Target::resolve_jump("/repo#5", &cur), None);
        assert_eq!(Target::resolve_jump("owner/#5", &cur), None);
        assert!(!is_valid_github_segment(""));
        assert!(!is_valid_github_segment("bad?seg"));

        // Malformed linear_id edge cases for linear_team_prefix
        let mut bad_prefix = cur.clone();
        bad_prefix.linear_id = "-123".to_owned();
        assert_eq!(bad_prefix.linear_team_prefix(), None);
        bad_prefix.linear_id = "DEV-".to_owned();
        assert_eq!(bad_prefix.linear_team_prefix(), None);
    }

    #[test]
    fn resolves_jump_targets_from_github_context() {
        let cur_pr = Target::parse("https://github.com/acme/api/pull/10", "acme");
        assert_eq!(cur_pr.linear_team_prefix(), None);

        // `#42` and `42` inherit PR kind when viewing a PR
        assert_eq!(
            Target::resolve_jump("#42", &cur_pr).unwrap().canonical_id(),
            "pr:acme/api#42"
        );
        assert_eq!(
            Target::resolve_jump("42", &cur_pr).unwrap().canonical_id(),
            "pr:acme/api#42"
        );
        // Explicit switch to Issue from PR
        assert_eq!(
            Target::resolve_jump("issue#42", &cur_pr)
                .unwrap()
                .canonical_id(),
            "ghi:acme/api#42"
        );
        assert_eq!(
            Target::resolve_jump("issue #42", &cur_pr)
                .unwrap()
                .canonical_id(),
            "ghi:acme/api#42"
        );
        assert_eq!(
            Target::resolve_jump("i#42", &cur_pr)
                .unwrap()
                .canonical_id(),
            "ghi:acme/api#42"
        );
        // Jump from GitHub PR directly to a Linear issue
        let lin = Target::resolve_jump("DEV-999", &cur_pr).unwrap();
        assert_eq!(lin.canonical_id(), "lin:DEV-999");
        assert_eq!(lin.linear_workspace, "acme");

        // From a GitHub Issue, `#42` stays Issue, `pr#42` / `!42` switches to PR
        let cur_issue = Target::parse("https://github.com/acme/api/issues/5", "acme");
        assert_eq!(
            Target::resolve_jump("#42", &cur_issue)
                .unwrap()
                .canonical_id(),
            "ghi:acme/api#42"
        );
        assert_eq!(
            Target::resolve_jump("pr#42", &cur_issue)
                .unwrap()
                .canonical_id(),
            "pr:acme/api#42"
        );
        assert_eq!(
            Target::resolve_jump("pr #42", &cur_issue)
                .unwrap()
                .canonical_id(),
            "pr:acme/api#42"
        );
        assert_eq!(
            Target::resolve_jump("!42", &cur_issue)
                .unwrap()
                .canonical_id(),
            "pr:acme/api#42"
        );
        assert_eq!(Target::resolve_jump("pr#0", &cur_issue), None);
        assert_eq!(
            Target::resolve_jump("owner/repo/unknown/5", &cur_issue),
            None
        );
        assert_eq!(Target::resolve_jump("bad/owner/repo#5", &cur_issue), None);
    }

    #[test]
    fn parses_github_remote_urls_and_cli_pr_shorthands() {
        assert_eq!(
            parse_github_remote_url("git@github.com:hongqn/sukima.git"),
            Some(("hongqn".into(), "sukima".into()))
        );
        assert_eq!(
            parse_github_remote_url("git@github.com:hongqn/sukima"),
            Some(("hongqn".into(), "sukima".into()))
        );
        assert_eq!(
            parse_github_remote_url("ssh://git@github.com/acme/api.git"),
            Some(("acme".into(), "api".into()))
        );
        assert_eq!(
            parse_github_remote_url("ssh://git@github.com:22/acme/api.git"),
            Some(("acme".into(), "api".into()))
        );
        assert_eq!(
            parse_github_remote_url("https://github.com/acme/api.git"),
            Some(("acme".into(), "api".into()))
        );
        assert_eq!(
            parse_github_remote_url("https://token@github.com/acme/api/"),
            Some(("acme".into(), "api".into()))
        );
        assert_eq!(
            parse_github_remote_url("git://github.com/acme/api.git"),
            Some(("acme".into(), "api".into()))
        );

        // Reject non-GitHub hosts, bad ports, traversal, extra path segments
        assert_eq!(parse_github_remote_url("git@gitlab.com:acme/api.git"), None);
        assert_eq!(
            parse_github_remote_url("https://evilgithub.com/acme/api.git"),
            None
        );
        assert_eq!(
            parse_github_remote_url("https://github.com.evil.com/acme/api.git"),
            None
        );
        assert_eq!(
            parse_github_remote_url("https://github.com:bad/acme/api.git"),
            None
        );
        assert_eq!(
            parse_github_remote_url("https://github.com/acme/api/extra"),
            None
        );
        assert_eq!(
            parse_github_remote_url("https://github.com/../api.git"),
            None
        );
        assert_eq!(
            parse_github_remote_url("ftp://github.com/acme/api.git"),
            None
        );

        // CLI shorthand resolution with inferred cwd repo
        let cwd = Some(("acme", "api"));
        for input in [
            "PR#123", "pr#123", "pr/123", "pull/123", "!123", "#123", "123",
        ] {
            assert!(is_repo_relative_github_shorthand(input));
            let t = Target::parse_cli(input, "ws", cwd);
            assert_eq!(t.kind, TargetKind::GitHubPr);
            assert_eq!(t.url, "https://github.com/acme/api/pull/123");
            assert_eq!(t.canonical_id(), "pr:acme/api#123");
        }
        for input in ["issue#77", "ISSUE#77", "i#77", "issues/77"] {
            assert!(is_repo_relative_github_shorthand(input));
            let t = Target::parse_cli(input, "ws", cwd);
            assert_eq!(t.kind, TargetKind::GitHubIssue);
            assert_eq!(t.url, "https://github.com/acme/api/issues/77");
        }
        // Cross-repo and Linear IDs work without a cwd repo
        assert!(!is_repo_relative_github_shorthand("DEV-123"));
        assert!(!is_repo_relative_github_shorthand("other/repo!9"));
        assert_eq!(
            Target::parse_cli("other/repo!9", "", None).canonical_id(),
            "pr:other/repo#9"
        );
        assert_eq!(
            Target::parse_cli("DEV-123", "ws", None).canonical_id(),
            "lin:DEV-123"
        );
        // Without cwd repo, PR#123 stays Unknown
        assert!(!Target::parse_cli("PR#123", "", None).is_supported());

        // From a Linear issue, explicit PR#42 jumps using cwd repo while bare 42 stays Linear
        let lin = Target::parse("https://linear.app/acme/issue/DEV-10", "");
        assert_eq!(
            Target::resolve_jump_with_repo("42", &lin, cwd)
                .unwrap()
                .canonical_id(),
            "lin:DEV-42"
        );
        assert_eq!(
            Target::resolve_jump_with_repo("PR#42", &lin, cwd)
                .unwrap()
                .canonical_id(),
            "pr:acme/api#42"
        );
        assert_eq!(
            Target::resolve_jump_with_repo("issue#42", &lin, cwd)
                .unwrap()
                .canonical_id(),
            "ghi:acme/api#42"
        );
    }

    #[test]
    fn parses_local_and_github_markdown_targets_and_extracts_with_cwd() {
        // GitHub blob .md URL with line fragment
        let ghmd = Target::parse(
            "https://github.com/acme/api/blob/main/docs/ARCHITECTURE.md#L42-L60",
            "",
        );
        assert_eq!(ghmd.kind, TargetKind::GitHubMarkdown);
        assert_eq!(ghmd.owner, "acme");
        assert_eq!(ghmd.repo, "api");
        assert_eq!(ghmd.git_ref, "main");
        assert_eq!(ghmd.file_path, "docs/ARCHITECTURE.md");
        assert_eq!(ghmd.line_hint, Some(42));
        assert_eq!(
            ghmd.canonical_id(),
            "ghmd:acme/api@main:docs/ARCHITECTURE.md"
        );

        // Local file:// URL with percent-encoded space and line fragment
        let fmd = Target::parse("file:///tmp/my%20docs/plan.md#L15", "");
        assert_eq!(fmd.kind, TargetKind::MarkdownFile);
        assert_eq!(fmd.file_path, "/tmp/my docs/plan.md");
        assert_eq!(fmd.line_hint, Some(15));
        assert_eq!(fmd.title, "plan.md");

        // Local relative path with :line syntax
        let rmd = Target::parse("docs/guide.md:20", "");
        assert_eq!(rmd.kind, TargetKind::MarkdownFile);
        assert_eq!(rmd.file_path, "docs/guide.md");
        assert_eq!(rmd.line_hint, Some(20));

        // Arbitrary https .md (non-GitHub) stays Unknown
        let ext = Target::parse("https://example.com/notes.md", "");
        assert_eq!(ext.kind, TargetKind::Unknown);

        // Relative jump from one local .md to another resolves against parent dir
        let jumped = Target::resolve_jump("../README.md#L5", &fmd).unwrap();
        assert_eq!(jumped.kind, TargetKind::MarkdownFile);
        assert_eq!(jumped.file_path, "/tmp/README.md");
        assert_eq!(jumped.line_hint, Some(5));

        // Screen extraction with cwd picks GitHub .md, file:// .md, and relative .md
        let screen = "\
Check https://github.com/acme/api/blob/main/README.md
See file:///tmp/notes.md#L3
Updated docs/ARCHITECTURE.md cleanly.
";
        let links = extract_targets_with_cwd(
            screen,
            &Config::default().ignored_prefixes(),
            Some("/work/repo"),
        );
        let ids: Vec<&str> = links.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "/work/repo/docs/ARCHITECTURE.md",
                "/tmp/notes.md#L3",
                "https://github.com/acme/api/blob/main/README.md",
            ]
        );
    }

    #[test]
    fn detects_github_pr_not_found_error() {
        assert!(is_github_pr_not_found_error(
            "GraphQL: Could not resolve to a PullRequest with the number of 6. (repository.pullRequest)"
        ));
        assert!(is_github_pr_not_found_error(
            "could not resolve to a pullrequest"
        ));
        assert!(!is_github_pr_not_found_error("authentication required"));
    }
}
