# sukima (隙間)

A fast, modern terminal TUI viewer for **GitHub Pull Requests**, **GitHub Issues**, **Linear Issues**, and **Markdown files** (local `.md` & GitHub blobs) — built in Rust with first-class **Rex**, **tmux**, and native **macOS (`SukimaOpener.app`)** integrations.

Open a side-pane rift right next to your terminal or AI coding agent instead of losing focus to 50 duplicate browser tabs.

<p align="center">
  <img src="docs/demo.gif" alt="sukima demo: modern split-pane PR Overview with pill tabs, structured TrueColor Diff with inline review threads, multi-line visual selection, pending inline drafts, floating Pull Request Review modal, Changed Files diffstat picker, live floating search, Quick Jump Command Palette, Linear Blocked by/Blocking view, and floating shortcuts modal" width="900">
  <br>
  <sub><em>Pick a PR or Linear link from your terminal → modern pill-tab PR Overview → structured Diff with inline threads, multi-line <code>V</code> review drafts &amp; floating <code>R</code> Review submit modal → floating Changed Files (<code>f</code>) &amp; live <code>/</code> Search → <code>O</code> Quick Jump Command Palette → Linear <code>Blocked by</code>/<code>Blocking</code> view.</em></sub>
</p>

## Features

- **Modern floating TUI & terminal native**:
  - **Floating rounded modals with soft drop shadows** over dimmed backdrops: `O` / `Ctrl-k` **Quick Jump Command Palette** (live target preview badge + fuzzy Linked & Recent picker), top-right docked **live incremental `/` search** (highlights as you type, `Esc` restores scroll), floating **`l` Links** & **`f` Changed Files** pickers (with 5-block GitHub-style `■■■□□` diffstat bars + per-file thread/draft badges), **`R` PR Review** modal, and **`?` Shortcuts** modal
  - **Modern chrome**: pill-tab header with semantic type glyphs (`⎇` / `◈` / `⊙` / `▤`), back-stack pill, pending review counter badge, keycap-styled bottom bar, and semantic colored status toasts
  - **DEC Mode 2026** synchronized output (tear-free atomic frame rendering)
  - **24-bit TrueColor** semantic badges using exact Linear & GitHub hex colors
  - **SGR underline styles** (colored dotted/curly underlines), italic, strikethrough
  - **OSC 8** clickable hyperlinks cleanly preserved across line wraps
  - **Kitty Graphics Protocol** inline images & **Mermaid diagrams** (async download, cross-platform PNG/JPEG/WebP/GIF decoding, external `mmdc` Mermaid-to-PNG rendering with persistent disk cache & raw-code fallback, vertical viewport cropping, real pixel-aspect cell sizing, GPU texture cache)
  - **OSC 52** clipboard copy (works seamlessly over remote SSH / Rex sessions)
  - **SGR 1006** mouse wheel scrolling + click-to-focus diff lines (`m` toggles for text selection)
- **Rich PR Review, Linear & Markdown workflows**:
  - **Full PR Review Mode**: `1` Overview (with live **Checks summary pill** in the header card), `2`/`d` interactive **Structured Diff** (line cursor, auto-folded lockfiles/generated files with `z` per-file fold toggle, `[test]`/`[gen]` file badges, inline GitHub `reviewThreads`, multi-line `V` hunk range selection, local `[PENDING]` inline comments & thread replies via `$EDITOR`, **`a` Send-to-Agent** straight into the companion Rex pane, and `R` batch **Approve / Request Changes / Comment** submit modal), `3` Checks (with pass/fail/pending status badge in the tab bar) — **prefetched concurrently in the background** with epoch/generation guards, manual `r` refresh by default (zero idle API load; optional background polling via `refresh_interval_secs`), and auto-revalidation of PR Diff/Checks when Overview updates
  - **Linear Issues**: direct **GraphQL API** (via `LINEAR_API_KEY` or `linear auth token`) showing **color label pills**, **`Blocked by`**, **`Blocking`**, **`Sub-issues`**, dedicated **`Pull Requests`** section with live PR status pills, and cycle-safe threaded comments
  - **Markdown viewer**: view local `.md` files (`sukima README.md`, `file:///.../plan.md#L15`, with **2s live-reload**, relative Kitty inline images, and `e` to edit in `$EDITOR`) and GitHub `blob/.../*.md` files (works on private repos via `gh`)
  - `[` / `]` jump between comments or review threads, `t` toggle collapsed bot/noise comments (or resolved review threads in Diff)
  - `O` / `:` / `Ctrl-k` Quick Jump Command Palette (`DEV-1234`, bare `1234`, `#42`, `PR#42`, `issue#42`, `owner/repo!42`, `README.md`, URL, or fuzzy search over linked/recent items), `l` floating linked-items picker, `Backspace` navigates back (persisted across invocations)
  - `o` smart external open (deduplicates & focuses existing Chrome tabs on macOS; opens local `.md` in your configured Markdown app)
- **Zero-config providers**:
  - **GitHub**: uses `gh` CLI (reuses existing auth, 2FA, and GitHub Enterprise config — zero extra diff binaries required)
  - **Linear**: direct **GraphQL API** via `LINEAR_API_KEY` or `linear auth token`, with automatic fallback to `@schpet/linear-cli`
- **Single binary for everything**: TUI viewer (`sukima <target>`), multiplexer pane reuse (`sukima open`), browser tab dedup (`sukima browser`), screen link extraction (`sukima extract`), setup helpers (`sukima setup`), and diagnostics (`sukima doctor`).

## Installation

### From source

```bash
# Install directly from GitHub
cargo install --git https://github.com/hongqn/sukima sukima

# Or from a local clone (runs full verification and installs to ~/.local/bin/sukima)
git clone https://github.com/hongqn/sukima.git
cd sukima
cargo xtask install
```

### Prerequisites

- **GitHub**: [`gh`](https://cli.github.com/) (`gh auth login`)
- **Linear**: set `LINEAR_API_KEY` **or** install [`@schpet/linear-cli`](https://github.com/schpet/linear-cli)

## Quick Start

```bash
# View a GitHub PR, GitHub Issue, GitHub Markdown blob, Linear Issue, or local `.md` file
sukima https://github.com/owner/repo/pull/42
sukima PR#42                                  # infers owner/repo from current git repo
sukima 42                                     # 42, #42, and owner/repo#42 auto-resolve to PR or Issue
sukima issue#12                               # also supports pr/42, !42, owner/repo!42
sukima https://linear.app/acme/issue/DEV-123
sukima DEV-123
sukima README.md                              # local .md with 2s live-reload & `e` to edit
sukima https://github.com/owner/repo/blob/main/docs/ARCHITECTURE.md

# Open in a reusable right-hand split pane (auto-detects Rex or tmux)
sukima open PR#42
sukima open https://github.com/owner/repo/pull/42

# Extract GitHub/Linear links from stdin (for Rex, tmux, fzf)
pbpaste | sukima extract --format json

# Focus existing Chrome tab (or open a new one)
sukima browser https://github.com/owner/repo/pull/42

# Check environment & dependencies
sukima doctor
```

## Keybindings

| Key | Action |
| --- | --- |
| `j` / `k` / `↑` / `↓` / wheel | Scroll line by line |
| `Space` / `b` / `Ctrl-d` / `Ctrl-u` | Page / half-page scroll |
| `g` / `G` | Top / bottom |
| `]` / `[` | Next / previous comment |
| `1` / `2` (`d`) / `3` | PR tabs: Overview / Diff / Checks |
| `f` / `z` | Floating Changed Files modal (with diffstat, `[test]`/`[gen]` badges & review counts) / fold-unfold current file (PR Diff) |
| `V` / `c` / `a` / `x` / `C` (Diff) | Multi-line range select / inline draft / send selection to Agent pane / delete draft / top-level PR comment |
| `R` (PR) | Floating Review modal (`1`/`2`/`3`: Comment/Approve/Request Changes, `e`: edit, `d`: delete, `a`: send notes to Agent, `S`: submit) |
| `/` / `n` / `N` / `Esc` | Live floating incremental search / next / prev / cancel & restore scroll |
| `O` / `:` / `Ctrl-k` | Floating **Quick Jump Command Palette** (ID, URL, or fuzzy filter over linked & recent items) |
| `l` / `Backspace` | Floating linked Issue / PR / `.md` picker / go back in history |
| `c` / `e` | Post comment via `$EDITOR` / edit local `.md` file via `$EDITOR` |
| `t` | Toggle collapsed bot/noise comments (or resolved review threads in PR Diff) |
| `i` / `m` | Toggle inline Kitty images / mouse wheel |
| `y` / `o` / `r` / `?` / `q` | Copy URL (OSC 52) / open browser / refresh / shortcuts help / quit |

## Integrations

**No third-party macOS automation apps required.** You get the full TUI, pane reuse, browser tab deduplication, keyboard-driven link picking, and native `Cmd+Click` interception (`SukimaOpener.app`) out of the box.

### 1. Rex — Keyboard Screen Link Picker (Zero extra tools)

```bash
sukima setup rex --write
```

Add to `~/.config/rex/init.lua`:

```lua
local sukima = dofile(os.getenv("HOME") .. "/.config/sukima/rex.lua")
sukima.setup() -- binds Cmd+Shift+O to extract links/IDs from the screen and open a split pane
```

### 2. tmux — Screen Link Picker (with `fzf`)

```bash
sukima setup tmux   # prints the ~/.tmux.conf binding (Prefix + O)
```

### 3. Optional: Intercept `Cmd+Click` in Rex (macOS)

Because Rex's `terminal.url_clicked` event is currently notify-only (it cannot suppress opening the default browser/app), intercepting mouse `Cmd+Click` on links and `.md` files uses a macOS URL/document router.

**Option A — Native `SukimaOpener.app` (Recommended, zero third-party apps)**

Handles **both** `http/https` (GitHub PR/Issue/Markdown + Linear) **and** local `.md` files in one tiny `LSUIElement` app (no Dock/menu-bar icon, auto-exits after 15s idle, reads `~/.config/sukima/config.toml`):

```bash
sukima setup macos-opener --write
```

Then set `SukimaOpener` as your default web browser (System Settings → Desktop & Dock → Default web browser) and/or default `.md` viewer (Finder → Get Info on a `.md` file → Open with → Change All). Non-work URLs and non-Rex `.md` files forward straight to `browser_bundle` and `markdown_app_bundle`.

**Option B — Hammerspoon (if you already use Hammerspoon)**

```bash
sukima setup hammerspoon --write
```

Add to `~/.hammerspoon/init.lua`:

```lua
local sukima = dofile(os.getenv("HOME") .. "/.config/sukima/hammerspoon.lua")
sukima.install({ browser_bundle = "com.google.Chrome" })
```

**Option C — Finicky** (`~/.finicky.js` — lightweight alternative if you already use Finicky)

```js
const isTracked = (url) =>
  /^https?:\/\/github\.com\/[^/]+\/[^/]+\/(pull|issues)\/\d+/.test(url) ||
  /^https?:\/\/github\.com\/[^/]+\/[^/]+\/blob\/[^/]+\/.+\.(md|markdown)($|[?#])/i.test(url) ||
  /^https?:\/\/linear\.app\/[^/]+\/issue\/[A-Za-z][A-Za-z0-9]*-\d+/.test(url);

export default {
  defaultBrowser: "Google Chrome",
  handlers: [
    {
      match: ({ urlString, opener }) =>
        opener?.bundleId === "com.superlogical.rex" &&
        !urlString.endsWith("#sukima-browser") &&
        isTracked(urlString),
      browser: ({ urlString }) => {
        finicky.exec("~/.local/bin/sukima", ["open", urlString, "--mux", "rex"]);
        return null;
      },
    },
  ],
};
```

## Configuration (`~/.config/sukima/config.toml`)

```toml
default_linear_workspace = "acme"
viewer_label = "sukima"
split_ratio = 48
mux = "auto"      # auto | rex | tmux
browser = "auto"  # auto | chrome | system
show_images = true
mouse_wheel = true
refresh_interval_secs = 0   # remote GitHub/Linear polling in seconds (0 = manual `r` refresh; local `.md` always live-reloads every 2s)
browser_bundle = "com.google.Chrome"
markdown_app_bundle = "com.apple.TextEdit"
terminal_bundles = ["com.superlogical.rex"]

# Dynamic Rex pane icons via OSC 7501 (set mode = "off" to disable, or e.g. "aside" for a fixed icon)
[rex_icons]
mode = "auto"      # auto | off | <app-id>
github = "github"
diff = "hunk"
linear = "task"
markdown = "bat"
fallback = "browser"

# Collapse noisy bot comments by default (press `t` to expand)
[[collapse_rules]]
author = "vercel"
body_contains = "Deployment"
label = "Vercel deploy"
```

## Verification & Architecture

`sukima` follows a strict **Functional Core / Imperative Shell** architecture with multi-layered verification (see [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)):

- `cargo xtask verify` — `rustfmt`, `clippy -D warnings` (enforcing zero IO and `#![forbid(unsafe_code)]` in `sukima-core`), unit tests, `proptest` property tests, `insta` snapshots, and end-to-end tests.
- `cargo xtask kani` — Kani bounded model-checking proofs (Linear token URL security policy, safe pane reuse, OSC 8 wrap closure, cycle-safe comment threading, Kitty chunk framing & viewport bounds).
- `cargo xtask model` — TLA+ / TLC model checking of `spec/ViewerState.tla` (`Fixed.cfg` proves no stale async overwrites; `Naive.cfg` must still catch the race).
- `cargo xtask mutants` — Mutation testing of `sukima-core` with `cargo-mutants`.

## License

MIT — see [LICENSE](LICENSE).
