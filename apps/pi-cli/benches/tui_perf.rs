use std::fs::{self, File};
use std::hint::black_box;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pi_bench::{
    BenchConfig, BenchResult, BenchmarkReport, fixture_hash, measure, measure_with_setup,
    parameter_map,
};
use pi_cli::bench_support::{
    TranscriptBenchHarness, discover_session_choices_count, latest_context_usage_tokens,
};
use pi_core::{
    AssistantMessage, ContentBlock, Message, ModelId, ProviderId, StopReason, TextContent,
    ToolCallId, ToolResultMessage, Usage, UserMessage,
};
use pi_session::{
    AgentMessage, MAIN_LANE, SessionEntry, SessionHeader, SessionMutation, SessionRecord,
};
use tempfile::TempDir;

const TIMESTAMP_MS: i64 = 1_793_001_600_123;

fn main() -> BenchResult {
    let config = BenchConfig::from_env(3, 15)?;
    let mut report = BenchmarkReport::new("tui_perf");

    let session_fixture = SessionCatalogFixture::create(20, 200, 100, 512)?;
    report.push(measure(
        "tui_discover_sessions_20_project_200_other",
        config,
        fixture_hash("tui-discover-sessions:v1:20:200:100:512"),
        parameter_map(&[
            ("project_sessions", "20"),
            ("other_sessions", "200"),
            ("entries_per_project_session", "100"),
            ("payload_bytes", "512"),
        ]),
        || {
            let count = discover_session_choices_count(
                &session_fixture.current_session_path,
                &session_fixture.project_cwd,
            );
            if count != 20 {
                return Err(format!("expected 20 project sessions, discovered {count}"));
            }
            black_box(count);
            Ok(())
        },
    )?);

    for (label, pairs, light) in [
        ("tui_streaming_delta_dark_64_pairs", 64usize, false),
        ("tui_streaming_delta_dark_256_pairs", 256usize, false),
        ("tui_streaming_delta_light_256_pairs", 256usize, true),
    ] {
        let harness = std::cell::RefCell::new(TranscriptBenchHarness::new(pairs, light, 120, 40)?);
        let expected_len = pairs * 3 + 1;
        report.push(measure_with_setup(
            label,
            config,
            fixture_hash(format!("tui-streaming-delta:v1:{pairs}:{light}:120x40")),
            parameter_map(&[
                ("history_pairs", pairs.to_string()),
                ("transcript_items", expected_len.to_string()),
                (
                    "appearance",
                    if light { "light" } else { "dark" }.to_string(),
                ),
                ("viewport", "120x40".to_string()),
            ]),
            || harness.borrow_mut().reset_streaming_tail(),
            |_| harness.borrow_mut().step_streaming_delta(" token"),
            |_, item_count| {
                if *item_count != expected_len {
                    return Err(format!(
                        "expected {expected_len} transcript items, got {item_count}"
                    ));
                }
                Ok(())
            },
        )?);
    }

    let mut cached_harness = TranscriptBenchHarness::new(256, false, 120, 40)?;
    report.push(measure(
        "tui_draw_cached_frame_256_pairs",
        config,
        fixture_hash("tui-draw-cached-frame:v1:256:dark:120x40"),
        parameter_map(&[
            ("history_pairs", "256"),
            ("transcript_items", "769"),
            ("appearance", "dark"),
            ("viewport", "120x40"),
        ]),
        || {
            let cells = cached_harness.draw_cached_frame()?;
            if cells != 120 * 40 {
                return Err(format!("expected 4800 cells, drew {cells}"));
            }
            black_box(cells);
            Ok(())
        },
    )?);

    for count in [256usize, 1_024] {
        let messages = build_mixed_messages(count);
        report.push(measure(
            format!("tui_latest_context_usage_{count}_messages"),
            config,
            fixture_hash(format!("tui-context-usage:v1:{count}:4096")),
            parameter_map(&[
                ("messages", count.to_string()),
                ("tool_bytes", "4096".into()),
            ]),
            || {
                let tokens = latest_context_usage_tokens(&messages);
                if tokens == 0 {
                    return Err("expected non-zero context token estimate".to_string());
                }
                black_box(tokens);
                Ok(())
            },
        )?);
    }

    report.finish()
}

fn build_mixed_messages(count: usize) -> Vec<Message> {
    let tool_body = "line_of_output_for_context_estimation\n".repeat(108);
    (0..count)
        .map(|index| match index % 3 {
            0 => Message::User(UserMessage::text(
                format!("Prompt turn {index}: inspect session layout and streaming delta cost."),
                index as i64,
            )),
            1 => Message::assistant(AssistantMessage {
                duration_ms: None,
                thinking_level: None,
                content: vec![ContentBlock::Text(TextContent::new(
                    "Assistant response with tool invocation.",
                ))],
                api: "scripted".into(),
                provider: ProviderId::new("scripted"),
                model: ModelId::new("test"),
                provider_thinking_level: None,
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: Usage {
                    input: 1_200,
                    output: 320,
                    cache_read: 640,
                    cache_write: 0,
                    total_tokens: 2_160,
                    ..Usage::default()
                },
                stop_reason: StopReason::Stop,
                error_message: None,
                deferred: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp_ms: index as i64,
            }),
            _ => Message::ToolResult(Arc::new(ToolResultMessage {
                duration_ms: Some(12),
                tool_call_id: ToolCallId::new(format!("call-{index}")),
                tool_name: "read".to_string(),
                content: vec![ContentBlock::Text(TextContent::new(tool_body.clone()))],
                details: None,
                usage: None,
                added_tool_names: None,
                is_error: false,
                timestamp_ms: index as i64,
            })),
        })
        .collect()
}

struct SessionCatalogFixture {
    _directory: TempDir,
    project_cwd: PathBuf,
    current_session_path: PathBuf,
}

impl SessionCatalogFixture {
    fn create(
        project_sessions: usize,
        other_sessions: usize,
        entries_per_project_session: usize,
        payload_bytes: usize,
    ) -> BenchResult<Self> {
        let directory = tempfile::tempdir()?;
        let root = fs::canonicalize(directory.path())?;
        let project_cwd = root.join("active-project");
        let other_cwd = root.join("other-project");
        fs::create_dir_all(&project_cwd)?;
        fs::create_dir_all(&other_cwd)?;
        let project_cwd = fs::canonicalize(&project_cwd)?;
        let other_cwd = fs::canonicalize(&other_cwd)?;

        let sessions_root = root.join("sessions");
        let current_dir = sessions_root.join("--active-project--");
        let other_dir = sessions_root.join("--other-project--");
        fs::create_dir_all(&current_dir)?;
        fs::create_dir_all(&other_dir)?;

        let mut current_session_path = PathBuf::new();
        let encoded_project_body =
            encode_session_entries(entries_per_project_session, payload_bytes)?;
        for index in 0..project_sessions {
            let path = current_dir.join(format!("session-active-{index:04}.jsonl"));
            write_session_file(
                &path,
                &format!("active-{index:04}"),
                &project_cwd,
                &encoded_project_body,
            )?;
            if index == 0 {
                current_session_path = path;
            }
        }

        let encoded_other_body = encode_session_entries(2, 64)?;
        for index in 0..other_sessions {
            let path = other_dir.join(format!("session-other-{index:04}.jsonl"));
            write_session_file(
                &path,
                &format!("other-{index:04}"),
                &other_cwd,
                &encoded_other_body,
            )?;
        }

        Ok(Self {
            _directory: directory,
            project_cwd,
            current_session_path,
        })
    }
}

fn encode_session_entries(entries: usize, payload_bytes: usize) -> BenchResult<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut parent_id = None;
    let payload = "x".repeat(payload_bytes);
    for index in 0..entries {
        let id = format!("entry-{index:04}");
        let message = if index % 2 == 0 {
            Message::User(UserMessage::text(
                format!("user turn {index}: {payload}"),
                TIMESTAMP_MS + index as i64,
            ))
        } else {
            Message::assistant(AssistantMessage {
                duration_ms: None,
                thinking_level: None,
                content: vec![ContentBlock::Text(TextContent::new(format!(
                    "assistant turn {index}: {payload}"
                )))],
                api: "scripted".into(),
                provider: ProviderId::new("scripted"),
                model: ModelId::new("test"),
                provider_thinking_level: None,
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error_message: None,
                deferred: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp_ms: TIMESTAMP_MS + index as i64,
            })
        };
        let mutation = SessionMutation::Entry {
            lane: Some(MAIN_LANE.to_string()),
            record: Arc::new(SessionRecord {
                id: id.clone(),
                seq: index as u64 + 1,
                parent_id,
                timestamp_ms: TIMESTAMP_MS + index as i64,
                entry: Arc::new(SessionEntry::message(AgentMessage::from_message(message)?)),
                raw: None,
            }),
        };
        serde_json::to_writer(&mut bytes, &mutation)?;
        bytes.push(b'\n');
        parent_id = Some(id);
    }
    Ok(bytes)
}

fn write_session_file(path: &Path, id: &str, cwd: &Path, body: &[u8]) -> BenchResult {
    let mut file = File::create(path)?;
    use pi_coding::SessionHeaderWorkspaceExt;
    let mut header = SessionHeader::new(id).with_cwd(cwd)?;
    header.created_at = TIMESTAMP_MS;
    serde_json::to_writer(&mut file, &header)?;
    file.write_all(b"\n")?;
    file.write_all(body)?;
    Ok(())
}
