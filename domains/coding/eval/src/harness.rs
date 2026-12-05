use std::collections::BTreeMap;
use std::sync::Arc;

use pi_coding::{Config, Pi};
use pi_eval::{ArtifactStore, EvalError, EvalRun, EvalRunContext, EvalRunner, PreparedEvalTarget};
use pi_js_plugin::JsPluginHost;
use pi_plugin::PresentationMode;

use crate::sandbox::{
    prepare_isolated_agent_dir, remove_pi_documentation, resolve_extension_source,
    resolve_local_path,
};
use crate::{CodingEvalCase, CodingEvalOptions, CodingEvalSystemPrompt, CodingEvalVariant};

/// Runs the Coding product in an isolated workspace through the generic eval runner.
pub struct CodingEvalHarness {
    runner: EvalRunner,
    js_plugin_host: Option<Arc<dyn JsPluginHost>>,
}

impl CodingEvalHarness {
    pub fn new(artifacts: ArtifactStore) -> Self {
        Self {
            runner: EvalRunner::new(artifacts).ignored_directories([
                ".git",
                "node_modules",
                "target",
                ".eval",
            ]),
            js_plugin_host: None,
        }
    }

    pub fn with_js_plugin_host(mut self, host: Arc<dyn JsPluginHost>) -> Self {
        self.js_plugin_host = Some(host);
        self
    }

    pub fn artifacts(&self) -> &ArtifactStore {
        self.runner.artifacts()
    }

    pub async fn run(
        &self,
        case: &CodingEvalCase,
        variant: impl Into<CodingEvalVariant>,
        repetition: u32,
        config: Config,
    ) -> Result<EvalRun, EvalError> {
        let variant = variant.into();
        let options = case.options;
        let js_plugin_host = self.js_plugin_host.clone();
        self.runner
            .run(
                &case.case,
                variant.name.clone(),
                repetition,
                move |context| async move {
                    prepare_target(context, options, variant, config, js_plugin_host)
                },
            )
            .await
    }
}

fn prepare_target(
    context: EvalRunContext,
    options: CodingEvalOptions,
    variant: CodingEvalVariant,
    mut config: Config,
    js_plugin_host: Option<Arc<dyn JsPluginHost>>,
) -> Result<PreparedEvalTarget, EvalError> {
    if (options.requires_js_host || !variant.extensions.is_empty()) && js_plugin_host.is_none() {
        return Err(EvalError::Runtime(
            "eval case requires the JavaScript/TypeScript extension host; run it through the Node pi-eval launcher"
                .to_string(),
        ));
    }

    let provider = config.provider.clone();
    let model = config
        .model
        .clone()
        .unwrap_or_else(|| config.fallback_model.clone());
    let source_cwd = config.cwd.clone();
    let isolated_home = context.root.join("home");
    let agent_dir = prepare_isolated_agent_dir(
        &isolated_home,
        &config.agent_dir,
        context.active_tools.as_deref(),
    )?;

    config.cwd = context.workspace.clone();
    config.agent_dir = agent_dir.clone();
    config.session_path = context.session_path;
    config.trust_override = Some(true);
    config.discover_extensions = options.discover_extensions;
    config.load_mcp_config = false;
    config.extensions = config
        .extensions
        .iter()
        .chain(&variant.extensions)
        .map(|source| resolve_extension_source(&source_cwd, source))
        .collect();
    config.native_plugins = config
        .native_plugins
        .iter()
        .chain(&variant.native_plugins)
        .map(|path| resolve_local_path(&source_cwd, path))
        .collect();

    let mut builder = Pi::builder(config).presentation_mode(PresentationMode::Print);
    if let Some(host) = js_plugin_host {
        builder = builder.js_plugin_host(host);
    }
    let host = builder.build().map_err(EvalError::Runtime)?;
    let mut target = PreparedEvalTarget::new(host.sessions().clone(), provider, model);
    target.template_bindings = BTreeMap::from([
        (
            "workspace".to_string(),
            context.workspace.display().to_string(),
        ),
        ("agent_dir".to_string(), agent_dir.display().to_string()),
        ("home".to_string(), isolated_home.display().to_string()),
    ]);
    if variant.system_prompt == CodingEvalSystemPrompt::WithoutPiDocumentation {
        target.prompt_transform = Some(Arc::new(remove_pi_documentation));
    }
    Ok(target)
}
