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

#[test]
fn dump_frame_renders_full_pr_tui_chrome_and_checks_summary_pill() {
    let tmp = TempDir::new("dump-frame");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();

    write_exec(
        &bin_dir,
        "gh",
        r#"#!/bin/sh
if [ "$1" = "pr" ] && [ "$2" = "checks" ]; then
  printf '✓  Verify  12s  https://github.com/acme/repo/actions/runs/1\n'
  printf 'X  e2e  5s  https://github.com/acme/repo/actions/runs/2\n'
  exit 1
fi
cat <<'EOF'
{
  "number": 77,
  "title": "Headless TUI preview test",
  "state": "OPEN",
  "isDraft": false,
  "url": "https://github.com/acme/repo/pull/77",
  "author": { "login": "alice" },
  "baseRefName": "main",
  "headRefName": "feat/dump",
  "additions": 20,
  "deletions": 4,
  "changedFiles": 2,
  "labels": [],
  "reviewDecision": "",
  "body": "Body text",
  "createdAt": "2026-06-15T00:00:00Z",
  "comments": [],
  "reviews": []
}
EOF
"#,
    );

    let out = Command::new(sukima_bin())
        .args([
            "--dump-frame",
            "--cols",
            "120",
            "--rows",
            "30",
            "https://github.com/acme/repo/pull/77",
        ])
        .env("PATH", format!("{}:/usr/bin:/bin", bin_dir.display()))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plain = sukima_core::ansi::strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(
        plain.contains("Headless TUI preview test"),
        "plain:\n{plain}"
    );
    assert!(plain.contains("1/2 checks failed"), "plain:\n{plain}");
    assert!(plain.contains("o  Web"), "plain:\n{plain}");
}

#[test]
fn browser_command_forwards_remote_rex_session_via_rex_open() {
    let tmp = TempDir::new("remote-rex-browser");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let rex_log = tmp.path().join("rex.log");

    write_exec(
        &bin_dir,
        "rex",
        &format!(
            r#"#!/bin/sh
echo "$@" >> "{}"
for arg in "$@"; do
  case "$arg" in
    whoami)
      echo '{{"session_id":"session:remote-1","block_id":"block:remote-b1"}}'
      exit 0
      ;;
    client)
      cat <<'EOF'
{{
  "clients": [
    {{
      "info": {{ "kind": "app", "name": "Rex" }},
      "principal": {{ "transport": "tailscale" }},
      "connection_state": "connected",
      "session_ids": ["session:remote-1"]
    }}
  ]
}}
EOF
      exit 0
      ;;
    open)
      exit 0
      ;;
  esac
done
exit 0
"#,
            rex_log.display()
        ),
    );

    let out = Command::new(sukima_bin())
        .args(["browser", "https://github.com/acme/repo/pull/9"])
        .env("REX_BLOCK", "block:remote-b1")
        .env_remove("REX_SESSION")
        .env("PATH", format!("{}:/usr/bin:/bin", bin_dir.display()))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Opened on client via Rex"),
        "stdout: {stdout}"
    );
    let log = fs::read_to_string(&rex_log).unwrap();
    assert!(
        log.contains("open https://github.com/acme/repo/pull/9#sukima-browser"),
        "rex.log:\n{log}"
    );
}

#[test]
fn interactive_pty_tui_renders_dec2026_mermaid_kitty_and_exits_cleanly() {
    let python = if Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        "python3"
    } else {
        return;
    };

    let tmp = TempDir::new("pty-tui-e2e");
    let bin_dir = tmp.path().join("bin");
    let cache_dir = tmp.path().join("cache");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();

    // Fake `mmdc` that writes a valid 2x2 PNG (base64-decoded via python3) and logs invocations.
    let mmdc_log = tmp.path().join("mmdc.log");
    write_exec(
        &bin_dir,
        "mmdc",
        &format!(
            r#"#!/bin/sh
echo "called" >> "{}"
out=""
while [ $# -gt 0 ]; do
  if [ "$1" = "-o" ]; then
    shift
    out="$1"
  fi
  shift
done
python3 -c 'import base64, sys; open(sys.argv[1], "wb").write(base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAEklEQVR42mP8z8BQz0AEYBxVSF+FABJADveWkH6oAAAAAElFTkSuQmCC"))' "$out"
"#,
            mmdc_log.display()
        ),
    );

    let md_path = tmp.path().join("diagram.md");
    fs::write(
        &md_path,
        "# PTY Verification\n\n```mermaid\nflowchart LR\n  A --> B\n```\n",
    )
    .unwrap();

    // Drive `sukima` inside a real PTY, verify DEC 2026 frames + Kitty image transmit (`a=t`)
    // + help overlay (`?`) + clean quit (`q`).
    let driver = r#"
import os, pty, select, subprocess, sys, time, fcntl, termios, struct

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 100, 1000, 640))
proc = subprocess.Popen(
    [sys.argv[1], sys.argv[2]],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    close_fds=True,
)
os.close(slave)

chunks = []
deadline = time.monotonic() + 8.0
sent_help = False
sent_quit = False

while time.monotonic() < deadline:
    r, _, _ = select.select([master], [], [], 0.1)
    if r:
        try:
            data = os.read(master, 65536)
        except OSError:
            break
        if not data:
            break
        chunks.append(data)
    joined = b"".join(chunks)
    if not sent_help and b"a=t,f=100" in joined:
        os.write(master, b"?")
        sent_help = True
    elif sent_help and not sent_quit and b"Keyboard Shortcuts" in joined:
        os.write(master, b"\x1bq")
        sent_quit = True
    if proc.poll() is not None:
        break

if proc.poll() is None:
    try:
        os.write(master, b"q")
    except OSError:
        pass
    proc.wait(timeout=3)

os.close(master)
out = b"".join(chunks)
assert proc.returncode == 0, f"non-zero exit: {proc.returncode}, out={out[:400]!r}"
assert b"\x1b[?2026h" in out and b"\x1b[?2026l" in out, f"missing DEC 2026 sync framing, out={out[:400]!r}"
assert b"PTY Verification" in out, f"missing markdown title, out={out[:400]!r}"
assert b"a=t,f=100" in out, f"missing Kitty Graphics transmit for Mermaid PNG, out={out[:400]!r}"
assert b"Keyboard Shortcuts" in out, f"missing help overlay on `?`, out={out[:400]!r}"
"#;

    let out = Command::new(python)
        .args(["-c", driver, sukima_bin(), &md_path.to_string_lossy()])
        .env("XDG_CACHE_HOME", &cache_dir)
        .env(
            "PATH",
            format!(
                "{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
                bin_dir.display()
            ),
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "PTY driver failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // Confirm fake mmdc ran once and cached the rendered PNG on disk.
    let mmdc_calls = fs::read_to_string(&mmdc_log).unwrap();
    assert_eq!(mmdc_calls.lines().count(), 1);
    let cached_pngs: Vec<_> = fs::read_dir(cache_dir.join("sukima/mermaid"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("png"))
        .collect();
    assert_eq!(cached_pngs.len(), 1);
}

#[test]
fn cli_auto_resolves_ambiguous_github_issue_and_pr_shorthands() {
    let tmp = TempDir::new("auto-resolve-gh");
    let bin_dir = tmp.path().join("bin");
    let repo_dir = tmp.path().join("repo");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&repo_dir).unwrap();

    let clear_git_env = |cmd: &mut Command| {
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR");
    };
    let mut init_cmd = Command::new("git");
    init_cmd.args(["init", "-q"]).current_dir(&repo_dir);
    clear_git_env(&mut init_cmd);
    assert!(init_cmd.status().unwrap().success());

    let mut remote_cmd = Command::new("git");
    remote_cmd
        .args(["remote", "add", "origin", "git@github.com:acme/api.git"])
        .current_dir(&repo_dir);
    clear_git_env(&mut remote_cmd);
    assert!(remote_cmd.status().unwrap().success());

    let gh_log = tmp.path().join("gh.log");
    write_exec(
        &bin_dir,
        "gh",
        &format!(
            r#"#!/bin/sh
echo "$@" >> "{}"
if [ "$1" = "pr" ] && [ "$2" = "view" ] && [ "$3" = "https://github.com/acme/api/pull/6" ]; then
  echo "GraphQL: Could not resolve to a PullRequest with the number of 6. (repository.pullRequest)" >&2
  exit 1
fi
if [ "$1" = "issue" ] && [ "$2" = "view" ] && [ "$3" = "https://github.com/acme/api/pull/6" ]; then
  cat <<'EOF'
{{
  "number": 6,
  "title": "Resolved issue via bare number",
  "state": "OPEN",
  "url": "https://github.com/acme/api/issues/6",
  "author": {{ "login": "alice" }},
  "labels": [],
  "body": "Issue details",
  "createdAt": "2026-06-15T00:00:00Z",
  "comments": []
}}
EOF
  exit 0
fi
if [ "$1" = "issue" ] && [ "$2" = "view" ] && [ "$3" = "https://github.com/acme/api/issues/7" ]; then
  cat <<'EOF'
{{
  "number": 7,
  "title": "Upgraded PR via owner/repo#7",
  "state": "OPEN",
  "url": "https://github.com/acme/api/pull/7",
  "author": {{ "login": "bob" }},
  "labels": [],
  "body": "PR details",
  "createdAt": "2026-06-15T00:00:00Z",
  "comments": []
}}
EOF
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "view" ] && [ "$3" = "https://github.com/acme/api/pull/7" ]; then
  cat <<'EOF'
{{
  "number": 7,
  "title": "Upgraded PR via owner/repo#7",
  "state": "OPEN",
  "isDraft": false,
  "url": "https://github.com/acme/api/pull/7",
  "author": {{ "login": "bob" }},
  "baseRefName": "main",
  "headRefName": "feat/auto",
  "additions": 12,
  "deletions": 3,
  "changedFiles": 1,
  "labels": [],
  "reviewDecision": "",
  "body": "PR details",
  "createdAt": "2026-06-15T00:00:00Z",
  "comments": [],
  "reviews": []
}}
EOF
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "checks" ] && [ "$3" = "https://github.com/acme/api/pull/7" ]; then
  printf '✓  Verify  8s  https://github.com/acme/api/actions/runs/1\n'
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "view" ] && [ "$3" = "https://github.com/acme/api/pull/999" ]; then
  echo "GraphQL: Could not resolve to a PullRequest with the number of 999. (repository.pullRequest)" >&2
  exit 1
fi
if [ "$1" = "issue" ] && [ "$2" = "view" ] && [ "$3" = "https://github.com/acme/api/pull/999" ]; then
  echo "GraphQL: Could not resolve to an issue or pull request with the number of 999. (repository.issue)" >&2
  exit 1
fi
echo "unexpected gh args: $*" >&2
exit 1
"#,
            gh_log.display()
        ),
    );

    let path_env = format!("{}:/usr/bin:/bin:/opt/homebrew/bin", bin_dir.display());

    // 1. Bare `sukima 6` in static mode falls back from PR to Issue #6.
    let mut static_issue = Command::new(sukima_bin());
    static_issue
        .arg("6")
        .current_dir(&repo_dir)
        .env("PATH", &path_env)
        .stdin(Stdio::null());
    clear_git_env(&mut static_issue);
    let out = static_issue.output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = sukima_core::ansi::strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(stdout.contains("Issue #6"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("Resolved issue via bare number"),
        "stdout:\n{stdout}"
    );

    // 2. `--dump-frame 6` reconciles TUI chrome to Issue (no PR tabs, no `gh pr checks` call).
    fs::write(&gh_log, "").unwrap();
    let mut dump_issue = Command::new(sukima_bin());
    dump_issue
        .args(["--dump-frame", "--cols", "120", "--rows", "30", "6"])
        .current_dir(&repo_dir)
        .env("PATH", &path_env)
        .stdin(Stdio::null());
    clear_git_env(&mut dump_issue);
    let out = dump_issue.output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plain = sukima_core::ansi::strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(plain.contains("Issue #6"), "plain:\n{plain}");
    assert!(!plain.contains("2 Diff"), "plain:\n{plain}");
    let log = fs::read_to_string(&gh_log).unwrap();
    assert!(!log.contains("pr checks"), "gh.log:\n{log}");

    // 3. Static `sukima acme/api#7` and `--dump-frame acme/api#7` upgrade from Issue shorthand to full PR.
    let mut static_pr = Command::new(sukima_bin());
    static_pr
        .arg("acme/api#7")
        .current_dir(&repo_dir)
        .env("PATH", &path_env)
        .stdin(Stdio::null());
    clear_git_env(&mut static_pr);
    let out = static_pr.output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = sukima_core::ansi::strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(stdout.contains("PR #7"), "stdout:\n{stdout}");
    assert!(stdout.contains("feat/auto"), "stdout:\n{stdout}");

    let mut dump_pr = Command::new(sukima_bin());
    dump_pr
        .args([
            "--dump-frame",
            "--cols",
            "120",
            "--rows",
            "30",
            "acme/api#7",
        ])
        .current_dir(&repo_dir)
        .env("PATH", &path_env)
        .stdin(Stdio::null());
    clear_git_env(&mut dump_pr);
    let out = dump_pr.output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plain = sukima_core::ansi::strip_ansi(&String::from_utf8_lossy(&out.stdout));
    assert!(plain.contains("PR #7"), "plain:\n{plain}");
    assert!(plain.contains("feat/auto"), "plain:\n{plain}");
    assert!(plain.contains("2 Diff"), "plain:\n{plain}");
    assert!(plain.contains("1/1 checks passed"), "plain:\n{plain}");

    // 4. Non-existent number surfaces the fallback `gh issue view` error cleanly.
    let mut missing = Command::new(sukima_bin());
    missing
        .arg("999")
        .current_dir(&repo_dir)
        .env("PATH", &path_env)
        .stdin(Stdio::null());
    clear_git_env(&mut missing);
    let out = missing.output().unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Could not resolve to an issue or pull request"),
        "stderr:\n{stderr}"
    );
}
