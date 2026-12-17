# sukima (隙間)

A fast, modern terminal TUI viewer for **GitHub Pull Requests**, **GitHub Issues**, **Linear Issues**, and **Markdown files** (local `.md` & GitHub blobs) — built in Rust with first-class **Rex**, **tmux**, and native **macOS (`SukimaOpener.app`)** integrations.

Open a side-pane rift right next to your terminal or AI coding agent instead of losing focus to 50 duplicate browser tabs.

<p align="center">
  <img src="docs/demo.gif" alt="sukima demo: pick a GitHub PR or Linear link from your terminal, inspect overview, delta diff, changed files, CI checks, follow linked Linear issues in-place, and jump back with Backspace" width="900">
  <br>
  <sub><em>Pick a PR or Linear link from your agent terminal → inspect Overview, prefetched <code>delta</code> Diff, Files &amp; Checks → follow linked Linear issues in-place (<code>l</code>) → jump back (<code>Backspace</code>).</em></sub>
</p>

## Features

- **Modern terminal native**:
  - **DEC Mode 2026** synchronized output (tear-free atomic frame rendering)
  - **24-bit TrueColor** semantic badges using exact Linear & GitHub hex colors
  - **SGR underline styles** (colored dotted/curly underlines), italic, strikethrough
  - **OSC 8** clickable hyperlinks cleanly preserved across line wraps
  - **Kitty Graphics Protocol** inline images (async download, cross-platform PNG/JPEG/WebP/GIF decoding, real pixel-aspect cell sizing, GPU texture cache)
  - **OSC 52** clipboard copy (works seamlessly over remote SSH / Rex sessions)
  - **SGR 1006** mouse wheel scrolling with trackpad burst coalescing (`m` toggles for text selection)
- **Rich PR, Issue & Markdown workflows**:
  - PR tabs: `1` Overview, `2`/`d` interactive **Diff & Review** (line cursor, inline review threads, multi-line `V` range selection, batch pending review drafts, and `R` Approve / Request Changes / Comment submit modal), `3` Checks — **prefetched concurrently in the background** with epoch/generation guards, plus **live auto-refresh** (stale-while-revalidate, zero flicker, auto-updates PR Diff/Checks when commits or state change)
  - **Markdown viewer**: view local `.md` files (`sukima README.md`, `file:///.../plan.md#L15`, with **2s live-reload**, relative Kitty inline images, and `e` to edit in `$EDITOR`) and GitHub `blob/.../*.md` files (works on private repos via `gh`)
  - `f` changed-files jump overlay in Diff view
  - `[` / `]` jump between comments, `/` search (`n`/`N`), `t` toggle configurable collapsible bot/noise comments, `?` floating shortcuts modal
  - `l` traverse linked PRs / Issues / sub-issues / parent / branch Linear IDs / relative `.md` docs in-place, `O` / `:` / `Ctrl-k` jump directly to any issue, PR, or `.md` (`DEV-1234`, bare `1234`, `#42`, `PR#42`, `issue#42`, `owner/repo!42`, `README.md`, or URL), `Backspace` navigates back (persisted across invocations)
  - `c` post comments via `$EDITOR`, `e` edit local `.md` via `$EDITOR`
  - `o` smart external open (deduplicates & focuses existing Chrome tabs on macOS; opens local `.md` in your configured Markdown app)
- **Zero-config providers**:
  - **GitHub**: uses `gh` CLI (reuses existing auth, 2FA, and GitHub Enterprise config)
  - **Linear**: direct **GraphQL API** when `LINEAR_API_KEY` is set (fast, no Node required), with automatic fallback to `@schpet/linear-cli`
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

- **GitHub**: [`gh`](https://cli.github.com/) (`gh auth login`), optional [`delta`](https://github.com/dandavison/delta) for syntax-highlighted diffs
- **Linear**: set `LINEAR_API_KEY` **or** install [`@schpet/linear-cli`](https://github.com/schpet/linear-cli)

## Quick Start

```bash
# View a GitHub PR, GitHub Issue, GitHub Markdown blob, Linear Issue, or local `.md` file
sukima https://github.com/owner/repo/pull/42
sukima PR#42                                  # infers owner/repo from current git repo
sukima issue#12                               # also supports #42, pr/42, !42, owner/repo!42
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
| `f` | Changed files jump overlay (PR Diff) |
| `V` / `c` / `x` / `C` (Diff) | Multi-line range select / add-reply-edit inline draft / delete draft / top-level PR comment |
| `R` (PR) | Open Review modal (`1`/`2`/`3`: Comment/Approve/Request Changes, `e`: edit, `d`: delete, `S`: submit) |
| `/` / `n` / `N` / `Esc` | Search / next / prev / clear |
| `O` / `:` / `Ctrl-k` | Jump directly to any Linear issue (`DEV-123`, `123`), GitHub PR/Issue (`#42`, `PR#42`, `issue#42`, `owner/repo!42`), `.md` file, or URL |
| `l` / `Backspace` | Open linked Issue / PR / `.md` in-place / go back |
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
refresh_interval_secs = 15  # live auto-refresh interval in seconds (0 to disable; local .md uses 2s)
browser_bundle = "com.google.Chrome"
markdown_app_bundle = "com.apple.TextEdit"
terminal_bundles = ["com.superlogical.rex"]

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
