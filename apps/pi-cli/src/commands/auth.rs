use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::Path;

#[cfg(test)]
use pi_coding::read_stored_credential;
use pi_coding::{StoredCredential, modify_credentials, read_credentials};

use crate::cli::AuthCommand;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthProviderInfo {
    pub(crate) id: String,
    pub(crate) supports_oauth: bool,
    pub(crate) stored_kind: Option<&'static str>,
}

/// Interactive prompt abstraction shared between CLI stdio (`pi auth login`) and the
/// inline TUI `/login` dialog (`apps/pi-cli/src/tui/login_dialog.rs`).
#[async_trait::async_trait]
pub(crate) trait AuthPrompter: Send + Sync {
    fn is_interactive(&self) -> bool {
        true
    }
    async fn show_info(&self, message: &str);
    async fn show_auth_url(&self, url: &str, instructions: Option<&str>);
    async fn show_device_code(&self, verification_uri: &str, user_code: &str);
    async fn prompt_select(&self, title: &str, options: &[&str]) -> Result<usize, String>;
    async fn prompt_input(
        &self,
        message: &str,
        placeholder: Option<&str>,
        secret: bool,
    ) -> Result<String, String>;
}

struct StdioAuthPrompter;

#[async_trait::async_trait]
impl AuthPrompter for StdioAuthPrompter {
    fn is_interactive(&self) -> bool {
        std::io::stdin().is_terminal()
    }

    async fn show_info(&self, message: &str) {
        println!("{message}");
    }

    async fn show_auth_url(&self, url: &str, instructions: Option<&str>) {
        if let Some(instructions) = instructions {
            println!("{instructions}\n{url}");
        } else {
            println!("Open this URL to authorize:\n{url}");
        }
        if let Err(error) = open_browser(url) {
            eprintln!("Could not open the browser automatically: {error}");
        }
    }

    async fn show_device_code(&self, verification_uri: &str, user_code: &str) {
        println!("Open this URL to authorize:\n{verification_uri}");
        println!("Verification code: {user_code}");
        if let Err(error) = open_browser(verification_uri) {
            eprintln!("Could not open the browser automatically: {error}");
        }
    }

    async fn prompt_select(&self, title: &str, options: &[&str]) -> Result<usize, String> {
        println!("{title}:");
        for (idx, option) in options.iter().enumerate() {
            println!("  {}) {option}", idx + 1);
        }
        let raw = prompt_line("Selection number: ")?;
        if raw.is_empty() && !options.is_empty() {
            return Ok(0);
        }
        if let Ok(num) = raw.parse::<usize>()
            && let Some(idx) = num.checked_sub(1)
            && idx < options.len()
        {
            return Ok(idx);
        }
        let lower = raw.to_ascii_lowercase();
        if let Some(idx) = options
            .iter()
            .position(|opt| opt.to_ascii_lowercase().starts_with(&lower))
        {
            return Ok(idx);
        }
        Err(format!("unknown selection {raw:?}"))
    }

    async fn prompt_input(
        &self,
        message: &str,
        _placeholder: Option<&str>,
        secret: bool,
    ) -> Result<String, String> {
        if secret {
            if !std::io::stdin().is_terminal() {
                return Err(format!("{message} requires an interactive terminal"));
            }
            rpassword::prompt_password(format!("{message}: "))
                .map_err(|error| format!("failed to read secret: {error}"))
                .map(|s| s.trim().to_string())
        } else {
            prompt_line(&format!("{message}: "))
        }
    }
}

pub(crate) fn run_logout(agent_dir: &Path, provider: &str) -> Result<String, String> {
    validate_provider_id(provider)?;
    let removed = modify_credentials(agent_dir, |credentials| credentials.remove(provider))?;
    if removed.is_some() {
        Ok(format!(
            "Removed stored credential for {provider} · environment and models.json credentials are unchanged"
        ))
    } else {
        Ok(format!("No stored credential for {provider}."))
    }
}

pub(crate) async fn run_login_with_prompter(
    agent_dir: &Path,
    provider: &str,
    prompter: &dyn AuthPrompter,
) -> Result<String, String> {
    validate_provider_id(provider)?;
    let radius_gateway = radius_oauth_gateway(agent_dir, provider);
    let specialized = match provider {
        "amazon-bedrock" => Some(run_amazon_bedrock_auth_with(prompter).await?),
        "google-vertex" => Some(run_google_vertex_auth_with(prompter).await?),
        "cloudflare-workers-ai" | "cloudflare-ai-gateway" => {
            Some(run_cloudflare_auth_with(provider, prompter).await?)
        }
        _ => None,
    };
    if let Some(credential) = specialized {
        modify_credentials(agent_dir, |credentials| {
            credentials.insert(provider.to_string(), credential);
        })?;
        return Ok(format!("Configured authentication for {provider}"));
    }

    let use_oauth = if oauth_supported_in(agent_dir, provider) {
        let choice = prompter
            .prompt_select(
                &format!("Select authentication for {provider}"),
                &["OAuth subscription/browser login", "API key"],
            )
            .await?;
        choice == 0
    } else {
        false
    };

    let credential = if use_oauth {
        run_provider_oauth_with(agent_dir, provider, radius_gateway.is_some(), prompter).await?
    } else {
        let secret = prompter
            .prompt_input(&format!("API key for {provider}"), None, true)
            .await?;
        let trimmed = secret.trim().to_string();
        if trimmed.is_empty() {
            return Err("credential cannot be empty".to_string());
        }
        StoredCredential::ApiKey {
            key: Some(trimmed),
            env: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    };
    modify_credentials(agent_dir, |credentials| {
        credentials.insert(provider.to_string(), credential);
    })?;
    Ok(format!("Configured authentication for {provider}"))
}

pub(crate) fn login_provider_catalog(agent_dir: &Path) -> Result<Vec<AuthProviderInfo>, String> {
    let credentials = read_credentials(&agent_dir.join("auth.json"))?;
    Ok(provider_catalog(agent_dir)?
        .into_iter()
        .map(|id| AuthProviderInfo {
            supports_oauth: oauth_supported_in(agent_dir, &id),
            stored_kind: credentials.get(&id).map(StoredCredential::kind),
            id,
        })
        .collect())
}

pub(crate) fn logout_provider_catalog(agent_dir: &Path) -> Result<Vec<AuthProviderInfo>, String> {
    Ok(read_credentials(&agent_dir.join("auth.json"))?
        .into_iter()
        .map(|(id, credential)| AuthProviderInfo {
            supports_oauth: oauth_supported_in(agent_dir, &id),
            stored_kind: Some(credential.kind()),
            id,
        })
        .collect())
}

pub(crate) async fn run(agent_dir: &Path, command: &AuthCommand) -> Result<(), String> {
    match command {
        AuthCommand::Check { .. } => {
            return Err("auth check requires the exit-code-aware CLI entry point".into());
        }
        AuthCommand::Login {
            provider,
            api_key,
            oauth,
            oauth_token,
            token,
            refresh_token,
            expires,
        } => {
            let provider = select_provider(agent_dir, provider.as_deref())?;
            let radius_gateway = radius_oauth_gateway(agent_dir, &provider);
            if *oauth {
                let credential =
                    run_provider_oauth(agent_dir, &provider, radius_gateway.is_some()).await?;
                modify_credentials(agent_dir, |credentials| {
                    credentials.insert(provider.clone(), credential);
                })?;
                println!("OAuth login successful for {provider}.");
                return Ok(());
            }
            if *oauth_token && !oauth_supported_in(agent_dir, &provider) {
                return Err(format!(
                    "provider {provider:?} does not support stored OAuth tokens"
                ));
            }
            if *oauth_token && provider == "openai" {
                return Err("OpenAI ChatGPT OAuth requires its issued client ID; use `pi auth login openai --oauth`".into());
            }
            if !*api_key && !*oauth_token && token.is_none() {
                let credential = match provider.as_str() {
                    "amazon-bedrock" => Some(run_amazon_bedrock_auth()?),
                    "google-vertex" => Some(run_google_vertex_auth()?),
                    "cloudflare-workers-ai" | "cloudflare-ai-gateway" => {
                        Some(run_cloudflare_auth(&provider)?)
                    }
                    _ => None,
                };
                if let Some(credential) = credential {
                    modify_credentials(agent_dir, |credentials| {
                        credentials.insert(provider.clone(), credential);
                    })?;
                    println!("Stored authentication configuration for {provider}.");
                    return Ok(());
                }
            }
            let use_oauth = if !*api_key && !*oauth_token && token.is_none() {
                select_auth_type(agent_dir, &provider)?
            } else {
                false
            };
            if use_oauth {
                let credential =
                    run_provider_oauth(agent_dir, &provider, radius_gateway.is_some()).await?;
                modify_credentials(agent_dir, |credentials| {
                    credentials.insert(provider.clone(), credential);
                })?;
                println!("OAuth login successful for {provider}.");
                return Ok(());
            }
            let secret = match token {
                Some(token) => token.trim().to_string(),
                None if std::io::stdin().is_terminal() => rpassword::prompt_password(format!(
                    "{} for {provider}: ",
                    if *oauth_token {
                        "OAuth access token"
                    } else {
                        "API key"
                    }
                ))
                .map_err(|error| format!("failed to read secret: {error}"))?
                .trim()
                .to_string(),
                None => {
                    return Err(
                        "auth login requires a terminal prompt or the hidden --token option"
                            .to_string(),
                    );
                }
            };
            if secret.is_empty() {
                return Err("credential cannot be empty".to_string());
            }
            let credential = if *oauth_token {
                let mut extra = BTreeMap::new();
                if provider == "radius" || radius_gateway.is_some() {
                    let gateway = radius_gateway
                        .map(|(_, gw)| gw)
                        .unwrap_or_else(pi_coding::radius::radius_gateway_url);
                    extra.insert("oauthProvider".into(), serde_json::json!("radius"));
                    extra.insert("gatewayUrl".into(), serde_json::json!(gateway));
                }
                StoredCredential::Oauth {
                    access: secret,
                    refresh: refresh_token.clone().unwrap_or_default(),
                    expires: expires.unwrap_or(0.0),
                    extra,
                }
            } else {
                let _ = api_key;
                StoredCredential::ApiKey {
                    key: Some(secret),
                    env: BTreeMap::new(),
                    extra: BTreeMap::new(),
                }
            };
            modify_credentials(agent_dir, |credentials| {
                credentials.insert(provider.clone(), credential);
            })?;
            println!(
                "Stored {} credential for {provider}.",
                if *oauth_token { "OAuth" } else { "API key" }
            );
        }
        AuthCommand::Logout { provider } => {
            validate_provider_id(provider)?;
            let removed =
                modify_credentials(agent_dir, |credentials| credentials.remove(provider))?;
            if removed.is_some() {
                println!("Removed stored credential for {provider}.");
            } else {
                println!("No stored credential for {provider}.");
            }
        }
        AuthCommand::Status { provider } => {
            let credentials = read_credentials(&agent_dir.join("auth.json"))?;
            if let Some(provider) = provider {
                validate_provider_id(provider)?;
                match credentials.get(provider) {
                    Some(credential) => println!("{provider}\t{}\tstored", credential.kind()),
                    None => println!("{provider}\tunconfigured"),
                }
            } else if credentials.is_empty() {
                println!("No stored credentials.");
            } else {
                for (provider, credential) in credentials {
                    println!("{provider}\t{}\tstored", credential.kind());
                }
            }
        }
    }
    Ok(())
}

pub(crate) async fn check(
    config: &pi_coding::Config,
    command: &AuthCommand,
) -> Result<i32, String> {
    let AuthCommand::Check {
        provider,
        model,
        json,
        credentials,
        no_refresh,
    } = command
    else {
        return Err("expected auth check".into());
    };
    let result = pi_coding::check_auth(
        config,
        &pi_coding::AuthCheckOptions {
            provider: provider.clone(),
            model: model.clone(),
            credentials: *credentials,
            no_refresh: *no_refresh,
        },
    )
    .await;
    if *json {
        println!(
            "{}",
            serde_json::to_string(&result).map_err(|error| error.to_string())?
        );
    } else {
        println!(
            "{}",
            result
                .credentials
                .as_deref()
                .unwrap_or(result.status.as_str())
        );
    }
    Ok(result.status.exit_code())
}

async fn run_provider_oauth(
    agent_dir: &Path,
    provider: &str,
    has_radius_gateway: bool,
) -> Result<StoredCredential, String> {
    run_provider_oauth_with(agent_dir, provider, has_radius_gateway, &StdioAuthPrompter).await
}

async fn run_provider_oauth_with(
    agent_dir: &Path,
    provider: &str,
    has_radius_gateway: bool,
    prompter: &dyn AuthPrompter,
) -> Result<StoredCredential, String> {
    match provider {
        "xai" => run_xai_oauth(prompter).await,
        "anthropic" => run_anthropic_oauth(prompter).await,
        "openai-codex" => run_openai_oauth(prompter).await,
        "openai" => run_chatgpt_oauth(agent_dir, prompter).await,
        "kimi-coding" => run_kimi_oauth(prompter).await,
        "meta" => run_meta_oauth(prompter).await,
        "radius" => run_radius_oauth(agent_dir, provider, prompter).await,
        "github-copilot" => run_github_copilot_oauth(prompter).await,
        "openrouter" => run_openrouter_oauth(prompter).await,
        _ if has_radius_gateway => run_radius_oauth(agent_dir, provider, prompter).await,
        _ => Err(format!(
            "provider {provider:?} does not support browser/device OAuth"
        )),
    }
}

async fn run_anthropic_oauth(prompter: &dyn AuthPrompter) -> Result<StoredCredential, String> {
    let start = pi_plugin_anthropic::start_oauth()?;
    prompter
        .show_auth_url(
            &start.url,
            Some("Open this URL to authorize Anthropic/Claude:"),
        )
        .await;
    if !prompter.is_interactive() {
        return Err(
            "Anthropic OAuth requires a terminal to paste the callback URL/code".to_string(),
        );
    }
    let input = prompter
        .prompt_input(
            "Paste the final callback URL or authorization code",
            Some("https://... or code"),
            true,
        )
        .await?;
    let credential = pi_plugin_anthropic::complete_oauth(&input, &start.verifier).await?;
    Ok(StoredCredential::Oauth {
        access: credential.access,
        refresh: credential.refresh,
        expires: credential.expires as f64,
        extra: BTreeMap::new(),
    })
}

async fn run_openai_oauth(prompter: &dyn AuthPrompter) -> Result<StoredCredential, String> {
    let authorization = pi_plugin_openai::start_openai_device_authorization().await?;
    prompter
        .show_device_code(&authorization.verification_uri, &authorization.user_code)
        .await;
    let credential = pi_plugin_openai::poll_openai_device_authorization(&authorization).await?;
    Ok(StoredCredential::Oauth {
        access: credential.access,
        refresh: credential.refresh,
        expires: credential.expires as f64,
        extra: BTreeMap::new(),
    })
}

async fn run_xai_oauth(prompter: &dyn AuthPrompter) -> Result<StoredCredential, String> {
    let authorization = pi_plugin_xai::start_device_authorization().await?;
    let url = authorization
        .verification_uri_complete
        .as_deref()
        .unwrap_or(&authorization.verification_uri);
    prompter
        .show_device_code(url, &authorization.user_code)
        .await;
    let credential = pi_plugin_xai::poll_device_authorization(&authorization).await?;
    Ok(StoredCredential::Oauth {
        access: credential.access,
        refresh: credential.refresh,
        expires: credential.expires as f64,
        extra: BTreeMap::new(),
    })
}

async fn run_github_copilot_oauth(prompter: &dyn AuthPrompter) -> Result<StoredCredential, String> {
    let enterprise = prompter
        .prompt_input(
            "GitHub Enterprise URL/domain (blank for github.com)",
            Some("github.example.com"),
            false,
        )
        .await?;
    let enterprise_domain = pi_plugin_copilot::normalize_enterprise_domain(&enterprise)?;
    let authorization =
        pi_plugin_copilot::start_github_copilot_device_authorization(enterprise_domain.as_deref())
            .await?;
    prompter
        .show_device_code(&authorization.verification_uri, &authorization.user_code)
        .await;
    let credential =
        pi_plugin_copilot::poll_github_copilot_device_authorization(&authorization).await?;
    let mut extra = BTreeMap::new();
    if let Some(domain) = &credential.enterprise_domain {
        extra.insert(
            "enterpriseUrl".to_string(),
            serde_json::Value::String(domain.clone()),
        );
    }
    extra.insert(
        "availableModelIds".to_string(),
        serde_json::json!(credential.available_model_ids),
    );
    Ok(StoredCredential::Oauth {
        access: credential.access,
        refresh: credential.refresh,
        expires: credential.expires as f64,
        extra,
    })
}

async fn run_openrouter_oauth(prompter: &dyn AuthPrompter) -> Result<StoredCredential, String> {
    let login = pi_plugin_openrouter::start_openrouter_oauth().await?;
    prompter
        .show_auth_url(
            &login.url,
            Some(&format!(
                "Open this URL to authorize OpenRouter (listening on {}):",
                login.callback_url
            )),
        )
        .await;
    let credential = login.wait_for_credential().await?;
    Ok(StoredCredential::Oauth {
        access: credential.access,
        refresh: credential.refresh,
        expires: credential.expires as f64,
        extra: BTreeMap::new(),
    })
}

async fn run_amazon_bedrock_auth_with(
    prompter: &dyn AuthPrompter,
) -> Result<StoredCredential, String> {
    let selection = prompter
        .prompt_select(
            "Select Amazon Bedrock authentication method",
            &[
                "Bearer token",
                "AWS profile",
                "Existing AWS credential chain",
            ],
        )
        .await?;
    match selection {
        0 => {
            let token = prompter
                .prompt_input("Amazon Bedrock bearer token", None, true)
                .await?;
            let token = token.trim();
            if token.is_empty() {
                return Err("Amazon Bedrock bearer token cannot be empty".to_string());
            }
            Ok(StoredCredential::ApiKey {
                key: Some(token.to_string()),
                env: BTreeMap::new(),
                extra: BTreeMap::new(),
            })
        }
        1 => {
            let profile = prompter
                .prompt_input("AWS profile name", Some("default"), false)
                .await?;
            validate_environment_value("AWS profile", &profile)?;
            Ok(StoredCredential::ApiKey {
                key: None,
                env: BTreeMap::from([("AWS_PROFILE".to_string(), profile)]),
                extra: BTreeMap::new(),
            })
        }
        _ => Ok(StoredCredential::ApiKey {
            key: None,
            env: BTreeMap::new(),
            extra: BTreeMap::new(),
        }),
    }
}

async fn run_google_vertex_auth_with(
    prompter: &dyn AuthPrompter,
) -> Result<StoredCredential, String> {
    let selection = prompter
        .prompt_select(
            "Select Google Vertex AI authentication method",
            &[
                "Google Cloud API key",
                "Application Default Credentials",
                "Service account credentials file",
            ],
        )
        .await?;
    if selection == 0 {
        let key = prompter
            .prompt_input("Google Cloud API key", None, true)
            .await?;
        let key = key.trim();
        if key.is_empty() {
            return Err("Google Cloud API key cannot be empty".to_string());
        }
        return Ok(StoredCredential::ApiKey {
            key: Some(key.to_string()),
            env: BTreeMap::new(),
            extra: BTreeMap::new(),
        });
    }
    let service_account = selection == 2;
    let project = prompter
        .prompt_input("Google Cloud project ID", Some("my-gcp-project"), false)
        .await?;
    validate_environment_value("Google Cloud project ID", &project)?;
    let location = prompter
        .prompt_input("Google Cloud location", Some("us-central1"), false)
        .await?;
    validate_environment_value("Google Cloud location", &location)?;
    let mut env = BTreeMap::from([
        ("GOOGLE_CLOUD_PROJECT".to_string(), project),
        ("GOOGLE_CLOUD_LOCATION".to_string(), location),
    ]);
    if service_account {
        let path = prompter
            .prompt_input(
                "Service account credentials file path",
                Some("/path/to/key.json"),
                false,
            )
            .await?;
        validate_environment_value("service account credentials path", &path)?;
        env.insert("GOOGLE_APPLICATION_CREDENTIALS".to_string(), path);
    }
    Ok(StoredCredential::ApiKey {
        key: None,
        env,
        extra: BTreeMap::new(),
    })
}

async fn run_cloudflare_auth_with(
    provider: &str,
    prompter: &dyn AuthPrompter,
) -> Result<StoredCredential, String> {
    let key = prompter
        .prompt_input("Cloudflare API key", None, true)
        .await?;
    validate_environment_value("Cloudflare API key", &key)?;
    let account = prompter
        .prompt_input("Cloudflare account ID", None, false)
        .await?;
    validate_environment_value("Cloudflare account ID", &account)?;
    let mut env = BTreeMap::from([("CLOUDFLARE_ACCOUNT_ID".into(), account)]);
    if provider == "cloudflare-ai-gateway" {
        let gateway = prompter
            .prompt_input("Cloudflare AI Gateway ID", None, false)
            .await?;
        validate_environment_value("Cloudflare AI Gateway ID", &gateway)?;
        env.insert("CLOUDFLARE_GATEWAY_ID".into(), gateway);
    }
    Ok(StoredCredential::ApiKey {
        key: Some(key),
        env,
        extra: BTreeMap::new(),
    })
}

fn run_amazon_bedrock_auth() -> Result<StoredCredential, String> {
    require_interactive_auth("Amazon Bedrock")?;
    println!(
        "Select Amazon Bedrock authentication method:\n  1) Bearer token\n  2) AWS profile\n  3) Existing AWS credential chain"
    );
    match prompt_line("Authentication number: ")?.as_str() {
        "1" | "bearer" | "bearer-token" => {
            let token = rpassword::prompt_password("Amazon Bedrock bearer token: ")
                .map_err(|error| format!("failed to read bearer token: {error}"))?;
            let token = token.trim();
            if token.is_empty() {
                return Err("Amazon Bedrock bearer token cannot be empty".to_string());
            }
            Ok(StoredCredential::ApiKey {
                key: Some(token.to_string()),
                env: BTreeMap::new(),
                extra: BTreeMap::new(),
            })
        }
        "2" | "profile" | "aws-profile" => {
            let profile = prompt_line("AWS profile name: ")?;
            validate_environment_value("AWS profile", &profile)?;
            Ok(StoredCredential::ApiKey {
                key: None,
                env: BTreeMap::from([("AWS_PROFILE".to_string(), profile)]),
                extra: BTreeMap::new(),
            })
        }
        "3" | "chain" | "credential-chain" => Ok(StoredCredential::ApiKey {
            key: None,
            env: BTreeMap::new(),
            extra: BTreeMap::new(),
        }),
        value => Err(format!(
            "unknown Amazon Bedrock authentication selection {value:?}"
        )),
    }
}

fn run_google_vertex_auth() -> Result<StoredCredential, String> {
    require_interactive_auth("Google Vertex AI")?;
    println!(
        "Select Google Vertex AI authentication method:\n  1) Google Cloud API key\n  2) Application Default Credentials\n  3) Service account credentials file"
    );
    let method = prompt_line("Authentication number: ")?;
    if matches!(method.as_str(), "1" | "api" | "api-key") {
        let key = rpassword::prompt_password("Google Cloud API key: ")
            .map_err(|error| format!("failed to read API key: {error}"))?;
        let key = key.trim();
        if key.is_empty() {
            return Err("Google Cloud API key cannot be empty".to_string());
        }
        return Ok(StoredCredential::ApiKey {
            key: Some(key.to_string()),
            env: BTreeMap::new(),
            extra: BTreeMap::new(),
        });
    }
    let service_account = matches!(method.as_str(), "3" | "service" | "service-account");
    if !service_account && !matches!(method.as_str(), "2" | "adc") {
        return Err(format!(
            "unknown Google Vertex AI authentication selection {method:?}"
        ));
    }
    let project = prompt_line("Google Cloud project ID: ")?;
    validate_environment_value("Google Cloud project ID", &project)?;
    let location = prompt_line("Google Cloud location: ")?;
    validate_environment_value("Google Cloud location", &location)?;
    let mut env = BTreeMap::from([
        ("GOOGLE_CLOUD_PROJECT".to_string(), project),
        ("GOOGLE_CLOUD_LOCATION".to_string(), location),
    ]);
    if service_account {
        let path = prompt_line("Service account credentials file path: ")?;
        validate_environment_value("service account credentials path", &path)?;
        env.insert("GOOGLE_APPLICATION_CREDENTIALS".to_string(), path);
    }
    Ok(StoredCredential::ApiKey {
        key: None,
        env,
        extra: BTreeMap::new(),
    })
}

fn require_interactive_auth(provider: &str) -> Result<(), String> {
    if std::io::stdin().is_terminal() {
        Ok(())
    } else {
        Err(format!(
            "{provider} authentication setup requires a terminal; use --api-key --token for a bearer/API key"
        ))
    }
}

fn validate_environment_value(label: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() || value.contains(['\r', '\n', '\0']) {
        Err(format!(
            "{label} cannot be empty or contain control characters"
        ))
    } else {
        Ok(())
    }
}

pub(crate) fn open_browser(url: &str) -> Result<(), String> {
    let status = if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).status()
    } else if cfg!(target_os = "windows") {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .status()
    } else {
        std::process::Command::new("xdg-open").arg(url).status()
    }
    .map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("browser opener exited with {status}"))
    }
}

fn select_provider(agent_dir: &Path, requested: Option<&str>) -> Result<String, String> {
    if let Some(provider) = requested.map(str::trim).filter(|value| !value.is_empty()) {
        validate_provider_id(provider)?;
        return Ok(provider.to_string());
    }
    if !std::io::stdin().is_terminal() {
        return Err("auth login requires a provider in non-interactive mode".to_string());
    }
    let providers = provider_catalog(agent_dir)?;
    println!("Select provider to configure:");
    for (index, provider) in providers.iter().enumerate() {
        let methods = match provider.as_str() {
            "amazon-bedrock" => "AWS credentials or bearer token",
            "google-vertex" => "API key, ADC, or service account",
            _ if oauth_supported_in(agent_dir, provider) => "OAuth or API key",
            _ => "API key",
        };
        println!("  {}) {provider} ({methods})", index + 1);
    }
    let selection = prompt_line("Provider number or ID: ")?;
    if let Ok(index) = selection.parse::<usize>()
        && let Some(provider) = index.checked_sub(1).and_then(|index| providers.get(index))
    {
        return Ok(provider.clone());
    }
    validate_provider_id(&selection)?;
    Ok(selection)
}

fn provider_catalog(agent_dir: &Path) -> Result<Vec<String>, String> {
    let mut providers = [
        "amazon-bedrock",
        "anthropic",
        "azure-openai-responses",
        "github-copilot",
        "google",
        "google-vertex",
        "mistral",
        "openai-codex",
        "openai",
        "azure",
        "openai-compatible",
        "openrouter",
        "radius",
        "xai",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    providers.extend(
        pi_coding::gateway_definitions()
            .iter()
            .map(|definition| definition.id.clone()),
    );
    let models_path = agent_dir.join("models.json");
    let configured = pi_plugin_models::ModelsPlugin::load(
        pi_plugin_models::ModelsPluginOptions::new(&models_path),
    )
    .map_err(|error| error.to_string())?;
    providers.extend(
        configured
            .provider_ids()
            .into_iter()
            .map(|provider| provider.as_str().to_string()),
    );
    providers.extend(read_credentials(&agent_dir.join("auth.json"))?.into_keys());
    providers.sort();
    providers.dedup();
    Ok(providers)
}

fn select_auth_type(agent_dir: &Path, provider: &str) -> Result<bool, String> {
    if !oauth_supported_in(agent_dir, provider) {
        return Ok(false);
    }
    println!(
        "Select authentication for {provider}:\n  1) OAuth subscription/browser login\n  2) API key"
    );
    match prompt_line("Authentication number: ")?.as_str() {
        "1" | "oauth" => Ok(true),
        "2" | "api" | "api_key" => Ok(false),
        value => Err(format!("unknown authentication selection {value:?}")),
    }
}

fn oauth_supported(provider: &str) -> bool {
    matches!(
        provider,
        "anthropic"
            | "github-copilot"
            | "openai-codex"
            | "openrouter"
            | "xai"
            | "openai"
            | "kimi-coding"
            | "meta"
            | "radius"
    )
}

fn radius_oauth_gateway(agent_dir: &Path, provider: &str) -> Option<(String, String)> {
    let models = pi_plugin_models::ModelsPlugin::load(
        pi_plugin_models::ModelsPluginOptions::for_agent_dir(agent_dir),
    )
    .ok()?;
    models
        .radius_oauth_providers()
        .into_iter()
        .find(|(id, _, _)| id.as_str() == provider)
        .map(|(_, name, base_url)| (name, pi_coding::radius::gateway_from_base_url(&base_url)))
}

fn oauth_supported_in(agent_dir: &Path, provider: &str) -> bool {
    oauth_supported(provider) || radius_oauth_gateway(agent_dir, provider).is_some()
}

fn prompt_line(prompt: &str) -> Result<String, String> {
    print!("{prompt}");
    std::io::stdout()
        .flush()
        .map_err(|error| error.to_string())?;
    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .map_err(|error| error.to_string())?;
    Ok(input.trim().to_string())
}

fn validate_provider_id(provider: &str) -> Result<(), String> {
    if provider.is_empty()
        || provider.len() > 128
        || !provider
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(format!("invalid provider ID {provider:?}"));
    }
    Ok(())
}

async fn run_chatgpt_oauth(
    agent_dir: &Path,
    prompter: &dyn AuthPrompter,
) -> Result<StoredCredential, String> {
    std::fs::create_dir_all(agent_dir).map_err(|error| error.to_string())?;
    let path = agent_dir.join("device-id");
    let device = match std::fs::read_to_string(&path) {
        Ok(value) => value.trim().to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let value = uuid::Uuid::now_v7().to_string();
            std::fs::write(&path, &value).map_err(|error| error.to_string())?;
            value
        }
        Err(error) => return Err(error.to_string()),
    };
    let login = pi_plugin_openai::chatgpt_oauth::start(&device).await?;
    prompter
        .show_auth_url(&login.url, Some("Open this URL to sign in with ChatGPT:"))
        .await;
    let value = login.wait().await?;
    Ok(StoredCredential::Oauth {
        access: value.access,
        refresh: value.refresh,
        expires: value.expires as f64,
        extra: value.metadata,
    })
}

async fn run_kimi_oauth(prompter: &dyn AuthPrompter) -> Result<StoredCredential, String> {
    let device = pi_coding::kimi_oauth::start().await?;
    prompter
        .show_device_code(&device.verification_uri_complete, &device.user_code)
        .await;
    let value = pi_coding::kimi_oauth::poll(&device).await?;
    Ok(StoredCredential::Oauth {
        access: value.access,
        refresh: value.refresh,
        expires: value.expires as f64,
        extra: BTreeMap::new(),
    })
}

async fn run_meta_oauth(prompter: &dyn AuthPrompter) -> Result<StoredCredential, String> {
    let device = pi_coding::meta_oauth::start().await?;
    prompter
        .show_device_code(&device.verification_uri, &device.user_code)
        .await;
    prompter
        .show_info("Waiting for authorization and enabling Meta Model API access...")
        .await;
    let value = pi_coding::meta_oauth::poll(&device).await?;
    Ok(StoredCredential::Oauth {
        access: value.access,
        refresh: value.refresh,
        expires: value.expires as f64,
        extra: BTreeMap::new(),
    })
}

async fn run_radius_oauth(
    agent_dir: &Path,
    provider: &str,
    prompter: &dyn AuthPrompter,
) -> Result<StoredCredential, String> {
    let (display_name, gateway) = radius_oauth_gateway(agent_dir, provider).unwrap_or_else(|| {
        (
            "Radius".to_string(),
            pi_coding::radius::radius_gateway_url(),
        )
    });
    let use_browser = if prompter.is_interactive() {
        prompter
            .prompt_select(
                &format!("Sign in to {display_name}"),
                &[
                    "Sign in with browser (recommended)",
                    "Sign in with device code (when signing in from another device)",
                ],
            )
            .await?
            == 0
    } else {
        false
    };

    let value = if use_browser {
        run_radius_browser_oauth(&display_name, &gateway, prompter).await?
    } else {
        run_radius_device_oauth(&display_name, &gateway, prompter).await?
    };

    let mut extra = BTreeMap::from([
        ("oauthProvider".into(), serde_json::json!("radius")),
        ("gatewayUrl".into(), serde_json::json!(gateway)),
    ]);
    if let Some(scope) = value.scope {
        extra.insert("scope".into(), serde_json::json!(scope));
    }
    Ok(StoredCredential::Oauth {
        access: value.access,
        refresh: value.refresh,
        expires: value.expires as f64,
        extra,
    })
}

async fn run_radius_device_oauth(
    display_name: &str,
    gateway: &str,
    prompter: &dyn AuthPrompter,
) -> Result<pi_coding::radius::oauth::Credential, String> {
    let device = pi_coding::radius::oauth::start_device_authorization(gateway).await?;
    prompter
        .show_device_code(&device.verification_uri, &device.user_code)
        .await;
    prompter
        .show_info(&format!(
            "Waiting for {display_name} device authorization..."
        ))
        .await;
    pi_coding::radius::oauth::poll_device_authorization(&device).await
}

async fn run_radius_browser_oauth(
    display_name: &str,
    gateway: &str,
    prompter: &dyn AuthPrompter,
) -> Result<pi_coding::radius::oauth::Credential, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let authorization_endpoint =
        pi_coding::radius::oauth::discover_authorization_endpoint(gateway).await?;
    let verifier = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let challenge = pi_coding::pkce_s256_challenge(&verifier);
    let state = uuid::Uuid::new_v4().to_string();
    let listener = tokio::net::TcpListener::bind((
        pi_coding::radius::RADIUS_CALLBACK_HOST,
        pi_coding::radius::RADIUS_CALLBACK_PORT,
    ))
    .await
    .map_err(|error| {
        format!(
            "failed to bind Radius OAuth callback listener on {}:{}: {error} (try device-code sign-in instead)",
            pi_coding::radius::RADIUS_CALLBACK_HOST,
            pi_coding::radius::RADIUS_CALLBACK_PORT
        )
    })?;
    let authorize_url = pi_coding::radius::oauth::build_authorization_url(
        &authorization_endpoint,
        pi_coding::radius::RADIUS_REDIRECT_URI,
        &challenge,
        &state,
    )?;
    prompter
        .show_auth_url(
            &authorize_url,
            Some(&format!(
                "Listening on {} — open this URL to sign in to {display_name}:",
                pi_coding::radius::RADIUS_REDIRECT_URI
            )),
        )
        .await;

    tokio::time::timeout(std::time::Duration::from_secs(300), async {
        loop {
            let (mut socket, _) = listener
                .accept()
                .await
                .map_err(|error| format!("OAuth callback accept failed: {error}"))?;
            let mut buffer = [0u8; 8192];
            let count = socket
                .read(&mut buffer)
                .await
                .map_err(|error| format!("OAuth callback read failed: {error}"))?;
            if count == 0 {
                continue;
            }
            let request = String::from_utf8_lossy(&buffer[..count]);
            let Some(request_line) = request.lines().next() else {
                continue;
            };
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let target = parts.next().unwrap_or("/");
            if method != "GET" {
                let _ = write_callback_html(
                    &mut socket,
                    "405 Method Not Allowed",
                    "Method not allowed.",
                )
                .await;
                continue;
            }
            let Ok(parsed) = url::Url::parse(&format!("http://localhost{target}")) else {
                let _ =
                    write_callback_html(&mut socket, "400 Bad Request", "Invalid callback URL.")
                        .await;
                continue;
            };
            if parsed.path() != pi_coding::radius::RADIUS_CALLBACK_PATH {
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                continue;
            }
            let params: BTreeMap<String, String> = parsed.query_pairs().into_owned().collect();
            if let Some(error) = params.get("error") {
                let description = params
                    .get("error_description")
                    .map(String::as_str)
                    .unwrap_or(error.as_str());
                let _ = write_callback_html(
                    &mut socket,
                    "400 Bad Request",
                    "Authentication failed. You can close this window.",
                )
                .await;
                return Err(format!("Radius OAuth authorization failed: {description}"));
            }
            if params.get("state").map(String::as_str) != Some(state.as_str()) {
                let _ = write_callback_html(
                    &mut socket,
                    "400 Bad Request",
                    "Invalid OAuth state. You can close this window.",
                )
                .await;
                return Err("Radius OAuth callback state mismatch".to_string());
            }
            let Some(code) = params.get("code").filter(|code| !code.is_empty()) else {
                let _ = write_callback_html(
                    &mut socket,
                    "400 Bad Request",
                    "Missing authorization code. You can close this window.",
                )
                .await;
                return Err("Radius OAuth callback missing authorization code".to_string());
            };
            match pi_coding::radius::oauth::exchange_authorization_code(
                gateway,
                pi_coding::radius::RADIUS_REDIRECT_URI,
                code,
                &verifier,
            )
            .await
            {
                Ok(credential) => {
                    let _ = write_callback_html(
                        &mut socket,
                        "200 OK",
                        "Authentication complete. You can close this window and return to pi.",
                    )
                    .await;
                    return Ok(credential);
                }
                Err(error) => {
                    let _ = write_callback_html(
                        &mut socket,
                        "500 Internal Server Error",
                        "Token exchange failed. You can close this window.",
                    )
                    .await;
                    return Err(error);
                }
            }
        }
    })
    .await
    .map_err(|_| "Radius OAuth callback timed out.".to_string())?
}

async fn write_callback_html(
    socket: &mut tokio::net::TcpStream,
    status: &str,
    message: &str,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Pi OAuth</title></head><body><p>{message}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await
}

fn run_cloudflare_auth(provider: &str) -> Result<StoredCredential, String> {
    require_interactive_auth("Cloudflare")?;
    let key =
        rpassword::prompt_password("Cloudflare API key: ").map_err(|error| error.to_string())?;
    validate_environment_value("Cloudflare API key", &key)?;
    let account = prompt_line("Cloudflare account ID: ")?;
    validate_environment_value("Cloudflare account ID", &account)?;
    let mut env = BTreeMap::from([("CLOUDFLARE_ACCOUNT_ID".into(), account)]);
    if provider == "cloudflare-ai-gateway" {
        let gateway = prompt_line("Cloudflare AI Gateway ID: ")?;
        validate_environment_value("Cloudflare AI Gateway ID", &gateway)?;
        env.insert("CLOUDFLARE_GATEWAY_ID".into(), gateway);
    }
    Ok(StoredCredential::ApiKey {
        key: Some(key),
        env,
        extra: BTreeMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_catalog_includes_jsonc_custom_providers() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("models.json"),
            r#"{
              // Third-party providers use API-key auth by default.
              "providers": {
                "acme-gateway": {
                  "api": "openai-completions",
                  "baseUrl": "https://gateway.example/v1",
                  "models": [{"id":"model"}]
                }
              }
            }"#,
        )
        .unwrap();
        assert!(
            provider_catalog(directory.path())
                .unwrap()
                .contains(&"acme-gateway".to_string())
        );
        assert!(!oauth_supported("acme-gateway"));
    }

    #[test]
    fn login_catalog_includes_all_builtin_provider_auth_surfaces() {
        let directory = tempfile::tempdir().unwrap();

        let catalog = login_provider_catalog(directory.path()).unwrap();
        for provider in [
            "amazon-bedrock",
            "azure-openai-responses",
            "github-copilot",
            "google",
            "google-vertex",
            "mistral",
            "openrouter",
        ] {
            assert!(
                catalog.iter().any(|candidate| candidate.id == provider),
                "missing {provider}"
            );
        }

        let google = catalog
            .iter()
            .find(|provider| provider.id == "google")
            .unwrap();
        assert!(!google.supports_oauth);
        assert_eq!(google.stored_kind, None);
        assert!(
            catalog
                .iter()
                .find(|provider| provider.id == "openrouter")
                .unwrap()
                .supports_oauth
        );
    }

    #[test]
    fn tui_auth_catalogs_distinguish_login_options_from_stored_credentials() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("auth.json"),
            r#"{
              "anthropic": {"type":"oauth","access":"token","refresh":"refresh","expires":123},
              "private-gateway": {"type":"api_key","key":"secret"}
            }"#,
        )
        .unwrap();

        let login = login_provider_catalog(directory.path()).unwrap();
        assert!(login.iter().any(|provider| {
            provider.id == "anthropic"
                && provider.supports_oauth
                && provider.stored_kind == Some("oauth")
        }));
        assert!(login.iter().any(|provider| {
            provider.id == "openai-compatible" && provider.stored_kind.is_none()
        }));

        let logout = logout_provider_catalog(directory.path()).unwrap();
        assert_eq!(logout.len(), 2);
        assert!(logout.iter().any(|provider| {
            provider.id == "private-gateway" && provider.stored_kind == Some("api_key")
        }));
    }

    #[test]
    fn reads_pi_api_key_and_oauth_shapes() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("auth.json"),
            r#"{
              "anthropic": {"type":"oauth","access":"token","refresh":"refresh","expires":123},
              "xai": {"type":"api_key","key":"xai-key","env":{"region":"test"}},
              "github-copilot": {"type":"oauth","access":"copilot","refresh":"github","expires":123,"availableModelIds":["gpt-4.1"]}
            }"#,
        )
        .unwrap();

        let anthropic = read_stored_credential(directory.path(), "anthropic")
            .unwrap()
            .unwrap();
        assert!(anthropic.is_oauth());
        assert_eq!(anthropic.secret(), Some("token"));
        let xai = read_stored_credential(directory.path(), "xai")
            .unwrap()
            .unwrap();
        assert!(!xai.is_oauth());
        assert_eq!(xai.secret(), Some("xai-key"));
        let copilot = read_stored_credential(directory.path(), "github-copilot")
            .unwrap()
            .unwrap();
        assert_eq!(
            copilot.extra_strings("availableModelIds"),
            Some(vec!["gpt-4.1".to_string()])
        );
    }

    #[tokio::test]
    async fn writes_and_removes_credentials_without_exposing_secrets() {
        let directory = tempfile::tempdir().unwrap();
        run(
            directory.path(),
            &AuthCommand::Login {
                provider: Some("xai".to_string()),
                api_key: true,
                oauth: false,
                oauth_token: false,
                token: Some("secret".to_string()),
                refresh_token: None,
                expires: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            read_stored_credential(directory.path(), "xai")
                .unwrap()
                .unwrap()
                .secret(),
            Some("secret")
        );
        run(
            directory.path(),
            &AuthCommand::Logout {
                provider: "xai".to_string(),
            },
        )
        .await
        .unwrap();
        assert!(
            read_stored_credential(directory.path(), "xai")
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn meta_radius_and_custom_radius_oauth_providers_expose_oauth_surfaces() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("models.json"),
            r#"{
              "providers": {
                "radius-staging": {
                  "name": "Radius Staging",
                  "baseUrl": "https://staging.radius.example/v1",
                  "oauth": "radius"
                }
              }
            }"#,
        )
        .unwrap();

        let catalog = login_provider_catalog(directory.path()).unwrap();
        for id in [
            "meta",
            "radius",
            "radius-staging",
            "qwen-token-plan-individual-cn",
        ] {
            assert!(
                catalog.iter().any(|entry| entry.id == id),
                "missing provider {id} in login catalog"
            );
        }
        for id in ["meta", "radius", "radius-staging"] {
            assert!(
                catalog
                    .iter()
                    .find(|entry| entry.id == id)
                    .unwrap()
                    .supports_oauth,
                "{id} should support OAuth"
            );
        }

        run(
            directory.path(),
            &AuthCommand::Login {
                provider: Some("radius-staging".to_string()),
                api_key: false,
                oauth: false,
                oauth_token: true,
                token: Some("rad-access".to_string()),
                refresh_token: Some("rad-refresh".to_string()),
                expires: Some(1_000_000.0),
            },
        )
        .await
        .unwrap();
        let stored = read_stored_credential(directory.path(), "radius-staging")
            .unwrap()
            .unwrap();
        assert!(stored.is_oauth());
        assert_eq!(stored.extra_string("oauthProvider"), Some("radius"));
        assert_eq!(
            stored.extra_string("gatewayUrl"),
            Some("https://staging.radius.example")
        );
    }
}
