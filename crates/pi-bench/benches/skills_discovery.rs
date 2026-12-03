use std::fs;
use std::hint::black_box;
use std::path::Path;
use std::sync::Arc;

use pi_bench::{BenchConfig, BenchResult, BenchmarkReport, fixture_hash, measure, parameter_map};
use pi_core::{AbortHandle, ModelId, ProviderId, RunId};
use pi_plugin::{BeforeAgentStartEvent, Plugin, PluginDriver};
use pi_plugin_skills::{SkillCatalog, SkillLoaderOptions, SkillsPlugin};
use tempfile::TempDir;

const SKILL_BODY_BYTES: usize = 3_072;

fn main() -> BenchResult {
    let config = BenchConfig::from_env(3, 15)?;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut report = BenchmarkReport::new("skills_discovery");
    let (_, signal) = AbortHandle::new();
    let run_id = RunId::new("bench-skills");

    for count in [64usize, 400] {
        let fixture = SkillsFixture::create(count)?;
        let parameters = parameter_map(&[
            ("skills", count.to_string()),
            ("body_bytes", SKILL_BODY_BYTES.to_string()),
            ("categories", "16".to_string()),
        ]);

        report.push(measure(
            format!("discover_skills_{count}"),
            config,
            fixture_hash(format!(
                "skills-discovery:v1:discover:{count}:{SKILL_BODY_BYTES}"
            )),
            parameters.clone(),
            || {
                let catalog = SkillCatalog::load(&fixture.options);
                if catalog.skills().len() != count {
                    return Err(format!(
                        "expected {count} skills, discovered {}",
                        catalog.skills().len()
                    ));
                }
                black_box(catalog);
                Ok(())
            },
        )?);

        let plugin: Arc<dyn Plugin> = Arc::new(SkillsPlugin::load(fixture.options.clone()));
        let driver = PluginDriver::new(vec![plugin])?;
        report.push(measure(
            format!("before_agent_start_{count}_skills"),
            config,
            fixture_hash(format!(
                "skills-discovery:v1:prompt:{count}:{SKILL_BODY_BYTES}"
            )),
            parameters,
            || {
                let event = BeforeAgentStartEvent {
                    system_prompt: "Base prompt".to_string(),
                    prompt_state: None,
                    input_messages: Vec::new(),
                    active_tools: vec!["read".to_string()],
                    provider_id: ProviderId::new("scripted"),
                    model_id: ModelId::new("test"),
                };
                let patch = executor
                    .block_on(driver.before_agent_start(
                        &run_id,
                        &fixture.options.cwd,
                        &signal,
                        event,
                    ))
                    .map_err(|error| error.to_string())?;
                let prompt = patch.system_prompt.as_deref().ok_or_else(|| {
                    "skills plugin did not contribute a system prompt".to_string()
                })?;
                if prompt.is_empty() {
                    return Err("skills system prompt was unexpectedly empty".to_string());
                }
                black_box(patch);
                Ok(())
            },
        )?);
    }

    report.finish()
}

struct SkillsFixture {
    _directory: TempDir,
    options: SkillLoaderOptions,
}

impl SkillsFixture {
    fn create(count: usize) -> BenchResult<Self> {
        let directory = tempfile::tempdir()?;
        let cwd = directory.path().join("workspace");
        let agent_dir = directory.path().join("agent");
        let skills_root = directory.path().join("skills-lib");
        fs::create_dir_all(&cwd)?;
        fs::create_dir_all(&agent_dir)?;
        fs::create_dir_all(&skills_root)?;

        populate_skills(&skills_root, count)?;

        let mut options = SkillLoaderOptions::new(cwd, agent_dir);
        options.additional_paths = vec![skills_root];
        options.include_defaults = false;
        options.enable_commands = true;
        options.project_trusted = true;

        Ok(Self {
            _directory: directory,
            options,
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
            "---\nname: skill-{index:04}\ndescription: Benchmark skill {index} for catalog loading and prompt assembly.\n---\n\n# Skill {index}\n\n{body}"
        );
        fs::write(dir.join("SKILL.md"), content)?;
    }
    Ok(())
}
