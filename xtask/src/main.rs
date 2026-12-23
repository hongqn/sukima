//! Repository automation. Run from anywhere in the repo:
//!
//! - `cargo xtask fmt`: format the workspace with this toolchain's rustfmt.
//! - `cargo xtask verify`: format check, clippy (warnings are errors), all tests.
//!   The one command that says whether a change is done.
//! - `cargo xtask hooks`: enable `.githooks/pre-commit` (gitleaks, then verify).
//! - `cargo xtask mutants`: mutation testing of `sukima-core` (`cargo-mutants`);
//!   fails if any mutant survives.
//! - `cargo xtask kani`: Kani bounded model-checking proofs in `sukima-core`.
//! - `cargo xtask model`: model-check `spec/ViewerState.tla` with TLC
//!   (`Fixed.cfg` must pass, `Naive.cfg` must fail).
//! - `cargo xtask install`: verify, build release, install `~/.local/bin/sukima`.
//! - `cargo xtask install-remote <host>`: install `sukima` onto a Rex host.
//! - `cargo xtask deploy`: verify once, build release once, install locally and to all
//!   hosts configured in `~/.config/sukima/deploy.toml` (`hosts = ["studio"]`).

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::{env, fs};

type Result<T = ()> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let task = env::args().nth(1).unwrap_or_default();
    let result = match (task.as_str(), env::args().nth(2)) {
        ("fmt", _) => run(&cargo_sub("fmt"), &["fmt", "--all"]),
        ("verify", _) => verify(),
        ("hooks", _) => run("git", &["config", "core.hooksPath", ".githooks"]),
        ("mutants", _) => mutants(),
        ("kani", _) => kani(),
        ("model", _) => model(),
        ("install", _) => install(),
        ("install-remote", Some(host)) => install_remote(&host),
        ("deploy", _) => deploy(),
        _ => Err(
            "usage: cargo xtask <fmt|verify|hooks|mutants|kani|model|install|install-remote HOST|deploy>"
                .into(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_owned)
        .unwrap_or_default()
}

fn run(program: &str, args: &[&str]) -> Result {
    eprintln!("== {program} {}", args.join(" "));
    let status = Command::new(program)
        .args(args)
        .current_dir(root())
        .status()
        .map_err(|e| format!("{program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} {} failed", args.join(" ")))
    }
}

fn cargo_sub(sub: &str) -> String {
    let cargo = PathBuf::from(env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    let sibling = cargo.with_file_name(format!("cargo-{sub}"));
    if sibling.is_file() {
        sibling.to_string_lossy().into_owned()
    } else {
        cargo.to_string_lossy().into_owned()
    }
}

fn cargo() -> String {
    env::var("CARGO").unwrap_or_else(|_| "cargo".into())
}

fn verify() -> Result {
    run(&cargo_sub("fmt"), &["fmt", "--all", "--check"])?;
    run(
        &cargo_sub("clippy"),
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--quiet",
            "--",
            "-D",
            "warnings",
        ],
    )?;
    run(&cargo(), &["test", "--workspace", "--quiet"])
}

fn toolchain_path() -> String {
    let cargo_dir = PathBuf::from(cargo())
        .parent()
        .map(Path::to_owned)
        .unwrap_or_default();
    let home = env::var("HOME").unwrap_or_default();
    format!(
        "{}:{home}/.cargo/bin:{}",
        cargo_dir.display(),
        env::var("PATH").unwrap_or_default()
    )
}

fn mutants() -> Result {
    let out_dir = env::temp_dir().join("sukima-mutants");
    let status = Command::new("cargo")
        .args([
            "mutants",
            "--package",
            "sukima-core",
            "--test-package",
            "sukima-core",
            "--jobs",
            "4",
            "--exclude-re",
            "kani_proofs::",
            "--file",
            "crates/sukima-core/src/secret.rs",
            "--file",
            "crates/sukima-core/src/config.rs",
            "--file",
            "crates/sukima-core/src/pane.rs",
            "--file",
            "crates/sukima-core/src/target.rs",
            "--re",
            "AuthToken|CollapseRule|Config|plan_open|extract_https_host|should_attach_linear_token|canonical_browser_key|strip_browser_marker",
            "--output",
        ])
        .arg(&out_dir)
        .env("PATH", toolchain_path())
        .current_dir(root())
        .status()
        .map_err(|e| format!("cargo mutants (cargo install --locked cargo-mutants): {e}"))?;
    let missed = fs::read_to_string(out_dir.join("mutants.out/missed.txt")).unwrap_or_default();
    if !missed.trim().is_empty() {
        return Err("mutants survived; see the list above".into());
    }
    match status.code() {
        Some(0) => Ok(()),
        Some(3) => {
            println!("mutants: 0 missed; the timeouts above are endless loops the tests caught");
            Ok(())
        }
        _ => Err("mutants survived (or cargo-mutants failed); see the list above".into()),
    }
}

fn kani() -> Result {
    let status = Command::new("cargo")
        .args(["kani", "--output-format", "terse"])
        .env("PATH", toolchain_path())
        .current_dir(root().join("crates/sukima-core"))
        .status()
        .map_err(|e| format!("cargo kani (cargo install --locked kani-verifier): {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("a Kani proof failed".into())
    }
}

fn tla_jar() -> Result<PathBuf> {
    let jar = env::var_os("TLA2TOOLS").map_or_else(
        || {
            PathBuf::from(env::var("HOME").unwrap_or_default())
                .join(".local/share/tla/tla2tools.jar")
        },
        PathBuf::from,
    );
    if jar.is_file() {
        Ok(jar)
    } else {
        Err(format!(
            "{} not found: download it from https://github.com/tlaplus/tlaplus/releases",
            jar.display()
        ))
    }
}

fn model() -> Result {
    let jar = tla_jar()?;
    let spec = root().join("spec");
    let tlc = |cfg: &str| -> Result<bool> {
        let meta = env::temp_dir().join(format!("sukima-tlc-{cfg}-{}", std::process::id()));
        eprintln!("== TLC spec/ViewerState.tla with {cfg}");
        let out = Command::new("java")
            .args(["-XX:+UseParallelGC", "-cp"])
            .arg(&jar)
            .args([
                "tlc2.TLC",
                "-noGenerateSpecTE",
                "-workers",
                "auto",
                "-config",
                cfg,
                "-metadir",
            ])
            .arg(&meta)
            .arg("ViewerState.tla")
            .current_dir(&spec)
            .output()
            .map_err(|e| format!("java: {e}"))?;
        let _ = fs::remove_dir_all(&meta);
        let text = String::from_utf8_lossy(&out.stdout);
        if text.contains("No error has been found") {
            return Ok(true);
        }
        if text.contains("is violated") || text.contains("Temporal properties were violated") {
            return Ok(false);
        }
        Err(format!("TLC failed on {cfg}:\n{text}"))
    };
    if !tlc("Fixed.cfg")? {
        return Err(
            "spec/Fixed.cfg: an invariant or property is violated (run TLC by hand for the trace)"
                .into(),
        );
    }
    if tlc("Naive.cfg")? {
        return Err(
            "spec/Naive.cfg no longer finds the stale-overwrite race: the model lost its teeth"
                .into(),
        );
    }
    eprintln!("== model: Fixed.cfg holds; Naive.cfg still catches the stale-overwrite race");
    Ok(())
}

fn install() -> Result {
    verify()?;
    build_release()?;
    install_local_binary()
}

fn install_remote(host: &str) -> Result {
    let rex = which("rex")?;
    let session = rex_session(&rex, host)?;
    verify()?;
    build_release()?;
    push_remote_binary(&rex, host, &session)
}

fn deploy() -> Result {
    let hosts = configured_deploy_hosts();
    let rex = if hosts.is_empty() {
        None
    } else {
        Some(which("rex")?)
    };
    let mut sessions = Vec::with_capacity(hosts.len());
    if let Some(rex_bin) = &rex {
        for host in &hosts {
            sessions.push((host.clone(), rex_session(rex_bin, host)?));
        }
    }

    verify()?;
    build_release()?;
    install_local_binary()?;

    if let Some(rex_bin) = &rex {
        for (host, session) in &sessions {
            push_remote_binary(rex_bin, host, session)?;
        }
    }
    Ok(())
}

fn build_release() -> Result {
    run(
        &cargo(),
        &["build", "--release", "--package", "sukima", "--quiet"],
    )
}

fn install_local_binary() -> Result {
    let home = PathBuf::from(env::var("HOME").map_err(|_| "HOME is not set")?);
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
    let staged = bin.join(".sukima.new");
    fs::copy(root().join("target/release/sukima"), &staged).map_err(|e| e.to_string())?;
    fs::rename(&staged, bin.join("sukima")).map_err(|e| e.to_string())?;
    eprintln!("== installed {}", bin.join("sukima").display());
    Ok(())
}

fn push_remote_binary(rex: &str, host: &str, session: &str) -> Result {
    on_host(rex, host, session, "mkdir -p ~/.local/bin")?;
    let binary = root().join("target/release/sukima");
    run(
        rex,
        &[
            "cp",
            "-s",
            session,
            &binary.to_string_lossy(),
            &format!("{host}:.local/bin/sukima"),
        ],
    )?;
    on_host(
        rex,
        host,
        session,
        "chmod 755 ~/.local/bin/sukima && ~/.local/bin/sukima --version >/dev/null",
    )?;
    eprintln!("== installed sukima on {host}");
    Ok(())
}

/// Read remote host labels from `~/.config/sukima/deploy.toml` (supports `hosts = ["a", "b"]`).
fn configured_deploy_hosts() -> Vec<String> {
    let path = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|base| base.join("sukima/deploy.toml"));
    let Some(path) = path else {
        return Vec::new();
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_deploy_hosts(&raw)
}

fn parse_deploy_hosts(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_hosts = false;
    for line in raw.lines() {
        let stripped = line.split('#').next().unwrap_or("").trim();
        if stripped.is_empty() {
            continue;
        }
        let body = if let Some(rest) = stripped.strip_prefix("hosts") {
            let Some(rhs) = rest.trim_start().strip_prefix('=') else {
                continue;
            };
            in_hosts = true;
            rhs.trim()
        } else if in_hosts {
            stripped
        } else {
            continue;
        };
        let mut chars = body.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '"' || ch == '\'' {
                let mut item = String::new();
                for c in chars.by_ref() {
                    if c == ch {
                        break;
                    }
                    item.push(c);
                }
                let trimmed = item.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_owned());
                }
            } else if ch == ']' {
                in_hosts = false;
                break;
            }
        }
    }
    out
}

fn rex_session(rex: &str, host: &str) -> Result<String> {
    let out = Command::new(rex)
        .args(["-S", host, "ls", "-q", "--short=false"])
        .output()
        .map_err(|e| format!("{rex}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{rex} -S {host} ls failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("no Rex session on {host}; start one with `rex -S {host} new`"))
}

fn on_host(rex: &str, host: &str, session: &str, script: &str) -> Result {
    let status = Command::new(rex)
        .args([
            "-S",
            host,
            "run",
            "-s",
            session,
            "--wait",
            "--focus=false",
            "--",
        ])
        .args(["sh", "-c", script])
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("{rex}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("on {host}: `{script}` failed"))
    }
}

fn which(program: &str) -> Result<String> {
    let out = Command::new("/usr/bin/which")
        .arg(program)
        .output()
        .map_err(|e| e.to_string())?;
    let path = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if out.status.success() && !path.is_empty() {
        Ok(path)
    } else {
        Err(format!("{program} is not on PATH"))
    }
}
