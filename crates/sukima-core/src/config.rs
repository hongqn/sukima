//! Pure configuration schema and TOML parsing.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Default uppercase prefixes that look like `FOO-123` on terminal screens
/// but are almost never Linear issue IDs.
pub const DEFAULT_IGNORED_PREFIXES: &[&str] = &[
    "UTF", "HTTP", "HTTPS", "SHA", "MD", "ISO", "RFC", "TLS", "SSL", "ERR", "EXIT", "BASE", "ARM",
    "X86", "AES", "RSA", "ECDSA", "ED", "CIDR", "IP", "TCP", "UDP", "DNS", "SSH", "MAC", "OS",
    "CPU", "GPU", "RAM", "API", "PR", "MR", "CI", "CD", "RC", "V", "AWS", "GCP", "EC", "RDS",
    "EKS", "IAM", "GPT", "CLAUDE", "GEMINI", "LLAMA", "QWEN", "NODE", "PYTHON", "GO", "RUST",
    "SWIFT", "CVE", "ALAS", "CVSS", "EOL", "AZ", "AMI", "HWE", "VPC", "CNI", "IPIP", "GRE", "FOU",
    "GUE", "NFSD", "NFS", "JST", "UTC", "EXITCODE", "CODE", "LINE", "PORT", "PID",
];

/// Multiplexer choice for `sukima open`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MuxMode {
    #[default]
    Auto,
    Rex,
    Tmux,
}

/// Browser opening strategy for `sukima browser` and the `o` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserMode {
    #[default]
    Auto,
    Chrome,
    System,
}

/// Rule that marks noisy bot/telemetry comments as collapsible by default (`t` toggles).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollapseRule {
    /// Case-insensitive author username match (empty matches any author).
    #[serde(default)]
    pub author: String,
    /// Substring that must appear in the comment body (empty matches any body).
    #[serde(default)]
    pub body_contains: String,
    /// Short label shown on the collapsed placeholder line.
    #[serde(default = "default_collapse_label")]
    pub label: String,
}

fn default_collapse_label() -> String {
    "collapsed".to_owned()
}

impl CollapseRule {
    /// Returns true if this rule matches the given comment author and body.
    /// A rule with both `author` and `body_contains` empty never matches.
    #[must_use]
    pub fn matches(&self, author: &str, body: &str) -> bool {
        if self.author.is_empty() && self.body_contains.is_empty() {
            return false;
        }
        let author_ok = self.author.is_empty() || author.eq_ignore_ascii_case(&self.author);
        let body_ok = self.body_contains.is_empty() || body.contains(&self.body_contains);
        author_ok && body_ok
    }
}

/// Dynamic Rex pane icon mapping emitted via OSC 7501 (`Program Status Protocol`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RexIconsConfig {
    /// Icon selection mode: `"auto"` (dynamic by target/tab), `"off"` (disable OSC 7501),
    /// or any fixed valid OSC 7501 `app` ID (e.g. `"aside"`, `"inspector"`, `"github"`).
    pub mode: String,
    /// `app` ID for GitHub PR Overview/Checks and GitHub Issues.
    pub github: String,
    /// `app` ID for GitHub PR Diff tab.
    pub diff: String,
    /// `app` ID for Linear Issues.
    pub linear: String,
    /// `app` ID for local and GitHub Markdown documents.
    pub markdown: String,
    /// `app` ID for unknown/fallback targets.
    pub fallback: String,
}

impl Default for RexIconsConfig {
    fn default() -> Self {
        Self {
            mode: "auto".to_owned(),
            github: "github".to_owned(),
            diff: "hunk".to_owned(),
            linear: "task".to_owned(),
            markdown: "bat".to_owned(),
            fallback: "browser".to_owned(),
        }
    }
}

/// Top-level user configuration loaded from `~/.config/sukima/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Default Linear workspace slug when viewing a bare Linear ID like `DEV-123`.
    pub default_linear_workspace: String,
    /// Label assigned to the split pane so repeated `sukima open` calls reuse it.
    pub viewer_label: String,
    /// Right-hand split ratio percentage (10..=90).
    pub split_ratio: u8,
    /// Preferred multiplexer for `sukima open`.
    pub mux: MuxMode,
    /// Preferred browser handler for `sukima browser`.
    pub browser: BrowserMode,
    /// Additional uppercase prefixes to ignore when scanning for bare Linear IDs.
    pub extra_ignored_prefixes: Vec<String>,
    /// Bot usernames styled with distinct accent color.
    pub bot_authors: Vec<String>,
    /// Rules for comments collapsed by default (toggleable with `t`).
    pub collapse_rules: Vec<CollapseRule>,
    /// Whether to show Kitty Graphics inline images by default.
    pub show_images: bool,
    /// Whether to capture SGR 1006 mouse wheel scrolling by default.
    pub mouse_wheel: bool,
    /// Background auto-refresh interval in seconds for remote GitHub/Linear targets
    /// (0 = manual `r` refresh by default; opt-in values clamp to 5..=3600; local `.md` always reloads every 2s).
    pub refresh_interval_secs: u64,
    /// macOS bundle ID of the fallback browser used by `SukimaOpener.app` for non-work URLs.
    pub browser_bundle: String,
    /// macOS bundle ID of the fallback Markdown app used by `SukimaOpener.app` (and `o` on `.md`).
    pub markdown_app_bundle: String,
    /// macOS terminal bundle IDs from which `SukimaOpener.app` routes clicks into `sukima open`.
    pub terminal_bundles: Vec<String>,
    /// Dynamic Rex pane icon mapping emitted via OSC 7501 (`Program Status Protocol`).
    pub rex_icons: RexIconsConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_linear_workspace: String::new(),
            viewer_label: "sukima".to_owned(),
            split_ratio: 48,
            mux: MuxMode::Auto,
            browser: BrowserMode::Auto,
            extra_ignored_prefixes: Vec::new(),
            bot_authors: vec![
                "linear".to_owned(),
                "github-actions".to_owned(),
                "dependabot".to_owned(),
                "vercel".to_owned(),
            ],
            collapse_rules: Vec::new(),
            show_images: true,
            mouse_wheel: true,
            refresh_interval_secs: 0,
            browser_bundle: "com.google.Chrome".to_owned(),
            markdown_app_bundle: String::new(),
            terminal_bundles: vec!["com.superlogical.rex".to_owned()],
            rex_icons: RexIconsConfig::default(),
        }
    }
}

impl Config {
    /// Parse TOML configuration text, clamping split ratio into a safe range.
    pub fn from_toml(src: &str) -> Result<Self, String> {
        let mut cfg: Self = toml::from_str(src).map_err(|e| format!("invalid config.toml: {e}"))?;
        cfg.split_ratio = cfg.split_ratio.clamp(15, 85);
        if cfg.refresh_interval_secs > 0 {
            cfg.refresh_interval_secs = cfg.refresh_interval_secs.clamp(5, 3600);
        }
        if cfg.viewer_label.trim().is_empty() {
            cfg.viewer_label = "sukima".to_owned();
        }
        Ok(cfg)
    }

    /// Effective set of uppercase prefixes ignored when scanning for bare Linear IDs.
    #[must_use]
    pub fn ignored_prefixes(&self) -> BTreeSet<String> {
        let mut set: BTreeSet<String> = DEFAULT_IGNORED_PREFIXES
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        for p in &self.extra_ignored_prefixes {
            let up = p.trim().to_ascii_uppercase();
            if !up.is_empty() {
                set.insert(up);
            }
        }
        set
    }

    /// Returns the collapse label if any configured rule matches this comment.
    #[must_use]
    pub fn match_collapse_rule(&self, author: &str, body: &str) -> Option<&str> {
        self.collapse_rules
            .iter()
            .find(|r| r.matches(author, body))
            .map(|r| r.label.as_str())
    }

    /// Returns true if the author should be highlighted as a bot.
    #[must_use]
    pub fn is_bot_author(&self, author: &str) -> bool {
        author.ends_with("[bot]")
            || self
                .bot_authors
                .iter()
                .any(|b| author.eq_ignore_ascii_case(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_sane() {
        let cfg = Config::default();
        assert_eq!(cfg.viewer_label, "sukima");
        assert_eq!(cfg.split_ratio, 48);
        assert!(cfg.show_images);
        assert!(cfg.mouse_wheel);
        assert_eq!(cfg.refresh_interval_secs, 0);
        assert!(cfg.ignored_prefixes().contains("HTTP"));
        assert!(cfg.is_bot_author("dependabot[bot]"));
        assert!(cfg.is_bot_author("Linear"));
        assert!(!cfg.is_bot_author("alice"));
    }

    #[test]
    fn toml_parses_and_clamps() {
        let src = r#"
            default_linear_workspace = "acme"
            viewer_label = "   "
            split_ratio = 99
            refresh_interval_secs = 2
            mux = "tmux"
            browser = "chrome"
            extra_ignored_prefixes = ["foo", ""]
            [[collapse_rules]]
            author = "ci-bot"
            body_contains = "Run progress"
            label = "CI telemetry"
        "#;
        let cfg = Config::from_toml(src).unwrap();
        assert_eq!(cfg.default_linear_workspace, "acme");
        assert_eq!(cfg.viewer_label, "sukima");
        assert_eq!(cfg.split_ratio, 85);
        assert_eq!(cfg.refresh_interval_secs, 5);
        assert_eq!(cfg.mux, MuxMode::Tmux);
        assert_eq!(cfg.browser, BrowserMode::Chrome);

        let disabled = Config::from_toml("refresh_interval_secs = 0").unwrap();
        assert_eq!(disabled.refresh_interval_secs, 0);
        let high = Config::from_toml("refresh_interval_secs = 9999").unwrap();
        assert_eq!(high.refresh_interval_secs, 3600);
        assert!(cfg.ignored_prefixes().contains("FOO"));
        assert_eq!(
            cfg.match_collapse_rule("CI-Bot", "## Run progress\nok"),
            Some("CI telemetry")
        );
        assert_eq!(cfg.match_collapse_rule("alice", "Run progress"), None);
    }

    #[test]
    fn empty_collapse_rule_never_matches_and_single_field_rules_work() {
        let empty = CollapseRule {
            author: String::new(),
            body_contains: String::new(),
            label: "x".to_owned(),
        };
        assert!(!empty.matches("bot", "anything"));

        // Omitting `label` in TOML uses the default `"collapsed"` label;
        // single-field rules (only author OR only body_contains) must match.
        let src = r#"
            [[collapse_rules]]
            author = "vercel"
            [[collapse_rules]]
            body_contains = "auto-generated"
        "#;
        let cfg = Config::from_toml(src).unwrap();
        assert_eq!(
            cfg.match_collapse_rule("vercel", "any body"),
            Some("collapsed")
        );
        assert_eq!(
            cfg.match_collapse_rule("anyone", "this is auto-generated"),
            Some("collapsed")
        );
        assert_eq!(cfg.match_collapse_rule("alice", "normal comment"), None);
    }

    #[test]
    fn invalid_toml_returns_err() {
        assert!(Config::from_toml("split_ratio = [unclosed").is_err());
    }

    #[test]
    fn rex_icons_config_defaults_and_overrides() {
        let def = Config::default();
        assert_eq!(def.rex_icons.mode, "auto");
        assert_eq!(def.rex_icons.github, "github");
        assert_eq!(def.rex_icons.diff, "hunk");
        assert_eq!(def.rex_icons.linear, "task");
        assert_eq!(def.rex_icons.markdown, "bat");
        assert_eq!(def.rex_icons.fallback, "browser");

        let custom = Config::from_toml(
            r#"
            [rex_icons]
            linear = "aside"
            diff = "gitchanges"
            "#,
        )
        .unwrap();
        assert_eq!(custom.rex_icons.mode, "auto");
        assert_eq!(custom.rex_icons.linear, "aside");
        assert_eq!(custom.rex_icons.diff, "gitchanges");
        assert_eq!(custom.rex_icons.github, "github");
    }
}
