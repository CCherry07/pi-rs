# Skill collision conformance design

Legacy Pi keeps the first loaded Skill for each name. Its interactive UI reports a name collision under `[Skill warnings]`, with the effective file and the skipped file. A direct `--skill <path>` is an additional path appended after the enabled resources, not a force-override flag.

## Task 1: actionable diagnostics

- Keep the existing pi-rs winner and command behavior. A collision between different files records the Skill name and winner path structurally; the diagnostic's existing path is the skipped file. Symlink aliases of the same file must not create a collision.
- Show one `[Skill warnings]` section, with `✓` for the active path and `✗` plus `(skipped)` for the skipped path. Keep normal Skill warnings and leave Prompt diagnostics unchanged. Exact grouping of multiple losers and source badges are not required.

## Task 2: direct CLI paths as fallbacks

- Separate direct CLI `--skill` paths from configured and managed roots. Append them, in CLI argument order, after all currently enabled pi-rs Skill roots, including `~/.agents/skills`. A unique explicitly supplied Skill continues to load and a higher-priority same-name resource wins. No reordering among existing non-CLI sources.
- Preserve cwd-relative resolution at startup, paths across reload and session cwd changes, canonical file deduplication, and the current trust, feature-gating, and default-root policies. In particular this does not change what `--no-skills`/feature disabling means in pi-rs. A caller that disables only default roots at the loader level still has its supplied roots.
- Document migration behavior: a same-named `~/.agents/skills` resource can now take precedence over a CLI path that used to win.

## Alternatives and boundaries

Use structured metadata rather than parsing an error string, and add a trailing-root tier rather than moving every `additional_paths` consumer. Reproducing legacy's entire settings/package precedence, ignore-file handling, or extension-provided Skill behavior would broaden the change and is out of scope. The tasks can be reviewed and accepted separately.

Behavior oracle: `legacy/pi/packages/coding-agent/src/core/skills.ts` (`loadSkills`), `src/main.ts` (direct CLI paths), `src/core/resource-loader.ts` (`reload` and `mergePaths`), and `src/modes/interactive/interactive-mode.ts` (`formatDiagnostics` and the Skill diagnostics section), all under `legacy/pi/packages/coding-agent/`.
