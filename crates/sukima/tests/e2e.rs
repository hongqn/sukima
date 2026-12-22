//! End-to-end integration tests running the compiled `sukima` binary against
//! fake `gh`/`rex` CLIs and a real local mock Linear GraphQL HTTP server.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use sukima_core::ansi::strip_ansi;

fn sukima_bin() -> &'static str {
    env!("CARGO_BIN_EXE_sukima")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "sukima-e2e-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_exec(dir: &Path, name: &str, script: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, script).expect("write fake cli");
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).expect("chmod fake cli");
    p
}

#[test]
fn extract_stdin_outputs_deduplicated_json_and_plain() {
    let input = "\
Opened https://github.com/acme/sukima/pull/7/files
Ignore UTF-8 and HTTP-2
Issue DEV-42 linked here
";
    let mut child = Command::new(sukima_bin())
        .args(["extract", "--format", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let arr = parsed.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["id"], "DEV-42");
    assert_eq!(arr[1]["id"], "https://github.com/acme/sukima/pull/7");
}

#[test]
fn static_github_pr_view_uses_gh_cli_and_renders_card() {
    let tmp = TempDir::new("gh-pr");
    write_exec(
        tmp.path(),
        "gh",
        r#"#!/bin/sh
cat <<'EOF'
{
  "number": 7,
  "title": "Add Kani proofs",
  "state": "OPEN",
  "isDraft": false,
  "url": "https://github.com/acme/sukima/pull/7",
  "author": { "login": "alice" },
  "baseRefName": "main",
  "headRefName": "feat/dev-42-kani",
  "additions": 88,
  "deletions": 12,
  "changedFiles": 3,
  "labels": [{ "name": "verified", "color": "2da44e" }],
  "reviewDecision": "APPROVED",
  "body": "Formal verification for sukima.",
  "createdAt": "2026-06-15T10:00:00Z",
  "comments": [{ "author": { "login": "bob" }, "createdAt": "2026-06-15T11:00:00Z", "body": "Ship it!" }],
  "reviews": []
}
EOF
"#,
    );

    let out = Command::new(sukima_bin())
        .arg("https://github.com/acme/sukima/pull/7")
        .env("PATH", format!("{}:/usr/bin:/bin", tmp.path().display()))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plain = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(plain.contains("PR #7"));
    assert!(plain.contains("Add Kani proofs"));
    assert!(plain.contains("APPROVED"));
    assert!(plain.contains("@bob"));
    assert!(plain.contains("Ship it!"));
}

#[test]
fn static_linear_view_uses_direct_graphql_api_with_auth_header() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 8192];
        let n = stream.read(&mut buf).unwrap_or(0);
        let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
        let body = r##"{
          "data": {
            "issue": {
              "id": "uuid-42",
              "identifier": "DEV-42",
              "title": "Direct GraphQL works",
              "url": "https://linear.app/acme/issue/DEV-42/direct-graphql",
              "branchName": "dev-42-graphql",
              "description": "Fast Linear loading without Node.",
              "state": { "name": "In Progress", "color": "#f2c94c" },
              "project": { "name": "Sukima" },
              "cycle": null,
              "parent": null,
              "children": { "nodes": [] },
              "attachments": { "nodes": [] },
              "comments": { "nodes": [] }
            }
          }
        }"##;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
        req_text
    });

    let out = Command::new(sukima_bin())
        .arg("DEV-42")
        .env("LINEAR_API_KEY", "lin_api_test_00000000000000000000")
        .env("SUKIMA_LINEAR_ENDPOINT", format!("http://{addr}/graphql"))
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let captured_req = server.join().unwrap();
    assert!(
        captured_req
            .to_ascii_lowercase()
            .contains("authorization: lin_api_test_00000000000000000000"),
        "expected raw Linear API key in Authorization header, got:\n{captured_req}"
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plain = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(plain.contains("DEV-42"));
    assert!(plain.contains("Direct GraphQL works"));
    assert!(plain.contains("Fast Linear loading without Node."));
}

#[test]
fn open_rex_closes_old_viewer_and_splits_from_anchor() {
    let tmp = TempDir::new("rex-open");
    let log_file = tmp.path().join("rex.log");
    write_exec(
        tmp.path(),
        "rex",
        &format!(
            r#"#!/bin/sh
echo "$@" >> "{}"
case "$*" in
  *"session inspect"*)
    cat <<'EOF'
{{
  "active_window_id": "w1",
  "windows": [{{
    "window_id": "w1",
    "focused_block_id": "b1",
    "layers": [{{
      "kind": "tiled",
      "blocks": [
        {{"block_id": "b1", "label": "shell"}},
        {{"block_id": "v1", "label": "sukima"}}
      ]
    }}]
  }}]
}}
EOF
    ;;
esac
"#,
            log_file.display()
        ),
    );

    let out = Command::new(sukima_bin())
        .args([
            "open",
            "https://github.com/acme/sukima/pull/7",
            "--mux",
            "rex",
            "--server",
            "local",
            "--session",
            "s1",
            "--block",
            "b1",
        ])
        .env("PATH", format!("{}:/usr/bin:/bin", tmp.path().display()))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let log = fs::read_to_string(&log_file).unwrap();
    assert!(log.contains("block close -s s1 v1"), "log:\n{log}");
    assert!(
        log.contains("split -s s1 --split=right --ratio=48 --label=sukima --shell=none -b b1"),
        "log:\n{log}"
    );

    // Remote Rex host resolves ~/.local/bin safely via positional $1.
    let out_remote = Command::new(sukima_bin())
        .args([
            "open",
            "https://github.com/acme/sukima/pull/7",
            "--mux",
            "rex",
            "--server",
            "devbox",
            "--session",
            "s1",
            "--block",
            "b1",
        ])
        .env("PATH", format!("{}:/usr/bin:/bin", tmp.path().display()))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out_remote.status.success(),
        "{}",
        String::from_utf8_lossy(&out_remote.stderr)
    );
    let log2 = fs::read_to_string(&log_file).unwrap();
    assert!(
        log2.contains("-S devbox --timeout 8s split -s s1")
            && log2.contains("$HOME/.cargo/bin")
            && log2.contains("exec sukima \"$1\""),
        "log2:\n{log2}"
    );
}

#[test]
fn doctor_and_open_discover_cargo_bin_and_rex_app_under_launchd_path() {
    let tmp = TempDir::new("launchd-path");
    let cargo_bin = tmp.path().join(".cargo/bin");
    fs::create_dir_all(&cargo_bin).unwrap();
    write_exec(
        &cargo_bin,
        "gh",
        r#"#!/bin/sh
exit 0
"#,
    );

    #[cfg(target_os = "macos")]
    let rex_log = tmp.path().join("bundled-rex.log");
    #[cfg(target_os = "macos")]
    {
        let rex_dir = tmp.path().join(
            "Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS",
        );
        fs::create_dir_all(&rex_dir).unwrap();
        write_exec(
            &rex_dir,
            "rex",
            &format!(
                r#"#!/bin/sh
echo "$@" >> "{}"
case "$*" in
  *"session inspect"*)
    cat <<'EOF'
{{
  "active_window_id": "w1",
  "windows": [{{
    "window_id": "w1",
    "focused_block_id": "b1",
    "layers": [{{
      "kind": "tiled",
      "blocks": [
        {{"block_id": "b1", "label": "shell"}}
      ]
    }}]
  }}]
}}
EOF
    ;;
esac
"#,
                rex_log.display()
            ),
        );
    }

    let launchd_path = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
    let doc = Command::new(sukima_bin())
        .arg("doctor")
        .env("HOME", tmp.path())
        .env("PATH", launchd_path)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        doc.status.success(),
        "doctor stderr:\n{}",
        String::from_utf8_lossy(&doc.stderr)
    );
    let doc_out = String::from_utf8_lossy(&doc.stdout);
    assert!(
        doc_out.contains(&format!("{}/gh", cargo_bin.display())),
        "expected doctor to find gh in ~/.cargo/bin, got:\n{doc_out}"
    );

    #[cfg(target_os = "macos")]
    {
        assert!(
            doc_out.contains("Rex Server.app/Contents/MacOS/rex"),
            "expected doctor to find bundled Rex.app CLI, got:\n{doc_out}"
        );

        let open = Command::new(sukima_bin())
            .args([
                "open",
                "https://github.com/acme/sukima/pull/7",
                "--mux",
                "rex",
                "--server",
                "local",
                "--session",
                "s1",
                "--block",
                "b1",
            ])
            .env("HOME", tmp.path())
            .env("PATH", launchd_path)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            open.status.success(),
            "open stderr:\n{}",
            String::from_utf8_lossy(&open.stderr)
        );
        let log = fs::read_to_string(&rex_log).unwrap();
        assert!(
            log.contains("split -s s1 --split=right"),
            "expected bundled rex CLI to be invoked, log:\n{log}"
        );
    }
}

#[test]
fn setup_integrations_include_cargo_bin_candidate() {
    for kind in ["rex", "macos-opener", "hammerspoon"] {
        let out = Command::new(sukima_bin())
            .args(["setup", kind])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "setup {kind} failed");
        let body = String::from_utf8_lossy(&out.stdout);
        assert!(
            body.contains(".cargo/bin/sukima"),
            "expected setup {kind} to include ~/.cargo/bin/sukima candidate"
        );
    }
}

#[test]
fn setup_prints_all_three_integrations() {
    for kind in ["rex", "macos-opener", "hammerspoon", "tmux"] {
        let out = Command::new(sukima_bin())
            .args(["setup", kind])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "setup {kind} failed");
        assert!(!out.stdout.is_empty());
    }
}

#[test]
fn renders_local_markdown_file_in_static_mode() {
    let tmp = TempDir::new("local_md");
    let md_path = tmp.path().join("plan.md");
    fs::write(
        &md_path,
        "# Release Plan\n\n- [x] Ship Markdown viewer\n\n| Step | State |\n| --- | --- |\n| Build | Ready |\n",
    )
    .unwrap();

    let out = Command::new(sukima_bin())
        .arg(&md_path)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("plan.md"), "stdout:\n{stdout}");
    assert!(stdout.contains("Release Plan"), "stdout:\n{stdout}");
    assert!(stdout.contains("Ship Markdown viewer"), "stdout:\n{stdout}");
}

#[test]
fn cli_resolves_pr_shorthand_from_cwd_git_remote() {
    let tmp = TempDir::new("pr_cwd");
    let bin_dir = tmp.path().join("bin");
    let repo_dir = tmp.path().join("repo");
    let non_repo_dir = tmp.path().join("plain");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&repo_dir).unwrap();
    fs::create_dir_all(&non_repo_dir).unwrap();

    // Initialize a real local git repo with a GitHub SSH origin remote.
    // Clear inherited GIT_* env vars (e.g. set during git worktree pre-commit hooks).
    let clear_git_env = |cmd: &mut Command| {
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR");
    };
    let mut init_cmd = Command::new("git");
    init_cmd.args(["init", "-q"]).current_dir(&repo_dir);
    clear_git_env(&mut init_cmd);
    let init = init_cmd.status().unwrap();
    assert!(init.success());

    let mut remote_cmd = Command::new("git");
    remote_cmd
        .args(["remote", "add", "origin", "git@github.com:acme/api.git"])
        .current_dir(&repo_dir);
    clear_git_env(&mut remote_cmd);
    let remote = remote_cmd.status().unwrap();
    assert!(remote.success());

    // Fake `gh` CLI that verifies sukima passed the inferred full GitHub PR URL.
    let gh_log = tmp.path().join("gh.log");
    write_exec(
        &bin_dir,
        "gh",
        &format!(
            r#"#!/bin/sh
echo "$@" >> "{}"
cat <<'EOF'
{{
  "number": 123,
  "title": "Inferred PR from cwd",
  "state": "OPEN",
  "isDraft": false,
  "url": "https://github.com/acme/api/pull/123",
  "author": {{ "login": "alice" }},
  "baseRefName": "main",
  "headRefName": "feat/inferred",
  "additions": 5,
  "deletions": 1,
  "changedFiles": 1,
  "labels": [],
  "reviewDecision": "",
  "body": "Body",
  "createdAt": "2026-06-15T00:00:00Z",
  "comments": [],
  "reviews": []
}}
EOF
"#,
            gh_log.display()
        ),
    );

    let mut out_cmd = Command::new(sukima_bin());
    out_cmd
        .arg("PR#123")
        .current_dir(&repo_dir)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin:/opt/homebrew/bin", bin_dir.display()),
        )
        .stdin(Stdio::null());
    clear_git_env(&mut out_cmd);
    let out = out_cmd.output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Inferred PR from cwd"), "stdout:\n{stdout}");
    let logged = fs::read_to_string(&gh_log).unwrap();
    assert!(
        logged.contains("https://github.com/acme/api/pull/123"),
        "gh.log:\n{logged}"
    );

    // Outside any git repo, `sukima PR#123` fails cleanly with a helpful message.
    let mut fail_cmd = Command::new(sukima_bin());
    fail_cmd
        .arg("PR#123")
        .current_dir(&non_repo_dir)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin:/opt/homebrew/bin", bin_dir.display()),
        )
        .stdin(Stdio::null());
    clear_git_env(&mut fail_cmd);
    let fail = fail_cmd.output().unwrap();
    assert!(!fail.status.success());
    let stderr = String::from_utf8_lossy(&fail.stderr);
    assert!(
        stderr.contains("not inside a GitHub git repository"),
        "stderr:\n{stderr}"
    );
}
