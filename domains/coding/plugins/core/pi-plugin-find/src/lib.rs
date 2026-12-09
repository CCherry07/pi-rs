use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use ignore::{WalkBuilder, WalkState};
use pi_core::{PluginId, ToolCallId, ToolResult, ToolSpec};
use pi_plugin::{
    Plugin, Presentation, RegisterContext, SemanticColor, Tool, ToolContext, ToolError,
    ToolPresentationContext, ToolPresenter, ToolUpdateSink, ViewBlock, ViewLine, ViewSpan,
    ViewStyle,
};
use pi_tool_support::presentation::{
    DEFAULT_MAX_BYTES, FIND_COMPACT_PREVIEW_LINES, FIND_PREVIEW_LINES, arg_str, format_size,
    preview_limit, push_preview_or_error, push_result_images, shorten_home_path,
    tool_frame_for_ctx, tool_pattern_style, tool_title_span,
};
use pi_tool_support::with_prompt;
use pi_tool_support::{
    execution, json_value, optional_result_limit, raw_json, require_str, require_tool_cwd,
    resolve_to_cwd, spec, truncate_lines_by_bytes,
};
use serde_json::{Map, Value, json, value::RawValue};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const DEFAULT_LIMIT: usize = 1000;
const MAX_OUTPUT_BYTES: usize = 50 * 1024;

pub struct FindPlugin;
pub struct FindTool;
pub struct FindPresenter;

impl ToolPresenter for FindPresenter {
    fn matches_tool(&self, tool_name: &str) -> bool {
        tool_name == "find"
    }

    fn present_tool(
        &self,
        ctx: &ToolPresentationContext<'_>,
        _next: &dyn Fn() -> Option<Presentation>,
    ) -> Option<Presentation> {
        let mut header_spans = vec![tool_title_span("find"), ViewSpan::raw(" ")];
        match arg_str(ctx.args, "pattern") {
            Some(Err(())) => header_spans.push(ViewSpan::styled(
                "[invalid arg]",
                ViewStyle::semantic(SemanticColor::Error),
            )),
            Some(Ok(pattern)) => header_spans.push(ViewSpan::styled(pattern, tool_pattern_style())),
            None => {}
        }
        let path_display = match arg_str(ctx.args, "path") {
            Some(Err(())) => None,
            Some(Ok(path)) if !path.is_empty() => Some(shorten_home_path(path)),
            _ => Some(".".to_string()),
        };
        if let Some(path) = path_display {
            header_spans.push(ViewSpan::styled(
                format!(" in {path}"),
                ViewStyle::semantic(SemanticColor::ToolOutput),
            ));
        } else {
            header_spans.push(ViewSpan::styled(
                " in ",
                ViewStyle::semantic(SemanticColor::ToolOutput),
            ));
            header_spans.push(ViewSpan::styled(
                "[invalid arg]",
                ViewStyle::semantic(SemanticColor::Error),
            ));
        }
        if let Some(limit) = ctx.args.get("limit").and_then(Value::as_u64) {
            header_spans.push(ViewSpan::styled(
                format!(" (limit {limit})"),
                ViewStyle::semantic(SemanticColor::ToolOutput),
            ));
        }

        let mut body = Vec::new();
        let limit = preview_limit(
            FIND_PREVIEW_LINES,
            FIND_COMPACT_PREVIEW_LINES,
            ctx.preferences.density,
        );
        push_preview_or_error(&mut body, ctx, limit);

        if let Some(details) = ctx.details() {
            let mut warnings = Vec::new();
            if let Some(limit) = details.get("resultLimitReached").and_then(Value::as_u64) {
                warnings.push(format!("{limit} results limit"));
            }
            if let Some(trunc) = details.get("truncation")
                && trunc
                    .get("truncated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                let max_b = trunc
                    .get("maxBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_MAX_BYTES);
                warnings.push(format!("{} limit", format_size(max_b)));
            }
            if !warnings.is_empty() {
                body.push(ViewBlock::Line(ViewLine::new(vec![ViewSpan::styled(
                    format!("[Truncated: {}]", warnings.join(", ")),
                    ViewStyle::semantic(SemanticColor::Warning),
                )])));
            }
        }

        push_result_images(&mut body, ctx.render_result);
        Some(Presentation {
            frame: tool_frame_for_ctx(ctx),
            icon: None,
            header: ViewLine::new(header_spans),
            body,
            footer: None,
            collapsible: true,
        })
    }
}

#[pi_plugin::plugin]
impl Plugin for FindPlugin {
    fn id(&self) -> PluginId {
        PluginId::new("find-tool")
    }
    fn register(&self, c: &mut RegisterContext<'_>) -> pi_plugin::Result<()> {
        c.register_tool(Arc::new(FindTool))?;
        c.register_tool_presenter(Arc::new(FindPresenter));
        Ok(())
    }
}
#[async_trait]
impl Tool for FindTool {
    fn spec(&self) -> ToolSpec {
        with_prompt(
            spec(
                "find",
                "Search for files by glob pattern. Returns matching file paths relative to the search directory. Respects .gitignore. Output is truncated to 1000 results or 50KB (whichever is hit first).",
                json!({
                    "type":"object","properties":{"pattern":{"type":"string","description":"Glob pattern relative to the search directory, e.g. 'src/**/*.ts'. Without '/', e.g. '*.ts', it matches file names at any depth"},"path":{"type":"string","description":"Directory to search in (default: current directory)"},"limit":{"type":"number","description":"Maximum number of results (default: 1000)"}},
                    "required":["pattern"]
                }),
            ),
            "Find files by glob pattern (respects .gitignore)",
            std::iter::empty::<&str>(),
        )
    }

    async fn execute(
        &self,
        context: ToolContext,
        _id: ToolCallId,
        input: Arc<RawValue>,
        _updates: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let input = json_value(&input)?;
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        let pattern = require_str(&input, "pattern")?;
        let matcher = build_glob(pattern)?;
        let cwd = require_tool_cwd(&context)?;
        let root = resolve_to_cwd(
            &cwd,
            input.get("path").and_then(Value::as_str).unwrap_or("."),
        )?;
        let metadata = std::fs::metadata(&root)
            .map_err(|_| execution(format!("Path not found: {}", root.display())))?;
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        if !metadata.is_dir() {
            return Err(execution(format!("Not a directory: {}", root.display())));
        }
        let limit = optional_result_limit(&input, "limit", DEFAULT_LIMIT)?;
        let require_git = is_inside_git_repository(&root, context.signal())?;
        let signal = context.signal().clone();
        let mut entries = tokio::task::spawn_blocking(move || {
            let threads = std::thread::available_parallelism()
                .map_or(1, usize::from)
                .clamp(1, 8);
            let mut builder = WalkBuilder::new(&root);
            builder
                .threads(threads)
                .hidden(false)
                .ignore(true)
                .git_ignore(true)
                .git_global(true)
                .git_exclude(true)
                .require_git(require_git)
                .add_custom_ignore_filename(".fdignore");

            struct WorkerMatches<'a> {
                entries: Vec<String>,
                all_entries: &'a Mutex<Vec<String>>,
            }
            impl Drop for WorkerMatches<'_> {
                fn drop(&mut self) {
                    if !self.entries.is_empty() {
                        self.all_entries
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .extend(self.entries.drain(..));
                    }
                }
            }

            let found_count = AtomicUsize::new(0);
            let stop_early = AtomicBool::new(false);
            let first_error: Mutex<Option<ToolError>> = Mutex::new(None);
            let all_entries: Mutex<Vec<String>> = Mutex::new(Vec::new());
            let matcher_ref = &matcher;
            let root_ref = &root;
            let signal_ref = &signal;
            let found_count_ref = &found_count;
            let stop_early_ref = &stop_early;
            let first_error_ref = &first_error;
            let all_entries_ref = &all_entries;

            builder.build_parallel().run(|| {
                let mut worker = WorkerMatches {
                    entries: Vec::new(),
                    all_entries: all_entries_ref,
                };
                Box::new(move |entry| {
                    if signal_ref.is_aborted() {
                        let mut guard = first_error_ref
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *guard = Some(ToolError::Aborted);
                        return WalkState::Quit;
                    }
                    if stop_early_ref.load(Ordering::Relaxed) {
                        return WalkState::Quit;
                    }
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) => {
                            let mut guard = first_error_ref
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if guard.is_none() {
                                *guard = Some(execution(error.to_string()));
                            }
                            return WalkState::Quit;
                        }
                    };
                    if entry.depth() == 0 {
                        return WalkState::Continue;
                    }
                    let rel = entry.path().strip_prefix(root_ref).unwrap_or(entry.path());
                    let candidate = if matcher_ref.absolute_path {
                        entry.path()
                    } else if matcher_ref.full_path {
                        rel
                    } else {
                        entry.path().file_name().map(Path::new).unwrap_or(rel)
                    };
                    if !matcher_ref.glob.is_match(candidate) {
                        return WalkState::Continue;
                    }
                    let mut rendered = rel.to_string_lossy().replace('\\', "/");
                    if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                        rendered.push('/');
                    }
                    // One extra result proves the limit actually cut something off.
                    let previous = found_count_ref.fetch_add(1, Ordering::Relaxed);
                    if previous <= limit {
                        worker.entries.push(rendered);
                    }
                    if previous >= limit {
                        stop_early_ref.store(true, Ordering::Relaxed);
                        return WalkState::Quit;
                    }
                    WalkState::Continue
                })
            });

            if signal.is_aborted() {
                return Err(ToolError::Aborted);
            }
            if let Some(error) = first_error
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                return Err(error);
            }
            let mut entries = all_entries
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.sort_unstable();
            Ok(entries)
        })
        .await
        .map_err(|e| execution(e.to_string()))??;

        if entries.is_empty() {
            return Ok(ToolResult::text("No files found matching pattern"));
        }

        let result_limit_reached = entries.len() > limit;
        entries.truncate(limit);
        let (mut text, truncation) = truncate_lines_by_bytes(&entries, MAX_OUTPUT_BYTES);
        let mut notices = Vec::new();
        let mut details = Map::new();
        if result_limit_reached {
            notices.push(format!(
                "{limit} results limit reached. Use limit={} for more, or refine pattern",
                limit.saturating_mul(2)
            ));
            details.insert("resultLimitReached".into(), json!(limit));
        }
        if let Some(truncation) = truncation {
            notices.push("50.0KB limit reached".to_string());
            details.insert("truncation".into(), truncation);
        }
        if !notices.is_empty() {
            text.push_str(&format!("\n\n[{}]", notices.join(". ")));
        }
        let mut result = ToolResult::text(text);
        result.details = (!details.is_empty()).then(|| raw_json(Value::Object(details)));
        Ok(result)
    }
}

struct FindMatcher {
    glob: GlobMatcher,
    full_path: bool,
    absolute_path: bool,
}

fn build_glob(pattern: &str) -> Result<FindMatcher, ToolError> {
    #[cfg(windows)]
    let normalized = pattern.replace('\\', "/");
    #[cfg(windows)]
    let pattern = normalized.as_str();
    let pattern = pattern.trim_start_matches("./");
    let full_path = pattern.contains('/');
    let absolute_path = Path::new(pattern).is_absolute();
    // fd's smart case is determined by the user's pattern, never the root's spelling.
    let ignore_case = pattern == pattern.to_lowercase();
    let glob = GlobBuilder::new(pattern)
        .literal_separator(true)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|error| pi_tool_support::invalid(format!("invalid glob: {error}")))?
        .compile_matcher();
    Ok(FindMatcher {
        glob,
        full_path,
        absolute_path,
    })
}

fn is_inside_git_repository(path: &Path, signal: &pi_core::AbortSignal) -> Result<bool, ToolError> {
    for ancestor in path.ancestors() {
        signal.check().map_err(|_| ToolError::Aborted)?;
        if ancestor.join(".git").exists() {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pi_core::AbortHandle;

    fn details(result: &ToolResult) -> Value {
        json_value(result.details.as_ref().unwrap()).unwrap()
    }

    async fn execute_find(
        cwd: &std::path::Path,
        input: Value,
        signal: pi_core::AbortSignal,
    ) -> Result<ToolResult, ToolError> {
        let (updates, _) = ToolUpdateSink::channel();
        FindTool
            .execute(
                pi_tool_support::standalone_tool_context(cwd, signal),
                ToolCallId::new("test"),
                raw_json(input),
                updates,
            )
            .await
    }

    async fn run_find(cwd: &std::path::Path, input: Value) -> Result<ToolResult, ToolError> {
        let (_, signal) = AbortHandle::new();
        execute_find(cwd, input, signal).await
    }

    fn result_text(result: &ToolResult) -> &str {
        match &result.content[0] {
            pi_core::ContentBlock::Text(value) => &value.text,
            _ => panic!("expected text result"),
        }
    }

    #[tokio::test]
    async fn respects_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(dir.path().join("visible.txt"), "ok").unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "no").unwrap();
        let (_, signal) = AbortHandle::new();
        let (updates, _) = ToolUpdateSink::channel();
        let result = FindTool
            .execute(
                pi_tool_support::standalone_tool_context(dir.path(), signal),
                ToolCallId::new("1"),
                raw_json(json!({"pattern":"*.txt"})),
                updates,
            )
            .await
            .unwrap();
        let text = match &result.content[0] {
            pi_core::ContentBlock::Text(v) => &v.text,
            _ => panic!(),
        };
        assert!(text.contains("visible.txt"));
        assert!(!text.contains("ignored.txt"));
    }

    #[tokio::test]
    async fn does_not_report_a_limit_when_the_result_count_is_exact() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("one.txt"), "").unwrap();
        let result = run_find(dir.path(), json!({"pattern":"*.txt", "limit":1}))
            .await
            .unwrap();
        assert_eq!(result_text(&result), "one.txt");
        assert!(result.details.is_none());
    }

    #[tokio::test]
    async fn anchors_path_globs_at_the_search_root_and_strips_dot_slash() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "Root[1]/src/a.ts",
            "Root[1]/pkg/src/b.ts",
            "elsewhere/src/c.ts",
        ] {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        for pattern in ["src/*.ts", "./src/*.ts", "././src/*.ts"] {
            let result = run_find(dir.path(), json!({"pattern":pattern, "path":"Root[1]"}))
                .await
                .unwrap();
            assert_eq!(result_text(&result), "src/a.ts", "{pattern}");
        }
        let recursive = run_find(
            dir.path(),
            json!({"pattern":"**/src/*.ts", "path":"Root[1]"}),
        )
        .await
        .unwrap();
        assert!(result_text(&recursive).contains("src/a.ts"));
        assert!(result_text(&recursive).contains("pkg/src/b.ts"));
    }

    #[tokio::test]
    async fn smart_case_depends_on_the_pattern_not_the_search_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("UPPER/SRC")).unwrap();
        std::fs::write(dir.path().join("UPPER/SRC/a.TS"), "").unwrap();
        for pattern in ["*.ts", "src/*.ts", "**/*.ts"] {
            let result = run_find(dir.path(), json!({"pattern":pattern, "path":"UPPER"}))
                .await
                .unwrap();
            assert_eq!(result_text(&result), "SRC/a.TS", "{pattern}");
        }
        let sensitive = run_find(dir.path(), json!({"pattern":"src/*.TS", "path":"UPPER"}))
            .await
            .unwrap();
        assert_eq!(result_text(&sensitive), "No files found matching pattern");
        let exact = run_find(dir.path(), json!({"pattern":"SRC/*.TS", "path":"UPPER"}))
            .await
            .unwrap();
        assert_eq!(result_text(&exact), "SRC/a.TS");
    }

    #[tokio::test]
    async fn floors_numeric_result_limits_like_pi() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["one.txt", "two.txt", "three.txt"] {
            std::fs::write(directory.path().join(name), "").unwrap();
        }
        for limit in [-1.0, 0.0, 1.9] {
            let result = run_find(directory.path(), json!({"pattern":"*.txt", "limit":limit}))
                .await
                .unwrap();
            assert_eq!(details(&result)["resultLimitReached"], 1);
            assert_eq!(
                result_text(&result)
                    .lines()
                    .filter(|line| line.ends_with(".txt"))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn includes_hidden_files_and_respects_gitignore_outside_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".secret")).unwrap();
        std::fs::write(dir.path().join(".secret/hidden.txt"), "yes").unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "no").unwrap();

        let result = run_find(dir.path(), json!({"pattern":"**/*.txt"}))
            .await
            .unwrap();
        let text = result_text(&result);

        assert!(text.contains(".secret/hidden.txt"));
        assert!(!text.contains("ignored.txt"));
    }

    #[tokio::test]
    async fn matches_basenames_unless_pattern_contains_a_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/nested")).unwrap();
        std::fs::create_dir_all(dir.path().join("other")).unwrap();
        std::fs::write(dir.path().join("src/nested/one.spec.ts"), "").unwrap();
        std::fs::write(dir.path().join("other/two.spec.ts"), "").unwrap();

        let basename = run_find(dir.path(), json!({"pattern":"*.ts"}))
            .await
            .unwrap();
        assert!(result_text(&basename).contains("src/nested/one.spec.ts"));
        assert!(result_text(&basename).contains("other/two.spec.ts"));

        let full_path = run_find(dir.path(), json!({"pattern":"src/**/*.spec.ts"}))
            .await
            .unwrap();
        assert!(result_text(&full_path).contains("src/nested/one.spec.ts"));
        assert!(!result_text(&full_path).contains("other/two.spec.ts"));
    }

    #[tokio::test]
    async fn stops_parent_gitignore_rules_at_a_nested_repository() {
        let dir = tempfile::tempdir().unwrap();
        let repository = dir.path().join("nested-repo");
        std::fs::create_dir_all(repository.join(".git")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "visible-inside.txt\n").unwrap();
        std::fs::write(repository.join("visible-inside.txt"), "yes").unwrap();

        let result = run_find(dir.path(), json!({"pattern":"*.txt", "path":repository}))
            .await
            .unwrap();

        assert!(result_text(&result).contains("visible-inside.txt"));
    }

    #[tokio::test]
    async fn reports_empty_and_limited_results_like_pi() {
        let dir = tempfile::tempdir().unwrap();
        let empty = run_find(dir.path(), json!({"pattern":"--help"}))
            .await
            .unwrap();
        assert_eq!(result_text(&empty), "No files found matching pattern");
        assert!(empty.details.is_none());

        std::fs::write(dir.path().join("one.txt"), "").unwrap();
        std::fs::write(dir.path().join("two.txt"), "").unwrap();
        let limited = run_find(dir.path(), json!({"pattern":"*.txt", "limit":1}))
            .await
            .unwrap();
        assert!(result_text(&limited).contains("1 results limit reached"));
        assert_eq!(details(&limited)["resultLimitReached"], 1);
    }

    #[tokio::test]
    async fn truncates_output_at_fifty_kibibytes() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..500 {
            let name = format!("{index:03}-{}.txt", "x".repeat(110));
            std::fs::write(dir.path().join(name), "").unwrap();
        }

        let result = run_find(dir.path(), json!({"pattern":"*.txt"}))
            .await
            .unwrap();
        let text = result_text(&result);

        assert!(text.len() < 52 * 1024);
        assert!(text.contains("50.0KB limit reached"));
        assert_eq!(details(&result)["truncation"]["truncated"], true);
    }

    #[tokio::test]
    async fn surfaces_invalid_glob_patterns() {
        let dir = tempfile::tempdir().unwrap();

        let error = run_find(dir.path(), json!({"pattern":"["}))
            .await
            .unwrap_err();

        assert!(matches!(error, ToolError::InvalidArguments(_)));
        assert!(error.to_string().contains("invalid glob"));
    }

    #[tokio::test]
    async fn reports_full_output_totals_past_the_byte_cap() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..300 {
            let name = format!("{index:03}{}.txt", "x".repeat(193));
            assert_eq!(name.len(), 200);
            std::fs::write(dir.path().join(name), "").unwrap();
        }

        let result = run_find(dir.path(), json!({"pattern":"*.txt"}))
            .await
            .unwrap();
        let result_details = details(&result);
        let truncation = &result_details["truncation"];

        assert!(result_text(&result).ends_with("\n\n[50.0KB limit reached]"));
        assert_eq!(truncation["totalLines"], 300);
        assert_eq!(truncation["totalBytes"], 60_299);
        assert_eq!(truncation["outputLines"], 254);
        assert_eq!(truncation["outputBytes"], 51_053);
        assert!(result_details.get("resultLimitReached").is_none());
    }

    #[tokio::test]
    async fn uses_tool_context_cwd_for_relative_search_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ctx-cwd-find.txt"), "find me").unwrap();

        let result = run_find(dir.path(), json!({"pattern":"ctx-cwd-find.txt"}))
            .await
            .unwrap();

        assert_eq!(result_text(&result), "ctx-cwd-find.txt");
    }

    #[tokio::test]
    async fn pre_aborted_find_returns_before_glob_or_filesystem_work() {
        let dir = tempfile::tempdir().unwrap();
        let (abort, signal) = AbortHandle::new();
        abort.abort();

        let result = execute_find(
            dir.path(),
            json!({"pattern":"*.ts", "path":"missing"}),
            signal,
        )
        .await;

        assert!(matches!(result, Err(ToolError::Aborted)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn is_independent_of_external_fd_binary_configuration() {
        use std::os::unix::fs::PermissionsExt;

        static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _guard = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let marker = dir.path().join("fd-was-run");
        let fake_fd = bin.join("fd");
        std::fs::write(
            &fake_fd,
            format!("#!/bin/sh\necho external > {}\nexit 99\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake_fd, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.path().join("inside.txt"), "").unwrap();
        let previous = std::env::var_os("PATH");
        // SAFETY: this package's tests serialize PATH mutations, and the internal
        // walker never launches another thread that consults the process PATH.
        unsafe { std::env::set_var("PATH", &bin) };

        let result = run_find(dir.path(), json!({"pattern":"*.txt"}))
            .await
            .unwrap();

        match previous {
            Some(value) => unsafe { std::env::set_var("PATH", value) },
            None => unsafe { std::env::remove_var("PATH") },
        }
        assert_eq!(result_text(&result), "inside.txt");
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn distinguishes_missing_search_roots_from_non_directories() {
        let dir = tempfile::tempdir().unwrap();
        let missing = run_find(dir.path(), json!({"pattern":"*.txt", "path":"missing"}))
            .await
            .unwrap_err();
        assert!(missing.to_string().contains("Path not found:"));

        std::fs::write(dir.path().join("file.txt"), "").unwrap();
        let file = run_find(dir.path(), json!({"pattern":"*.txt", "path":"file.txt"}))
            .await
            .unwrap_err();
        assert!(file.to_string().contains("Not a directory:"));
    }

    #[tokio::test]
    async fn parallel_walk_returns_sorted_results_and_respects_limit() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..240 {
            let sub = dir.path().join(format!("pkg-{:02}", index % 12));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join(format!("item_{index:03}.rs")), "").unwrap();
        }

        let all = run_find(dir.path(), json!({"pattern": "**/*.rs"}))
            .await
            .unwrap();
        let all_lines = result_text(&all).lines().collect::<Vec<_>>();
        assert_eq!(all_lines.len(), 240);
        let mut sorted = all_lines.clone();
        sorted.sort_unstable();
        assert_eq!(all_lines, sorted);
        assert!(all.details.is_none());

        let limited = run_find(dir.path(), json!({"pattern": "**/*.rs", "limit": 25}))
            .await
            .unwrap();
        let limited_lines = result_text(&limited)
            .lines()
            .filter(|line| line.ends_with(".rs"))
            .collect::<Vec<_>>();
        assert_eq!(limited_lines.len(), 25);
        assert_eq!(details(&limited)["resultLimitReached"], 25);
    }
}
