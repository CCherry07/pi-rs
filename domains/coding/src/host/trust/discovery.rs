use std::path::{Path, PathBuf};

use super::{ProjectTrustError, normalize_path};

const TRUST_REQUIRING_PI_RESOURCES: &[&str] = &[
    "mcp.json",
    "settings.json",
    "extensions",
    "plugins",
    "plugins.json",
    "plugins.lock",
    "agents",
    "skills",
    "prompts",
    "themes",
    "SYSTEM.md",
    "APPEND_SYSTEM.md",
];

pub(super) fn has_trust_requiring_project_resources(cwd: &Path) -> Result<bool, ProjectTrustError> {
    let cwd = normalize_path(cwd)?;
    if TRUST_REQUIRING_PI_RESOURCES
        .iter()
        .any(|entry| cwd.join(".pi").join(entry).exists())
    {
        return Ok(true);
    }

    // Conservative trust probe: prompt whenever `.hermes/skills` exists at the Git root,
    // independent of whether Hermes memory is currently enabled in user settings.
    if pi_plugin_memory_hermes::has_trust_requiring_project_skills(&cwd) {
        return Ok(true);
    }
    let git_root = cwd
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists());
    for ancestor in cwd.ancestors() {
        if ancestor.join(".pi/agents").exists() {
            return Ok(true);
        }
        if git_root == Some(ancestor) {
            break;
        }
    }

    let user_skills = std::env::var_os("HOME")
        .map(PathBuf::from)
        .and_then(|home| normalize_path(&home.join(".agents/skills")).ok());
    for ancestor in cwd.ancestors() {
        let skills = ancestor.join(".agents/skills");
        if skills.exists()
            && user_skills.as_ref().is_none_or(|user_skills| {
                normalize_path(&skills).ok().as_ref() != Some(user_skills)
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}
