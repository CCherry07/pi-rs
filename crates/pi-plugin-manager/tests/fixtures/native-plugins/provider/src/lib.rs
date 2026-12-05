use pi_plugin::prelude::*;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct FixtureOptions {
    marker: Option<String>,
    expected_agent_dir: Option<std::path::PathBuf>,
    expected_project_trusted: Option<bool>,
}

pub struct FixtureProviderPlugin {
    _marker: Option<String>,
}

#[pi_plugin::native_provider(factory)]
impl ProviderPlugin for FixtureProviderPlugin {
    type Options = FixtureOptions;

    fn prepare(context: &PrepareContext, options: Self::Options) -> PrepareResult<Option<Self>> {
        if let Some(expected) = &options.expected_agent_dir {
            let actual = context
                .env()
                .metadata::<std::path::PathBuf>("pi-rs.agent-dir")
                .map_err(|error| PrepareError::initialization(error.to_string()))?;
            if actual.as_ref() != Some(expected) {
                return Err(PrepareError::initialization(
                    "incorrect agent profile directory",
                ));
            }
        }
        if let Some(expected) = options.expected_project_trusted {
            let actual = context
                .env()
                .metadata::<bool>("pi-rs.project-trusted")
                .map_err(|error| PrepareError::initialization(error.to_string()))?
                .unwrap_or(false);
            if actual != expected {
                return Err(PrepareError::initialization("incorrect project trust"));
            }
        }
        Ok(Some(Self {
            _marker: options.marker,
        }))
    }
}
