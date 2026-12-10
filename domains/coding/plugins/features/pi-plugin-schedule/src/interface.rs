use std::sync::Arc;

use async_trait::async_trait;
use pi_core::{ToolCallId, ToolExecutionMode, ToolResult, ToolSpec};
use pi_plugin::{
    Command, CommandContext, CommandError, CommandOutcome, CommandSpec, IsolatedSessionOptions,
    NoticeLevel, SessionExecutionOrigin, Tool, ToolContext, ToolError, ToolUpdateSink,
};
use pi_workspace::CodingContextExt;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

use crate::{
    Error, FollowUpLimits, Result, ScheduleOptions, now_ms, schedule::Schedule, store::Job,
};

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    #[default]
    Global,
    Project,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Create {
        name: String,
        prompt: String,
        /// 'in 30m', 'every 2h', RFC3339 timestamp, or five-field cron.
        schedule: String,
        /// IANA timezone for cron expressions; defaults to UTC.
        #[serde(default = "utc")]
        timezone: String,
        #[serde(default = "default_timeout")]
        timeout_seconds: u64,
        #[serde(default)]
        max_runs: Option<u64>,
        #[serde(default)]
        paused: bool,
        #[serde(default = "yes")]
        notify: bool,
    },
    FollowUp {
        name: String,
        prompt: String,
        /// One-shot delay ('in 60s', 'in 5m', 'in 1h') or future RFC3339 timestamp.
        schedule: String,
        #[serde(default = "default_timeout")]
        timeout_seconds: u64,
        #[serde(default)]
        notify: bool,
    },
    List {},
    Pause {
        job_id: String,
    },
    Resume {
        job_id: String,
    },
    Remove {
        job_id: String,
    },
    RunNow {
        job_id: String,
    },
    History {
        #[serde(default)]
        job_id: Option<String>,
    },
}

#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    scope: Scope,
    #[serde(flatten)]
    action: Action,
}

fn utc() -> String {
    "UTC".into()
}
fn default_timeout() -> u64 {
    600
}
fn yes() -> bool {
    true
}

fn validate_name_and_prompt(name: &str, prompt: &str) -> Result<()> {
    if name.trim().is_empty()
        || name.len() > 200
        || prompt.trim().is_empty()
        || prompt.len() > 64 * 1024
    {
        return Err(Error::Invalid(
            "name must be 1–200 bytes and prompt 1–65536 bytes".into(),
        ));
    }
    Ok(())
}

fn parse_follow_up_schedule(schedule: &str, limits: FollowUpLimits, now: i64) -> Result<Schedule> {
    let parsed = Schedule::parse(schedule, "UTC", now)?;
    let Schedule::Once { at } = parsed else {
        return Err(Error::Invalid(
            "follow_up only accepts one-shot schedules ('in Ns/Nm/Nh/Nd' or a future RFC3339 timestamp); recurring 'every' and cron schedules require user creation"
                .into(),
        ));
    };
    let min_delay_ms = i64::try_from(limits.min_delay_seconds)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000);
    if at.saturating_sub(now) < min_delay_ms {
        return Err(Error::Invalid(format!(
            "follow_up schedule must be at least {}s in the future",
            limits.min_delay_seconds
        )));
    }
    Ok(parsed)
}

impl Request {
    fn parse(value: Value) -> Result<Self> {
        Self::parse_with_limits(value, FollowUpLimits::default(), now_ms())
    }

    fn parse_with_limits(value: Value, limits: FollowUpLimits, now: i64) -> Result<Self> {
        let request: Self = serde_json::from_value(value)?;
        match &request.action {
            Action::Create {
                name,
                prompt,
                schedule,
                timezone,
                timeout_seconds,
                max_runs,
                ..
            } => {
                validate_name_and_prompt(name, prompt)?;
                if !(1..=86_400).contains(timeout_seconds) || *max_runs == Some(0) {
                    return Err(Error::Invalid(
                        "timeout_seconds must be 1–86400; max_runs must be positive".into(),
                    ));
                }
                Schedule::parse(schedule, timezone, now)?;
            }
            Action::FollowUp {
                name,
                prompt,
                schedule,
                timeout_seconds,
                ..
            } => {
                validate_name_and_prompt(name, prompt)?;
                if !(1..=86_400).contains(timeout_seconds) {
                    return Err(Error::Invalid("timeout_seconds must be 1–86400".into()));
                }
                parse_follow_up_schedule(schedule, limits, now)?;
            }
            _ => {}
        }
        Ok(request)
    }
}

pub(crate) struct ScheduleTool {
    options: ScheduleOptions,
}
pub(crate) struct ScheduleCommand {
    options: ScheduleOptions,
}

impl ScheduleTool {
    pub fn new(options: ScheduleOptions) -> Self {
        Self { options }
    }
}

impl ScheduleCommand {
    pub fn new(options: ScheduleOptions) -> Self {
        Self { options }
    }
}

fn tool_parameters() -> Arc<RawValue> {
    pi_core::json::parse_raw_value(
        &serde_json::to_vec(&json!({
        "type": "object",
        "oneOf": [
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["action", "name", "prompt", "schedule"],
                "properties": {
                    "action": {"type": "string", "enum": ["create"]},
                    "scope": {"type": "string", "enum": ["global", "project"]},
                    "name": {"type": "string"},
                    "prompt": {"type": "string"},
                    "schedule": {"type": "string", "description": "in 30m, every 2h, RFC3339, or five-field cron"},
                    "timezone": {"type": "string", "description": "IANA timezone; default UTC"},
                    "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 86400},
                    "max_runs": {"type": "integer", "minimum": 1},
                    "paused": {"type": "boolean"},
                    "notify": {"type": "boolean"}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {"type": "string", "enum": ["list"]},
                    "scope": {"type": "string", "enum": ["global", "project"]}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["action", "job_id"],
                "properties": {
                    "action": {"type": "string", "enum": ["pause", "resume", "remove", "run_now"]},
                    "scope": {"type": "string", "enum": ["global", "project"]},
                    "job_id": {"type": "string", "minLength": 1}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {"type": "string", "enum": ["history"]},
                    "scope": {"type": "string", "enum": ["global", "project"]},
                    "job_id": {"type": "string", "minLength": 1}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["action", "name", "prompt", "schedule"],
                "properties": {
                    "action": {"type": "string", "enum": ["follow_up"]},
                    "scope": {"type": "string", "enum": ["global", "project"]},
                    "name": {"type": "string"},
                    "prompt": {"type": "string"},
                    "schedule": {"type": "string", "description": "One-shot delay (e.g. in 60s, in 5m, in 1h) or future RFC3339 timestamp"},
                    "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 86400},
                    "notify": {"type": "boolean"}
                }
            }
        ]
        }))
        .expect("schedule tool parameters serialize as JSON"),
    )
    .expect("schedule tool parameters are valid JSON")
}

#[async_trait]
impl Tool for ScheduleTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            output_schema: None,
            constrained_sampling: None,
            name: "schedule".into(), label: "Scheduled tasks".into(),
            description: "Manage persistent scheduled prompts. Jobs run in fresh isolated sessions while a primary Pi session with the same workspace roots and execution directory is open and idle, or through the background daemon. Actions: create, follow_up, list, pause, resume, remove, run_now, history. Use follow_up for bounded one-shot delayed re-checks in background runs. run_now queues an asynchronous run. Scope defaults to global; project requires trust. Creating a job snapshots the current workspace, model, thinking and active tools.".into(),
            parameters: tool_parameters(),
            execution_mode: ToolExecutionMode::Sequential,
            prompt_snippet: Some("Schedule future or recurring work with the schedule tool.".into()),
            prompt_guidelines: vec!["Use self-contained prompts: scheduled sessions have no parent conversation history. Omit job_id when creating a task; job_id is only used to address an existing task. Specify an IANA timezone for wall-clock cron times. Pi must remain running in the job's working directory. Missed triggers coalesce; interrupted attempts are not automatically replayed.".into()],
        }
    }

    fn validate_arguments(&self, input: &Arc<RawValue>) -> std::result::Result<(), ToolError> {
        let input = serde_json::from_str(input.get())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        Request::parse_with_limits(input, self.options.follow_up_limits, now_ms())
            .map(|_| ())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))
    }

    async fn execute(
        &self,
        context: ToolContext,
        _: ToolCallId,
        input: Arc<RawValue>,
        _: ToolUpdateSink,
    ) -> std::result::Result<ToolResult, ToolError> {
        context.signal().check().map_err(|_| ToolError::Aborted)?;
        let origin = context.session.execution_origin()?;
        let input = serde_json::from_str(input.get())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let now = now_ms();
        let request = Request::parse_with_limits(input, self.options.follow_up_limits, now)
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let next_chain_depth = if matches!(request.action, Action::FollowUp { .. }) {
            let current_depth = context
                .env()
                .metadata::<u32>(crate::FOLLOW_UP_DEPTH_METADATA_KEY)
                .map_err(|error| {
                    ToolError::Execution(format!(
                        "invalid {} environment metadata: {error}",
                        crate::FOLLOW_UP_DEPTH_METADATA_KEY
                    ))
                })?
                .unwrap_or(0);
            let max_depth = self.options.follow_up_limits.max_chain_depth;
            if current_depth >= max_depth {
                return Err(ToolError::Execution(format!(
                    "follow_up chain depth limit reached ({current_depth}/{max_depth}); escalate to the user or wait for human input instead of scheduling another follow_up"
                )));
            }
            current_depth.saturating_add(1)
        } else {
            ensure_primary(origin).map_err(|error| ToolError::Execution(error.to_string()))?;
            0
        };
        let selections = if matches!(
            request.action,
            Action::Create { .. } | Action::FollowUp { .. }
        ) {
            IsolatedSessionOptions {
                model: context.models.selection()?,
                thinking_level: context.models.thinking_level()?,
                active_tools: Some(context.session.active_tools()?),
                ..IsolatedSessionOptions::default()
            }
        } else {
            IsolatedSessionOptions::default()
        };
        let workspace = context
            .require_workspace()
            .map_err(|error| ToolError::Execution(error.to_string()))?
            .spec()
            .clone();
        let result = manage(
            self.options.clone(),
            request,
            selections,
            workspace,
            next_chain_depth,
            now,
        )
        .await
        .map_err(|error| ToolError::Execution(error.to_string()))?;
        let mut output =
            ToolResult::text(serde_json::to_string_pretty(&result).unwrap_or_default());
        output.details = Some(
            pi_core::json::parse_raw_value(
                &serde_json::to_vec(&result).expect("schedule result serializes as JSON"),
            )
            .expect("schedule result is valid JSON"),
        );
        Ok(output)
    }
}

const HELP: &str = "Scheduled tasks run while Pi is open in this working directory.\n\
  /schedule list [global|project]\n\
  /schedule history [job-id] [global|project]\n\
  /schedule pause|resume|remove|run_now <job-id> [global|project]\n\
  /schedule create {\"name\":\"CI\",\"schedule\":\"every 5m\",\"prompt\":\"Check CI status\"}\n\
Create accepts timezone (default UTC), scope (global/project), timeout_seconds, max_runs, paused, notify.\n\
Schedules: in 30m, every 2h, RFC3339, or five-field cron. Results: /schedule history.";

#[async_trait]
impl Command for ScheduleCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "schedule".into(),
            description: "Manage persistent scheduled tasks".into(),
            argument_hint: Some("[list|create|pause|resume|remove|run_now|history|help]".into()),
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> std::result::Result<CommandOutcome, CommandError> {
        context
            .signal()
            .check()
            .map_err(|_| CommandError::Aborted)?;
        ensure_primary(context.session.execution_origin()?)
            .map_err(|error| CommandError::Execution(error.to_string()))?;
        if arguments.trim() == "help" {
            context.ui.notify(NoticeLevel::Info, HELP)?;
            return Ok(CommandOutcome::Handled);
        }
        let request = parse_command(&arguments)
            .map_err(|error| CommandError::InvalidArguments(error.to_string()))?;
        let selections = if matches!(request.action, Action::Create { .. }) {
            IsolatedSessionOptions {
                model: context.models.selection()?,
                thinking_level: context.models.thinking_level()?,
                active_tools: Some(context.session.active_tools()?),
                ..IsolatedSessionOptions::default()
            }
        } else {
            IsolatedSessionOptions::default()
        };
        let workspace = context
            .require_workspace()
            .map_err(|error| CommandError::Execution(error.to_string()))?
            .spec()
            .clone();
        let result = manage(
            self.options.clone(),
            request,
            selections,
            workspace,
            0,
            now_ms(),
        )
        .await
        .map_err(|error| CommandError::Execution(error.to_string()))?;
        context.ui.notify(
            NoticeLevel::Info,
            serde_json::to_string_pretty(&result).unwrap_or_default(),
        )?;
        Ok(CommandOutcome::Handled)
    }
}

fn ensure_primary(origin: SessionExecutionOrigin) -> Result<()> {
    if origin != SessionExecutionOrigin::User {
        return Err(Error::Invalid(
            "isolated sessions cannot manage schedules".into(),
        ));
    }
    Ok(())
}

fn parse_command(arguments: &str) -> Result<Request> {
    let arguments = arguments.trim();
    if let Some(json) = arguments.strip_prefix("create ") {
        let mut value: Value = serde_json::from_str(json)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| Error::Invalid("create expects a JSON object".into()))?;
        object.insert("action".into(), json!("create"));
        return Request::parse(value);
    }
    let mut words: Vec<&str> = arguments.split_whitespace().collect();
    let scope = if words.last() == Some(&"project") {
        words.pop();
        "project"
    } else {
        if words.last() == Some(&"global") {
            words.pop();
        }
        "global"
    };
    let action = words.first().copied().unwrap_or("list");
    let value = match (action, words.get(1), words.len()) {
        ("list", None, _) => json!({"action": "list", "scope": scope}),
        ("history", id, 1..=2) => json!({"action": "history", "job_id": id, "scope": scope}),
        ("pause" | "resume" | "remove" | "run_now", Some(id), 2) => {
            json!({"action": action, "job_id": id, "scope": scope})
        }
        _ => return Err(Error::Invalid(HELP.into())),
    };
    Request::parse(value)
}

async fn manage(
    options: ScheduleOptions,
    request: Request,
    selections: IsolatedSessionOptions,
    workspace: pi_workspace::WorkspaceSpec,
    next_chain_depth: u32,
    now: i64,
) -> Result<Value> {
    tokio::task::spawn_blocking(move || {
        let store = options.store(request.scope)?;
        match request.action {
            Action::Create {
                name,
                prompt,
                schedule,
                timezone,
                timeout_seconds,
                max_runs,
                paused,
                notify,
            } => {
                let schedule = Schedule::parse(&schedule, &timezone, now)?;
                let next_run_at = Some(schedule.next(now)?);
                let job = Job {
                    id: uuid::Uuid::now_v7().to_string(),
                    name,
                    cwd: options.cwd,
                    workspace: Some(workspace),
                    prompt,
                    schedule,
                    options: selections,
                    enabled: !paused,
                    next_run_at,
                    manual_requested: false,
                    timeout_seconds,
                    max_runs,
                    runs: 0,
                    notify,
                    chain_depth: 0,
                };
                Ok(serde_json::to_value(store.create(job)?)?)
            }
            Action::FollowUp {
                name,
                prompt,
                schedule,
                timeout_seconds,
                notify,
            } => {
                let schedule = parse_follow_up_schedule(&schedule, options.follow_up_limits, now)?;
                let next_run_at = Some(schedule.next(now)?);
                let job = Job {
                    id: uuid::Uuid::now_v7().to_string(),
                    name,
                    cwd: options.cwd,
                    workspace: Some(workspace),
                    prompt,
                    schedule,
                    options: selections,
                    enabled: true,
                    next_run_at,
                    manual_requested: false,
                    timeout_seconds,
                    max_runs: Some(1),
                    runs: 0,
                    notify,
                    chain_depth: next_chain_depth,
                };
                Ok(serde_json::to_value(store.create(job)?)?)
            }
            Action::List {} => Ok(serde_json::to_value(store.list(&options.cwd)?)?),
            Action::History { job_id } => Ok(serde_json::to_value(
                store.history(&options.cwd, job_id.as_deref())?,
            )?),
            Action::Pause { job_id } => Ok(serde_json::to_value(store.change(
                &options.cwd,
                &job_id,
                "pause",
                now,
            )?)?),
            Action::Resume { job_id } => Ok(serde_json::to_value(store.change(
                &options.cwd,
                &job_id,
                "resume",
                now,
            )?)?),
            Action::Remove { job_id } => Ok(serde_json::to_value(store.change(
                &options.cwd,
                &job_id,
                "remove",
                now,
            )?)?),
            Action::RunNow { job_id } => Ok(serde_json::to_value(store.change(
                &options.cwd,
                &job_id,
                "run_now",
                now,
            )?)?),
        }
    })
    .await
    .map_err(|error| Error::Invalid(format!("schedule storage worker failed: {error}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn command_and_tool_share_validation() {
        assert!(parse_command(r#"create {"name":"检查","schedule":"every 5m","prompt":"检查服务","scope":"project"}"#).is_ok());
        assert!(parse_command("list project").is_ok());
        assert!(parse_command("pause abc project").is_ok());
        assert!(parse_command("history").is_ok());
        assert!(parse_command("pause").is_err());
        assert!(Request::parse(json!({"action":"create","name":"x","prompt":"x","schedule":"in 1m","timeout_seconds":0})).is_err());
        assert!(Request::parse(json!({"action":"list","unrecognized":true})).is_err());
    }

    #[test]
    fn tool_schema_scopes_job_id_to_actions_that_address_existing_jobs() {
        let parameters = tool_parameters();
        let parameters: Value = serde_json::from_str(parameters.get()).unwrap();
        let variants = parameters["oneOf"].as_array().unwrap();
        let create = &variants[0];
        let existing_job = &variants[2];

        assert_eq!(create["properties"]["action"]["enum"], json!(["create"]));
        assert!(create["properties"].get("job_id").is_none());
        assert_eq!(
            existing_job["properties"]["action"]["enum"],
            json!(["pause", "resume", "remove", "run_now"])
        );
        assert_eq!(existing_job["required"], json!(["action", "job_id"]));
        let follow_up = &variants[4];
        assert_eq!(
            follow_up["properties"]["action"]["enum"],
            json!(["follow_up"])
        );
        assert!(follow_up["properties"].get("job_id").is_none());
        assert!(
            Request::parse(json!({
                "action": "create",
                "job_id": "",
                "name": "hello 提醒",
                "prompt": "只向用户发送：hello",
                "schedule": "in 10s"
            }))
            .is_err()
        );
        assert!(
            Request::parse(json!({
                "action": "follow_up",
                "name": "recheck",
                "prompt": "check pod",
                "schedule": "in 30s"
            }))
            .is_ok()
        );
        assert!(
            Request::parse(json!({
                "action": "follow_up",
                "name": "recheck",
                "prompt": "check pod",
                "schedule": "in 29s"
            }))
            .is_err()
        );
    }
}
