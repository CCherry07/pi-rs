use std::collections::BTreeMap;
use std::fs::{self, File};
use std::hint::black_box;
use std::io::Write;
use std::path::{Path, PathBuf};

use pi_bench::{
    BenchConfig, BenchResult, BenchmarkReport, fixture_hash, measure_with_setup, parameter_map,
};
use pi_coding::{Config, Pi};
use pi_plugin::PresentationMode;
use pi_session::{CreateSessionOptions, JsonlSessionRepo, SessionHeader};
use serde_json::json;
use tempfile::TempDir;

const SKILL_BODY_BYTES: usize = 2_048;

fn main() -> BenchResult {
    let config = BenchConfig::from_env(3, 15)?;
    let executor = tokio::runtime::Runtime::new()?;
    let mut report = BenchmarkReport::new("coding_startup");

    report.push(measure_with_setup(
        "create_session_empty_project",
        config,
        fixture_hash("coding-startup:v1:empty"),
        parameter_map(&[("skills", "false"), ("auth_entries", "0")]),
        || StartupFixture::create(false, 0, 0),
        |fixture| run_create_session(&executor, fixture, false),
        |fixture, session_path| verify_unsaved_session(fixture, session_path),
    )?);

    report.push(measure_with_setup(
        "create_session_with_auth_json",
        config,
        fixture_hash("coding-startup:v1:auth-12"),
        parameter_map(&[("skills", "false"), ("auth_entries", "12")]),
        || StartupFixture::create(false, 12, 0),
        |fixture| run_create_session(&executor, fixture, false),
        |fixture, session_path| verify_unsaved_session(fixture, session_path),
    )?);

    report.push(measure_with_setup(
        "create_session_with_400_skills",
        config,
        fixture_hash("coding-startup:v1:skills-400"),
        parameter_map(&[
            ("skills", "true"),
            ("skills_added", "400"),
            ("skill_body_bytes", &SKILL_BODY_BYTES.to_string()),
        ]),
        || StartupFixture::create(true, 0, 400),
        |fixture| run_create_session(&executor, fixture, true),
        |fixture, session_path| {
            verify_unsaved_session(fixture, session_path)?;
            Ok(())
        },
    )?);

    report.push(measure_with_setup(
        "create_session_1000_existing_sessions",
        config,
        fixture_hash("coding-startup:v1:existing-sessions-1000"),
        parameter_map(&[("skills", "false"), ("existing_sessions", "1000")]),
        || {
            let fixture = StartupFixture::create(false, 0, 0)?;
            let repo = JsonlSessionRepo::new(fixture.agent_dir.join("sessions"));
            let sample_target = repo.allocate_new(&fixture.cwd)?;
            let parent = sample_target
                .path
                .parent()
                .ok_or("allocated session path missing parent directory")?;
            fs::create_dir_all(parent)?;
            for index in 0..1_000 {
                let header = SessionHeader::new(format!("known-{index}"), &fixture.cwd);
                let mut file = File::create(parent.join(format!("session-{index:04}.jsonl")))?;
                serde_json::to_writer(&mut file, &header)?;
                file.write_all(b"\n")?;
            }
            Ok(fixture)
        },
        |fixture| {
            let repo = JsonlSessionRepo::new(fixture.agent_dir.join("sessions"));
            let target = repo.allocate_new(&fixture.cwd)?;
            let host = Pi::builder(fixture.config.clone())
                .presentation_mode(PresentationMode::Rpc)
                .build()?;
            let session =
                executor.block_on(host.sessions().create_session(CreateSessionOptions {
                    workspace: pi_core::WorkspaceSpec::from_cwd(&fixture.cwd),
                    path: target.path.clone(),
                    in_memory: false,
                    session_id: Some(target.id),
                    metadata: None,
                    generation_overlay: Default::default(),
                }))?;
            let path = session.path();
            black_box(&session);
            executor.block_on(host.sessions().shutdown())?;
            Ok(path)
        },
        |fixture, session_path| verify_unsaved_session(fixture, session_path),
    )?);

    report.finish()
}

fn run_create_session(
    executor: &tokio::runtime::Runtime,
    fixture: &StartupFixture,
    expect_skills: bool,
) -> BenchResult<PathBuf> {
    let host = Pi::builder(fixture.config.clone())
        .presentation_mode(PresentationMode::Rpc)
        .build()?;
    let repo = JsonlSessionRepo::new(fixture.agent_dir.join("sessions"));
    let target = repo.allocate_new(&fixture.cwd)?;
    let session = executor.block_on(host.sessions().create_session(CreateSessionOptions {
        workspace: pi_core::WorkspaceSpec::from_cwd(&fixture.cwd),
        path: target.path,
        in_memory: false,
        session_id: Some(target.id),
        metadata: None,
        generation_overlay: Default::default(),
    }))?;
    let live = session.current();
    if expect_skills {
        let skill_commands = live
            .catalog()
            .command_specs()
            .into_iter()
            .filter(|spec| spec.name.starts_with("skill:"))
            .count();
        if skill_commands < 400 {
            return Err(
                format!("expected at least 400 skill commands, got {skill_commands}").into(),
            );
        }
    }
    let path = session.path();
    black_box(&live);
    executor.block_on(host.sessions().shutdown())?;
    Ok(path)
}

fn verify_unsaved_session(_fixture: &StartupFixture, session_path: &Path) -> BenchResult {
    if session_path.exists() {
        return Err(format!(
            "new session should stay deferred before first message: {}",
            session_path.display()
        )
        .into());
    }
    Ok(())
}

struct StartupFixture {
    _directory: TempDir,
    cwd: PathBuf,
    agent_dir: PathBuf,
    config: Config,
}

impl StartupFixture {
    fn create(enable_skills: bool, auth_entries: usize, skill_count: usize) -> BenchResult<Self> {
        let directory = tempfile::tempdir()?;
        let cwd = directory.path().join("project");
        let agent_dir = directory.path().join("agent");
        fs::create_dir_all(&cwd)?;
        fs::create_dir_all(&agent_dir)?;
        fs::write(
            agent_dir.join("memory.json"),
            r#"{"version": 1, "enabled": false}"#,
        )?;

        if auth_entries > 0 {
            let mut entries = BTreeMap::new();
            for provider in [
                "anthropic",
                "google",
                "google-vertex",
                "xai",
                "mistral",
                "azure",
                "openrouter",
                "github-copilot",
                "amazon-bedrock",
                "openai-codex",
                "openai",
                "openai-compatible",
            ]
            .into_iter()
            .take(auth_entries)
            {
                entries.insert(
                    provider,
                    json!({
                        "type": "api_key",
                        "key": format!("bench-key-{provider}")
                    }),
                );
            }
            fs::write(
                agent_dir.join("auth.json"),
                serde_json::to_string(&entries)?,
            )?;
        }

        if skill_count > 0 {
            let skills_root = directory.path().join("skills-lib");
            populate_skills(&skills_root, skill_count)?;
            fs::write(
                agent_dir.join("settings.json"),
                serde_json::to_string(&json!({
                    "skills": [skills_root],
                }))?,
            )?;
        }

        let mut config = Config::new(cwd.clone(), agent_dir.clone());
        config.offline = true;
        config.discover_extensions = false;
        config.load_mcp_config = false;
        config.trust_override = Some(true);
        config.api_key = Some("bench-key".to_string());
        config.provider = "openai-compatible".to_string();
        config.requested_provider = Some("openai-compatible".to_string());
        config.model = Some("gpt-4o-mini".to_string());
        config.features.skills = enable_skills;

        Ok(Self {
            _directory: directory,
            cwd,
            agent_dir,
            config,
        })
    }
}

fn populate_skills(root: &Path, count: usize) -> BenchResult {
    let body_line = format!("- Guidance: {}\n", "x".repeat(80));
    let body = body_line.repeat(SKILL_BODY_BYTES / body_line.len() + 1);
    for index in 0..count {
        let dir = root
            .join(format!("cat-{:02}", index % 16))
            .join(format!("skill-{index:04}"));
        fs::create_dir_all(&dir)?;
        let content = format!(
            "---\nname: skill-{index:04}\ndescription: Benchmark skill {index} for startup discovery.\n---\n\n# Skill {index}\n\n{body}"
        );
        fs::write(dir.join("SKILL.md"), content)?;
    }
    Ok(())
}
