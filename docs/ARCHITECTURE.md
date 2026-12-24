# Architecture

## Bird's-eye view

```text
  Rex Cmd+Shift+O / Hammerspoon Cmd+Click / CLI
          │
          ├── sukima extract            (stdin -> JSON targets)
          ├── sukima open <target>      (pane reuse plan -> rex/tmux split)
          ├── sukima browser <url>      (Chrome tab dedup/focus or system open)
          └── sukima <target>           (interactive TUI or static ANSI)
                    │
                    ▼
        ┌───────────────────────┐       Events        ┌──────────────────────────┐
        │   sukima (shell)      │ ──────────────────> │   sukima-core (pure)     │
        │  - crossterm TTY      │                     │  - target / auth policy  │
        │  - gh / linear CLI    │ <────────────────── │  - input state machine   │
        │  - Linear GraphQL     │       Effects       │  - markdown / ansi / TUI │
        │  - HTTP + image crate │                     │  - kitty / DEC 2026      │
        │  - mmdc -> PNG cache  │                     │  - pane reuse policy     │
        └───────────────────────┘                     └──────────────────────────┘
```

The workspace is split into a pure functional core (`sukima-core`) and an imperative shell
(`sukima`). The crate boundary enforces the split: `sukima-core` cannot touch the filesystem,
network, environment, clock, stdout, or threads.

## Invariants

1. **No Linear token leakage**: `AuthToken` has no `Display` or `Serialize`, redacts `Debug`, and
   is attached to an image request only when `should_attach_linear_token(url)` proves the URL uses
   `https://` with no userinfo and a host equal to `linear.app` or a `*.linear.app` subdomain.
2. **Safe pane reuse**: `pane::plan_open` closes only blocks labeled with the viewer label, never
   closes the last surviving block in a window, and never chooses a closed block as the split
   anchor.
3. **No stale async overwrite & liveness**: concurrent background fetches (tab prefetches, refreshes,
   image downloads) carry `(TargetEpoch, RequestGen)`. Responses from superseded targets or
   generations are rejected, any in-flight load that finishes clears the loading indicator, and
   GitHub PR ↔ Issue reclassification cancels or starts secondary tabs atomically without leaving
   orphan loading or stale secondary state. Model: `spec/ViewerState.tla`.
4. **Total, cycle-safe comment threading**: `render::order_threaded_comments` visits every comment
   at most once and exactly once, even when parent references form cycles, with strictly bounded
   indentation depth.
5. **Well-formed ANSI & OSC 8 wrapping**: `ansi::wrap_ansi_line` closes every active OSC 8
   hyperlink and SGR attribute before line breaks and restores them on continuation lines;
   `ansi::highlight_ansi_line` preserves the exact plain text when ANSI is stripped.
6. **Valid Kitty Graphics framing & viewport geometry**: `kitty::calc_cell_box` never overflows or
   divides by zero; `kitty::encode_transmit_chunks` emits valid `m=1..0` 4096-byte chunks whose
   concatenation equals the input; viewport placements stay strictly within the body rows and
   frames always wrap writes in balanced DEC 2026 begin/end sequences.
7. **Chunk-invariant, panic-free input parsing**: `input::InputParser` produces identical events
   regardless of how a byte stream is chunked, handles truncated/malformed escape sequences without
   panicking, and keeps its internal buffer strictly bounded.
8. **Pure core**: `sukima-core` has `#![forbid(unsafe_code)]` and clippy-enforced IO bans.
9. **Single-source-of-truth Rex environment**: all `REX_BLOCK` / `REX_SESSION` / `REX_SERVER`
   lookups and local-vs-remote Rex GUI client detection live exclusively in `crates/sukima/src/rex_env.rs`
   (enforced by an automated source-tree test).

## Assurance

What holds each invariant up, and what is only assumed. Keep this table current as invariants or
checks evolve.

| Invariant | Enforced by | Checked by |
| --- | --- | --- |
| No Linear token leakage | `AuthToken` (no `Display`/`Serialize`, redacted `Debug`); `should_attach_linear_token` strict HTTPS host parser | Kani `linear_token_never_attaches_to_untrusted_host`; `proptest` cross-checked against `url::Url`; e2e HTTP server test |
| Safe pane reuse | `pane::plan_open` pure planner | Kani `pane_plan_preserves_window_and_valid_anchor`; unit tests; mutants |
| No stale async overwrite & liveness | `AppState` monotonic `TargetEpoch` + `RequestGen` | TLC on `spec/ViewerState.tla` (`Fixed.cfg` holds, `Naive.cfg` fails); replayed counterexample simulation tests in `app.rs`; mutants |
| Cycle-safe comment threading | `order_threaded_comments` visited set + depth clamp | Kani `threaded_comments_visit_every_node_once_even_with_cycles`; unit tests; mutants |
| Well-formed ANSI & OSC 8 wrapping | `wrap_ansi_line` & `highlight_ansi_line` state tracking | Kani `wrapped_lines_always_close_osc8`; `proptest` plain-text preservation & width bounds; `insta` snapshots |
| Valid Kitty framing & geometry | `calc_cell_box`, `encode_transmit_chunks`, viewport filter | Kani `cell_box_never_overflows_or_exceeds_bounds`, `kitty_chunks_roundtrip_and_terminate`; unit tests |
| Chunk-invariant input parsing | `InputParser` bounded state machine | `proptest` arbitrary chunk-split equivalence & adversarial bytes; unit tests; mutants |
| Pure, unsafe-free core | `crates/sukima-core/clippy.toml` + `#![forbid(unsafe_code)]` | `cargo xtask verify` (clippy `-D warnings`) |
| Single-source Rex env & remote forwarding | `crates/sukima/src/rex_env.rs` + `pane::is_remote_rex_client_json` | Source guardrail unit test; remote Rex `browser` e2e test |
| Interactive TUI & Mermaid runtime loop | DEC 2026 sync frames + `mmdc` disk cache + Kitty graphics | Real PTY interactive e2e test (`crates/sukima/tests/e2e.rs`) + `--dump-frame` |

### Assumed, not checked

- **External CLIs (`gh`, `linear`, `delta`, `rex`, `tmux`)** honour their documented JSON/stdout
  formats and manage their own authentication.
- **Terminal emulator** implements DEC 2026, OSC 8, OSC 52, SGR 1006 mouse, and Kitty Graphics
  according to spec.
- **Bounds**: Kani verifies within finite array/string bounds, `proptest` samples randomly, and TLC
  explores a finite number of targets, tabs, and generations.

## Testing

- `cargo xtask verify`: fmt, clippy `-D warnings`, all unit/property/snapshot/e2e tests.
- `cargo xtask kani`: bounded model-checking proofs in `sukima-core`.
- `cargo xtask model`: TLC on `spec/ViewerState.tla` (`Fixed.cfg` must hold, `Naive.cfg` must fail).
- `cargo xtask mutants`: mutation testing of `sukima-core` (0 surviving mutants target).
