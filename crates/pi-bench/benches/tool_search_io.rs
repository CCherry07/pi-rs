use std::fs;
use std::hint::black_box;
use std::path::Path;
use std::sync::Arc;

use pi_bench::{BenchConfig, BenchResult, BenchmarkReport, fixture_hash, measure, parameter_map};
use pi_core::{AbortHandle, ContentBlock, ToolCallId, ToolResult};
use pi_plugin::{Tool, ToolContext, ToolUpdateSink};
use pi_plugin_find::FindTool;
use pi_plugin_grep::GrepTool;
use serde_json::{Value, json};
use tempfile::TempDir;

const TRACKED_FILES: usize = 1_000;
const IGNORED_FILES_PER_DIR: usize = 50;
const LINES_PER_FILE: usize = 64;

fn main() -> BenchResult {
    let config = BenchConfig::from_env(3, 15)?;
    let executor = tokio::runtime::Runtime::new()?;
    let mut report = BenchmarkReport::new("tool_search_io");
    let (_, signal) = AbortHandle::new();

    let fixture = SearchRepoFixture::create()?;
    let parameters = parameter_map(&[
        ("tracked_files", TRACKED_FILES.to_string()),
        ("ignored_files", (IGNORED_FILES_PER_DIR * 2).to_string()),
        ("lines_per_file", LINES_PER_FILE.to_string()),
    ]);

    let grep = GrepTool;
    let find = FindTool;

    report.push(measure(
        "grep_literal_miss_1000_files",
        config,
        fixture_hash("tool-search-io:v1:grep-literal-miss:1000"),
        parameters.clone(),
        || {
            let result = execute_tool(
                &executor,
                &grep,
                fixture.root(),
                &signal,
                json!({
                    "pattern": "PI_BENCH_ABSENT_NEEDLE",
                    "literal": true,
                }),
            )?;
            let text = result_text(&result)?;
            if !text.contains("No matches found") {
                return Err(format!("expected miss, got: {text}"));
            }
            black_box(result);
            Ok(())
        },
    )?);

    report.push(measure(
        "grep_regex_matches_1000_files",
        config,
        fixture_hash("tool-search-io:v1:grep-regex-matches:1000"),
        parameters.clone(),
        || {
            let result = execute_tool(
                &executor,
                &grep,
                fixture.root(),
                &signal,
                json!({
                    "pattern": "PI_BENCH_TARGET_[A-Z]+",
                }),
            )?;
            let text = result_text(&result)?;
            if text.contains("No matches found") || text.is_empty() {
                return Err("expected regex matches across tracked files".to_string());
            }
            if text.contains("target/") || text.contains("node_modules/") {
                return Err("grep leaked gitignored files".to_string());
            }
            let match_lines = text
                .lines()
                .filter(|line| line.contains("PI_BENCH_TARGET_NEEDLE"))
                .count();
            if match_lines != 12 {
                return Err(format!("expected 12 match lines, got {match_lines}"));
            }
            black_box(result);
            Ok(())
        },
    )?);

    report.push(measure(
        "find_glob_rs_1000_files",
        config,
        fixture_hash("tool-search-io:v1:find-glob-rs:1000"),
        parameters.clone(),
        || {
            let result = execute_tool(
                &executor,
                &find,
                fixture.root(),
                &signal,
                json!({
                    "pattern": "**/*.rs",
                }),
            )?;
            let text = result_text(&result)?;
            let count = text.lines().filter(|line| line.ends_with(".rs")).count();
            if count != 500 {
                return Err(format!("expected 500 .rs files, got {count}"));
            }
            black_box(result);
            Ok(())
        },
    )?);

    report.push(measure(
        "find_glob_miss_1000_files",
        config,
        fixture_hash("tool-search-io:v1:find-glob-miss:1000"),
        parameters,
        || {
            let result = execute_tool(
                &executor,
                &find,
                fixture.root(),
                &signal,
                json!({
                    "pattern": "**/*.nonexistent",
                }),
            )?;
            let text = result_text(&result)?;
            if !text.contains("No files found") {
                return Err(format!("expected no files found, got: {text}"));
            }
            black_box(result);
            Ok(())
        },
    )?);

    report.finish()
}

fn execute_tool(
    executor: &tokio::runtime::Runtime,
    tool: &impl Tool,
    root: &Path,
    signal: &pi_core::AbortSignal,
    input: Value,
) -> Result<ToolResult, String> {
    let raw = Arc::from(serde_json::value::to_raw_value(&input).map_err(|e| e.to_string())?);
    let (updates, _) = ToolUpdateSink::channel();
    executor
        .block_on(tool.execute(
            ToolContext::standalone(root.to_path_buf(), signal.clone()),
            ToolCallId::new("bench-call"),
            raw,
            updates,
        ))
        .map_err(|error| error.to_string())
}

fn result_text(result: &ToolResult) -> Result<&str, String> {
    match result.content.first() {
        Some(ContentBlock::Text(text)) => Ok(&text.text),
        other => Err(format!("unexpected tool result content: {other:?}")),
    }
}

struct SearchRepoFixture {
    directory: TempDir,
}

impl SearchRepoFixture {
    fn create() -> BenchResult<Self> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::create_dir_all(root.join(".git"))?;
        fs::write(root.join(".gitignore"), "target/\nnode_modules/\n")?;

        let filler_line = format!(
            "pub fn helper_symbol_value() -> &'static str {{ \"{}\" }}\n",
            "alpha_beta_gamma_".repeat(2)
        );
        let base_body = filler_line.repeat(LINES_PER_FILE);

        for index in 0..TRACKED_FILES {
            let pkg = index % 20;
            let sub = (index / 20) % 5;
            let ext = if index % 2 == 0 { "rs" } else { "ts" };
            let dir = root
                .join(format!("pkg-{pkg:02}"))
                .join(format!("sub-{sub}"));
            fs::create_dir_all(&dir)?;
            let mut body = base_body.clone();
            if index < 12 * 80 && index % 80 == 0 {
                body.push_str("pub const NEEDLE: &str = \"PI_BENCH_TARGET_NEEDLE\";\n");
            }
            fs::write(dir.join(format!("file_{index:04}.{ext}")), body)?;
        }

        for noise_dir in ["target", "node_modules"] {
            let dir = root.join(noise_dir).join("nested");
            fs::create_dir_all(&dir)?;
            for index in 0..IGNORED_FILES_PER_DIR {
                let mut body = base_body.clone();
                body.push_str("const IGNORED: &str = \"PI_BENCH_TARGET_NEEDLE\";\n");
                fs::write(dir.join(format!("ignored_{index:03}.rs")), body)?;
            }
        }

        Ok(Self { directory })
    }

    fn root(&self) -> &Path {
        self.directory.path()
    }
}
