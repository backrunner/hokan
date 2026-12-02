# Hokan 0.1.1

Hokan shows matching commands and paths sooner while typing. In a native macOS
zsh benchmark with 2,000 files, the 95th-percentile time from input to a
matching suggestion fell from 32.4 ms to 17.4 ms across three paired release
build runs.

- History and PATH completion use prefix indexes. Directory scans make fewer
  filesystem calls and stop when a newer edit supersedes the query. Candidate
  limits apply after ranking and deduplication.
- History follows the directory where a command ran, including when a shell
  uses a symlink. Path suggestions account for directory search permission.
  Completions respect Unicode grapheme boundaries when editing the line.
- Command help recognizes wrapped signatures such as `claude mcp add`. Cargo
  uses its installed command list to filter stale manual entries while keeping
  locally installed extensions available.
- Concurrent shells can prune and compact history while other sessions append
  commands. A session can start with in-memory history if its state directory
  is unavailable. Duplicate zsh command-start notifications are handled across
  compound commands.
- Configuration writes, credential refreshes, and shell integration updates
  preserve concurrent changes. Local completion reads are bounded, and
  background command probes honor their timeouts when helpers keep pipes open.
- The installer validates its destination paths and stages file replacements.
  This release also updates the URL parser, signature verification dependencies,
  and Unix filesystem dependencies.

## Upgrade

```sh
hokan upgrade --channel stable --yes
```

Restart Hokan to use the new version. Release downloads include macOS and Linux
archives for x86_64 and aarch64, SPDX SBOMs, the installer, SHA-256 checksums,
and an Ed25519 signature for the checksum manifest.
