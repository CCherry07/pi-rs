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

/// Checks whether a root directory contains a top-level repository instruction file
/// without reading its contents.
pub(crate) fn find_root_context_file_name(root_path: &Path) -> Option<&'static str> {
    CONTEXT_CANDIDATES
        .iter()
        .copied()
        .find(|candidate| root_path.join(candidate).is_file())
}

/// Discovers repository instruction files along the directory chain from `root_path` down to
/// `target_path` (inclusive of `root_path`), skipping `target_path` itself when it is an
/// instruction file so reading `AGENTS.md` directly does not duplicate its content.
pub(crate) fn discover_context_files_for_target(
    target_path: &Path,
    root_path: &Path,
) -> Vec<WorkspaceContextFile> {
    let root_canonical = canonical_or_lexical(root_path);
    let target_canonical = canonical_or_lexical(target_path);
    if !target_canonical.starts_with(&root_canonical) {
        return Vec::new();
    }

    let start_dir = if target_canonical.is_dir() {
        target_canonical.as_path()
    } else {
        target_canonical.parent().unwrap_or(&target_canonical)
    };

    let mut chain = Vec::new();
    let mut cursor = Some(start_dir);
    while let Some(dir) = cursor {
        if !dir.starts_with(&root_canonical) {
            break;
        }
        chain.push(dir.to_path_buf());
        if dir == root_canonical {
            break;
        }
        cursor = dir.parent();
    }
    chain.reverse();

    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for directory in chain {
        if let Some(found) = load_first_candidate(&directory) {
            let canonical = canonical_or_lexical(&found.path);
            if canonical == target_canonical {
                continue;
            }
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
        let display_path = file.path.to_string_lossy().into_owned();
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

pub(crate) fn render_workspace_instructions(
    file: &WorkspaceContextFile,
) -> (String, PromptContribution) {
    let display_path = file.path.to_string_lossy().into_owned();
    let rendered = format!(
        "<workspace_instructions path=\"{display_path}\">\n{}\n</workspace_instructions>",
        file.content
    );
    let contribution = PromptContribution {
        category: ContextCategory::MemoryFiles,
        name: display_path,
        text: rendered.clone(),
    };
    (rendered, contribution)
}

pub(crate) fn render_lazy_context_files(root_name: &str, files: &[WorkspaceContextFile]) -> String {
    let mut blocks = Vec::with_capacity(files.len() + 1);
    blocks.push(format!(
        "Loaded repository instructions for workspace root \"{root_name}\":"
    ));
    for file in files {
        let display_path = file.path.to_string_lossy();
        blocks.push(format!(
            "<project_instructions path=\"{display_path}\">\n{}\n</project_instructions>",
            file.content
        ));
    }
    blocks.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn context_and_workspace_renderers_preserve_native_path_separators() {
        let file = WorkspaceContextFile {
            path: PathBuf::from(r"C:\repo\AGENTS.md"),
            content: "Follow rules.".into(),
        };
        let (rendered, contributions) = render_context_files(std::slice::from_ref(&file));
        assert!(
            rendered
                .unwrap()
                .contains(r#"<project_instructions path="C:\repo\AGENTS.md">"#)
        );
        assert_eq!(contributions[0].name, r"C:\repo\AGENTS.md");

        let (ws_rendered, ws_contrib) = render_workspace_instructions(&WorkspaceContextFile {
            path: PathBuf::from(r"C:\repo\WORKSPACE.md"),
            content: "Workspace rules.".into(),
        });
        assert!(ws_rendered.contains(r#"<workspace_instructions path="C:\repo\WORKSPACE.md">"#));
        assert_eq!(ws_contrib.name, r"C:\repo\WORKSPACE.md");

        let lazy = render_lazy_context_files("secondary", &[file]);
        assert!(lazy.contains(r#"<project_instructions path="C:\repo\AGENTS.md">"#));
    }
}
