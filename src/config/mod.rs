mod credentials;
mod model;
mod paths;
mod reload;

pub use credentials::{
    CredentialError, OAuthTokens, ProviderCredential, configured_credential_available,
    credential_available, delete_credential, load_api_key, read_credential,
    resolve_credential_path, write_api_key, write_credential,
};
pub(crate) use credentials::{
    replace_oauth_if_current, same_oauth_tokens, validate_account_id, validate_secret,
};
pub(crate) use model::AI_NO_AUTH_PROVIDER_SLUGS;
#[cfg(test)]
pub(crate) use model::{AI_OAUTH_PROVIDER_SLUGS, AI_PROVIDER_SLUGS};
pub use model::{
    AiAuth, AiConfig, CdEnterBehavior, Config, HistoryConfig, KeyBinding, KeysConfig,
    LoggingConfig, TitleMode, UiConfig, UpdateConfig,
};
pub use paths::ConfigPaths;
pub use reload::{ConfigReload, ConfigWatcher};
