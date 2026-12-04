use pi_settings::SettingsManager;

use crate::cli::{AppConfig, Cli, resolve_project_trust};

pub(crate) enum CuratorDispatch {
    CompletedLocal,
    SessionCommand(String),
}

pub(crate) async fn dispatch(
    cli: &Cli,
    config: &AppConfig,
    settings: &SettingsManager,
    arguments: &[String],
) -> Result<CuratorDispatch, String> {
    let trust = resolve_project_trust(cli, config, false, settings).await?;
    let agent_dir = config.agent_dir.clone();
    let cwd = config.cwd.clone();
    let args = arguments.to_vec();
    let output = tokio::task::spawn_blocking(move || {
        pi_coding::curator::execute_local(&agent_dir, &cwd, trust.trusted(), &args)
    })
    .await
    .map_err(|error| error.to_string())??;
    if let Some(output) = output {
        println!("{output}");
        return Ok(CuratorDispatch::CompletedLocal);
    }
    Ok(CuratorDispatch::SessionCommand(format!(
        "/curator {}",
        arguments.join(" ")
    )))
}
