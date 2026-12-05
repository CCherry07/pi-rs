use pi_plugin::native::PluginOptionsValue;
use pi_plugin::prelude::*;

pub struct FixtureSessionPlugin;

#[pi_plugin::native_plugin(factory)]
impl Plugin for FixtureSessionPlugin {
    type Options = std::collections::BTreeMap<String, String>;

    fn prepare(context: &PrepareContext, options: Self::Options) -> PrepareResult<Option<Self>> {
        let workspace: Option<PluginOptionsValue> = context
            .env()
            .metadata("pi-rs.workspace")
            .map_err(|error| PrepareError::initialization(error.to_string()))?;
        let cwd = workspace
            .as_ref()
            .and_then(|value| value.get("executionDir"))
            .and_then(PluginOptionsValue::as_str)
            .unwrap_or_default()
            .to_string();
        let roots = workspace
            .as_ref()
            .and_then(|value| value.get("roots"))
            .and_then(PluginOptionsValue::as_array)
            .map_or(0, Vec::len)
            .to_string();
        let project_trusted = context
            .env()
            .metadata::<bool>("pi-rs.project-trusted")
            .map_err(|error| PrepareError::initialization(error.to_string()))?
            .unwrap_or(false)
            .to_string();

        for (key, actual) in [
            ("expected_cwd", cwd),
            ("expected_project_trusted", project_trusted),
            ("expected_roots", roots),
        ] {
            if let Some(expected) = options.get(key)
                && actual != *expected
            {
                return Err(PrepareError::initialization(format!("incorrect {key}")));
            }
        }
        Ok(Some(Self))
    }

    async fn session_start(
        &self,
        _context: &SessionPluginContext,
        _event: &SessionStartEvent,
    ) -> std::result::Result<(), PluginError> {
        Ok(())
    }
}
