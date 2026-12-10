//! Execution frontends (`tui`, `print`, `json`, `rpc`, `acp`) over `MultiSessionManager` / `PiSession`.

pub(crate) mod acp;
pub(crate) mod attach;
pub(crate) mod input;
pub(crate) mod json;
pub(crate) mod print;
pub(crate) mod rpc;

use std::path::PathBuf;

use pi_coding::{ProjectTrustPromptRequest, ProjectTrustService};
use pi_core::{ContentBlock, Message};
use pi_plugin::PresentationMode;
use pi_session::{PiSession, PluginContextBinding, SessionInput};
use tokio::sync::mpsc;

use crate::cli::{Cli, OutputMode};
use crate::tui;

pub(crate) struct InteractiveRequestReceivers {
    pub(crate) project_trust: mpsc::UnboundedReceiver<ProjectTrustPromptRequest>,
    pub(crate) plugin_surface: tui::extensions::SurfaceReceiver,
    pub(crate) tui_overlays: tui::ratatui_host::TuiOverlayReceiver,
    pub(crate) rpc_connection: Option<pi_rpc::ui::RpcConnection>,
}

pub(crate) struct CliShutdown<'a> {
    pub(crate) binding: Option<PluginContextBinding>,
    pub(crate) rpc_signals: Option<&'a rpc::RpcSignals>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CliMode {
    Tui {
        initial_prompt: Option<SessionInput>,
    },
    Print {
        input: SessionInput,
    },
    Json {
        input: SessionInput,
    },
    Rpc,
    Acp,
}

impl CliMode {
    pub(crate) fn requested_presentation(cli: &Cli, stdin_is_terminal: bool) -> PresentationMode {
        if cli.acp || cli.mode == Some(OutputMode::Rpc) {
            PresentationMode::Rpc
        } else if cli.json || cli.mode == Some(OutputMode::Json) {
            PresentationMode::Json
        } else if cli.print || cli.mode == Some(OutputMode::Text) || !stdin_is_terminal {
            PresentationMode::Print
        } else {
            PresentationMode::Tui
        }
    }

    pub(crate) fn resolve(
        cli: &Cli,
        input: Option<SessionInput>,
        stdin_is_terminal: bool,
    ) -> Result<Self, String> {
        if cli.acp {
            return Ok(Self::Acp);
        }
        if cli.mode == Some(OutputMode::Rpc) {
            if cli.prompt.iter().any(|argument| argument.starts_with('@')) {
                return Err("@file arguments are not supported in RPC mode".to_string());
            }
            return Ok(Self::Rpc);
        }
        if Self::requested_presentation(cli, stdin_is_terminal) == PresentationMode::Json {
            let error = if cli.json {
                "--json requires a prompt or stdin"
            } else {
                "JSON mode requires a prompt or stdin"
            };
            return input
                .map(|input| Self::Json { input })
                .ok_or_else(|| error.to_string());
        }
        if Self::requested_presentation(cli, stdin_is_terminal) == PresentationMode::Print {
            let error = if cli.print || !stdin_is_terminal {
                "--print requires a prompt or stdin"
            } else {
                "text mode requires a prompt or stdin"
            };
            return input
                .map(|input| Self::Print { input })
                .ok_or_else(|| error.to_string());
        }
        Ok(Self::Tui {
            initial_prompt: input,
        })
    }

    #[cfg(test)]
    fn is_interactive(&self) -> bool {
        matches!(self, Self::Tui { .. })
    }

    pub(crate) fn presentation_mode(&self) -> PresentationMode {
        match self {
            Self::Tui { .. } => PresentationMode::Tui,
            Self::Print { .. } => PresentationMode::Print,
            Self::Json { .. } => PresentationMode::Json,
            Self::Rpc | Self::Acp => PresentationMode::Rpc,
        }
    }
}

pub(crate) async fn run_mode_with_shutdown(
    mode: CliMode,
    session: PiSession,
    fullscreen: bool,
    project_trust: ProjectTrustService,
    interactive_requests: InteractiveRequestReceivers,
    agent_dir: PathBuf,
    shutdown: CliShutdown<'_>,
) -> Result<(), String> {
    let CliShutdown {
        binding: shutdown,
        rpc_signals,
    } = shutdown;
    if matches!(mode, CliMode::Rpc) {
        let connection = interactive_requests
            .rpc_connection
            .ok_or_else(|| "RPC connection unavailable".to_string())?;
        return rpc::run_rpc_with_shutdown(session, connection, shutdown, rpc_signals).await;
    }
    if let Some(shutdown) = shutdown {
        let abort_session = session.clone();
        tokio::select! {
            result = run_mode(
                mode,
                session,
                fullscreen,
                project_trust,
                interactive_requests,
                agent_dir,
            ) => result,
            () = shutdown.wait_for_shutdown() => {
                abort_session.abort();
                Ok(())
            }
        }
    } else {
        run_mode(
            mode,
            session,
            fullscreen,
            project_trust,
            interactive_requests,
            agent_dir,
        )
        .await
    }
}

async fn run_mode(
    mode: CliMode,
    session: PiSession,
    fullscreen: bool,
    project_trust: ProjectTrustService,
    interactive_requests: InteractiveRequestReceivers,
    agent_dir: PathBuf,
) -> Result<(), String> {
    match mode {
        CliMode::Json { input } => json::run_json(session, input).await,
        CliMode::Rpc => {
            let connection = interactive_requests
                .rpc_connection
                .ok_or_else(|| "RPC connection unavailable".to_string())?;
            rpc::run_rpc(session, connection).await
        }
        CliMode::Acp => Err("ACP mode must start before creating a CLI session".to_string()),
        CliMode::Print { input } => print::run_print(session, input).await,
        CliMode::Tui { initial_prompt } => {
            tui::run(
                session,
                fullscreen,
                initial_prompt,
                project_trust,
                interactive_requests,
                agent_dir,
            )
            .await
        }
    }
}

pub(crate) fn finish_run(
    result: Result<(), String>,
    shutdown: Result<(), String>,
) -> Result<(), String> {
    match (result, shutdown) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(error), Err(shutdown_error)) => Err(format!(
            "{error}\nmulti-session shutdown also failed: {shutdown_error}"
        )),
    }
}

pub(crate) fn assistant_text(message: &Message) -> Option<String> {
    let Message::Assistant(message) = message else {
        return None;
    };
    Some(
        message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(""),
    )
}

pub(crate) fn shell_command(input: &str) -> Option<(String, bool)> {
    let excluded = input.starts_with("!!");
    let command = if excluded {
        input.strip_prefix("!!")?
    } else {
        input.strip_prefix('!')?
    }
    .trim();
    (!command.is_empty()).then(|| (command.to_string(), excluded))
}

#[cfg(test)]
mod tests {
    use pi_plugin::PresentationMode;

    use super::{CliMode, finish_run};
    use crate::cli::Cli;

    fn cli(arguments: &[&str]) -> Cli {
        Cli::try_parse_pi_from(
            arguments
                .iter()
                .map(|argument| (*argument).to_string())
                .collect(),
        )
        .unwrap()
    }

    #[test]
    fn resolves_each_frontend_through_one_mode_boundary() {
        let tui = CliMode::resolve(&cli(&[]), None, true).unwrap();
        assert_eq!(
            tui,
            CliMode::Tui {
                initial_prompt: None
            }
        );
        assert!(tui.is_interactive());
        assert_eq!(tui.presentation_mode(), PresentationMode::Tui);

        let print = CliMode::resolve(&cli(&[]), Some("piped".into()), false).unwrap();
        assert_eq!(
            print,
            CliMode::Print {
                input: "piped".into()
            }
        );
        assert!(!print.is_interactive());
        assert_eq!(print.presentation_mode(), PresentationMode::Print);

        let json =
            CliMode::resolve(&cli(&["--print", "--json"]), Some("prompt".into()), true).unwrap();
        assert_eq!(json.presentation_mode(), PresentationMode::Json);

        let rpc = CliMode::resolve(&cli(&["--mode", "rpc"]), None, true).unwrap();
        assert_eq!(rpc, CliMode::Rpc);
        assert!(!rpc.is_interactive());
        assert_eq!(rpc.presentation_mode(), PresentationMode::Rpc);

        let acp = CliMode::resolve(&cli(&["--acp"]), None, false).unwrap();
        assert_eq!(acp, CliMode::Acp);
        assert!(!acp.is_interactive());
        assert_eq!(acp.presentation_mode(), PresentationMode::Rpc);
    }

    #[test]
    fn noninteractive_frontends_require_input_before_application_startup() {
        assert_eq!(
            CliMode::resolve(&cli(&["--json"]), None, true),
            Err("--json requires a prompt or stdin".to_string())
        );
        assert_eq!(
            CliMode::resolve(&cli(&["--print"]), None, true),
            Err("--print requires a prompt or stdin".to_string())
        );
        assert_eq!(
            CliMode::resolve(&cli(&[]), None, false),
            Err("--print requires a prompt or stdin".to_string())
        );
        assert_eq!(
            CliMode::resolve(&cli(&["--mode", "json"]), None, true),
            Err("JSON mode requires a prompt or stdin".to_string())
        );
        assert_eq!(
            CliMode::resolve(&cli(&["--mode", "text"]), None, true),
            Err("text mode requires a prompt or stdin".to_string())
        );
    }

    #[test]
    fn frontend_error_stays_primary_when_shutdown_also_fails() {
        assert_eq!(
            finish_run(
                Err("frontend failed".to_string()),
                Err("shutdown failed".to_string())
            ),
            Err("frontend failed\nmulti-session shutdown also failed: shutdown failed".to_string())
        );
        assert_eq!(
            finish_run(Ok(()), Err("shutdown failed".to_string())),
            Err("shutdown failed".to_string())
        );
    }
}
