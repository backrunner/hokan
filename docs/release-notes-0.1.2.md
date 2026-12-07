# Hokan 0.1.2

Terminal tabs in Cursor, VS Code, and other terminals now show what each
session is actually running instead of `hokan`, and keep working-directory
descriptions and split-terminal inheritance synchronized.

- Hokan publishes sanitized command summaries by default (`ui.title_mode =
  "command"`, for example `npm run dev`, `cargo test`, `python3 app.py`, or
  `ssh deploy@prod`) while stripping environment assignments, URLs, credentials,
  and sensitive flags. Set `ui.title_mode = "process"` for bare executable
  names only, or `ui.sync_title = false` to disable Hokan title sync; both
  settings reload live.
- `hokan install` detects installed VS Code-family editors (Cursor, VS Code,
  VS Code Insiders, VSCodium, Windsurf, Kiro, Trae, and Antigravity) and safely
  sets `"terminal.integrated.tabs.title": "${sequence}"` when unset or still
  `"${process}"`, preserving JSONC comments and custom values. Pass
  `--skip-editor-title` to opt out. `hokan doctor` reports editor tab-title
  readiness under `editor title`.
- Hokan synchronizes shell working directories via standard `OSC 7` and, inside
  VS Code / Cursor automatic shell-integration injection, emits trusted
  `OSC 633;P;Cwd` updates while isolating `VSCODE_NONCE` from child commands.
- Process-group title fallback now tracks active pipeline members even after
  the process-group leader exits (for example `cat file | less`), uses direct
  `/proc` inspection and `/proc/self/comm` updates on Linux, and no longer lets
  `OSC 1` icon titles or empty `OSC 0`/`OSC 2` payloads suppress title sync.
- Updates `serde_json` to `1.0.157` (addressing RUSTSEC-2026-0649 and
  RUSTSEC-2026-0650) and replaces the yanked `pin-project-lite` release.

## Upgrade

```sh
hokan upgrade --channel stable --yes
```

Restart Hokan to use the new version. To apply the editor tab-title setting to
existing Cursor or VS Code installations, run `hokan install` once after
upgrading and open a new terminal tab. Release downloads include macOS and
Linux archives for x86_64 and aarch64, SPDX SBOMs, the installer, SHA-256
checksums, and an Ed25519 signature for the checksum manifest.
