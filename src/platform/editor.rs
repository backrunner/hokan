use std::{
    env, fs,
    io::{self, ErrorKind, Read, Write},
    ops::Range,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use nix::fcntl::OFlag;
use tempfile::NamedTempFile;

const TITLE_KEY: &str = "terminal.integrated.tabs.title";
const SEQUENCE_TITLE: &str = "${sequence}";
const PROCESS_TITLE: &str = "${process}";
const SETTINGS_MAX_BYTES: u64 = 4 * 1024 * 1024;

const EDITORS: &[(&str, &str)] = &[
    ("Cursor", "Cursor"),
    ("VS Code", "Code"),
    ("VS Code Insiders", "Code - Insiders"),
    ("VSCodium", "VSCodium"),
    ("Windsurf", "Windsurf"),
    ("Kiro", "Kiro"),
    ("Trae", "Trae"),
    ("Antigravity", "Antigravity"),
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EditorTarget {
    pub(crate) name: &'static str,
    pub(crate) settings_path: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum EditorTitleStatus {
    Configured(String),
    DefaultProcess,
    Custom(String),
    Unreadable(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EditorTitleReport {
    pub(crate) editor: EditorTarget,
    pub(crate) status: EditorTitleStatus,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum EditorTitleOutcome {
    Configured,
    AlreadyConfigured,
    SkippedCustom(String),
    Failed(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EditorTitleUpdate {
    pub(crate) editor: EditorTarget,
    pub(crate) outcome: EditorTitleOutcome,
}

/// Discover installed VS Code-family editors whose `User` configuration
/// directory already exists. Never creates directories for uninstalled editors.
pub(crate) fn detect_installed_editors() -> Vec<EditorTarget> {
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let xdg_config = env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    detect_editors_in(&home, xdg_config.as_deref(), env::consts::OS)
}

pub(crate) fn detect_editors_in(
    home: &Path,
    xdg_config: Option<&Path>,
    os: &str,
) -> Vec<EditorTarget> {
    let base = match os {
        "macos" => home.join("Library/Application Support"),
        _ => xdg_config
            .map(Path::to_owned)
            .unwrap_or_else(|| home.join(".config")),
    };
    EDITORS
        .iter()
        .filter_map(|&(name, directory)| {
            let user_dir = base.join(directory).join("User");
            fs::metadata(&user_dir)
                .ok()
                .filter(fs::Metadata::is_dir)
                .map(|_| EditorTarget {
                    name,
                    settings_path: user_dir.join("settings.json"),
                })
        })
        .collect()
}

/// Inspect `terminal.integrated.tabs.title` across installed VS Code-family editors.
pub(crate) fn inspect_editor_titles() -> Vec<EditorTitleReport> {
    inspect_editor_titles_for(&detect_installed_editors())
}

pub(crate) fn inspect_editor_titles_for(editors: &[EditorTarget]) -> Vec<EditorTitleReport> {
    editors
        .iter()
        .cloned()
        .map(|editor| {
            let status = inspect_settings_file(&editor.settings_path);
            EditorTitleReport { editor, status }
        })
        .collect()
}

/// Ensure `"terminal.integrated.tabs.title": "${sequence}"` in every detected
/// VS Code-family editor whose setting is absent or still `"${process}"`.
/// Preserves JSONC comments, formatting, and any custom user value.
pub(crate) fn configure_editor_titles_for(editors: &[EditorTarget]) -> Vec<EditorTitleUpdate> {
    editors
        .iter()
        .cloned()
        .map(|editor| {
            let outcome = configure_settings_file(&editor.settings_path);
            EditorTitleUpdate { editor, outcome }
        })
        .collect()
}

/// True when the current terminal session is hosted inside a VS Code-family
/// integrated terminal (VS Code, Cursor, Windsurf, VSCodium, etc.).
pub(crate) fn running_in_vscode_family() -> bool {
    env::var("TERM_PROGRAM")
        .ok()
        .is_some_and(|program| program == "vscode")
}

/// Resolve the active VS Code-family settings path for font probing (Cursor
/// and other forks use `TERM_PROGRAM=vscode` too).
pub(crate) fn active_vscode_family_settings(
    home: &Path,
    os: &str,
    get_env: &dyn Fn(&str) -> Option<String>,
) -> Vec<PathBuf> {
    let xdg = get_env("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let base = match os {
        "macos" => home.join("Library/Application Support"),
        "windows" => home.join("AppData/Roaming"),
        _ => xdg.unwrap_or_else(|| home.join(".config")),
    };
    let mut order: Vec<&str> = Vec::with_capacity(EDITORS.len());
    let looks_like_cursor = get_env("CURSOR_TRACE_ID").is_some()
        || get_env("__CFBundleIdentifier")
            .is_some_and(|bundle| bundle.to_ascii_lowercase().contains("cursor"))
        || get_env("VSCODE_GIT_ASKPASS_MAIN")
            .is_some_and(|path| path.to_ascii_lowercase().contains("cursor"));
    if looks_like_cursor {
        order.push("Cursor");
    }
    order.push("Code");
    for &(_, directory) in EDITORS {
        if !order.contains(&directory) {
            order.push(directory);
        }
    }
    order
        .into_iter()
        .map(|directory| base.join(directory).join("User/settings.json"))
        .collect()
}

fn inspect_settings_file(path: &Path) -> EditorTitleStatus {
    let target = match resolve_settings_target(path) {
        Ok(target) => target,
        Err(error) => return EditorTitleStatus::Unreadable(error),
    };
    let contents = match read_optional_settings(&target) {
        Ok(Some((contents, _))) => contents,
        Ok(None) => return EditorTitleStatus::DefaultProcess,
        Err(error) => return EditorTitleStatus::Unreadable(error),
    };
    if contents.trim().trim_start_matches('\u{feff}').is_empty() {
        return EditorTitleStatus::DefaultProcess;
    }
    match scan_top_level(&contents) {
        Ok(scan) => match scan.title {
            None => EditorTitleStatus::DefaultProcess,
            Some(FoundTitle::String { value, .. }) => {
                if value.contains(SEQUENCE_TITLE) {
                    EditorTitleStatus::Configured(value)
                } else if value.trim().is_empty() || value.trim() == PROCESS_TITLE {
                    EditorTitleStatus::DefaultProcess
                } else {
                    EditorTitleStatus::Custom(value)
                }
            }
            Some(FoundTitle::NonString) => EditorTitleStatus::Custom("<non-string>".into()),
        },
        Err(error) => EditorTitleStatus::Unreadable(error),
    }
}

fn configure_settings_file(path: &Path) -> EditorTitleOutcome {
    let target = match resolve_settings_target(path) {
        Ok(target) => target,
        Err(error) => return EditorTitleOutcome::Failed(error),
    };
    let existing = match read_optional_settings(&target) {
        Ok(existing) => existing,
        Err(error) => return EditorTitleOutcome::Failed(error),
    };
    let (patched, mode) = match existing {
        None => (
            format!("{{\n    \"{TITLE_KEY}\": \"{SEQUENCE_TITLE}\"\n}}\n"),
            0o644,
        ),
        Some((contents, mode)) => match patch_title_setting(&contents) {
            Ok(PatchResult::Updated(updated)) => (updated, mode),
            Ok(PatchResult::AlreadyConfigured) => return EditorTitleOutcome::AlreadyConfigured,
            Ok(PatchResult::SkippedCustom(value)) => {
                return EditorTitleOutcome::SkippedCustom(value);
            }
            Err(error) => return EditorTitleOutcome::Failed(error),
        },
    };
    // Validate the generated JSONC before replacing the user's file.
    match scan_top_level(&patched) {
        Ok(scan) => match scan.title {
            Some(FoundTitle::String { value, .. }) if value == SEQUENCE_TITLE => {}
            _ => {
                return EditorTitleOutcome::Failed(
                    "patched settings did not verify cleanly".into(),
                );
            }
        },
        Err(error) => {
            return EditorTitleOutcome::Failed(format!(
                "patched settings failed verification: {error}"
            ));
        }
    }
    if let Err(error) = write_settings_atomic(&target, patched.as_bytes(), mode) {
        return EditorTitleOutcome::Failed(error.to_string());
    }
    EditorTitleOutcome::Configured
}

fn resolve_settings_target(path: &Path) -> Result<PathBuf, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let resolved = fs::canonicalize(path).map_err(|error| error.to_string())?;
            let target_meta = fs::symlink_metadata(&resolved).map_err(|error| error.to_string())?;
            if !target_meta.file_type().is_file() {
                return Err(format!("{} is not a regular file", path.display()));
            }
            Ok(resolved)
        }
        Ok(metadata) if metadata.file_type().is_file() => Ok(path.to_owned()),
        Ok(_) => Err(format!("{} is not a regular file", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(path.to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

fn read_optional_settings(path: &Path) -> Result<Option<(String, u32)>, String> {
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if metadata.uid() != nix::unistd::geteuid().as_raw() {
        return Err(format!(
            "{} is not owned by the current user",
            path.display()
        ));
    }
    if metadata.len() > SETTINGS_MAX_BYTES {
        return Err(format!("{} exceeds the 4 MiB safety limit", path.display()));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(SETTINGS_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > SETTINGS_MAX_BYTES {
        return Err(format!("{} exceeds the 4 MiB safety limit", path.display()));
    }
    let contents =
        String::from_utf8(bytes).map_err(|_| format!("{} is not valid UTF-8", path.display()))?;
    Ok(Some((contents, metadata.permissions().mode() & 0o777)))
}

fn write_settings_atomic(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("settings path has no parent directory"))?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary
        .as_file_mut()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temporary.write_all(bytes)?;
    temporary.as_file_mut().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
enum PatchResult {
    Updated(String),
    AlreadyConfigured,
    SkippedCustom(String),
}

#[derive(Debug, Eq, PartialEq)]
enum FoundTitle {
    String { value: String, span: Range<usize> },
    NonString,
}

#[derive(Debug)]
struct TopLevelScan {
    open_brace: usize,
    close_brace: usize,
    last_value_end: Option<usize>,
    has_trailing_comma: bool,
    title: Option<FoundTitle>,
    indent: Option<String>,
}

fn patch_title_setting(contents: &str) -> Result<PatchResult, String> {
    let bom = contents.starts_with('\u{feff}');
    let body = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    if body.trim().is_empty() {
        let prefix = if bom { "\u{feff}" } else { "" };
        return Ok(PatchResult::Updated(format!(
            "{prefix}{{\n    \"{TITLE_KEY}\": \"{SEQUENCE_TITLE}\"\n}}\n"
        )));
    }
    let scan = scan_top_level(contents)?;
    if let Some(found) = scan.title {
        return match found {
            FoundTitle::String { value, span } => {
                if value.contains(SEQUENCE_TITLE) {
                    Ok(PatchResult::AlreadyConfigured)
                } else if value.trim().is_empty() || value.trim() == PROCESS_TITLE {
                    let mut updated = String::with_capacity(contents.len() + 16);
                    updated.push_str(&contents[..span.start]);
                    updated.push('"');
                    updated.push_str(SEQUENCE_TITLE);
                    updated.push('"');
                    updated.push_str(&contents[span.end..]);
                    Ok(PatchResult::Updated(updated))
                } else {
                    Ok(PatchResult::SkippedCustom(value))
                }
            }
            FoundTitle::NonString => Ok(PatchResult::SkippedCustom("<non-string>".into())),
        };
    }

    let eol = if contents.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let indent = scan.indent.as_deref().unwrap_or("    ");
    let entry = format!("\"{TITLE_KEY}\": \"{SEQUENCE_TITLE}\"");

    let updated = match scan.last_value_end {
        None => {
            let inner = &contents[scan.open_brace + 1..scan.close_brace];
            if inner.trim().is_empty() {
                let mut out = String::with_capacity(contents.len() + entry.len() + 16);
                out.push_str(&contents[..=scan.open_brace]);
                out.push_str(eol);
                out.push_str(indent);
                out.push_str(&entry);
                out.push_str(eol);
                out.push_str(&contents[scan.close_brace..]);
                out
            } else {
                // Empty object containing comments: preserve comments and place
                // the new setting on its own line just before the closing brace.
                let insert_at = line_start_before_closing_brace(contents, scan.close_brace);
                let needs_leading_eol = !contents[..insert_at].ends_with('\n');
                let mut out = String::with_capacity(contents.len() + entry.len() + 16);
                out.push_str(&contents[..insert_at]);
                if needs_leading_eol {
                    out.push_str(eol);
                }
                out.push_str(indent);
                out.push_str(&entry);
                out.push_str(eol);
                out.push_str(&contents[insert_at..]);
                out
            }
        }
        Some(last_value_end) => {
            let between = &contents[last_value_end..scan.close_brace];
            if !between.contains('\n')
                && !contents[scan.open_brace..scan.close_brace].contains('\n')
            {
                // Single-line object like `{"a": 1}` or `{"a": 1,}`.
                let mut out = String::with_capacity(contents.len() + entry.len() + 8);
                out.push_str(&contents[..last_value_end]);
                if !scan.has_trailing_comma {
                    out.push(',');
                }
                out.push_str(&contents[last_value_end..scan.close_brace]);
                if !out.ends_with(' ') && !out.ends_with('\t') {
                    out.push(' ');
                }
                out.push_str(&entry);
                out.push_str(&contents[scan.close_brace..]);
                out
            } else {
                let insert_at = line_start_before_closing_brace(contents, scan.close_brace);
                let mut out = String::with_capacity(contents.len() + entry.len() + 16);
                out.push_str(&contents[..last_value_end]);
                if !scan.has_trailing_comma {
                    out.push(',');
                }
                out.push_str(&contents[last_value_end..insert_at]);
                if !out.ends_with('\n') {
                    out.push_str(eol);
                }
                out.push_str(indent);
                out.push_str(&entry);
                out.push_str(eol);
                out.push_str(&contents[insert_at..]);
                out
            }
        }
    };
    Ok(PatchResult::Updated(updated))
}

fn line_start_before_closing_brace(contents: &str, close_brace: usize) -> usize {
    match contents[..close_brace].rfind('\n') {
        Some(newline) if contents[newline + 1..close_brace].trim().is_empty() => newline + 1,
        _ => close_brace,
    }
}

fn scan_top_level(input: &str) -> Result<TopLevelScan, String> {
    let mut cursor = JsoncCursor::new(input);
    cursor.skip_bom();
    cursor.skip_ws_and_comments()?;
    if cursor.peek() != Some(b'{') {
        return Err("settings.json root is not a JSON object".into());
    }
    let open_brace = cursor.pos;
    cursor.pos += 1;

    let mut last_value_end = None;
    let mut has_trailing_comma = false;
    let mut title = None;
    let mut indent = None;

    loop {
        cursor.skip_ws_and_comments()?;
        match cursor.peek() {
            Some(b'}') => {
                let close_brace = cursor.pos;
                cursor.pos += 1;
                cursor.skip_ws_and_comments()?;
                if cursor.pos != input.len() {
                    return Err("unexpected trailing content after JSON object".into());
                }
                return Ok(TopLevelScan {
                    open_brace,
                    close_brace,
                    last_value_end,
                    has_trailing_comma,
                    title,
                    indent,
                });
            }
            Some(b'"') => {
                let key_start = cursor.pos;
                if indent.is_none() {
                    indent = detect_line_indent(input, key_start);
                }
                let key_span = cursor.scan_string()?;
                let key: String = serde_json::from_str(&input[key_span])
                    .map_err(|error| format!("invalid JSON string key: {error}"))?;
                cursor.skip_ws_and_comments()?;
                if cursor.peek() != Some(b':') {
                    return Err("expected ':' after JSON object key".into());
                }
                cursor.pos += 1;
                cursor.skip_ws_and_comments()?;
                let value_start = cursor.pos;
                let value_is_string = cursor.peek() == Some(b'"');
                cursor.skip_value()?;
                let value_end = cursor.pos;

                if key == TITLE_KEY {
                    if value_is_string {
                        let value: String = serde_json::from_str(&input[value_start..value_end])
                            .map_err(|error| format!("invalid JSON string value: {error}"))?;
                        title = Some(FoundTitle::String {
                            value,
                            span: value_start..value_end,
                        });
                    } else {
                        title = Some(FoundTitle::NonString);
                    }
                }

                last_value_end = Some(value_end);
                has_trailing_comma = false;

                cursor.skip_ws_and_comments()?;
                match cursor.peek() {
                    Some(b',') => {
                        has_trailing_comma = true;
                        cursor.pos += 1;
                    }
                    Some(b'}') => {}
                    _ => return Err("expected ',' or '}' after JSON object property".into()),
                }
            }
            _ => return Err("expected property key or '}' in JSON object".into()),
        }
    }
}

fn detect_line_indent(input: &str, token_start: usize) -> Option<String> {
    let line_start = input[..token_start]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let prefix = &input[line_start..token_start];
    (!prefix.is_empty() && prefix.bytes().all(|byte| byte == b' ' || byte == b'\t'))
        .then(|| prefix.to_owned())
}

const MAX_JSONC_DEPTH: usize = 128;

struct JsoncCursor<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsoncCursor<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn skip_bom(&mut self) {
        if self.bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
            self.pos = 3;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws_and_comments(&mut self) -> Result<(), String> {
        loop {
            while let Some(byte) = self.peek() {
                if byte.is_ascii_whitespace() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.bytes[self.pos..].starts_with(b"//") {
                self.pos += 2;
                while let Some(byte) = self.peek() {
                    self.pos += 1;
                    if byte == b'\n' {
                        break;
                    }
                }
                continue;
            }
            if self.bytes[self.pos..].starts_with(b"/*") {
                self.pos += 2;
                let Some(end) = self.input[self.pos..].find("*/") else {
                    return Err("unterminated block comment in settings.json".into());
                };
                self.pos += end + 2;
                continue;
            }
            return Ok(());
        }
    }

    fn scan_string(&mut self) -> Result<Range<usize>, String> {
        let start = self.pos;
        if self.peek() != Some(b'"') {
            return Err("expected string literal".into());
        }
        self.pos += 1;
        while let Some(byte) = self.peek() {
            match byte {
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.bytes.len() {
                        return Err("unterminated escape in JSON string".into());
                    }
                    self.pos += 1;
                }
                b'"' => {
                    self.pos += 1;
                    return Ok(start..self.pos);
                }
                b'\n' | b'\r' => return Err("unescaped newline in JSON string".into()),
                _ => self.pos += 1,
            }
        }
        Err("unterminated JSON string".into())
    }

    fn skip_value(&mut self) -> Result<(), String> {
        match self.peek() {
            Some(b'"') => {
                self.scan_string()?;
                Ok(())
            }
            Some(b'{') => self.skip_object(),
            Some(b'[') => self.skip_array(),
            Some(_) => self.skip_primitive(),
            None => Err("unexpected end of settings.json while reading value".into()),
        }
    }

    fn skip_object(&mut self) -> Result<(), String> {
        if self.depth >= MAX_JSONC_DEPTH {
            return Err("settings.json nesting depth exceeded limit".into());
        }
        self.depth += 1;
        let result = (|| {
            self.pos += 1;
            loop {
                self.skip_ws_and_comments()?;
                match self.peek() {
                    Some(b'}') => {
                        self.pos += 1;
                        return Ok(());
                    }
                    Some(b'"') => {
                        self.scan_string()?;
                        self.skip_ws_and_comments()?;
                        if self.peek() != Some(b':') {
                            return Err("expected ':' inside nested JSON object".into());
                        }
                        self.pos += 1;
                        self.skip_ws_and_comments()?;
                        self.skip_value()?;
                        self.skip_ws_and_comments()?;
                        match self.peek() {
                            Some(b',') => self.pos += 1,
                            Some(b'}') => {}
                            _ => return Err("expected ',' or '}' inside nested JSON object".into()),
                        }
                    }
                    _ => return Err("expected key or '}' inside nested JSON object".into()),
                }
            }
        })();
        self.depth -= 1;
        result
    }

    fn skip_array(&mut self) -> Result<(), String> {
        if self.depth >= MAX_JSONC_DEPTH {
            return Err("settings.json nesting depth exceeded limit".into());
        }
        self.depth += 1;
        let result = (|| {
            self.pos += 1;
            loop {
                self.skip_ws_and_comments()?;
                match self.peek() {
                    Some(b']') => {
                        self.pos += 1;
                        return Ok(());
                    }
                    Some(_) => {
                        self.skip_value()?;
                        self.skip_ws_and_comments()?;
                        match self.peek() {
                            Some(b',') => self.pos += 1,
                            Some(b']') => {}
                            _ => return Err("expected ',' or ']' inside JSON array".into()),
                        }
                    }
                    None => return Err("unterminated JSON array".into()),
                }
            }
        })();
        self.depth -= 1;
        result
    }

    fn skip_primitive(&mut self) -> Result<(), String> {
        let start = self.pos;
        while let Some(byte) = self.peek() {
            if byte.is_ascii_whitespace()
                || matches!(byte, b',' | b'}' | b']')
                || self.bytes[self.pos..].starts_with(b"//")
                || self.bytes[self.pos..].starts_with(b"/*")
            {
                break;
            }
            self.pos += 1;
        }
        let token = &self.input[start..self.pos];
        if token.is_empty() {
            return Err("expected JSON value".into());
        }
        if matches!(token, "true" | "false" | "null")
            || serde_json::from_str::<serde_json::Number>(token).is_ok()
        {
            Ok(())
        } else {
            Err(format!("invalid JSON literal {token:?}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_inserts_into_commented_jsonc_without_trailing_comma() {
        let input = "\
{
  // Keep user comment intact
  \"editor.fontSize\": 14,
  \"workbench.colorTheme\": \"Default Dark+\" // inline comment
}
";
        let PatchResult::Updated(updated) = patch_title_setting(input).expect("patch") else {
            panic!("expected updated JSONC");
        };
        assert_eq!(
            updated,
            "\
{
  // Keep user comment intact
  \"editor.fontSize\": 14,
  \"workbench.colorTheme\": \"Default Dark+\", // inline comment
  \"terminal.integrated.tabs.title\": \"${sequence}\"
}
"
        );
    }

    #[test]
    fn patch_preserves_existing_trailing_comma_and_comments() {
        let input = "\
{
    /* block comment with } inside */
    \"editor.tabSize\": 2,
    // trailing comment
}
";
        let PatchResult::Updated(updated) = patch_title_setting(input).expect("patch") else {
            panic!("expected updated JSONC");
        };
        assert_eq!(
            updated,
            "\
{
    /* block comment with } inside */
    \"editor.tabSize\": 2,
    // trailing comment
    \"terminal.integrated.tabs.title\": \"${sequence}\"
}
"
        );
    }

    #[test]
    fn patch_replaces_explicit_default_process_and_skips_custom_values() {
        let explicit_default = "{\n  \"terminal.integrated.tabs.title\": \"${process}\"\n}\n";
        let PatchResult::Updated(updated) = patch_title_setting(explicit_default).expect("patch")
        else {
            panic!("expected replacement");
        };
        assert_eq!(
            updated,
            "{\n  \"terminal.integrated.tabs.title\": \"${sequence}\"\n}\n"
        );

        let already =
            "{\n  \"terminal.integrated.tabs.title\": \"${sequence}${separator}${cwdFolder}\"\n}\n";
        assert_eq!(
            patch_title_setting(already).expect("already"),
            PatchResult::AlreadyConfigured
        );

        let custom = "{\n  \"terminal.integrated.tabs.title\": \"${cwdFolder}\"\n}\n";
        assert_eq!(
            patch_title_setting(custom).expect("custom"),
            PatchResult::SkippedCustom("${cwdFolder}".into())
        );
    }

    #[test]
    fn patch_ignores_nested_key_with_same_name_and_handles_empty_or_single_line() {
        let nested = "{\n  \"nested\": {\n    \"terminal.integrated.tabs.title\": \"${cwdFolder}\"\n  }\n}\n";
        let PatchResult::Updated(updated) = patch_title_setting(nested).expect("nested") else {
            panic!("expected top-level insert");
        };
        assert!(
            updated.contains(
                "\"nested\": {\n    \"terminal.integrated.tabs.title\": \"${cwdFolder}\""
            )
        );
        assert!(updated.ends_with("  \"terminal.integrated.tabs.title\": \"${sequence}\"\n}\n"));

        let empty = "{}\n";
        let PatchResult::Updated(updated) = patch_title_setting(empty).expect("empty") else {
            panic!("expected empty insert");
        };
        assert_eq!(
            updated,
            "{\n    \"terminal.integrated.tabs.title\": \"${sequence}\"\n}\n"
        );

        let single_line = "{\"a\": 1}";
        let PatchResult::Updated(updated) = patch_title_setting(single_line).expect("single line")
        else {
            panic!("expected single line insert");
        };
        assert_eq!(
            updated,
            "{\"a\": 1, \"terminal.integrated.tabs.title\": \"${sequence}\"}"
        );
    }

    #[test]
    fn configure_and_inspect_only_touch_installed_editors() {
        let home = tempfile::tempdir().expect("home");
        let cursor_user = home.path().join("Library/Application Support/Cursor/User");
        fs::create_dir_all(&cursor_user).expect("cursor user dir");
        let cursor_settings = cursor_user.join("settings.json");
        fs::write(&cursor_settings, "{\n  // cursor\n  \"a\": 1\n}\n").expect("cursor settings");

        let code_user = home.path().join("Library/Application Support/Code/User");
        fs::create_dir_all(&code_user).expect("code user dir");

        let editors = detect_editors_in(home.path(), None, "macos");
        assert_eq!(editors.len(), 2);
        assert_eq!(editors[0].name, "Cursor");
        assert_eq!(editors[1].name, "VS Code");

        let reports = inspect_editor_titles_for(&editors);
        assert!(
            reports
                .iter()
                .all(|report| report.status == EditorTitleStatus::DefaultProcess)
        );

        let updates = configure_editor_titles_for(&editors);
        assert!(
            updates
                .iter()
                .all(|update| update.outcome == EditorTitleOutcome::Configured)
        );

        let second = configure_editor_titles_for(&editors);
        assert!(
            second
                .iter()
                .all(|update| update.outcome == EditorTitleOutcome::AlreadyConfigured)
        );

        let after = inspect_editor_titles_for(&editors);
        assert!(after.iter().all(|report| {
            report.status == EditorTitleStatus::Configured("${sequence}".into())
        }));
        assert!(
            !home
                .path()
                .join("Library/Application Support/Windsurf")
                .exists()
        );
    }

    #[test]
    fn patch_rejects_malformed_jsonc() {
        assert!(patch_title_setting("not json").is_err());
        assert!(patch_title_setting("{\"a\": 1").is_err());
        assert!(patch_title_setting("/* unclosed").is_err());
        assert!(patch_title_setting("[1, 2, 3]").is_err());
    }
}
