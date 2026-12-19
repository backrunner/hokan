use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use crate::{
    config::{AiAuth, Config, ConfigPaths, CredentialError, ProviderCredential},
    shell::{PROTOCOL_VERSION, ShellKind},
};

use super::{Check, CheckLevel, ShellIntegrationReport};

pub(super) fn configured_shell_ready(shells: &BTreeMap<&'static str, bool>) -> bool {
    env::var("SHELL")
        .ok()
        .and_then(|shell| shell.parse::<ShellKind>().ok())
        .is_some_and(|shell| shells.get(shell.name()).copied().unwrap_or(false))
}

pub(super) fn inspect_config() -> (Option<ConfigPaths>, Option<Config>, Check, Check) {
    let paths = match ConfigPaths::discover() {
        Ok(paths) => paths,
        Err(error) => {
            let detail = error.to_string();
            return (
                None,
                None,
                Check::new(CheckLevel::Error, detail.clone()),
                Check::new(CheckLevel::Error, detail),
            );
        }
    };
    if fs::symlink_metadata(&paths.config_file)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return (
            Some(paths),
            Some(Config::default()),
            Check::new(CheckLevel::NotApplicable, "not created; defaults are valid"),
            Check::new(CheckLevel::Ok, "default bindings have no conflicts"),
        );
    }
    match Config::load(&paths.config_file) {
        Ok(config) => (
            Some(paths),
            Some(config),
            Check::new(CheckLevel::Ok, "TOML and values are valid"),
            Check::new(CheckLevel::Ok, "enabled bindings have no conflicts"),
        ),
        Err(error) => {
            let detail = error.to_string();
            (
                Some(paths),
                None,
                Check::new(CheckLevel::Error, detail.clone()),
                Check::new(CheckLevel::Error, format!("not validated: {detail}")),
            )
        }
    }
}

pub(super) fn inspect_data_directories(
    paths: Option<&ConfigPaths>,
) -> BTreeMap<&'static str, Check> {
    let Some(paths) = paths else {
        return BTreeMap::new();
    };
    let mut directories = BTreeMap::new();
    if let Some(config_directory) = paths.config_file.parent() {
        directories.insert(
            "config",
            inspect_directory(config_directory, DirectoryPolicy::OwnerOnlyWrites),
        );
    }
    directories.insert(
        "state",
        inspect_directory(&paths.state_directory, DirectoryPolicy::Private),
    );
    directories.insert(
        "cache",
        inspect_directory(&paths.cache_directory, DirectoryPolicy::OwnerOnlyWrites),
    );
    directories
}

#[derive(Clone, Copy)]
pub(super) enum DirectoryPolicy {
    Private,
    OwnerOnlyWrites,
}

pub(super) fn inspect_directory(path: &Path, policy: DirectoryPolicy) -> Check {
    let normalized = path.components().collect::<std::path::PathBuf>();
    let metadata = match policy {
        DirectoryPolicy::Private => fs::symlink_metadata(&normalized),
        DirectoryPolicy::OwnerOnlyWrites => fs::metadata(&normalized),
    };
    let metadata = match metadata {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Check::new(CheckLevel::NotApplicable, "not created yet");
        }
        Err(error) => return Check::new(CheckLevel::Error, format!("cannot inspect: {error}")),
    };
    if metadata.file_type().is_symlink() {
        return Check::new(
            CheckLevel::Error,
            "private directory must not be a symbolic link",
        );
    }
    if !metadata.is_dir() {
        return Check::new(CheckLevel::Error, "path exists but is not a directory");
    }
    inspect_directory_metadata(&metadata, policy)
}

#[cfg(unix)]
fn inspect_directory_metadata(metadata: &fs::Metadata, policy: DirectoryPolicy) -> Check {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let mode = metadata.permissions().mode() & 0o777;
    if metadata.uid() != nix::unistd::geteuid().as_raw() {
        return Check::new(
            CheckLevel::Error,
            format!("owner differs from the current user; mode {mode:03o}"),
        );
    }
    let forbidden = match policy {
        DirectoryPolicy::Private => mode & 0o077,
        DirectoryPolicy::OwnerOnlyWrites => mode & 0o022,
    };
    if forbidden != 0 {
        let expectation = match policy {
            DirectoryPolicy::Private => "group/other access must be disabled",
            DirectoryPolicy::OwnerOnlyWrites => "group/other write access must be disabled",
        };
        return Check::new(CheckLevel::Error, format!("mode {mode:03o}; {expectation}"));
    }
    Check::new(
        CheckLevel::Ok,
        format!("owned by current user; mode {mode:03o}"),
    )
}

#[cfg(not(unix))]
fn inspect_directory_metadata(_: &fs::Metadata, _: DirectoryPolicy) -> Check {
    Check::new(
        CheckLevel::NotApplicable,
        "ownership and mode checks unavailable",
    )
}

pub(super) fn inspect_ai(config: Option<&Config>, paths: Option<&ConfigPaths>) -> Check {
    let (Some(config), Some(paths)) = (config, paths) else {
        return Check::new(CheckLevel::Error, "configuration is unavailable");
    };
    let file_configured =
        crate::config::resolve_credential_path(&config.ai, &paths.credentials_file).is_some();
    if !config.ai.enabled && !file_configured {
        return Check::new(CheckLevel::NotApplicable, "disabled; no credential is read");
    }
    match inspect_ai_credential(config, paths) {
        Ok(()) if config.ai.enabled => Check::new(
            CheckLevel::Ok,
            "enabled; endpoint, model, and credential are valid",
        ),
        Ok(()) => Check::new(
            CheckLevel::Ok,
            "disabled; configured credential file is private and valid",
        ),
        Err(error) => Check::new(CheckLevel::Error, error.to_string()),
    }
}

/// Validates the credential the way the configured auth method consumes it:
/// API-key configs resolve through `load_api_key`, OAuth configs require a
/// stored OAuth token set for `ai.provider` (an API-key entry does not
/// satisfy an OAuth setup).
fn inspect_ai_credential(config: &Config, paths: &ConfigPaths) -> crate::Result<()> {
    if config.ai.auth == AiAuth::OAuth {
        let provider = config.ai.provider.trim();
        let path = crate::config::resolve_credential_path(&config.ai, &paths.credentials_file)
            .unwrap_or_else(|| paths.credentials_file.clone());
        return match crate::config::read_credential(&path, provider) {
            Ok(ProviderCredential::OAuth(_)) => Ok(()),
            Ok(ProviderCredential::ApiKey(_)) => Err(CredentialError::InvalidFormat),
            Err(error) => Err(error),
        }
        .map_err(|error| crate::Error::Config(error.to_string()));
    }
    if crate::config::AI_NO_AUTH_PROVIDER_SLUGS.contains(&config.ai.provider.trim()) {
        if crate::config::resolve_credential_path(&config.ai, &paths.credentials_file).is_none() {
            return Ok(());
        }
        return match crate::config::load_api_key(&config.ai, &paths.credentials_file) {
            Ok(_) | Err(CredentialError::Missing) => Ok(()),
            Err(error) => Err(crate::Error::Config(error.to_string())),
        };
    }
    crate::config::load_api_key(&config.ai, &paths.credentials_file)
        .map(|_| ())
        .map_err(|error| crate::Error::Config(error.to_string()))
}

/// Provider/auth/credential-source lines reported for an enabled AI config.
/// Never carries secrets: OAuth reports only whether the credentials entry
/// exists, API-key configs report no credential detail (the `ai` check
/// already validates the key without echoing it).
pub(super) struct AiDetails {
    pub(super) provider: Option<String>,
    pub(super) auth: &'static str,
    pub(super) credential: Option<String>,
}

pub(super) fn inspect_ai_details(
    config: Option<&Config>,
    paths: Option<&ConfigPaths>,
) -> Option<AiDetails> {
    let config = config?;
    if !config.ai.enabled {
        return None;
    }
    let provider = config.ai.provider.trim();
    let auth = match config.ai.auth {
        AiAuth::ApiKey => "api-key",
        AiAuth::OAuth => "oauth",
    };
    let credential = if config.ai.auth == AiAuth::OAuth {
        let paths = paths?;
        let path = crate::config::resolve_credential_path(&config.ai, &paths.credentials_file)
            .unwrap_or_else(|| paths.credentials_file.clone());
        let detail = match crate::config::read_credential(&path, provider) {
            Ok(ProviderCredential::OAuth(_)) => {
                format!("{} entry for {provider} is present", path.display())
            }
            Ok(ProviderCredential::ApiKey(_)) => {
                format!(
                    "{} entry for {provider} is an API key, not OAuth tokens",
                    path.display()
                )
            }
            Err(CredentialError::Missing) => {
                format!("no entry for {provider} in {}", path.display())
            }
            Err(error) => format!("{} is unreadable: {error}", path.display()),
        };
        Some(detail)
    } else {
        None
    };
    Some(AiDetails {
        provider: (!provider.is_empty()).then(|| provider.to_owned()),
        auth,
        credential,
    })
}

pub(super) fn inspect_debug_logging(config: Option<&Config>, paths: Option<&ConfigPaths>) -> Check {
    let (Some(config), Some(paths)) = (config, paths) else {
        return Check::new(CheckLevel::Error, "configuration is unavailable");
    };
    if !config.logging.enabled {
        return Check::new(
            CheckLevel::NotApplicable,
            "disabled; no log file is created",
        );
    }
    let directory = inspect_directory(&paths.state_directory, DirectoryPolicy::Private);
    if directory.level == CheckLevel::Error {
        return Check::new(
            CheckLevel::Error,
            format!("state directory is unsafe: {}", directory.detail),
        );
    }
    Check::new(
        CheckLevel::Ok,
        format!(
            "enabled; {} bytes per file with {} rotations; typed events exclude query text",
            config.logging.max_bytes, config.logging.rotations
        ),
    )
}

/// Update-section fields reported alongside the `update` check line.
pub(super) struct UpdateDetails {
    pub(super) check: Check,
    pub(super) channel: Option<String>,
    pub(super) interval_secs: Option<u64>,
    /// Latest version the most recent check recorded in the TTL cache.
    pub(super) latest_known: Option<String>,
    pub(super) exe: Check,
}

pub(super) fn inspect_update(
    config: Option<&Config>,
    paths: Option<&ConfigPaths>,
    exe: &Path,
) -> UpdateDetails {
    let exe_check = inspect_update_exe(exe);
    let (Some(config), Some(paths)) = (config, paths) else {
        return UpdateDetails {
            check: Check::new(CheckLevel::Error, "configuration is unavailable"),
            channel: None,
            interval_secs: None,
            latest_known: None,
            exe: exe_check,
        };
    };
    let check = if config.update.enabled {
        Check::new(
            CheckLevel::Ok,
            format!(
                "enabled; channel {}, checks every {}s",
                crate::update::Channel::current(),
                config.update.interval_secs
            ),
        )
    } else {
        Check::new(
            CheckLevel::NotApplicable,
            "disabled; no background update checks run",
        )
    };
    let latest_known = crate::update::read_cached_check(&paths.state_directory)
        .filter(|cached| cached.channel == crate::update::Channel::current().as_str())
        .map(|cached| cached.latest_known);
    UpdateDetails {
        check,
        channel: Some(crate::update::Channel::current().as_str().to_owned()),
        interval_secs: Some(config.update.interval_secs),
        latest_known,
        exe: exe_check,
    }
}

/// Writability of the running executable's directory: package-manager
/// installs live in system paths that self-update must not touch.
fn inspect_update_exe(exe: &Path) -> Check {
    let resolved = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    if crate::update::managed_install(&resolved) {
        return Check::new(
            CheckLevel::Warn,
            "managed installation; upgrade through your package manager",
        );
    }
    let directory = resolved.parent().unwrap_or(&resolved);
    if crate::update::directory_writable(directory) {
        Check::new(
            CheckLevel::Ok,
            format!(
                "{} is writable; self-updates can apply",
                directory.display()
            ),
        )
    } else {
        Check::new(
            CheckLevel::Warn,
            format!(
                "{} is not writable or has unsafe ownership/permissions; check installation permissions or upgrade through your package manager",
                directory.display()
            ),
        )
    }
}

pub(super) fn inspect_shell_integration() -> ShellIntegrationReport {
    let active = env::var_os("HOKAN_ACTIVE").is_some();
    if !active {
        let inactive = || {
            Check::new(
                CheckLevel::NotApplicable,
                "not inside a running Hokan child shell",
            )
        };
        return ShellIntegrationReport {
            active,
            hook: inactive(),
            protocol: inactive(),
            session_directory: inactive(),
            control_channel: inactive(),
        };
    }

    let hook = if env::var_os("HOKAN_SESSION_TOKEN").is_some() {
        Check::new(CheckLevel::Ok, "session marker and token are present")
    } else {
        Check::new(CheckLevel::Error, "HOKAN_SESSION_TOKEN is missing")
    };
    let protocol = match env::var("HOKAN_PROTOCOL_VERSION") {
        Ok(value) if value == PROTOCOL_VERSION.to_string() => {
            Check::new(CheckLevel::Ok, format!("protocol v{PROTOCOL_VERSION}"))
        }
        Ok(value) => Check::new(
            CheckLevel::Error,
            format!("hook protocol {value:?} does not match v{PROTOCOL_VERSION}"),
        ),
        Err(_) => Check::new(CheckLevel::Error, "HOKAN_PROTOCOL_VERSION is missing"),
    };
    let session_path = env::var_os("HOKAN_SESSION_DIR").map(PathBuf::from);
    let session_directory = session_path.as_ref().map_or_else(
        || Check::new(CheckLevel::Error, "HOKAN_SESSION_DIR is missing"),
        |path| inspect_directory(path, DirectoryPolicy::Private),
    );
    let control_channel = match (
        session_path.as_deref(),
        env::var_os("HOKAN_CONTROL_FIFO").map(PathBuf::from),
    ) {
        (_, None) => Check::new(CheckLevel::Error, "HOKAN_CONTROL_FIFO is missing"),
        (session, Some(path)) => inspect_control_channel(session, &path),
    };
    ShellIntegrationReport {
        active,
        hook,
        protocol,
        session_directory,
        control_channel,
    }
}

#[cfg(unix)]
pub(super) fn inspect_control_channel(session: Option<&Path>, path: &Path) -> Check {
    use std::os::unix::fs::FileTypeExt;

    if session.is_none_or(|session| path.parent() != Some(session)) {
        return Check::new(
            CheckLevel::Error,
            "control FIFO is outside HOKAN_SESSION_DIR",
        );
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_fifo() => {
            Check::new(CheckLevel::Ok, "private control FIFO is present")
        }
        Ok(_) => Check::new(CheckLevel::Error, "control path is not a FIFO"),
        Err(error) => Check::new(CheckLevel::Error, format!("cannot inspect FIFO: {error}")),
    }
}

#[cfg(not(unix))]
pub(super) fn inspect_control_channel(_: Option<&Path>, _: &Path) -> Check {
    Check::new(CheckLevel::NotApplicable, "FIFO checks unavailable")
}

/// Nerd Font coverage for the overlay icon column. Probing is best-effort:
/// a terminal cannot be asked which font it renders with, so this checks
/// terminals with bundled symbols, the configured font where readable, then
/// the installed font files.
pub(super) fn inspect_nerd_font(config: Option<&Config>) -> Check {
    if config.is_some_and(|config| !config.ui.nerd_fonts) {
        return Check::new(
            CheckLevel::NotApplicable,
            "overlay icons are disabled (ui.nerd_fonts = false)",
        );
    }
    use crate::platform::fonts::NerdFontCoverage;
    let probe = crate::platform::fonts::probe();
    let note = probe
        .note
        .map(|note| format!("; {note}"))
        .unwrap_or_default();
    match probe.coverage {
        NerdFontCoverage::Covered(detail) => Check::new(CheckLevel::Ok, format!("{detail}{note}")),
        NerdFontCoverage::Installed(names) => {
            let mut preview: Vec<&str> = names.iter().take(3).map(String::as_str).collect();
            if names.len() > 3 {
                preview.push("…");
            }
            Check::new(
                CheckLevel::Ok,
                format!("installed: {}{note}", preview.join(", ")),
            )
        }
        NerdFontCoverage::Missing => Check::new(
            CheckLevel::Warn,
            format!(
                "no Nerd Font found — overlay icons render as placeholder boxes; `hokan install` installs Symbols Nerd Font{note}"
            ),
        ),
        NerdFontCoverage::RemoteClient => Check::new(
            CheckLevel::NotApplicable,
            "remote session — glyphs depend on the local terminal's font",
        ),
    }
}

/// Editor tab-title readiness for VS Code-family integrated terminals (Cursor,
/// VS Code, Windsurf, VSCodium, ...), whose default `"${process}"` template
/// reads the outer PTY executable (`hokan`) instead of Hokan's OSC 0 title.
pub(super) fn inspect_editor_title(config: Option<&Config>) -> Check {
    use crate::platform::editor::{inspect_editor_titles, running_in_vscode_family};

    if config.is_some_and(|config| !config.ui.sync_title) {
        return Check::new(
            CheckLevel::NotApplicable,
            "title sync is disabled (ui.sync_title = false)",
        );
    }
    inspect_editor_title_reports(&inspect_editor_titles(), running_in_vscode_family())
}

pub(super) fn inspect_editor_title_reports(
    reports: &[crate::platform::editor::EditorTitleReport],
    in_vscode_family: bool,
) -> Check {
    use crate::platform::editor::EditorTitleStatus;

    if reports.is_empty() {
        if in_vscode_family {
            return Check::new(
                CheckLevel::Warn,
                "running inside a VS Code-family terminal, but no editor User settings directory was found; set \"terminal.integrated.tabs.title\": \"${sequence}\" in editor settings",
            );
        }
        return Check::new(
            CheckLevel::NotApplicable,
            "no Cursor / VS Code user settings directory detected",
        );
    }

    let mut configured = Vec::new();
    let mut needs_update = Vec::new();
    let mut custom = Vec::new();
    let mut unreadable = Vec::new();

    for report in reports {
        match &report.status {
            EditorTitleStatus::Configured(_) => configured.push(report.editor.name),
            EditorTitleStatus::DefaultProcess => needs_update.push(report.editor.name),
            EditorTitleStatus::Custom(value) => {
                custom.push(format!("{}={value:?}", report.editor.name));
            }
            EditorTitleStatus::Unreadable(error) => {
                unreadable.push(format!("{} ({error})", report.editor.name));
            }
        }
    }

    if !needs_update.is_empty() || !unreadable.is_empty() {
        let mut parts = Vec::new();
        if !needs_update.is_empty() {
            let verb = if needs_update.len() == 1 {
                "uses"
            } else {
                "use"
            };
            parts.push(format!(
                "{} still {verb} ${{process}} (tabs show hokan); run `hokan install` or set \"terminal.integrated.tabs.title\": \"${{sequence}}\"",
                needs_update.join(", ")
            ));
        }
        if !unreadable.is_empty() {
            parts.push(format!("unreadable: {}", unreadable.join("; ")));
        }
        if !configured.is_empty() {
            parts.push(format!("configured: {}", configured.join(", ")));
        }
        if !custom.is_empty() {
            parts.push(format!("custom: {}", custom.join(", ")));
        }
        return Check::new(CheckLevel::Warn, parts.join("; "));
    }

    if !custom.is_empty() && configured.is_empty() {
        return Check::new(
            CheckLevel::Ok,
            format!(
                "custom terminal.integrated.tabs.title preserved ({})",
                custom.join(", ")
            ),
        );
    }

    let verb = if configured.len() == 1 { "uses" } else { "use" };
    let mut detail = format!(
        "{} {verb} ${{sequence}} for tab titles",
        configured.join(", ")
    );
    if !custom.is_empty() {
        detail.push_str(&format!("; custom: {}", custom.join(", ")));
    }
    Check::new(CheckLevel::Ok, detail)
}

pub(super) fn find_on_path(command: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|directory| directory.join(command))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    executable_permissions(metadata.permissions(), path.as_os_str())
}

#[cfg(unix)]
fn executable_permissions(permissions: fs::Permissions, _: &OsStr) -> bool {
    use std::os::unix::fs::PermissionsExt;
    permissions.mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable_permissions(_: fs::Permissions, path: &OsStr) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}
