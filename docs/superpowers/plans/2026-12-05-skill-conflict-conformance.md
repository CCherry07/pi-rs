# Skill Collision Conformance Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Explain which Skill won a collision, then separately align direct `--skill` precedence with legacy Pi.

**Architecture:** `pi-plugin-skills` owns name resolution and structured diagnostics. `pi-coding` projects diagnostics into the existing startup inventory and maps CLI paths to a trailing root tier; `pi-cli` renders that inventory without owning precedence policy.

**Tech Stack:** Rust workspace, Serde, Ratatui, `tempfile` fixtures; local TypeScript Pi as the behavior oracle.

**Spec:** [Skill collision conformance design](../specs/2026-12-05-skill-conflict-conformance-design.md)

## Global Constraints

- Keep first-loaded-by-name semantics and canonical file deduplication.
- No reordering among existing non-CLI sources. Do not change trust or feature gating, Prompt diagnostics, session wire formats, or native/JS CLI flag parsing.
- Before editing each owning symbol, run GitNexus upstream impact, report callers/processes/risk, warn before proceeding on HIGH/CRITICAL, and corroborate UNKNOWN with source searches. Do not touch unrelated worktree edits. Commit only if requested, after the repository's graph and full validation gates.

## Review Focus

- A non-collision warning in the same startup header keeps its original text and does not get a loser marker (Task 1).
- Several independent losers coexisting must each show the same winner, not replace it (Task 1).
- A CLI-only skill still loads with defaults disabled at the plugin API; this is not a CLI flag change (Task 2).
- A CLI symlink to a default Skill must not produce a collision or replace its displayed path (Task 2).
- Rebuilding for a different cwd must use the original absolute CLI path (Task 2).

---

### Task 1: show the effective and skipped Skill files

**Files:**
- Modify: `plugins/features/pi-plugin-skills/src/lib.rs` (`SkillDiagnostic`, `SourcedSkillDiagnostic`, `collect_skill_root`, `load_sourced_skills`, tests).
- Modify: `domains/coding/src/generation/composition.rs` (extract and test `skill_startup_diagnostic` next to the inventory projection).
- Modify: `apps/pi-cli/src/tui/view.rs`; test in `apps/pi-cli/src/tui/tests/transcript_and_layout.rs`.

**Interfaces:** Add `SkillCollision { pub name: String, pub winner_path: PathBuf }` and `pub collision: Option<SkillCollision>` to both diagnostics. On serialized `SkillDiagnostic`, use `#[serde(default, skip_serializing_if = "Option::is_none")]` on `collision`; retain `kind`, `path`, and `message`. The existing loser is diagnostic `path`. Coding uses `fn skill_startup_diagnostic(diag: &SkillDiagnostic) -> StartupResourceDiagnostic`; no change to `StartupResourceDiagnostic`.

- [ ] **Add owning regression `collision_retains_name_and_winner_for_each_skipped_file`.** Use three ordered directories with distinct `shared/SKILL.md` files. Assert only the first is loaded, both collisions have `name == "shared"`, both `winner_path` values equal the first file, and each `path` equals the corresponding loser. Extend the existing sourced diagnostic test with a same-root collision to assert both metadata and source survive projection; retain symlink regression.
- [ ] **Add `projects_skill_collision_as_startup_warning` in Coding.** Assert category `Skill warnings`, message `"shared" collision:`, and exact winner/loser paths. Verify a normal warning retains its message and `winner == None`.
- [ ] **Add `startup_skill_warning_shows_active_and_skipped_paths` in CLI.** Render the startup header with a collision, a regular Skill warning, and a Prompt collision. Assert `[Skill warnings]` appears once; `✓ <active-path>` precedes `✗ <skipped-path> (skipped)`; the regular warning remains plain text; `[Prompt conflicts]` remains unchanged. Use short fixture paths and a viewport that does not wrap them.
- [ ] **Verify red.** Run each named test with `cargo test -p <pi-plugin-skills|pi-coding|pi-cli> <test_name>`. A missing interface/helper is acceptable on the first run; before completing the implementation, verify at least one behavior assertion fails with the old mapping/rendering.
- [ ] **Implement.** Fill metadata at the existing duplicate-name branch and forward it in the sourced adapter. Use the Coding helper to populate existing startup fields, without parsing the diagnostic message. Render `(skipped)` only for the structured Skill collision. Preserve existing diagnostic text for non-TUI consumers.
- [ ] **Verify green.** Rerun all three focused tests, the sourced and symlink regressions, and package suites. Task 1 is complete independently: current winner and CLI root order remain unchanged.

### Task 2: evaluate direct `--skill` paths after other roots

**Files:**
- Modify: `plugins/features/pi-plugin-skills/src/lib.rs` (options, root builder, catalog scope classification, tests) and `plugins/features/pi-plugin-skills/src/management.rs` (use the same ordered roots as catalog discovery).
- Modify: `domains/coding/src/skills.rs` (route CLI paths to the trailing tier and adapt runtime options tests).
- Modify: `docs/architecture.md` and `packages/pi/docs/skills.md` (document precedence and migration; regenerate `packages/pi/docs` artifacts only if repository tooling requires it).

**Interfaces:** Add `#[serde(default, skip_serializing_if = "Vec::is_empty")] pub fallback_paths: Vec<PathBuf>` to `SkillLoaderOptions`, initialized empty by `new`. Pass `fallback_paths: &[PathBuf]` after `extra` to `skill_roots` and `skill_roots_with_home`, and use the same root sequence in `SkillCatalog::load` and `SkillLibrary::list`. `runtime_skill_options` continues to return `SkillLoaderOptions` and fills `fallback_paths` only from `Config::explicit_skill_paths`.

- [ ] **Add `fallback_skill_paths_load_last_and_remain_available_without_defaults`.** Use the existing injectable `home` seam and fixtures for project `.pi`, agent dir, configured/managed (in `extra`), `~/.agents/skills`, and two fallback roots with the same name `shared`. Assert the exact root order with defaults on, then use a user-default-vs-fallback fixture to assert the user file wins and the first fallback file is reported as skipped. Assert a fallback-only name loads with defaults on; with defaults off assert only supplied roots remain and the first CLI path beats the second for a name not provided by `extra`. On Unix, pass a symlink alias to a default root as a fallback and assert the default file's visible path wins with zero diagnostics. Leave the test that pins pre-default `additional_paths` behavior in place and rename it to distinguish that tier from direct CLI paths.
- [ ] **Extend Coding wiring tests.** In `explicit_skills_survive_settings_refresh_and_session_cwd_changes`, assert the absolute `project/extra-skills` path is in `fallback_paths`, not in `additional_paths`. In `runtime_options_only_add_configured_and_cross_feature_roots`, assert pure configured/managed roots stay in `additional_paths` and no fallback roots are created without CLI arguments.
- [ ] **Verify red.** Run `cargo test -p pi-plugin-skills fallback_skill_paths_load_last_and_remain_available_without_defaults` and `cargo test -p pi-coding explicit_skills_survive_settings_refresh_and_session_cwd_changes`; confirm the old wiring cannot satisfy the assertions.
- [ ] **Implement.** Append fallback roots after defaults using the same absolute/relative joining rules as `extra`. Include fallback roots in catalog additional-root source classification and in the management root list. Do not change project trust checks, default root order, feature flags, path resolution at `Config::set_skill_paths`, or CLI parsing.
- [ ] **Document.** Near `SkillsPlugin` in `docs/architecture.md`, distinguish configured/managed roots from direct `--skill` fallbacks. In the Skills guide note that existing Skills (including `~/.agents/skills`) win a name collision with `--skill`; users relying on the previous order may see a different file selected for the same name.
- [ ] **Verify green.** Rerun both focused tests, the unchanged configured/managed precedence tests, and package suites. For this task, a same-name user default must be selected by the catalog, while a unique CLI path still appears in it.

## Final validation

- [ ] Run affected package suites and targeted Clippy: `cargo test -p pi-plugin-skills -p pi-coding -p pi-cli`; `cargo clippy -p pi-plugin-skills -p pi-coding -p pi-cli --all-targets -- -D warnings`.
- [ ] Public diagnostic/options structs change: run `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`, and `git diff --check`. Report any blockers separately from regressions.
- [ ] If the Skills guide inside `packages/pi` changes, follow that package's current typecheck/test scripts per `AGENTS.md`. CLI output is covered by the Ratatui render test; no real provider credentials are needed.
