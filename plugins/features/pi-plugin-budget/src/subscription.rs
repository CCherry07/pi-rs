use std::sync::Arc;

/// Static flat-rate subscription provider IDs matching `apps/pi-cli/src/tui/footer.rs`.
pub const STATIC_SUBSCRIPTION_PROVIDERS: &[&str] = &[
    "github-copilot",
    "openai-codex",
    "kimi-coding",
    "anthropic-oauth",
];

pub fn is_static_subscription_provider(provider_id: &str) -> bool {
    STATIC_SUBSCRIPTION_PROVIDERS.contains(&provider_id)
}

pub trait SubscriptionClassifier: Send + Sync {
    fn is_subscription(&self, provider_id: &str) -> bool;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StaticSubscriptionClassifier;

impl SubscriptionClassifier for StaticSubscriptionClassifier {
    fn is_subscription(&self, provider_id: &str) -> bool {
        is_static_subscription_provider(provider_id)
    }
}

pub struct FnSubscriptionClassifier(Arc<dyn Fn(&str) -> bool + Send + Sync>);

impl FnSubscriptionClassifier {
    pub fn new(f: impl Fn(&str) -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
}

impl SubscriptionClassifier for FnSubscriptionClassifier {
    fn is_subscription(&self, provider_id: &str) -> bool {
        (self.0)(provider_id)
    }
}

#[cfg(feature = "sqlite")]
#[derive(Default)]
struct CachedAuthOAuth {
    fingerprint: Option<u64>,
    oauth_providers: std::collections::HashSet<String>,
}

#[cfg(feature = "sqlite")]
#[derive(serde::Deserialize)]
struct MinimalAuthEntry {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    access: String,
}

#[cfg(feature = "sqlite")]
fn fnv1a_auth(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^ (bytes.len() as u64)
}

#[cfg(feature = "sqlite")]
pub struct AgentDirSubscriptionClassifier {
    auth_path: std::path::PathBuf,
    cache: std::sync::Mutex<CachedAuthOAuth>,
}

#[cfg(feature = "sqlite")]
impl AgentDirSubscriptionClassifier {
    pub fn new(agent_dir: impl Into<std::path::PathBuf>) -> Self {
        Self {
            auth_path: agent_dir.into().join("auth.json"),
            cache: std::sync::Mutex::new(CachedAuthOAuth::default()),
        }
    }
}

#[cfg(feature = "sqlite")]
impl SubscriptionClassifier for AgentDirSubscriptionClassifier {
    fn is_subscription(&self, provider_id: &str) -> bool {
        if is_static_subscription_provider(provider_id) {
            return true;
        }
        let Ok(bytes) = std::fs::read(&self.auth_path) else {
            return false;
        };
        let fp = fnv1a_auth(&bytes);
        let mut guard = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.fingerprint != Some(fp) {
            if let Ok(parsed) =
                serde_json::from_slice::<std::collections::BTreeMap<String, MinimalAuthEntry>>(
                    &bytes,
                )
            {
                guard.oauth_providers = parsed
                    .into_iter()
                    .filter(|(_, entry)| entry.kind == "oauth" && !entry.access.trim().is_empty())
                    .map(|(provider, _)| provider)
                    .collect();
                guard.fingerprint = Some(fp);
            } else {
                return guard.oauth_providers.contains(provider_id);
            }
        }
        guard.oauth_providers.contains(provider_id)
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;

    #[test]
    fn agent_dir_subscription_classifier_detects_static_and_dynamic_oauth_transitions() {
        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");
        let classifier = AgentDirSubscriptionClassifier::new(dir.path());

        assert!(classifier.is_subscription("github-copilot"));
        assert!(classifier.is_subscription("openai-codex"));
        assert!(classifier.is_subscription("kimi-coding"));
        assert!(!classifier.is_subscription("anthropic"));
        assert!(!classifier.is_subscription("openai"));

        std::fs::write(
            &auth_path,
            r#"{"anthropic":{"type":"oauth","access":"tok","refresh":"ref","expires":9999999999.0}}"#,
        )
        .unwrap();
        assert!(classifier.is_subscription("anthropic"));
        assert!(!classifier.is_subscription("openai"));

        // Switching auth.json to api_key immediately makes anthropic a paid API provider again.
        std::fs::write(
            &auth_path,
            r#"{"anthropic":{"type":"api_key","key":"sk-ant-123"}}"#,
        )
        .unwrap();
        assert!(!classifier.is_subscription("anthropic"));
    }
}
