# Hokan 0.1.3

This release refreshes dependencies across the Rust crate and documentation site
and resolves reliability, terminal lifecycle, shell integration, safety, and AI
provider bugs found during a comprehensive codebase audit.

- Terminal lifecycle and PTY stability: re-anchor the cursor reliably after
  `SIGCONT`/`SIGWINCH` even when terminal dimensions do not change (notably on
  Linux), preserve trailing PTY bytes across `EIO`, fix render-gate, decoder,
  terminal model, and compositor synchronization edge cases, and prevent
  narrow-surface and UTF-8 boundary panics.
- Shell integration: add `vicmd` bindings in Zsh, support array-valued
  `PROMPT_COMMAND` and re-assert the `PS1` marker in Bash, and preserve command
  exit status across `fish_prompt` in Fish.
- Lexer, safety classifier, and completion: harden lexing for newlines,
  comments, ANSI-C quotes, and command wrappers; tighten high-risk detection for
  subshells, `find -exec`, `kill` signals, and `sh -ec`; enforce
  `EDIT_MAX_BYTES`; and fix completion provider edge cases.
- CLI, history, and configuration: fix `Ctrl-C` cancellation during secret
  entry in the setup wizard, managed rc-block range editing, history pruning
  order and Zsh history import, JSONC nesting depth limits, and
  doctor/config/updater checks.
- AI providers: fix ChatGPT Codex OAuth SSE streaming, Gemini Code Assist
  thought-part filtering and operation URL validation, and Anthropic text-block
  handling.
- Dependency maintenance and release automation: update Rust dependencies
  (replacing yanked `serde 1.0.229` with `1.0.230` and updating `sha2`, `vt100`,
  `tokio`, `clap`, `nix`, `toml`, `regex`, and dev-dependencies) within the Rust
  1.96 compatibility boundary, upgrade the documentation site to `svedocs 0.5.0`
  and SvelteKit 3 with zero audit vulnerabilities, and synchronize stable
  releases to `backrunner/homebrew-tap`.

## Upgrade

```sh
hokan upgrade --channel stable --yes
```

Restart Hokan to use the new version. Release downloads include macOS and Linux
archives for x86_64 and aarch64, SPDX SBOMs, the installer, SHA-256 checksums,
and an Ed25519 signature for the checksum manifest.
