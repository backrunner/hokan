<div align="center">

# Hokan

**Shell-aware inline completion for real terminals.**

[![CI](https://github.com/backrunner/hokan/actions/workflows/ci.yml/badge.svg)](https://github.com/backrunner/hokan/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/backrunner/hokan?include_prereleases&sort=semver)](https://github.com/backrunner/hokan/releases)
[![License: BSD-3-Clause](https://img.shields.io/badge/license-BSD--3--Clause-blue.svg)](LICENSE)
[![Rust 1.96+](https://img.shields.io/badge/rust-1.96%2B-orange.svg)](rust-toolchain.toml)
[![macOS and Linux](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey.svg)](docs/compatibility.md)

</div>

Hokan wraps your real zsh, bash, or fish shell in a PTY and renders a compact
completion overlay inside the current terminal. It combines shell history,
command recipes, files, project scripts, Git state, aliases, functions, man
pages, and explicitly requested AI suggestions without replacing your prompt
or launching a GUI.

Hokan `0.1.2` is the current stable release. The core terminal recovery
path is covered by real PTY tests, while several terminal, SSH, tmux, fish, and
cross-platform combinations still require release certification. See the
[compatibility matrix](docs/compatibility.md) for the exact status.

## Quick start

Install Hokan on macOS or Linux. The installer detects the OS, CPU
architecture, and current shell; verifies the release against `SHA256SUMS`;
installs into your home directory; and runs `hokan install`.

```bash
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/backrunner/hokan/releases/download/v0.1.2/hokan-installer.sh \
  | HOKAN_VERSION=0.1.2 sh
```

Open a new terminal, or restart the current shell:

```bash
exec "$SHELL" -l
```

Then verify the environment:

```bash
hokan --version
hokan doctor
```

`hokan --version` and its short form `hokan -V` print the installed version.

The default installation uses `~/.local/bin/hokan` and
`~/.local/share/man/man1/hokan.1`. It does not require `sudo`.

Prefer an on-demand `hk` command instead of automatic startup:

```bash
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/backrunner/hokan/releases/download/v0.1.2/hokan-installer.sh \
  | HOKAN_VERSION=0.1.2 HOKAN_ON_DEMAND=1 sh
```

## Why Hokan

- **Your shell stays real.** Hokan launches the actual zsh, bash, or fish and
  passes prompt output, themes, Nerd Font glyphs, colors, and control sequences
  through the PTY.
- **Suggestions understand context.** Ranking uses history, previous command
  transitions, failures, project type, Git state, aliases, functions, package
  scripts, files, PIDs, network interfaces, and command argument slots.
- **Selection remains deliberate.** `Tab` inserts text and never executes it.
  High-risk generated commands require a second confirmation before execution.
- **AI is optional and explicit.** Natural language is recognized locally. A
  network request happens only after you select the AI action, and the result
  is inserted for review rather than executed.
- **Terminal recovery is a first-class feature.** Hokan avoids the alternate
  screen, restores terminal state after signals and failures, and falls back
  safely when synchronized output is unavailable.
- **No account or telemetry is required.** Local completion works offline, and
  diagnostic logging is disabled by default.

## Install command

If the binary is already available, install shell integration with:

```bash
hokan install
```

Hokan detects `$SHELL`, writes a versioned managed block at the beginning of
the appropriate rc file, and creates a backup before changing an existing
file. Re-running the command is idempotent and upgrades older managed blocks.

| Shell | Default rc file |
| --- | --- |
| zsh | `${ZDOTDIR:-$HOME}/.zshrc` |
| bash on macOS | `~/.bash_profile` |
| bash on Linux | `~/.bashrc` |
| fish | `${XDG_CONFIG_HOME:-~/.config}/fish/config.fish` |

Useful variants:

```bash
hokan install --shell zsh
hokan install --shell bash --rc-file ~/.bashrc
hokan install --shell fish --on-demand
```

`hokan setup` remains a compatibility alias for `hokan install`.

To bypass automatic startup for one shell process:

```bash
HOKAN_AUTO_START=0 zsh -l
```

When Hokan is already active, leave it and continue in the underlying,
unwrapped shell with:

```bash
hokan-leave
```

This is a session-scoped shell function available only inside Hokan. With an
automatic installation it returns to the shell that started Hokan; in
on-demand mode it returns to the shell that called `hk`. Plain `exit` and
`Ctrl-D` keep their normal meaning and close the current shell session.
After upgrading an existing Hokan installation, rerun `hokan install` once so
the managed startup block preserves the underlying shell for this command.

You can also skip rc-file changes and launch Hokan directly:

```bash
hokan --shell zsh
```

## Uninstall

For a release installed by the Hokan installer:

```bash
hokan uninstall
```

This removes every integration recorded by the installer, the managed binary,
the man page, and any updater backup. Hokan preserves configuration,
credentials, custom specs, history, and diagnostic logs by default.

To remove only shell integration and keep the executable:

```bash
hokan uninstall --integration-only
```

Package-manager installations remain owned by their package manager. For a
Cargo installation, remove integration first and then remove the package:

```bash
hokan uninstall
cargo uninstall hokan
```

## Install from source

Building from source requires Rust 1.96 or newer:

```bash
cargo install --git https://github.com/backrunner/hokan --locked
hokan install
```

For repository development:

```bash
cargo install --path . --locked
hokan install
```

The release installer supports these optional environment variables:

| Variable | Purpose |
| --- | --- |
| `HOKAN_VERSION` | Install an exact release such as `0.1.2` |
| `HOKAN_INSTALL_DIR` | Override the binary directory |
| `HOKAN_MAN_DIR` | Override the man-page directory |
| `HOKAN_SHELL` | Select `zsh`, `bash`, or `fish` |
| `HOKAN_RC_FILE` | Select an explicit shell rc file |
| `HOKAN_ON_DEMAND=1` | Install the `hk` command without automatic startup |

## Completion sources

Hokan merges and ranks candidates from several independent providers:

| Source | Examples |
| --- | --- |
| Shell history | zsh, bash, and fish history with fuzzy search and failure penalties |
| Command specs | Built-in recipes, flags, subcommands, argument slots, and risk levels |
| Help pages | Documented flags and subcommands from help and man pages, supplementing built-in recipes |
| Filesystem | Files, directories, executable scripts, quoting, spaces, and Unicode paths |
| Project metadata | npm, pnpm, yarn, bun, Deno, Cargo, Make, just, and workspace members |
| Git state | Contextual `init`, `clone`, `status`, `add`, `commit`, `push`, `pull`, and more |
| Shell definitions | Aliases, functions, abbreviations, and inferred function argument slots |
| System state | Running processes, PIDs, and network interfaces |
| AI action | An explicit OpenAI-compatible request selected by you |

History suggestions recheck single-path commands such as `rm -rf`, `rmdir`,
`cd`, `ls`, and `du` against the current filesystem. Once the target disappears,
the command is hidden; recreating the target makes it eligible again without
deleting its history record. Creation commands such as `mkdir` and `touch`,
dynamic shell expressions, and compound commands retain their existing behavior.

## Keys

| Key | Action |
| --- | --- |
| `Up` / `Down` | Move the selection, wrapping at either end |
| `PageUp` / `PageDown` | Move between pages, wrapping at either end |
| `Tab` | Insert the selected or highest-ranked candidate; never execute it |
| `Enter` | Run typed input, or run the explicitly selected candidate |
| `Esc` | Close the overlay or cancel an AI request |
| `Ctrl-R` | Toggle the history-focused view |
| `Shift-Tab` | Show or hide the completion list |

Matching candidates are kept in full by default; `ui.max_rows` controls the
visible page height. Existing configurations with a nonzero
`completion.max_candidates` still cap the list. Set it to `0` to keep all
matches. With no selection, PageDown selects the first row and PageUp selects
the first row of the last page.

## Shell and theme compatibility

Hokan runs themes and shell frameworks inside the managed child shell. Prompt
bytes are passed through exactly, including private-use Nerd Font glyphs used
by powerline-style themes.

Completion systems that draw their own suggestions or take over the same keys
can conflict with Hokan. Guard them so they remain active in normal shells but
stay disabled inside Hokan:

```zsh
[[ -z $HOKAN_ACTIVE ]] && source /path/to/zsh-autosuggestions.zsh
```

For zsh themes initialized only from `.zprofile`, set `core.login_shell = true`
so the managed child shell loads the same login configuration. `hokan doctor`
detects this case and known conflicting plugins.

## Configuration

Hokan follows XDG paths for configuration. The main configuration is
`~/.config/hokan/config.toml` by default, while private state (history,
snapshots, locks, and the update-check cache) lives in `~/.hokan`. Set
`HOKAN_STATE_DIR` — or `XDG_STATE_HOME` — to relocate it.

```bash
hokan config init
hokan config show
hokan config validate
hokan spec validate
```

Example UI settings:

```toml
[ui]
max_rows = 8
max_width = 76
nerd_fonts = true
sync_title = true
title_mode = "command" # default; or "process"
```

Set `nerd_fonts = false` if icons render as empty squares.

Hokan publishes terminal titles by default: the shell name at an idle prompt,
and a sanitized command summary (`title_mode = "command"`, e.g. `npm run dev`,
`cargo test`, `python3 app.py`) while a command runs—stripping env assignments,
URLs, credentials, and sensitive flags, and falling back to the active
foreground process group member when needed. Set `title_mode = "process"` to
publish only the foreground executable basename. Program-supplied OSC 0/2
titles always take priority during that command, and shells/themes that publish
a window title at startup keep ownership of their prompt titles. Set
`sync_title = false` to leave all titles to your shell/theme; these settings
reload live.

Hokan also synchronizes the active working directory (`OSC 7` universally, and
trusted `OSC 633;P;Cwd` inside VS Code / Cursor when bridging shell-integration
injection) so tab folder descriptions and split-terminal CWD inheritance stay
up to date, yielding automatically if your shell or theme emits its own CWD
sequences.

Cursor, VS Code, Windsurf, VSCodium, and other VS Code-family editors default
to `"terminal.integrated.tabs.title": "${process}"`, which reads the outer PTY
executable (`hokan`). `hokan install` automatically detects installed editors
and safely updates default/unset configs to `"${sequence}"` while preserving
JSONC comments and custom values (pass `--skip-editor-title` to opt out);
`hokan doctor` checks and reports their status. To configure manually, add this
to the editor's user settings JSON:

```json
"terminal.integrated.tabs.title": "${sequence}"
```

In macOS Terminal, disable **Active process name** in the profile's Window/Tab
title settings if it still appends `hokan`. This changes title presentation;
the outer process remains Hokan, and closing-window confirmation is unchanged.
See [terminal title troubleshooting](docs/troubleshooting.md#终端标题始终显示-hokan).

Selecting a directory for `cd` and pressing `Enter` executes `cd` immediately
by default. To fill the path and keep suggesting child directories instead,
set `cd_enter_behavior = "continue"`:

```toml
[completion]
cd_enter_behavior = "execute" # default; or "continue"
```

`Tab` always fills the path and continues completion without executing.

Misspelled paths can offer explicit repairs, including adjacent-letter swaps
and a missing intermediate directory name. Recovery rows show the corrected
path or a readable parent; they never create directories. `Enter` on a repair
only fills the command, even with `cd_enter_behavior = "execute"`, and leaves
the refreshed list unselected. `mkdir -p` may name directories that do not exist.

Diagnostic logging is opt-in and bounded:

```toml
[logging]
enabled = false
max_bytes = 1048576
rotations = 3
```

When enabled, logs are written to `~/.hokan/debug.log` (the default state
directory). They contain typed event
categories and timing data, not query text, history entries, full working
directories, HTTP bodies, or environment variable values.

## Optional AI setup

Run the interactive provider wizard in a real terminal:

```bash
hokan ai setup
```

The wizard uses a colored, step-by-step terminal UI: errors are red, successful
checks are green, and provider/model choices are easy to scan. It tests the
connection before atomically writing the configuration. Set
`ui.color = "never"` or `NO_COLOR=1` when a plain terminal is preferred.

| Route | Providers |
| --- | --- |
| Account sign-in | ChatGPT/Codex, Gemini Code Assist, xAI Grok |
| Direct API | OpenAI, Anthropic, Gemini, xAI, DeepSeek, Groq, Mistral, Together AI, Kimi/Moonshot (global and China), Z.AI/GLM, StepFun, Alibaba/DashScope, Hugging Face, NVIDIA NIM, Xiaomi MiMo, Tencent TokenHub, Fireworks AI, NovitaAI, DeepInfra, MiniMax (global and China) |
| Subscription or gateway | OpenCode Go, OpenCode Zen, OpenRouter, Kimi Coding Plan, Alibaba Coding Plan, Ollama Cloud, Vercel AI Gateway, Kilo Code |
| Local or self-hosted | Ollama, LM Studio, any custom OpenAI-compatible endpoint |

The selected provider determines the wire protocol. Direct Anthropic, MiniMax,
and Kimi Coding Plan use Anthropic Messages, OpenAI API keys use Responses, and
OpenCode Go or Zen switch between Chat Completions, Messages, and Responses
according to the selected model. Other gateways remain on their
OpenAI-compatible route. Kimi/Moonshot chat requests omit `temperature` so the
provider can apply the model's required server-side setting.

For OpenCode Go or Zen, create a key at <https://opencode.ai/auth> and select
the matching route in the wizard. For OpenRouter, create a key at
<https://openrouter.ai/settings/keys> and select `OpenRouter`; its model list
is loaded from the OpenRouter `/models` endpoint when available. Kimi Coding
Plan keys (`sk-kimi-...`) use the dedicated `Kimi Coding Plan` route, while
Moonshot platform keys use `Kimi / Moonshot`.

The wizard also detects the common provider environment variables, including
`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GROQ_API_KEY`, `MISTRAL_API_KEY`,
`KIMI_API_KEY`, `KIMI_CODING_API_KEY`, `ZAI_API_KEY`/`GLM_API_KEY`,
`DASHSCOPE_API_KEY`, `OPENCODE_GO_API_KEY`, `HF_TOKEN`, `NOVITA_API_KEY`,
`DEEPINFRA_API_KEY`, and the gateway-specific variables shown during setup.
Accepted values are copied into the private per-provider credential store;
manually entered keys are read with terminal echo disabled and are never
printed.

Nous Portal, Qwen OAuth, MiniMax OAuth, GitHub Copilot, AWS Bedrock, and Google
Vertex AI are not presented as working options yet. They require a dedicated
OAuth exchange, external process, or cloud identity flow; their tokens must not
be pasted as ordinary API keys.

For scripted configuration, keep the API key in an environment variable:

```bash
export OPENAI_API_KEY='...'
hokan config ai --enable \
  --endpoint https://api.openai.com/v1 \
  --model gpt-5-mini \
  --api-key-env OPENAI_API_KEY
```

Credentials can also be piped from a password manager into a private `0600`
credentials file:

```bash
password-manager read openai-key | hokan config ai \
  --enable --model gpt-5-mini --api-key-stdin
```

## Maintenance and updates

```bash
hokan doctor --json
hokan history stats
hokan history repair
hokan history compact
hokan spec list
hokan upgrade --check
```

Writable release-installer binaries can update themselves from GitHub
releases. Updates download the matching archive, verify the Ed25519 signature
of `SHA256SUMS` and then its archive digest, run a binary smoke test, back up
the current executable, and replace it atomically. Releases without the
detached `SHA256SUMS.sig` asset are rejected.

```bash
hokan upgrade
hokan upgrade --channel beta
```

When automatic updates are enabled, each new Hokan session starts a silent
background check. Long-running sessions revisit the shared cache every minute
and check the network when the configured interval expires. Checks and failed retries are
limited to once every 30 minutes by default; running sessions keep their
current binary, and the update takes effect on the next launch. Updates use an
installation lock, keep a `.bak` backup, and stage beside the installed binary
so a cache on another disk works too. Known package-manager installations
(including writable Homebrew Cellar paths) are left to their package manager.
Self-updates require a user-owned installation directory without group/other
write access, and preserve the executable's permissions.

Updates default to the installed binary's channel: beta builds check beta
releases, and stable builds check stable releases. Use `--channel` to target
another channel for this invocation. Only a higher semantic version can be
installed across channels; `--force` allows an equal-version reinstall but
never a downgrade. After installation, future checks follow the new binary's
channel. Checking, cancelling, or failing an upgrade never switches channels.
Legacy `[update].channel` values are accepted but ignored.

```bash
hokan upgrade --channel stable --check
hokan upgrade --channel stable --yes
hokan upgrade --channel beta --yes
```

If the requested channel has no published release yet, Hokan reports that
without changing the installation. A beta-only repository does not require
a stable release for beta updates to work.

All built-in HTTP requests (updates, AI, OAuth, model lists, and font downloads)
use macOS HTTP/HTTPS system proxies by default. `HTTP_PROXY` / `HTTPS_PROXY`
(or their lowercase forms) override the corresponding system setting;
`ALL_PROXY` supplies a fallback, including `socks5h://` proxies. On Linux, use
these environment variables. Use `NO_PROXY=localhost,127.0.0.1,::1` to keep local
AI endpoints direct. PAC scripts and macOS proxy exception lists are not
evaluated; use explicit proxy variables and `NO_PROXY` for those setups.
A macOS SOCKS-only system setting also needs an explicit proxy variable.

Update checks try GitHub directly first, then `gh-proxy.com` and
`gh-api.p3terx.com` if the request fails. Asset downloads fall back to
`gh-proxy.com` and `ghproxy.net`. Set `HOKAN_UPDATE_MIRRORS` to replace
these defaults with up to four comma- or newline-separated HTTPS templates;
`{url}` expands to the complete GitHub URL and `{path}` to its path and
query. An empty value disables mirrors. For example:

```bash
HOKAN_UPDATE_MIRRORS='https://mirror.example/{url}' hokan upgrade --check
HOKAN_UPDATE_MIRRORS='' hokan upgrade --check
```

Mirrors are untrusted transports. The pinned Ed25519 key authenticates
`SHA256SUMS` before downloading or executing an archive; the checksum entry
binds its exact version and platform. Missing or invalid signatures always
stop installation, including with `--force`. A mirror can still withhold
releases or return stale version listings; checks do not prove freshness.
The initial shell installer continues to download directly from GitHub;
signature enforcement applies to manual and automatic self-updates after
installing this version.

An update HTTP 403 can come from GitHub rate limiting or a proxy/gateway
denial. Hokan identifies rate limits from response headers and reports the
retry delay when supplied. Unauthenticated GitHub API requests share a limit
of 60 requests per hour per public IP, including other users of the same proxy.

Set `HOKAN_NO_AUTO_UPDATE=1` to disable automatic updating for one session, or
configure `[update]` (set `enabled = false` to disable it persistently):

```toml
[update]
enabled = true
interval_secs = 1800
```

## Terminal input over SSH

Fragments such as `29R` appearing at the prompt can be delayed cursor-position
replies. Hokan keeps recognized partial replies within its two-second late-reply
window, then discards completed stale replies without passing them to the shell.
A standalone Escape still uses the 32 ms ambiguity window. Native PTY tests
cover delayed private and standard cursor replies; remote SSH environments still
require verification. See [troubleshooting](docs/troubleshooting.md).

Color replies such as `#ffffff` or `rgb:ffff/ffff/ffff` can also arrive after
the querying program exits. Hokan tracks emitted OSC 4, 10–19 and 21 queries
before forwarding output, preserves split-response ownership across the prompt,
and consumes recognized late replies within a two-second grace period. Active
programs and shell widgets still receive their replies; ordinary color text and
bracketed paste remain input. Native PTY tests cover complete and partial late
color replies as well as live foreground queries.

## Development

Follow the repository [development guidelines](AGENTS.md). Run local validation
natively on macOS only. Linux builds and tests run in GitHub Actions; do not
create or use local Linux containers or virtual machines for validation.

```bash
cargo fmt --all -- --check
cargo check --all-targets
cargo test
cargo clippy --all-targets --all-features -- -D warnings
cargo test --release
cargo audit
cargo deny check advisories licenses sources
```

Additional documentation:

- [Compatibility matrix](docs/compatibility.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Release checklist](docs/release-checklist.md)
- [Manual page](docs/hokan.1)
- [Architecture and delivery notes](.agents/README.md)

## Acknowledgments

Inspired by [IRIS](https://github.com/versenilvis/IRIS).

## License

Hokan is licensed under the [BSD 3-Clause License](LICENSE).

## Documentation site

The svedocs-powered documentation site lives in [`website/`](website/README.md). It includes the product landing page, installation and configuration guides, compatibility notes, search, agent-friendly Markdown twins, SEO metadata, a Hokan logo, and generated Open Graph images.
