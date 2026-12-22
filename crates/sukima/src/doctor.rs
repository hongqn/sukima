//! Live environment diagnostics (`sukima doctor`).

use crate::browser::find_bin;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use sukima_core::config::Config;

pub fn run_doctor(config_path: &PathBuf) -> Result<(), String> {
    let mut ok_all = true;

    println!("sukima doctor\n");

    // 1. Config file
    if config_path.is_file() {
        match std::fs::read_to_string(config_path).and_then(|s| {
            Config::from_toml(&s)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        }) {
            Ok(_) => println!("  ✓ config: {}", config_path.display()),
            Err(e) => {
                println!("  ✗ config: {} ({e})", config_path.display());
                ok_all = false;
            }
        }
    } else {
        println!(
            "  · config: {} (not present; using defaults)",
            config_path.display()
        );
    }

    // 2. GitHub (`gh`)
    match find_bin("gh") {
        Some(gh) => {
            let auth = Command::new(&gh)
                .args(["auth", "status"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if auth {
                println!("  ✓ gh: {gh} (authenticated)");
            } else {
                println!("  ✗ gh: {gh} (not authenticated — run `gh auth login`)");
                ok_all = false;
            }
        }
        None => {
            println!("  ✗ gh: not found (required for GitHub PRs/Issues)");
            ok_all = false;
        }
    }

    // 3. Linear (LINEAR_API_KEY or @schpet/linear-cli)
    let has_env_key = std::env::var("LINEAR_API_KEY")
        .ok()
        .is_some_and(|v| !v.trim().is_empty());
    let linear_bin = find_bin("linear");
    if has_env_key {
        println!("  ✓ linear: LINEAR_API_KEY set (direct GraphQL mode)");
    } else if let Some(bin) = linear_bin {
        println!("  ✓ linear: {bin} (CLI fallback mode)");
    } else {
        println!("  · linear: neither LINEAR_API_KEY nor `linear` CLI found (optional)");
    }

    // 4. Optional diff & diagram enhancers (`delta`, `mmdc`)
    match find_bin("delta") {
        Some(d) => println!("  ✓ delta: {d}"),
        None => println!("  · delta: not found (optional; diffs fall back to plain unified diff)"),
    }
    match find_bin("mmdc") {
        Some(m) => println!("  ✓ mmdc: {m}"),
        None => println!(
            "  · mmdc: not found (optional; install `@mermaid-js/mermaid-cli` for Mermaid diagrams)"
        ),
    }

    // 5. Multiplexers (`rex`, `tmux`)
    match find_bin("rex") {
        Some(r) => println!("  ✓ rex: {r}"),
        None => println!("  · rex: not found"),
    }
    match find_bin("tmux") {
        Some(t) => println!("  ✓ tmux: {t}"),
        None => println!("  · tmux: not found"),
    }

    // 6. Terminal capabilities hint
    let term = std::env::var("TERM").unwrap_or_default();
    let colorterm = std::env::var("COLORTERM").unwrap_or_default();
    println!("  · terminal: TERM={term:?} COLORTERM={colorterm:?}");

    if ok_all {
        Ok(())
    } else {
        Err("one or more required checks failed".to_owned())
    }
}
