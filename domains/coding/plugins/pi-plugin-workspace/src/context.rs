use std::collections::HashSet;
use std::path::{Path, PathBuf};

use pi_core::{ContextCategory, PromptContribution};
use pi_workspace::WorkspaceSpec;

use crate::config::{WorkspaceContextFile, canonical_or_lexical};

const CONTEXT_CANDIDATES: &[&str] = &[
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];

/// Discovers repository instruction files (`AGENTS.override.md`, `AGENTS.md`, `CLAUDE.md`)
/// from the containing `.git` root down to `cwd`, plus top-level instructions in supplemental roots.
pub fn discover_workspace_context_files(spec: &WorkspaceSpec) -> Vec<WorkspaceContextFile> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();

    for directory in ancestor_chain_to_git_root(spec.cwd()) {
        if let Some(found) = load_first_candidate(&directory) {
            let canonical = canonical_or_lexical(&found.path);
            if seen.insert(canonical) {
                files.push(found);
            }
        }
    }

    for root in spec.roots() {
        if root.id == *spec.primary_root_id() {
            continue;
        }
        if let Some(found) = load_first_candidate(&root.path) {
            let canonical = canonical_or_lexical(&found.path);
            if seen.insert(canonical) {
                files.push(found);
            }
        }
    }

    files
}

fn ancestor_chain_to_git_root(cwd: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut cursor = Some(cwd);
    while let Some(dir) = cursor {
        chain.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            break;
        }
        cursor = dir.parent();
    }
    chain.reverse();
    chain
}

fn load_first_candidate(dir: &Path) -> Option<WorkspaceContextFile> {
    for candidate in CONTEXT_CANDIDATES {
        let path = dir.join(candidate);
        if !path.is_file() {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&path) {
            let content = raw
                .strip_prefix('\u{feff}')
                .unwrap_or(&raw)
                .trim()
                .to_owned();
            if !content.is_empty() {
                return Some(WorkspaceContextFile { path, content });
            }
        }
    }
    None
}

pub(crate) fn render_context_files(
    files: &[WorkspaceContextFile],
) -> (Option<String>, Vec<PromptContribution>) {
    if files.is_empty() {
        return (None, Vec::new());
    }
    let mut blocks = Vec::with_capacity(files.len() + 1);
    let mut contributions = Vec::with_capacity(files.len());
    blocks.push("Project-specific instructions and guidelines:".to_owned());

    for file in files {
        let display_path = file.path.to_string_lossy().replace('\\', "/");
        let rendered = format!(
            "<project_instructions path=\"{display_path}\">\n{}\n</project_instructions>",
            file.content
        );
        contributions.push(PromptContribution {
            category: ContextCategory::MemoryFiles,
            name: display_path,
            text: rendered.clone(),
        });
        blocks.push(rendered);
    }

    (Some(blocks.join("\n\n")), contributions)
}
