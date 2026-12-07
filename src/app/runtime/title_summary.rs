use std::path::Path;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    parser::{
        Token, TokenKind, effective_command_index_for_shell, parse_line, semantic_word_tokens,
    },
    shell::ShellKind,
};

const MAX_SUMMARY_WIDTH: usize = 40;

const SETUP_BUILTINS: &[&str] = &[
    "cd", "pushd", "popd", "export", "unset", "set", "setopt", "unsetopt", "source", ".", "alias",
    "unalias", "typeset", "local", "declare", "readonly", "umask", "clear", "true", ":", "hash",
    "rehash",
];

const PIPELINE_FEEDERS: &[&str] = &["true", ":", "yes", "cat", "echo", "printf", "head", "tail"];

const INTERACTIVE_SHELLS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "dash", "ash", "ksh", "tcsh", "csh", "nu", "elvish", "pwsh",
];

const MULTI_ARG_COMMANDS: &[&str] = &[
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "npx",
    "pnpx",
    "bunx",
    "uv",
    "poetry",
    "pipenv",
    "pip",
    "pip3",
    "cargo",
    "rustup",
    "go",
    "docker",
    "podman",
    "kubectl",
    "helm",
    "terraform",
    "tofu",
    "git",
    "gh",
    "glab",
    "make",
    "just",
    "mise",
    "nix",
    "systemctl",
    "brew",
    "apt",
    "apt-get",
    "dnf",
    "pacman",
    "rails",
    "bundle",
    "composer",
    "dotnet",
    "gradle",
    "mvn",
    "bazel",
    "nx",
    "turbo",
    "wrangler",
    "fly",
    "flyctl",
    "vercel",
    "supabase",
    "prisma",
    "drizzle-kit",
];

const COMMAND_ONLY_NAMES: &[&str] = &[
    "sleep", "curl", "wget", "http", "xh", "echo", "printf", "cat", "rg", "grep", "egrep", "fgrep",
    "ag", "fd", "find", "sed", "awk", "jq", "yq", "kill", "pkill", "killall", "chmod", "chown",
    "rm", "mv", "cp", "mkdir", "rmdir", "touch", "ls", "eza", "exa", "tree", "ping", "dig",
    "nslookup", "host", "nc", "ncat", "socat", "openssl", "base64", "gpg", "age", "pass", "op",
    "vault", "pbcopy", "pbpaste", "xclip", "xsel", "wl-copy", "wl-paste", "read", "wait",
    "history",
];

const SECRET_PREFIXES: &[&str] = &[
    "sk-",
    "pk-",
    "rk-",
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "AKIA",
    "ASIA",
    "AIza",
    "ya29.",
    "eyJ",
];

const ALWAYS_VALUE_LONG_FLAGS: &[&str] = &[
    "--token",
    "--secret",
    "--password",
    "--passwd",
    "--pass",
    "--api-key",
    "--apikey",
    "--key",
    "--auth",
    "--authorization",
    "--bearer",
    "--header",
    "--cookie",
    "--data",
    "--data-raw",
    "--data-binary",
    "--data-urlencode",
    "--env",
    "--env-file",
    "--dsn",
    "--uri",
    "--url",
    "--database-url",
    "--identity",
    "--config",
    "--cert",
    "--cacert",
    "--user",
    "--username",
    "--host",
    "--hostname",
    "--port",
    "--output",
    "--file",
    "--directory",
    "--dir",
    "--cwd",
    "--namespace",
    "--context",
    "--kubeconfig",
    "--container",
    "--volume",
    "--publish",
    "--profile",
    "--target",
    "--features",
    "--manifest-path",
    "--message",
    "--eval",
    "--command",
];

/// Derive a concise, privacy-preserving tab title from a shell command line.
///
/// Returns `None` for empty/unparseable commands, job-control commands (`fg`,
/// `%1`), and bare interactive subshells so the runtime falls back to the
/// foreground process-group probe.
pub(super) fn summarize_command(command: &str, shell: ShellKind) -> Option<String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = parse_line(trimmed, trimmed.len()).ok()?;
    let segments = split_segments(&parsed.tokens);
    let chosen = select_segment(&segments, &parsed.tokens, shell)?;
    summarize_segment(chosen, shell)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SegmentLink {
    Start,
    Chain,
    Pipe,
}

struct Segment {
    range: std::ops::Range<usize>,
    link: SegmentLink,
}

fn split_segments(tokens: &[Token]) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut link = SegmentLink::Start;

    for token in tokens {
        match token.kind {
            TokenKind::Comment => {
                if token.range.start > start {
                    segments.push(Segment {
                        range: start..token.range.start,
                        link,
                    });
                }
                return segments;
            }
            TokenKind::Pipe => {
                if token.range.start > start {
                    segments.push(Segment {
                        range: start..token.range.start,
                        link,
                    });
                }
                start = token.range.end;
                link = SegmentLink::Pipe;
            }
            TokenKind::AndIf | TokenKind::OrIf | TokenKind::Separator => {
                if token.range.start > start {
                    segments.push(Segment {
                        range: start..token.range.start,
                        link,
                    });
                }
                start = token.range.end;
                link = SegmentLink::Chain;
            }
            _ => {}
        }
    }
    if let Some(last) = tokens.last()
        && last.range.end > start
    {
        segments.push(Segment {
            range: start..last.range.end,
            link,
        });
    }
    segments
}

fn select_segment<'a>(
    segments: &[Segment],
    tokens: &'a [Token],
    shell: ShellKind,
) -> Option<Vec<&'a Token>> {
    let mut extracted: Vec<(SegmentLink, Vec<&'a Token>)> = segments
        .iter()
        .map(|segment| (segment.link, semantic_word_tokens(tokens, &segment.range)))
        .filter(|(_, words)| !words.is_empty())
        .collect();
    if extracted.is_empty() {
        return None;
    }

    // Advance past leading setup commands (`cd api && cargo run`, `export X=1; npm dev`).
    let mut index = 0usize;
    while index + 1 < extracted.len() {
        let next_link = extracted[index + 1].0;
        let Some(cmd) = effective_command_basename(&extracted[index].1, shell) else {
            index += 1;
            continue;
        };
        let skip_chain = next_link == SegmentLink::Chain && SETUP_BUILTINS.contains(&cmd.as_str());
        let skip_feeder =
            next_link == SegmentLink::Pipe && PIPELINE_FEEDERS.contains(&cmd.as_str());
        if skip_chain || skip_feeder {
            index += 1;
        } else {
            break;
        }
    }

    Some(extracted.swap_remove(index).1)
}

fn effective_command_basename(words: &[&Token], shell: ShellKind) -> Option<String> {
    let cooked: Vec<&str> = words
        .iter()
        .map(|token| token.cooked_prefix.as_str())
        .collect();
    let command_index = effective_command_index_for_shell(&cooked, shell)?;
    normalize_executable_name(cooked[command_index])
}

fn summarize_segment(words: Vec<&Token>, shell: ShellKind) -> Option<String> {
    let cooked: Vec<&str> = words
        .iter()
        .map(|token| token.cooked_prefix.as_str())
        .collect();
    let command_index = effective_command_index_for_shell(&cooked, shell)?;
    let raw_command = cooked[command_index];
    if raw_command.starts_with('%') {
        return None;
    }
    let command = normalize_executable_name(raw_command)?;
    if matches!(command.as_str(), "fg" | "bg" | "jobs" | "su") {
        return None;
    }
    if command == "sudo" {
        // Unwrapping stopped at `sudo` (e.g. `sudo -i` / `sudo -s`): defer to
        // foreground process probe.
        return None;
    }

    let args = &cooked[command_index + 1..];
    if INTERACTIVE_SHELLS.contains(&command.as_str()) {
        return summarize_shell_invocation(&command, args);
    }

    let max_args = if COMMAND_ONLY_NAMES.contains(&command.as_str()) {
        0
    } else if MULTI_ARG_COMMANDS.contains(&command.as_str()) {
        2
    } else {
        1
    };

    let mut parts = Vec::with_capacity(1 + max_args);
    parts.push(command.clone());

    if max_args > 0 {
        collect_summary_args(&command, args, max_args, &mut parts);
    }

    let joined = parts.join(" ");
    truncate_display(&joined, MAX_SUMMARY_WIDTH)
}

fn summarize_shell_invocation(shell_name: &str, args: &[&str]) -> Option<String> {
    let mut index = 0usize;
    while index < args.len() {
        let token = args[index];
        if token == "--" {
            index += 1;
            break;
        }
        if token.starts_with('-') && token.len() > 1 {
            // `-c <script>` runs an arbitrary inline command string — omit the
            // body and let either bare shell or foreground probe represent it.
            if token == "-c" || token == "-o" {
                return Some(shell_name.to_owned());
            }
            index += 1;
            continue;
        }
        let script = sanitize_positional_arg(token, false)?;
        return truncate_display(&format!("{shell_name} {script}"), MAX_SUMMARY_WIDTH);
    }
    if let Some(&token) = args.get(index)
        && let Some(script) = sanitize_positional_arg(token, false)
    {
        return truncate_display(&format!("{shell_name} {script}"), MAX_SUMMARY_WIDTH);
    }
    // Bare interactive subshell (e.g. `zsh`, `bash -l`): defer to foreground probe
    // so programs run inside the subshell take over the title.
    None
}

fn collect_summary_args(command: &str, args: &[&str], max_args: usize, parts: &mut Vec<String>) {
    let mut index = 0usize;
    let mut allow_extra_for_python_module = false;

    while index < args.len() && parts.len() <= max_args + usize::from(allow_extra_for_python_module)
    {
        let token = args[index];
        if token == "--" {
            break;
        }

        if token.starts_with('-') && token.len() > 1 {
            if let Some((keep_flag, value_token)) =
                structural_flag_value(command, parts, args, index)
            {
                if keep_flag {
                    allow_extra_for_python_module = true;
                    parts.push(token.to_owned());
                }
                if let Some(safe) = sanitize_positional_arg(value_token, false) {
                    parts.push(safe);
                }
                index += 2;
                continue;
            }
            if !token.contains('=')
                && flag_consumes_next_value(command, parts, token)
                && args
                    .get(index + 1)
                    .is_some_and(|next| !next.starts_with('-'))
            {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }

        let allow_user_at_host = matches!(command, "ssh" | "mosh" | "sftp" | "scp");
        if let Some(safe) = sanitize_positional_arg(token, allow_user_at_host) {
            parts.push(safe);
        }
        index += 1;
    }
}

/// Structural selector flags whose value directly identifies *which* workload
/// is running (for example `python3 -m http.server`, `pnpm --filter web dev`,
/// `cargo run --bin worker`, `cargo watch -x test`).
fn structural_flag_value<'a>(
    command: &str,
    parts: &[String],
    args: &[&'a str],
    index: usize,
) -> Option<(bool, &'a str)> {
    let flag = args[index];
    let next = *args.get(index + 1)?;
    if next.starts_with('-') {
        return None;
    }
    let is_python = command == "python" || command.starts_with("python3");
    if is_python && flag == "-m" {
        return Some((true, next));
    }
    if command == "pnpm" && matches!(flag, "-F" | "--filter") {
        return Some((false, next));
    }
    if matches!(command, "npm" | "yarn") && matches!(flag, "-w" | "--workspace") {
        return Some((false, next));
    }
    if command == "cargo" {
        if matches!(flag, "--bin" | "--example" | "--bench" | "-p" | "--package") {
            return Some((false, next));
        }
        if parts.get(1).map(String::as_str) == Some("watch") && matches!(flag, "-x" | "--exec") {
            return Some((false, next));
        }
    }
    None
}

fn flag_consumes_next_value(command: &str, parts: &[String], flag: &str) -> bool {
    if ALWAYS_VALUE_LONG_FLAGS.contains(&flag) {
        return true;
    }
    if matches!(flag, "-H" | "-e" | "-u" | "-c") {
        return true;
    }
    let subcommand = parts.get(1).map(String::as_str);
    match command {
        "ssh" | "mosh" | "sftp" | "scp" => matches!(
            flag,
            "-i" | "-p"
                | "-l"
                | "-F"
                | "-J"
                | "-L"
                | "-R"
                | "-D"
                | "-o"
                | "-W"
                | "-b"
                | "-E"
                | "-I"
                | "-m"
                | "-O"
                | "-P"
                | "-Q"
                | "-S"
                | "-w"
        ),
        "docker" | "podman" | "kubectl" | "helm" => {
            if flag == "-f" && subcommand == Some("logs") {
                return false;
            }
            matches!(
                flag,
                "-n" | "-f" | "-v" | "-p" | "-m" | "-w" | "-l" | "-o" | "-s"
            )
        }
        "make" | "just" => matches!(flag, "-C" | "-f" | "-j"),
        "git" => matches!(flag, "-C" | "-m" | "-F" | "-c" | "-b" | "-B"),
        "psql" | "mysql" | "mariadb" | "redis-cli" | "mongosh" => {
            matches!(flag, "-h" | "-p" | "-P" | "-U" | "-d" | "-f" | "-a")
        }
        "npm" | "pnpm" | "yarn" | "bun" => matches!(flag, "-C" | "-c" | "--cwd" | "--prefix"),
        _ => false,
    }
}

fn normalize_executable_name(raw: &str) -> Option<String> {
    let cleaned = raw.trim().trim_start_matches('\\').trim_start_matches('-');
    if cleaned.is_empty() || cleaned.contains('\0') {
        return None;
    }
    let name = Path::new(cleaned)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(cleaned)
        .trim_start_matches('-');
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    (!name.is_empty()).then_some(name)
}

fn sanitize_positional_arg(raw: &str, allow_user_at_host: bool) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
        || trimmed.contains('=')
        || trimmed.contains("://")
        || trimmed.contains('$')
        || trimmed.contains('`')
    {
        return None;
    }
    if trimmed.contains('@') {
        let scoped_package = trimmed.starts_with('@')
            && trimmed.contains('/')
            && !trimmed[1..].contains('@')
            && !trimmed.contains(':');
        if !scoped_package && (!allow_user_at_host || trimmed.contains(':')) {
            return None;
        }
    }
    if looks_like_secret(trimmed) {
        return None;
    }

    // Reduce filesystem paths to their basename so full local directory trees
    // neither clutter the tab nor leak private path components.
    let candidate = if trimmed.contains('/') {
        let stripped = trimmed.trim_end_matches('/');
        if stripped.is_empty() || matches!(stripped, "." | ".." | "./...") {
            return None;
        }
        let base = Path::new(stripped)
            .file_name()
            .and_then(|value| value.to_str())?;
        if base.is_empty() || matches!(base, "." | ".." | "...") || looks_like_secret(base) {
            return None;
        }
        base
    } else {
        trimmed
    };

    if matches!(candidate, "." | ".." | "..." | "-" | "*") {
        return None;
    }
    if candidate.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(candidate.to_owned())
}

fn looks_like_secret(token: &str) -> bool {
    if SECRET_PREFIXES
        .iter()
        .any(|prefix| token.starts_with(prefix))
    {
        return true;
    }
    // Long hex digests/tokens (16+ hex chars).
    if token.len() >= 16 && token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return true;
    }
    // Long opaque tokens without path separators or ordinary file extensions.
    if token.len() >= 24 && !token.contains('/') {
        let has_letter = token.bytes().any(|b| b.is_ascii_alphabetic());
        let has_digit = token.bytes().any(|b| b.is_ascii_digit());
        if has_letter && has_digit {
            return true;
        }
    }
    false
}

fn truncate_display(text: &str, max_width: usize) -> Option<String> {
    let cleaned: String = text.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    if UnicodeWidthStr::width(trimmed) <= max_width {
        return Some(trimmed.to_owned());
    }
    let budget = max_width.saturating_sub(1);
    let mut out = String::new();
    let mut width = 0usize;
    for ch in trimmed.chars() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + ch_width > budget {
            break;
        }
        out.push(ch);
        width += ch_width;
    }
    let out = out.trim_end();
    if out.is_empty() {
        return None;
    }
    Some(format!("{out}…"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zsh(command: &str) -> Option<String> {
        summarize_command(command, ShellKind::Zsh)
    }

    #[test]
    fn summarizes_common_developer_commands() {
        assert_eq!(zsh("npm run dev").as_deref(), Some("npm run dev"));
        assert_eq!(
            zsh("pnpm --filter web dev --port 3000").as_deref(),
            Some("pnpm web dev")
        );
        assert_eq!(
            zsh("pnpm --filter @acme/web dev").as_deref(),
            Some("pnpm web dev")
        );
        assert_eq!(
            zsh("cargo run --bin worker -- --debug").as_deref(),
            Some("cargo run worker")
        );
        assert_eq!(zsh("cargo test --lib").as_deref(), Some("cargo test"));
        assert_eq!(
            zsh("cargo watch -x test").as_deref(),
            Some("cargo watch test")
        );
        assert_eq!(
            zsh("python3 src/server.py --port 8000").as_deref(),
            Some("python3 server.py")
        );
        assert_eq!(
            zsh("python3 -m http.server 8000").as_deref(),
            Some("python3 -m http.server")
        );
        assert_eq!(
            zsh("uv run pytest tests/api.py").as_deref(),
            Some("uv run pytest")
        );
        assert_eq!(
            zsh("go run ./cmd/gateway").as_deref(),
            Some("go run gateway")
        );
        assert_eq!(
            zsh("docker compose -f docker-compose.dev.yml up -d").as_deref(),
            Some("docker compose up")
        );
        assert_eq!(
            zsh("kubectl logs -f -n prod api-pod").as_deref(),
            Some("kubectl logs api-pod")
        );
        assert_eq!(
            zsh("ssh -i ~/.ssh/id_ed25519 -p 2222 deploy@prod-1").as_deref(),
            Some("ssh deploy@prod-1")
        );
        assert_eq!(
            zsh("vim src/terminal/output/title.rs").as_deref(),
            Some("vim title.rs")
        );
        assert_eq!(
            zsh("tail -f /var/log/nginx/error.log").as_deref(),
            Some("tail error.log")
        );
        assert_eq!(zsh("sleep 30").as_deref(), Some("sleep"));
        assert_eq!(zsh("exec /bin/sleep 30").as_deref(), Some("sleep"));
    }

    #[test]
    fn skips_setup_chains_and_trivial_pipeline_feeders() {
        assert_eq!(
            zsh("cd packages/web && pnpm dev").as_deref(),
            Some("pnpm dev")
        );
        assert_eq!(
            zsh("export NODE_ENV=development; npm run dev").as_deref(),
            Some("npm run dev")
        );
        assert_eq!(zsh("cat logs/app.log | less").as_deref(), Some("less"));
        assert_eq!(
            zsh("/usr/bin/true | /bin/sleep 30").as_deref(),
            Some("sleep")
        );
        assert_eq!(zsh("git diff | delta").as_deref(), Some("git diff"));
    }

    #[test]
    fn strips_secrets_credentials_urls_and_env_assignments() {
        assert_eq!(
            zsh("API_KEY=sk-live1234567890 npm run dev --token=secret").as_deref(),
            Some("npm run dev")
        );
        assert_eq!(
            zsh("curl -H 'Authorization: Bearer sk-123456' https://user:pass@api.example.com/v1?key=abc")
                .as_deref(),
            Some("curl")
        );
        assert_eq!(
            zsh("psql postgres://admin:supersecret@db.internal/prod").as_deref(),
            Some("psql")
        );
        assert_eq!(zsh("ssh user:password@host").as_deref(), Some("ssh"));
        assert_eq!(
            zsh("git commit -m 'secret commit message'").as_deref(),
            Some("git commit")
        );
        assert_eq!(
            zsh("node app.js ghp_abcdefghijklmnopqrstuvwxyz123456").as_deref(),
            Some("node app.js")
        );
        assert_eq!(zsh("node $SECRET_SCRIPT").as_deref(), Some("node"));
    }

    #[test]
    fn defers_job_control_and_interactive_subshells_to_process_probe() {
        assert_eq!(zsh("fg"), None);
        assert_eq!(zsh("%1"), None);
        assert_eq!(zsh("zsh"), None);
        assert_eq!(zsh("bash -l"), None);
        assert_eq!(zsh("sudo -i"), None);
        assert_eq!(
            zsh("bash scripts/deploy.sh").as_deref(),
            Some("bash deploy.sh")
        );
    }
}
