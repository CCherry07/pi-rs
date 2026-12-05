//! Coding settings and disk adapter over programmable `pi::providers::catalog::check_provider_auth`.

use pi::providers::catalog::{
    AuthCheckDefaults, AuthCheckOptions, AuthCheckResult, check_provider_auth,
};
use pi_settings::SettingsManager;

use crate::Config;
use crate::host::disk_bridge::load_provider_catalog_config;
use crate::host::settings::GenerationSettings;

/// Like Pi's auth check, resolves configured credentials and optionally refreshes OAuth.
/// With no selector, checks the configured global default even if unavailable;
/// only an absent default falls back to normal initial model selection.
/// Project resources and extension providers are deliberately not loaded by this query.
pub async fn check_auth(config: &Config, options: &AuthCheckOptions) -> AuthCheckResult {
    let settings =
        GenerationSettings::load(&SettingsManager::new(&config.agent_dir), config, false);
    let catalog_config = load_provider_catalog_config(config, &settings.values);
    let defaults = AuthCheckDefaults {
        default_provider: settings.values.default_provider.clone(),
        default_model: settings.values.default_model.clone(),
        fallback_model: config.fallback_model.clone(),
        cwd: config.cwd.clone(),
    };
    check_provider_auth(&catalog_config, &defaults, options).await
}

#[cfg(test)]
mod tests {
    use pi::providers::catalog::AuthCheckStatus;
    use serde_json::json;

    use super::*;
    use crate::read_stored_credential;

    fn fixture() -> (tempfile::TempDir, Config) {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("models.json"),
            serde_json::to_vec(&json!({"providers": {
                "auth-fixture": {"api":"openai-completions", "baseUrl":"http://127.0.0.1:1", "apiKey":"fixture-secret", "models":[{"id":"fixture-model"}]}
            }}))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            directory.path().join("settings.json"),
            br#"{"defaultProvider":"auth-fixture","defaultModel":"fixture-model"}"#,
        )
        .unwrap();
        let mut config = Config::new(directory.path().to_owned(), directory.path().to_owned());
        config.api_key = None;
        (directory, config)
    }

    #[tokio::test]
    async fn default_probe_uses_configured_model_and_never_materializes_a_session() {
        let (directory, config) = fixture();
        let result = check_auth(&config, &AuthCheckOptions::default()).await;
        assert_eq!(result.status, AuthCheckStatus::Ready);
        assert_eq!(result.provider, "auth-fixture");
        assert_eq!(result.status.exit_code(), 0);
        let wire = serde_json::to_string(&result).unwrap();
        assert!(!wire.contains("fixture-secret"));
        assert!(!wire.contains("credentials"));
        assert!(!directory.path().join("sessions").exists());
        assert!(!directory.path().join("auth.json").exists());
    }

    #[tokio::test]
    async fn explicit_model_and_secret_opt_in_share_provider_resolution() {
        let (_directory, config) = fixture();
        let result = check_auth(
            &config,
            &AuthCheckOptions {
                model: Some("auth-fixture/fixture-model".into()),
                credentials: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(result.status, AuthCheckStatus::Ready);
        assert_eq!(result.credentials.as_deref(), Some("fixture-secret"));
        let result = check_auth(
            &config,
            &AuthCheckOptions {
                provider: Some("missing-fixture".into()),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(result.status, AuthCheckStatus::NotReady);
        assert_eq!(result.reason, Some("provider_not_found"));
        assert_eq!(result.status.exit_code(), 1);
    }

    #[tokio::test]
    async fn malformed_configuration_is_invalid_and_redacted() {
        let (directory, config) = fixture();
        std::fs::write(directory.path().join("auth.json"), "secret-invalid-json").unwrap();
        let result = check_auth(&config, &AuthCheckOptions::default()).await;
        assert_eq!(result.status, AuthCheckStatus::Invalid);
        assert_eq!(result.status.exit_code(), 2);
        assert!(
            !serde_json::to_string(&result)
                .unwrap()
                .contains("secret-invalid-json")
        );
    }

    #[tokio::test]
    async fn no_refresh_reads_oauth_without_writing_and_failed_refresh_is_invalid() {
        let (directory, config) = fixture();
        std::fs::write(
            directory.path().join("auth.json"),
            br#"{"auth-fixture":{"type":"oauth","access":"expired-secret","refresh":"","expires":0}}"#,
        )
        .unwrap();
        std::fs::write(
            directory.path().join("models.json"),
            br#"{"providers":{"auth-fixture":{"api":"openai-completions","baseUrl":"http://127.0.0.1:1","models":[{"id":"fixture-model"}]}}}"#,
        )
        .unwrap();
        let result = check_auth(
            &config,
            &AuthCheckOptions {
                no_refresh: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(result.provider, "auth-fixture");
        assert_eq!(result.status, AuthCheckStatus::Ready);
        assert_eq!(result.auth_type, Some("oauth"));
        assert!(!directory.path().join("auth.json.lock").exists());
        let result = check_auth(&config, &AuthCheckOptions::default()).await;
        assert_eq!(result.status, AuthCheckStatus::Invalid);
        assert_eq!(
            read_stored_credential(directory.path(), "auth-fixture")
                .unwrap()
                .unwrap()
                .secret(),
            Some("expired-secret")
        );
    }
}
