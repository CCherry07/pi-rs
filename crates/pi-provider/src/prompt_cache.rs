//! Prompt-cache retention, environment lookup, and cache-key normalization helpers.

use std::collections::BTreeMap;

use pi_core::Environment;
use pi_plugin::CacheRetention;

use crate::EnvLookup;

/// Maximum Unicode scalar length for OpenAI/Codex/Azure `prompt_cache_key` and session headers.
pub const OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH: usize = 64;

/// Looks up a provider environment variable, preferring explicit entries on [`Environment`]
/// (`EnvLookup` extension, `"env"`/`"providerEnv"` metadata maps, or direct metadata string)
/// before falling back to the ambient process environment. Blank values are treated as unset.
pub fn lookup_provider_env(env: Option<&Environment>, name: &str) -> Option<String> {
    if let Some(env) = env {
        if let Some(lookup) = env.get::<EnvLookup>()
            && let Some(value) = lookup(name).filter(|value| !value.is_empty())
        {
            return Some(value);
        }
        for key in ["providerEnv", "env"] {
            if let Ok(Some(map)) = env.metadata::<BTreeMap<String, String>>(key)
                && let Some(value) = map.get(name).filter(|value| !value.is_empty())
            {
                return Some(value.clone());
            }
        }
        if let Ok(Some(value)) = env.metadata::<String>(name)
            && !value.is_empty()
        {
            return Some(value);
        }
    }
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Resolves prompt-cache retention preference, honoring an explicit request override first,
/// then `PI_CACHE_RETENTION` from provider/process environment (`"none"` / `"long"` / default `"short"`).
pub fn resolve_cache_retention(
    explicit: Option<CacheRetention>,
    env: Option<&Environment>,
) -> CacheRetention {
    if let Some(retention) = explicit {
        return retention;
    }
    match lookup_provider_env(env, "PI_CACHE_RETENTION").as_deref() {
        Some("none") => CacheRetention::None,
        Some("long") => CacheRetention::Long,
        _ => CacheRetention::Short,
    }
}

/// Clamps an OpenAI prompt cache key (or session affinity header) to at most 64 Unicode code points,
/// matching `clampOpenAIPromptCacheKey` in `legacy/pi/packages/ai/src/api/openai-prompt-cache.ts`.
pub fn clamp_prompt_cache_key(key: &str) -> String {
    key.chars()
        .take(OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map_env_lookup;

    #[test]
    fn resolves_cache_retention_from_explicit_override_or_environment() {
        let mut map = BTreeMap::new();
        map.insert("PI_CACHE_RETENTION".to_string(), "long".to_string());
        let env = Environment::builder()
            .extension(map_env_lookup(map))
            .build();
        assert_eq!(
            resolve_cache_retention(None, Some(&env)),
            CacheRetention::Long
        );
        assert_eq!(
            resolve_cache_retention(Some(CacheRetention::None), Some(&env)),
            CacheRetention::None
        );

        let mut none_map = BTreeMap::new();
        none_map.insert("PI_CACHE_RETENTION".to_string(), "none".to_string());
        let none_env = Environment::builder()
            .metadata("providerEnv", &none_map)
            .expect("metadata")
            .build();
        assert_eq!(
            resolve_cache_retention(None, Some(&none_env)),
            CacheRetention::None
        );
    }

    #[test]
    fn clamps_prompt_cache_key_by_unicode_code_points() {
        let long_ascii = "a".repeat(80);
        assert_eq!(clamp_prompt_cache_key(&long_ascii).chars().count(), 64);

        let long_unicode = "你".repeat(70);
        let clamped = clamp_prompt_cache_key(&long_unicode);
        assert_eq!(clamped.chars().count(), 64);
        assert_eq!(clamped, "你".repeat(64));
    }
}
