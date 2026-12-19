use std::{
    fs,
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use nix::fcntl::OFlag;
use serde::{Deserialize, Serialize};

use crate::shell::ShellKind;

const CONFIG_MAX_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub version: u32,
    pub core: CoreConfig,
    pub ui: UiConfig,
    pub keys: KeysConfig,
    pub history: HistoryConfig,
    pub completion: CompletionConfig,
    pub logging: LoggingConfig,
    pub ai: AiConfig,
    pub update: UpdateConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            core: CoreConfig::default(),
            ui: UiConfig::default(),
            keys: KeysConfig::default(),
            history: HistoryConfig::default(),
            completion: CompletionConfig::default(),
            logging: LoggingConfig::default(),
            ai: AiConfig::default(),
            update: UpdateConfig::default(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> crate::Result<Self> {
        let mut options = fs::OpenOptions::new();
        options.read(true).custom_flags(OFlag::O_NONBLOCK.bits());
        let mut file = match options.open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => match fs::symlink_metadata(path) {
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    return Ok(Self::default());
                }
                _ => return Err(config_read_error(path, error)),
            },
            Err(error) => return Err(config_read_error(path, error)),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(crate::Error::Config(format!(
                "{} is not a regular configuration file",
                path.display()
            )));
        }
        if metadata.len() > CONFIG_MAX_BYTES {
            return Err(crate::Error::Config(format!(
                "{} exceeds the 1 MiB configuration limit",
                path.display()
            )));
        }
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(CONFIG_MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > CONFIG_MAX_BYTES {
            return Err(crate::Error::Config(format!(
                "{} exceeds the 1 MiB configuration limit",
                path.display()
            )));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| crate::Error::Config(format!("{} is not valid UTF-8", path.display())))?;
        let config: Self = toml::from_str(&text).map_err(|error| {
            let location = error
                .span()
                .and_then(|span| text.get(..span.start))
                .map(|prefix| {
                    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
                    let column = prefix
                        .rsplit('\n')
                        .next()
                        .map_or(1, |tail| tail.chars().count() + 1);
                    format!(" at line {line}, column {column}")
                })
                .unwrap_or_default();
            crate::Error::Config(format!(
                "{}: invalid TOML configuration{location}",
                path.display()
            ))
        })?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> crate::Result<()> {
        if self.version != 1 {
            return Err(crate::Error::Config(format!(
                "unsupported config version {}",
                self.version
            )));
        }
        if !(3..=50).contains(&self.ui.max_rows) {
            return Err(crate::Error::Config(
                "ui.max_rows must be 3..=50 (bordered overlay minimum)".into(),
            ));
        }
        if !(40..=240).contains(&self.ui.max_width) {
            return Err(crate::Error::Config("ui.max_width must be 40..=240".into()));
        }
        if !matches!(self.ui.color.as_str(), "auto" | "always" | "never") {
            return Err(crate::Error::Config(
                "ui.color must be auto, always, or never".into(),
            ));
        }
        self.keys.validate()?;
        if !(100..=100_000).contains(&self.history.max_command_bytes) {
            return Err(crate::Error::Config(
                "history.max_command_bytes must be 100..=100000".into(),
            ));
        }
        if !(10..=5_000).contains(&self.completion.local_timeout_ms)
            || (self.completion.max_candidates != 0
                && !(10..=10_000).contains(&self.completion.max_candidates))
        {
            return Err(crate::Error::Config(
                "completion limits are outside their supported range".into(),
            ));
        }
        if !(64 * 1024..=64 * 1024 * 1024).contains(&self.logging.max_bytes)
            || !(1..=10).contains(&self.logging.rotations)
        {
            return Err(crate::Error::Config(
                "logging.max_bytes must be 65536..=67108864 and logging.rotations must be 1..=10"
                    .into(),
            ));
        }
        if !(60..=86_400).contains(&self.update.interval_secs) {
            return Err(crate::Error::Config(
                "update.interval_secs must be 60..=86400".into(),
            ));
        }
        if let Some(account_id) = self.ai.account_id.as_deref()
            && super::validate_account_id(account_id).is_err()
        {
            return Err(crate::Error::Config(
                "ai.account_id must be non-empty printable ASCII without whitespace".into(),
            ));
        }
        if self.ai.enabled {
            let provider = self.ai.provider.trim();
            if !provider.is_empty() && !AI_PROVIDER_SLUGS.contains(&provider) {
                return Err(crate::Error::Config(format!(
                    "ai.provider must be one of: {}",
                    AI_PROVIDER_SLUGS.join(", ")
                )));
            }
            let oauth = self.ai.auth == AiAuth::OAuth;
            if oauth && !AI_OAUTH_PROVIDER_SLUGS.contains(&provider) {
                return Err(crate::Error::Config(
                    "ai.auth = oauth requires ai.provider to be one of: openai-oauth, gemini-oauth, grok-oauth"
                    .into(),
                ));
            }
            let no_auth = AI_NO_AUTH_PROVIDER_SLUGS.contains(&provider);
            let has_credential_source = self
                .ai
                .api_key_file
                .as_ref()
                .is_some_and(|path| !path.as_os_str().is_empty())
                || !self.ai.api_key_env.trim().is_empty();
            if self.ai.endpoint.trim().is_empty()
                || self.ai.model.trim().is_empty()
                || !(oauth || no_auth || has_credential_source)
            {
                return Err(crate::Error::Config(
                    "enabled AI requires endpoint, model, and a credential source unless the provider is credential-free"
                        .into(),
                ));
            }
            if !(1_000..=120_000).contains(&self.ai.timeout_ms) {
                return Err(crate::Error::Config(
                    "ai.timeout_ms must be 1000..=120000".into(),
                ));
            }
            let endpoint = reqwest::Url::parse(self.ai.endpoint.trim()).map_err(|_| {
                crate::Error::Config("ai.endpoint must be an absolute HTTP(S) URL".into())
            })?;
            if !matches!(endpoint.scheme(), "http" | "https")
                || endpoint.host_str().is_none()
                || !endpoint.username().is_empty()
                || endpoint.password().is_some()
                || endpoint.query().is_some()
                || endpoint.fragment().is_some()
            {
                return Err(crate::Error::Config(
                    "ai.endpoint must be an HTTP(S) URL without credentials, query, or fragment"
                        .into(),
                ));
            }
        }
        Ok(())
    }

    pub fn write_default(path: &Path) -> crate::Result<()> {
        let (temporary, directory) = Self::default().stage_write(path)?;
        match temporary.persist_noclobber(path) {
            Ok(_) => {}
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                return Err(crate::Error::Config(format!(
                    "refusing to overwrite {}",
                    path.display()
                )));
            }
            Err(error) => return Err(error.error.into()),
        }
        directory.sync_all()?;
        Ok(())
    }

    pub fn write_atomic(&self, path: &Path) -> crate::Result<()> {
        let (temporary, directory) = self.stage_write(path)?;
        temporary.persist(path).map_err(|error| error.error)?;
        directory.sync_all()?;
        Ok(())
    }

    pub(crate) fn lock_edit(path: &Path) -> crate::Result<fs::File> {
        use fs2::FileExt;

        create_owner_writable_dir(crate::local_file::parent(path)?)?;
        let lock = crate::local_file::open_lock(&crate::local_file::with_suffix(path, ".lock"))?;
        FileExt::lock_exclusive(&lock)?;
        Ok(lock)
    }

    pub(crate) fn write_with_credential(
        &self,
        path: &Path,
        credential_path: &Path,
        slug: &str,
        credential: &super::ProviderCredential,
    ) -> crate::Result<()> {
        let (temporary, directory) = self.stage_write(path)?;
        let slug = if slug.is_empty() {
            super::credentials::LEGACY_PROVIDER_SLUG
        } else {
            slug
        };
        super::credentials::write_credential_then(credential_path, slug, credential, || {
            temporary
                .persist(path)
                .map(|_| ())
                .map_err(|error| error.error)
        })?;
        directory.sync_all()?;
        Ok(())
    }

    fn stage_write(&self, path: &Path) -> crate::Result<(tempfile::NamedTempFile, fs::File)> {
        self.validate()?;
        let parent = crate::local_file::parent(path)?;
        create_owner_writable_dir(parent)?;
        let directory = fs::File::open(parent)?;
        let text = toml::to_string_pretty(self)
            .map_err(|error| crate::Error::Config(error.to_string()))?;
        let mut temporary = tempfile::Builder::new()
            .prefix(".config.toml.")
            .tempfile_in(parent)?;
        temporary.write_all(text.as_bytes())?;
        temporary.as_file().sync_all()?;
        Ok((temporary, directory))
    }
}

fn create_owner_writable_dir(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(path)
}

fn config_read_error(path: &Path, error: std::io::Error) -> crate::Error {
    crate::Error::Config(format!("cannot open {}: {error}", path.display()))
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CoreConfig {
    pub shell: Option<ShellKind>,
    pub login_shell: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    /// Total overlay box height including the two border rows (3..=50).
    pub max_rows: usize,
    pub max_width: usize,
    pub color: String,
    /// Render the Nerd Font icon column (requires a Nerd Font in the terminal).
    pub nerd_fonts: bool,
    /// Publish shell/foreground program titles through OSC 0.
    pub sync_title: bool,
    /// What Hokan publishes for foreground commands when `sync_title = true`.
    pub title_mode: TitleMode,
    /// Removed in favor of `nerd_fonts`; accepted so old configs still load.
    #[serde(skip_serializing)]
    pub ascii_icons: Option<bool>,
    pub show_hidden: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeyBinding {
    Disabled,
    Up,
    Down,
    PageUp,
    PageDown,
    Tab,
    BackTab,
    Enter,
    Escape,
    CtrlC,
    CtrlD,
    CtrlL,
    CtrlR,
}

impl KeyBinding {
    #[must_use]
    pub const fn matches(self, input: &crate::terminal::InputKind) -> bool {
        matches!(
            (self, input),
            (Self::Up, crate::terminal::InputKind::Up)
                | (Self::Down, crate::terminal::InputKind::Down)
                | (Self::PageUp, crate::terminal::InputKind::PageUp)
                | (Self::PageDown, crate::terminal::InputKind::PageDown)
                | (Self::Tab, crate::terminal::InputKind::Tab)
                | (Self::BackTab, crate::terminal::InputKind::BackTab)
                | (Self::Enter, crate::terminal::InputKind::Enter)
                | (Self::Escape, crate::terminal::InputKind::Escape)
                | (Self::CtrlC, crate::terminal::InputKind::CtrlC)
                | (Self::CtrlD, crate::terminal::InputKind::CtrlD)
                | (Self::CtrlL, crate::terminal::InputKind::CtrlL)
                | (Self::CtrlR, crate::terminal::InputKind::CtrlR)
        )
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeysConfig {
    pub accept: KeyBinding,
    /// Enter is two-state: with no selection it executes the typed buffer
    /// as-is (pass-through); with an explicit selection it activates the
    /// selected candidate — executing runnable ones (after a confirmation
    /// step when dangerous) and degrading to the Tab fill-back otherwise.
    pub activate: KeyBinding,
    pub up: KeyBinding,
    pub down: KeyBinding,
    pub page_up: KeyBinding,
    pub page_down: KeyBinding,
    pub dismiss: KeyBinding,
    pub history: KeyBinding,
    pub toggle: KeyBinding,
}

impl Default for KeysConfig {
    fn default() -> Self {
        Self {
            accept: KeyBinding::Tab,
            activate: KeyBinding::Enter,
            up: KeyBinding::Up,
            down: KeyBinding::Down,
            page_up: KeyBinding::PageUp,
            page_down: KeyBinding::PageDown,
            dismiss: KeyBinding::Escape,
            history: KeyBinding::CtrlR,
            toggle: KeyBinding::BackTab,
        }
    }
}

impl KeysConfig {
    fn validate(&self) -> crate::Result<()> {
        let bindings = [
            ("accept", self.accept),
            ("activate", self.activate),
            ("up", self.up),
            ("down", self.down),
            ("page_up", self.page_up),
            ("page_down", self.page_down),
            ("dismiss", self.dismiss),
            ("history", self.history),
            ("toggle", self.toggle),
        ];
        for (index, (name, binding)) in bindings.iter().enumerate() {
            if *binding == KeyBinding::Disabled {
                continue;
            }
            if let Some((other, _)) = bindings[..index]
                .iter()
                .find(|(_, previous)| previous == binding)
            {
                return Err(crate::Error::Config(format!(
                    "keys.{name} conflicts with keys.{other}"
                )));
            }
        }
        Ok(())
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            max_rows: 8,
            max_width: 76,
            color: "auto".into(),
            nerd_fonts: true,
            sync_title: true,
            title_mode: TitleMode::Command,
            ascii_icons: None,
            show_hidden: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TitleMode {
    /// Publish a sanitized command summary (for example `npm run dev` or
    /// `cargo test`), falling back to the foreground process name.
    #[default]
    Command,
    /// Publish only the foreground executable basename (for example `node` or
    /// `cargo`).
    Process,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryConfig {
    pub enabled: bool,
    pub max_command_bytes: usize,
    pub exclude: Vec<String>,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_command_bytes: 16_384,
            exclude: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompletionConfig {
    /// Provider work between incremental batches; later sources still run.
    pub local_timeout_ms: u64,
    /// Maximum ranked rows, or zero to keep all matching candidates.
    pub max_candidates: usize,
    pub cd_enter_behavior: CdEnterBehavior,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CdEnterBehavior {
    #[default]
    Execute,
    Continue,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingConfig {
    pub enabled: bool,
    pub max_bytes: u64,
    pub rotations: usize,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_bytes: 1024 * 1024,
            rotations: 3,
        }
    }
}

impl Default for CompletionConfig {
    fn default() -> Self {
        Self {
            local_timeout_ms: 100,
            max_candidates: 0,
            cd_enter_behavior: CdEnterBehavior::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AiConfig {
    pub enabled: bool,
    /// Provider registry slug; `""` keeps the legacy single-endpoint behavior.
    pub provider: String,
    pub auth: AiAuth,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    pub endpoint: String,
    pub model: String,
    pub api_key_env: String,
    pub api_key_file: Option<PathBuf>,
    pub timeout_ms: u64,
    pub trigger_prefix: String,
    pub send_cwd_basename: bool,
}

/// Credential kind a provider entry uses, serialized kebab-case (`api-key` / `oauth`).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AiAuth {
    #[default]
    ApiKey,
    // `rename_all` alone would produce `o-auth`.
    #[serde(rename = "oauth")]
    OAuth,
}

/// Slugs accepted by `ai.provider`. Duplicated from `ai::providers::registry()`
/// because config is the lower-level module and must not depend on the ai
/// module; the `ai::providers` tests assert both lists stay in sync.
pub(crate) const AI_PROVIDER_SLUGS: [&str; 36] = [
    "deepseek",
    "openai-oauth",
    "gemini-oauth",
    "gemini",
    "grok-oauth",
    "grok",
    "ollama",
    "lmstudio",
    "custom",
    "opencode-go",
    "openrouter",
    "kimi-coding",
    "openai-api",
    "anthropic",
    "groq",
    "mistral",
    "together",
    "kimi",
    "kimi-cn",
    "zai",
    "stepfun",
    "alibaba",
    "alibaba-coding-plan",
    "ollama-cloud",
    "opencode-zen",
    "ai-gateway",
    "huggingface",
    "nvidia",
    "kilocode",
    "xiaomi",
    "tencent-tokenhub",
    "fireworks",
    "novita",
    "deepinfra",
    "minimax",
    "minimax-cn",
];

/// Slugs whose registry entries support `auth = "oauth"`.
pub(crate) const AI_OAUTH_PROVIDER_SLUGS: [&str; 3] =
    ["openai-oauth", "gemini-oauth", "grok-oauth"];

/// Slugs whose registry entries require no credential.
pub(crate) const AI_NO_AUTH_PROVIDER_SLUGS: [&str; 2] = ["ollama", "lmstudio"];

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: String::new(),
            auth: AiAuth::default(),
            account_id: None,
            endpoint: "https://api.openai.com/v1".into(),
            model: String::new(),
            api_key_env: "OPENAI_API_KEY".into(),
            api_key_file: None,
            timeout_ms: 8_000,
            trigger_prefix: "??".into(),
            send_cwd_basename: true,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateConfig {
    pub enabled: bool,
    /// Legacy setting, accepted but ignored. Updates follow the installed build;
    /// `upgrade --channel` selects another channel for one invocation only.
    #[serde(skip_serializing)]
    pub channel: Option<String>,
    pub interval_secs: u64,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            channel: None,
            interval_secs: 1_800,
        }
    }
}

#[cfg(test)]
mod tests;
