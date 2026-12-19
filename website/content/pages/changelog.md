---
title: Changelog
description: Hokan release notes covering completion speed and accuracy, shell integration, and updates.
---

## v0.1.3

This release updates dependencies across the Rust crate and documentation site
and fixes terminal lifecycle, shell integration, safety, CLI, and AI provider
bugs identified in a full codebase audit.

- Re-anchor the cursor reliably after `SIGCONT`/`SIGWINCH` when terminal
  dimensions do not change (including Linux), preserve trailing PTY bytes across
  `EIO`, fix render-gate/decoder/compositor sync edge cases, and prevent
  narrow-surface and UTF-8 boundary panics.
- Improve shell integration with Zsh `vicmd` bindings, Bash array
  `PROMPT_COMMAND` support and `PS1` marker re-assertion, and Fish exit-status
  preservation across `fish_prompt`.
- Harden shell lexing (newlines, comments, ANSI-C quotes, wrappers), tighten
  safety checks (`find -exec`, subshells, `kill` signals, `sh -ec`), and fix
  wizard `Ctrl-C` handling, rc-block editing, history pruning/import, JSONC
  depth limits, and doctor/updater checks.
- Fix ChatGPT Codex OAuth SSE streaming, Gemini Code Assist thought-part
  filtering and operation URL validation, and Anthropic text-block handling.
- Update Rust dependencies within Rust 1.96 compatibility (including replacing
  yanked `serde 1.0.229` with `1.0.230`), upgrade the docs site to `svedocs
  0.5.0` and SvelteKit 3, and automate Homebrew tap sync on stable releases.

Existing installations can update with `hokan upgrade --channel stable --yes`.
Restart Hokan to use the new binary.
[Release downloads](https://github.com/backrunner/hokan/releases/tag/v0.1.3)

## v0.1.2

Terminal tabs in Cursor, VS Code, and other terminals now show what each
session is actually running instead of `hokan`, while keeping working-directory
descriptions and split-terminal inheritance synchronized.

- Publish sanitized command summaries by default (`ui.title_mode = "command"`,
  such as `npm run dev`, `cargo test`, or `python3 app.py`), stripping env
  assignments, URLs, credentials, and sensitive flags. Use `"process"` for
  executable names only or `sync_title = false` to disable.
- `hokan install` detects installed Cursor / VS Code-family editors and safely
  sets `"terminal.integrated.tabs.title": "${sequence}"` when unset or still
  `"${process}"` (pass `--skip-editor-title` to opt out); `hokan doctor`
  checks editor title readiness.
- Synchronize working directories via `OSC 7` and trusted VS Code / Cursor
  `OSC 633;P;Cwd` while isolating `VSCODE_NONCE` from child commands.
- Track active foreground pipeline members after leader exit, use `/proc` and
  `/proc/self/comm` on Linux, and prevent `OSC 1` or empty titles from
  suppressing title sync.
- Update `serde_json` (`1.0.157`, fixing RUSTSEC-2026-0649 and
  RUSTSEC-2026-0650) and `pin-project-lite`.

Existing installations can update with `hokan upgrade --channel stable --yes`.
Restart Hokan and run `hokan install` once to apply editor tab-title settings.
[Release downloads](https://github.com/backrunner/hokan/releases/tag/v0.1.2)

## v0.1.1

File, executable, and history suggestions appear sooner while typing. In a
native macOS zsh benchmark with 2,000 files, the 95th-percentile time from
input to a matching suggestion fell from 32.4 ms to 17.4 ms.

- History and executable lookups use prefix indexes. Candidate limits apply
  after ranking so a relevant history entry can reach the top of the list.
- Long command signatures with wrapped help text appear in suggestions. Cargo
  uses its installed command list to filter entries from older manuals.
- Concurrent shell sessions preserve history during pruning and compaction.
  A session can still open when its history directory is inaccessible.
- Concurrent setup and credential changes preserve each other's updates.
  The installer also checks destination paths before downloading.

Existing installations can update with `hokan upgrade --channel stable --yes`.
Restart Hokan to use the new binary. [Release downloads](https://github.com/backrunner/hokan/releases/tag/v0.1.1)

## v0.1.0

The first stable release includes the CLI help improvements from beta.17 and
strengthens input ownership and filesystem completion.

- Only known local-path arguments trigger filesystem completion. Package names,
  repository and image names, expressions, and unknown command arguments no longer
  cause directory scans merely because they contain a slash. Known file slots
  and redirections retain completion; native shell Tab remains available when
  no Hokan menu is open.
- Completion tasks, AI results, pending Tab actions, and confirmations belong to
  one prompt. Late results cannot act on a later prompt, and foreground programs
  receive their own input.
- Track split and late terminal color replies across program exit, with a
  two-second grace period, while preserving replies for active programs.
- Offer explicit spelling and parent-path repairs. Accepting a repair only fills
  the command; it never creates directories or executes the correction.
- Probe command help with the interactive shell PATH and invalidate cached help
  when PATH or the executable changes.
- Handle duplicate shell notifications without disrupting history, and keep
  recoverable protocol diagnostics in opt-in logs.
- Refresh dependencies within the Rust 1.96 compatibility boundary.

Existing beta users can move to stable with:

```sh
hokan upgrade --channel stable --yes
```

Restart Hokan after updating. Future updates follow the installed binary's
stable channel. Configuration and history are retained. Certification remains
limited to the [tested environments](/docs/reference/compatibility).

The [GitHub release](https://github.com/backrunner/hokan/releases/tag/v0.1.0)
contains macOS and Linux archives for x86_64 and aarch64, SPDX SBOMs, SHA-256
checksums, and the pinned-key Ed25519 checksum signature.

## v0.1.0-beta.10

This beta fixes recommendation and terminal interaction races, and repairs
self-updates against the actual release archives.

- Keep dismissed suggestions closed until input changes or the list is reopened.
- Preserve meaningful quoted, escaped, multiline, and Unicode whitespace in
  history and completion filtering.
- Reuse substring-search state and avoid UTF-8 decoding for ASCII fuzzy
  queries when scanning large histories, while preserving Unicode matching.
- Require confirmation when a known high-risk operation appears alongside
  syntax whose risk cannot be determined.
- Reject stale cursor reports and restore terminal input modes correctly when
  a command is queued before the initial prompt.
- Finish outstanding cursor queries before restoring terminal modes on exit,
  with a bounded wait for terminals that do not respond.
- Make release archives readable by both existing updaters and the installer.
- Stage updates beside the executable, serialize concurrent installs, preserve
  the original backup, and verify the exact reported program version.
- Default new beta installations to the beta update channel, preserve explicit
  channel settings, respect automatic-update opt-outs, and throttle failed
  background retries as well as successful checks.
- Publish releases only after all archives, checksums, and SBOMs are uploaded.
- Fix flaky terminal fixtures and update the withdrawn chacha20 dependency.

Existing beta users whose configuration explicitly tracks stable can switch once:

```sh
hokan upgrade --channel beta --yes
```

Automatic updates run silently when a Hokan session starts, at most once per
configured interval (30 minutes by default). The next launch uses the updated
binary. Set `[update].enabled = false` or `HOKAN_NO_AUTO_UPDATE=1` to disable them.

If an older updater cannot replace an installation whose cache is on a different
disk, rerun the beta installer documented in the README to obtain this fix.
