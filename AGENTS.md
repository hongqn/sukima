# sukima

Modern terminal TUI viewer for GitHub PRs, GitHub Issues, and Linear Issues with first-class Rex,
tmux, and macOS Hammerspoon integrations. What and why: [README.md](README.md). How the code fits
together: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Checks

`cargo xtask verify` (fmt, clippy `-D warnings`, all tests) is done-or-not: a change is done when
it is green. The pre-commit hook runs it after gitleaks; run `cargo xtask hooks` once per clone.
`cargo xtask fmt` formats. `cargo xtask deploy` verifies once, builds release once, installs
locally, and pushes to any remote Rex hosts configured in `~/.config/sukima/deploy.toml`.

Tight loops: `cargo test -p sukima-core` (pure core, <1 s), `cargo test -p sukima --test e2e` (real
binary against fake `gh`/`linear`/`rex` CLIs and local HTTP server).

Deeper checks, by what you changed:

- Any decision, parser, or layout logic in `sukima-core`: `cargo xtask mutants`. Every surviving
  mutant is behaviour no test pins down; add the test.
- URL auth policy (`target.rs`), pane safety (`pane.rs`), Kitty geometry/chunking (`kitty.rs`),
  OSC 8 wrapping (`ansi.rs`), or comment threading (`render.rs`): `cargo xtask kani`.
- Async tab prefetching, target navigation, refresh, or image arrival in `app.rs`: update
  `spec/ViewerState.tla` and run `cargo xtask model`.
- Rendered cards, tables, or `extract` / `setup` outputs: review snapshots (`cargo insta review`).

## When something goes wrong

Make it go red first. Before fixing a bug, add the check that catches it (test, property, snapshot,
Kani proof, or TLA+ model invariant), watch it fail, then fix.

## Map

- `crates/sukima-core/`: pure functional core, no IO (`crates/sukima-core/clippy.toml` bans IO,
  `#![forbid(unsafe_code)]`).
  - `secret.rs`: `AuthToken` (no `Display`, redacted `Debug`, no `Serialize`).
  - `target.rs`: GitHub PR/Issue & Linear URL/ID parsing, canonical keys, text extraction, and
    strict HTTPS hostname auth policy (`should_attach_linear_token`).
  - `config.rs`: `config.toml` parsing, collapsible bot/noise comment rules, ignored ID prefixes.
  - `input.rs`: streaming byte-level terminal input state machine (UTF-8, CSI, SGR 1006 mouse wheel
    burst coalescing).
  - `ansi.rs`: CJK width-aware wrapping and search highlighting that preserve SGR and OSC 8 links.
  - `markdown.rs` / `render.rs`: `pulldown-cmark` renderer, Unicode tables, PR/Issue/Linear cards,
    cycle-safe threaded comment ordering, diff file parser & indexer.
  - `kitty.rs`: Kitty Graphics Protocol 4096-byte chunk encoder, pixel-aspect cell sizing, vertical
    source-rect viewport cropping, DEC 2026 atomic frame assembly & placement bounds.
  - `pane.rs`: pure split-pane reuse & layout plan (never closes the last block in a window),
    companion Agent pane selection, and local-vs-remote Rex GUI client detection.
  - `app/`: Elm-style TUI state machine (`mod.rs` state & transitions, `input.rs` key/mouse
    routing, `overlay.rs` floating modals, `chrome.rs` header/footer bars, `tests.rs`) with
    monotonic `TargetEpoch` / `RequestGen` guarding against stale async responses.
- `crates/sukima/`: imperative shell, single binary (`sukima`). Runs `gh`, `@schpet/linear-cli`,
  Linear GraphQL HTTP API, `delta`, `mmdc` (with disk cache), `rex`/`tmux` (via single-source
  `rex_env.rs`), Chrome AppleScript tab dedup + remote Rex forwarding, `crossterm` TUI (plus
  `--dump-frame` headless preview), cross-platform `image` decoding, `setup`, and `doctor`.
  `unsafe` lives only in `tty_size.rs` (`ioctl(TIOCGWINSZ)`), with `// SAFETY:` comments.
- `spec/`: TLA+ model (`ViewerState.tla`, `Fixed.cfg`, `Naive.cfg`).
- `integrations/`: minimal thin Lua glue for Rex and Hammerspoon.
- `xtask/`: repository automation.

## Rules

- Every decision, parser, renderer, and protocol encoder lives in `sukima-core` with tests. New
  external side effects become an explicit `Effect` or shell adapter.
- Everything is English: UI text, code, comments, and docs.
- Update `README.md` when user-visible behaviour changes, and `docs/ARCHITECTURE.md` when a module's
  job or an invariant changes.
