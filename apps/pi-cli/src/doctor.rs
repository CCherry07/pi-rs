use std::fs;
use std::path::Path;

use pi_coding::plugins::PluginLibrary;
use pi_coding::{
    AuthCheckOptions, AuthCheckStatus, ProjectTrustEvaluation, ProjectTrustService, check_auth,
};
use pi_plugin::native::{BUILD_FINGERPRINT, NATIVE_PLUGIN_ABI_VERSION};
use pi_plugin_manager::HOST_TARGET;
use pi_plugin_manager::loader::{NativePluginLoader, NativePluginLoaderOptions};
use pi_session::{JsonlSessionRepo, SessionStore};
use pi_settings::{SettingsContext, SettingsManager};
use serde::Serialize;

use crate::config::{self, Cli};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckLevel {
    Ok,
    Warn,
    Error,
}

impl CheckLevel {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DoctorCheck {
    pub(crate) name: &'static str,
    pub(crate) status: CheckLevel,
    pub(crate) summary: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) details: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DoctorErrorSpanSummary {
    pub(crate) ts_ms: u64,
    pub(crate) pid: u32,
    pub(crate) span: String,
    pub(crate) attributes: serde_json::Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DoctorReport {
    pub(crate) version: &'static str,
    pub(crate) target: &'static str,
    pub(crate) native_abi_version: u32,
    pub(crate) build_fingerprint: &'static str,
    pub(crate) healthy: bool,
    pub(crate) checks: Vec<DoctorCheck>,
    pub(crate) recent_error_spans: Vec<DoctorErrorSpanSummary>,
}

pub(crate) async fn run(cli: &Cli, json_output: bool) -> Result<i32, String> {
    let report = collect_report(cli).await?;
    if json_output {
        let rendered = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        println!("{rendered}");
    } else {
        print_human_report(&report);
    }
    Ok(if report.healthy { 0 } else { 1 })
}

pub(crate) async fn collect_report(cli: &Cli) -> Result<DoctorReport, String> {
    let config = config::resolve_app_config(cli)?;
    let settings = SettingsManager::new(&config.agent_dir);
    let default_trust = settings
        .load(&SettingsContext::new(&config.cwd, false))
        .default_project_trust();
    let (trust_service, _rx) = ProjectTrustService::new(
        &config.agent_dir,
        config.trust_override,
        false,
        default_trust,
    )
    .map_err(|error| error.to_string())?;
    let project_trusted = matches!(
        trust_service
            .evaluate(&config.cwd)
            .map_err(|error| error.to_string())?,
        ProjectTrustEvaluation::Known(true)
    );

    let mut checks = Vec::with_capacity(5);
    checks.push(DoctorCheck {
        name: "host",
        status: CheckLevel::Ok,
        summary: format!(
            "pi-rs {} ({}, native ABI {}, fingerprint {})",
            env!("CARGO_PKG_VERSION"),
            HOST_TARGET,
            NATIVE_PLUGIN_ABI_VERSION,
            BUILD_FINGERPRINT
        ),
        details: Vec::new(),
    });

    checks.push(check_storage(&config.agent_dir));
    checks.push(
        check_native_plugins(
            &config.agent_dir,
            &config.cwd,
            &config.native_plugins,
            &trust_service,
            project_trusted,
        )
        .await,
    );
    checks.push(check_auth_readiness(&config, cli).await);
    checks.push(check_recent_sessions(&config.agent_dir, &config.cwd));

    let log_dir = config.agent_dir.join("logs");
    let recent_error_spans = pi_telemetry::read_recent_error_spans(&log_dir, 10)
        .into_iter()
        .filter_map(|entry| match entry.record {
            pi_telemetry::TelemetryRecord::End {
                name, attributes, ..
            } => Some(DoctorErrorSpanSummary {
                ts_ms: entry.ts_ms,
                pid: entry.pid,
                span: name,
                attributes,
            }),
            pi_telemetry::TelemetryRecord::Start { .. } => None,
        })
        .collect();

    let healthy = checks
        .iter()
        .all(|check| !matches!(check.status, CheckLevel::Error));

    Ok(DoctorReport {
        version: env!("CARGO_PKG_VERSION"),
        target: HOST_TARGET,
        native_abi_version: NATIVE_PLUGIN_ABI_VERSION,
        build_fingerprint: BUILD_FINGERPRINT,
        healthy,
        checks,
        recent_error_spans,
    })
}

fn check_storage(agent_dir: &Path) -> DoctorCheck {
    let mut details = Vec::new();
    let mut status = CheckLevel::Ok;

    if agent_dir.exists() {
        match fs::metadata(agent_dir) {
            Ok(meta) if meta.is_dir() => {
                if meta.permissions().readonly() {
                    status = CheckLevel::Error;
                    details.push(format!(
                        "agent directory {} is read-only",
                        agent_dir.display()
                    ));
                }
            }
            Ok(_) => {
                status = CheckLevel::Error;
                details.push(format!(
                    "agent path {} exists but is not a directory",
                    agent_dir.display()
                ));
            }
            Err(error) => {
                status = CheckLevel::Error;
                details.push(format!("cannot inspect {}: {error}", agent_dir.display()));
            }
        }
    } else {
        details.push(format!(
            "agent directory {} does not exist yet (will be created on first persistent write)",
            agent_dir.display()
        ));
    }

    let projects_store = pi_coding::projects::ProjectStore::new(agent_dir.join("projects.json"));
    if let Err(error) = projects_store.list() {
        status = CheckLevel::Error;
        details.push(format!("projects.json failed validation: {error}"));
    }

    let summary = match status {
        CheckLevel::Ok => format!("agent profile root ready at {}", agent_dir.display()),
        CheckLevel::Warn => format!("storage warnings under {}", agent_dir.display()),
        CheckLevel::Error => format!("storage error under {}", agent_dir.display()),
    };
    DoctorCheck {
        name: "storage",
        status,
        summary,
        details,
    }
}

async fn check_native_plugins(
    agent_dir: &Path,
    cwd: &Path,
    explicit_plugins: &[std::path::PathBuf],
    trust_service: &ProjectTrustService,
    project_trusted: bool,
) -> DoctorCheck {
    let mut details = Vec::new();
    let mut status = CheckLevel::Ok;
    let mut total_installed = 0usize;

    let global_lib = PluginLibrary::new(agent_dir.to_path_buf(), None, trust_service.clone());
    match global_lib.read().await {
        Ok(snapshot) => {
            total_installed += snapshot.plugins.len();
            for diag in snapshot.diagnostics {
                status = merge_level(status, CheckLevel::Warn);
                details.push(format!("global: {diag}"));
            }
        }
        Err(error) => {
            status = merge_level(status, CheckLevel::Error);
            details.push(format!("global plugin library error: {error}"));
        }
    }

    if project_trusted {
        let project_lib = PluginLibrary::new(
            agent_dir.to_path_buf(),
            Some(cwd.to_path_buf()),
            trust_service.clone(),
        );
        if let Ok(snapshot) = project_lib.read().await {
            total_installed += snapshot.plugins.len();
            for diag in snapshot.diagnostics {
                status = merge_level(status, CheckLevel::Warn);
                details.push(format!("project: {diag}"));
            }
        }
    }

    let mut loader_options = NativePluginLoaderOptions::new(cwd, agent_dir);
    loader_options.project_trusted = project_trusted;
    loader_options.explicit_paths = explicit_plugins.to_vec();
    match NativePluginLoader::new(loader_options).discover() {
        Ok(_) => {}
        Err(error) => {
            status = merge_level(status, CheckLevel::Error);
            details.push(format!("native plugin discovery/ABI check failed: {error}"));
        }
    }

    let summary = match status {
        CheckLevel::Ok => format!(
            "{total_installed} installed native package(s) verified (project trusted: {project_trusted})"
        ),
        CheckLevel::Warn => {
            format!("native plugin warnings detected ({total_installed} package(s))")
        }
        CheckLevel::Error => "incompatible or corrupted native plugin detected".to_string(),
    };
    DoctorCheck {
        name: "native_plugins",
        status,
        summary,
        details,
    }
}

async fn check_auth_readiness(config: &pi_coding::Config, cli: &Cli) -> DoctorCheck {
    let options = AuthCheckOptions {
        provider: cli.provider.clone(),
        model: cli.model.clone(),
        credentials: false,
        no_refresh: true,
    };
    let result = check_auth(config, &options).await;
    let status = match result.status {
        AuthCheckStatus::Ready => CheckLevel::Ok,
        // Missing credentials should warn in `doctor` rather than fail offline CI checks,
        // while malformed credential configuration is an actionable error.
        AuthCheckStatus::NotReady => CheckLevel::Warn,
        AuthCheckStatus::Invalid => CheckLevel::Error,
    };
    let mut details = Vec::new();
    if let Some(reason) = result.reason {
        details.push(format!("reason: {reason}"));
    }
    if let Some(auth_type) = result.auth_type {
        details.push(format!("auth_type: {auth_type}"));
    }
    DoctorCheck {
        name: "auth",
        status,
        summary: format!(
            "provider '{}' auth status: {}",
            result.provider,
            result.status.as_str()
        ),
        details,
    }
}

fn check_recent_sessions(agent_dir: &Path, cwd: &Path) -> DoctorCheck {
    let sessions_dir = agent_dir.join("sessions");
    if !sessions_dir.is_dir() {
        return DoctorCheck {
            name: "sessions",
            status: CheckLevel::Ok,
            summary: "no persisted sessions yet".to_string(),
            details: Vec::new(),
        };
    }
    let repo = JsonlSessionRepo::new(&sessions_dir);
    let project_dir = match repo.allocate_new(cwd) {
        Ok(target) => target.path.parent().map(Path::to_path_buf),
        Err(error) => {
            return DoctorCheck {
                name: "sessions",
                status: CheckLevel::Error,
                summary: "failed to resolve workspace session directory".to_string(),
                details: vec![error.to_string()],
            };
        }
    };
    let Some(project_dir) = project_dir.filter(|dir| dir.is_dir()) else {
        return DoctorCheck {
            name: "sessions",
            status: CheckLevel::Ok,
            summary: "0 session(s) persisted for current workspace".to_string(),
            details: Vec::new(),
        };
    };
    match fs::read_dir(&project_dir) {
        Ok(entries) => {
            let mut files: Vec<_> = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
                .collect();
            files.sort();
            files.reverse();
            let count = files.len();
            let mut details = Vec::new();
            let mut status = CheckLevel::Ok;
            for path in files.iter().take(3) {
                if let Err(error) = SessionStore::read(path) {
                    status = CheckLevel::Error;
                    details.push(format!(
                        "session {} failed validation: {error}",
                        path.display()
                    ));
                }
            }
            DoctorCheck {
                name: "sessions",
                status,
                summary: format!("{count} session(s) persisted for current workspace"),
                details,
            }
        }
        Err(error) => DoctorCheck {
            name: "sessions",
            status: CheckLevel::Error,
            summary: "failed to scan workspace session directory".to_string(),
            details: vec![error.to_string()],
        },
    }
}

fn merge_level(current: CheckLevel, next: CheckLevel) -> CheckLevel {
    match (current, next) {
        (CheckLevel::Error, _) | (_, CheckLevel::Error) => CheckLevel::Error,
        (CheckLevel::Warn, _) | (_, CheckLevel::Warn) => CheckLevel::Warn,
        _ => CheckLevel::Ok,
    }
}

fn print_human_report(report: &DoctorReport) {
    println!(
        "pi-rs doctor — v{} ({}, ABI {}, fingerprint {})",
        report.version, report.target, report.native_abi_version, report.build_fingerprint
    );
    for check in &report.checks {
        println!(
            "[{}] {}: {}",
            check.status.label(),
            check.name,
            check.summary
        );
        for detail in &check.details {
            println!("      - {detail}");
        }
    }
    if !report.recent_error_spans.is_empty() {
        println!(
            "Recent telemetry error spans ({}):",
            report.recent_error_spans.len()
        );
        for span in &report.recent_error_spans {
            println!("  - [pid {} @ {}] {}", span.pid, span.ts_ms, span.span);
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use pi_telemetry::{
        FlightRecorderConfig, FlightRecorderSink, SpanStatus, TelemetryRecord, TelemetrySink,
    };
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn doctor_reports_host_abi_and_scrubbed_recent_error_spans_without_network() {
        let dir = tempfile::tempdir().unwrap();
        let agent_dir = dir.path().join("agent");
        let work_dir = dir.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let sink = FlightRecorderSink::new(FlightRecorderConfig::new(agent_dir.join("logs")));
        sink.record(TelemetryRecord::End {
            id: 7,
            name: "pi.ai.request".to_string(),
            attributes: json!({
                "apiKey": "sk-should-never-appear-1234567890",
                "pi.ai.provider": "openai"
            }),
            status: SpanStatus::Error,
        });

        let cli = Cli::try_parse_from([
            "pi",
            "--cwd",
            work_dir.to_str().unwrap(),
            "--agent-dir",
            agent_dir.to_str().unwrap(),
            "doctor",
            "--json",
        ])
        .unwrap();

        let report = collect_report(&cli).await.unwrap();
        assert!(report.healthy);
        assert_eq!(report.native_abi_version, NATIVE_PLUGIN_ABI_VERSION);
        assert_eq!(report.recent_error_spans.len(), 1);
        let serialized = serde_json::to_string(&report).unwrap();
        assert!(!serialized.contains("sk-should-never-appear"));
        assert!(serialized.contains("[REDACTED]"));
    }
}
