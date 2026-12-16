//! `sukima` CLI entrypoint.

mod browser;
mod doctor;
mod mux;
mod provider;
mod setup;
mod tty_size;
mod tui;

use clap::{Parser, Subcommand, ValueEnum};
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use sukima_core::config::{Config, MuxMode};
use sukima_core::target::{Target, extract_targets, is_repo_relative_github_shorthand};

#[derive(Debug, Parser)]
#[command(
    name = "sukima",
    version,
    about = "Modern terminal TUI viewer for GitHub PRs, GitHub Issues, and Linear Issues"
)]
struct Cli {
    /// Path to config.toml (defaults to ~/.config/sukima/config.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,

    /// Target URL or Linear ID to view directly (`sukima <TARGET>`).
    #[arg(value_name = "TARGET")]
    target: Option<String>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Open target in a reusable right-hand split pane (Rex or tmux).
    Open {
        target: String,
        #[arg(long, value_enum)]
        mux: Option<CliMux>,
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        block: Option<String>,
    },
    /// Open target URL in browser, focusing an existing Chrome tab on macOS when possible.
    Browser { target: String },
    /// Extract GitHub PR/Issue and Linear links/IDs from stdin or a file.
    Extract {
        #[arg(long, value_enum, default_value = "json")]
        format: ExtractFormat,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Print or install thin integration snippets for Rex, Hammerspoon, or tmux.
    Setup {
        #[arg(value_parser = ["rex", "hammerspoon", "tmux"])]
        integration: String,
        /// Write snippet into ~/.config/sukima/ instead of printing to stdout.
        #[arg(long)]
        write: bool,
    },
    /// Check dependencies, auth status, and config.
    Doctor,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliMux {
    Auto,
    Rex,
    Tmux,
}

impl From<CliMux> for MuxMode {
    fn from(m: CliMux) -> Self {
        match m {
            CliMux::Auto => Self::Auto,
            CliMux::Rex => Self::Rex,
            CliMux::Tmux => Self::Tmux,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ExtractFormat {
    Json,
    Plain,
}

fn default_config_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("sukima/config.toml");
    }
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".config/sukima/config.toml")
}

fn load_config(path: &PathBuf) -> Result<Config, String> {
    if !path.is_file() {
        return Ok(Config::default());
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    Config::from_toml(&raw)
}

fn resolve_cli_target(
    raw: &str,
    default_linear_ws: &str,
    preload_cwd_repo: bool,
) -> Result<(Target, Option<(String, String)>), String> {
    let needs_repo = is_repo_relative_github_shorthand(raw);
    let cwd_repo = if needs_repo {
        provider::infer_cwd_github_repo(true)
    } else if preload_cwd_repo {
        provider::infer_cwd_github_repo(false)
    } else {
        None
    };
    let cwd_ref = cwd_repo.as_ref().map(|(o, r)| (o.as_str(), r.as_str()));
    let target = Target::parse_cli(raw, default_linear_ws, cwd_ref);
    if !target.is_supported() && needs_repo && cwd_repo.is_none() {
        return Err(format!(
            "Cannot resolve \"{raw}\": current directory is not inside a GitHub git repository (pass owner/repo!123 or a full URL)"
        ));
    }
    Ok((target, cwd_repo))
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    let cfg_path = cli.config.unwrap_or_else(default_config_path);

    match cli.command {
        Some(Commands::Doctor) => doctor::run_doctor(&cfg_path),
        Some(Commands::Setup { integration, write }) => setup::run_setup(&integration, write),
        Some(Commands::Extract { format, file }) => {
            let cfg = load_config(&cfg_path)?;
            let text = if let Some(path) = file {
                std::fs::read_to_string(&path)
                    .map_err(|e| format!("failed to read {}: {e}", path.display()))?
            } else {
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| format!("failed to read stdin: {e}"))?;
                buf
            };
            let links = extract_targets(&text, &cfg.ignored_prefixes());
            match format {
                ExtractFormat::Json => {
                    let out = serde_json::to_string(&links).map_err(|e| e.to_string())?;
                    println!("{out}");
                }
                ExtractFormat::Plain => {
                    for l in links {
                        println!("{}\t{}\t{}", l.id, l.detail, l.title);
                    }
                }
            }
            Ok(())
        }
        Some(Commands::Browser { target }) => {
            let cfg = load_config(&cfg_path)?;
            let (parsed, _) = resolve_cli_target(&target, &cfg.default_linear_workspace, false)?;
            let url = if !parsed.url.is_empty() {
                parsed.url
            } else if parsed.kind == sukima_core::target::TargetKind::LinearIssue {
                // Resolve URL via provider if opened from a bare Linear ID without default workspace.
                match provider::fetch_tab(&parsed, sukima_core::model::Tab::Overview, 100, 40, &cfg)
                {
                    Ok(sukima_core::model::TabPayload::Linear(issue)) if !issue.url.is_empty() => {
                        issue.url
                    }
                    _ => return Err(format!("Could not resolve URL for {target}")),
                }
            } else {
                target
            };
            let msg = browser::open_in_browser(&url, cfg.browser)?;
            println!("{msg}");
            Ok(())
        }
        Some(Commands::Open {
            target,
            mux,
            server,
            session,
            block,
        }) => {
            let cfg = load_config(&cfg_path)?;
            let (parsed, _) = resolve_cli_target(&target, &cfg.default_linear_workspace, false)?;
            let dispatch_target = if parsed.is_supported() && !parsed.url.is_empty() {
                parsed.url
            } else {
                target
            };
            mux::open_in_pane(
                &dispatch_target,
                &cfg,
                mux.map(Into::into),
                server.as_deref(),
                session.as_deref(),
                block.as_deref(),
            )
        }
        None => {
            let Some(raw) = cli.target else {
                return Err(
                    "usage: sukima <github-pr-url | PR#123 | github-issue-url | linear-url | LINEAR-ID>\n       sukima --help"
                        .to_owned(),
                );
            };
            let cfg = load_config(&cfg_path)?;
            let (target, cwd_repo) = resolve_cli_target(&raw, &cfg.default_linear_workspace, true)?;
            tui::run_viewer(target, cfg, cwd_repo)
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sukima: {e}");
            ExitCode::FAILURE
        }
    }
}
