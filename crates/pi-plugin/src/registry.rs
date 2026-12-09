use std::collections::{HashMap, HashSet};
use std::sync::Arc;

mod typed_models;

use crate::{
    Command, CoreError, ModelId, ModelRuntime, ModelSpec, Plugin, PluginContextEpoch, PluginDriver,
    PluginId, Provider, ProviderId, ProviderPlugin, ProviderPluginDriver, Result, Tool,
};

const COMMAND_SOURCE_PRIORITY: [crate::CommandSource; 3] = [
    crate::CommandSource::Extension,
    crate::CommandSource::Skill,
    crate::CommandSource::Prompt,
];

fn command_source(command: &dyn Command) -> crate::CommandSource {
    command
        .metadata()
        .map_or(crate::CommandSource::Extension, |metadata| metadata.source)
}

#[derive(Clone)]
struct RegisteredCommand {
    owner: PluginId,
    command: Arc<dyn Command>,
    completions: Arc<[crate::UiCompletion]>,
}

/// Feature-independent type-erased extension slot stored inside generation registries.
/// Keeps `RegistriesBuilder` and `FrozenRegistries` byte-identical across feature sets.
#[derive(Clone)]
pub struct RegisteredExtension {
    pub owner: PluginId,
    pub slot: &'static str,
    pub value: Arc<dyn std::any::Any + Send + Sync>,
}

#[derive(Default)]
pub struct RegistriesBuilder {
    tools: HashMap<String, (PluginId, Arc<dyn Tool>)>,
    tool_order: Vec<String>,
    provider_order: Vec<ProviderId>,
    model_order: Vec<(ProviderId, ModelId)>,
    typed_model_order: Vec<(crate::ModelType, ProviderId, ModelId)>,
    tool_discovery: HashMap<String, crate::ToolDiscovery>,
    commands: HashMap<(crate::CommandSource, String), RegisteredCommand>,
    command_order: Vec<(crate::CommandSource, String)>,
    providers: HashMap<ProviderId, (PluginId, Arc<dyn Provider>)>,
    provider_overrides: HashSet<ProviderId>,
    models: HashMap<(ProviderId, ModelId), (PluginId, ModelSpec)>,
    model_overrides: HashSet<(ProviderId, ModelId)>,
    model_catalog_replacements: HashSet<ProviderId>,
    typed_models: HashMap<(crate::ModelType, ProviderId, ModelId), (PluginId, crate::AnyModelSpec)>,
    typed_catalog_replacements: HashSet<(crate::ModelType, ProviderId)>,
    tool_presenters: Vec<(PluginId, Arc<dyn crate::ToolPresenter>)>,
    message_presenters: Vec<(PluginId, Arc<dyn crate::MessagePresenter>)>,
    extensions: Vec<RegisteredExtension>,
}

impl RegistriesBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_tool(&mut self, owner: PluginId, tool: Arc<dyn Tool>) -> Result<()> {
        self.register_tool_with_discovery(owner, tool, crate::ToolDiscovery::default())
    }

    pub fn register_tool_with_discovery(
        &mut self,
        owner: PluginId,
        tool: Arc<dyn Tool>,
        discovery: crate::ToolDiscovery,
    ) -> Result<()> {
        let name = tool.spec().name;
        if self.tools.contains_key(&name) {
            return Err(CoreError::DuplicateTool(name));
        }
        self.tool_order.push(name.clone());
        self.tool_discovery.insert(name.clone(), discovery);
        self.tools.insert(name, (owner, tool));
        Ok(())
    }

    /// Registers a tool, replacing any previously registered tool with the same name.
    ///
    /// Preserves the existing registration slot in `tool_order` when overriding so
    /// generation ordering remains deterministic without duplicate entries.
    pub fn register_tool_override(&mut self, owner: PluginId, tool: Arc<dyn Tool>) {
        self.register_tool_with_discovery_override(owner, tool, crate::ToolDiscovery::default());
    }

    /// Registers a tool and its discovery metadata, replacing any previously registered
    /// tool with the same name.
    ///
    /// Preserves the existing registration slot in `tool_order` when overriding so
    /// generation ordering remains deterministic without duplicate entries.
    pub fn register_tool_with_discovery_override(
        &mut self,
        owner: PluginId,
        tool: Arc<dyn Tool>,
        discovery: crate::ToolDiscovery,
    ) {
        let name = tool.spec().name;
        if !self.tools.contains_key(&name) {
            self.tool_order.push(name.clone());
        }
        self.tool_discovery.insert(name.clone(), discovery);
        self.tools.insert(name, (owner, tool));
    }

    pub fn register_command(&mut self, owner: PluginId, command: Arc<dyn Command>) -> Result<()> {
        self.register_command_with_completions(owner, command, Vec::new())
    }

    /// Freezes completion data with the command; duplicate registration within
    /// the same [`CommandSource`] changes neither. Distinct command sources
    /// (for example `Extension` vs `Prompt`) may coexist under the same name
    /// and are resolved deterministically by source priority (`Extension` >
    /// `Skill` > `Prompt`).
    pub fn register_command_with_completions(
        &mut self,
        owner: PluginId,
        command: Arc<dyn Command>,
        completions: Vec<crate::UiCompletion>,
    ) -> Result<()> {
        let name = command.spec().name;
        let source = command_source(command.as_ref());
        let key = (source, name.clone());
        if self.commands.contains_key(&key) {
            return Err(CoreError::DuplicateCommand(name));
        }
        self.command_order.push(key.clone());
        self.commands.insert(
            key,
            RegisteredCommand {
                owner,
                command,
                completions: completions.into(),
            },
        );
        Ok(())
    }

    pub fn register_tool_presenter(
        &mut self,
        owner: PluginId,
        presenter: Arc<dyn crate::ToolPresenter>,
    ) {
        self.tool_presenters.push((owner, presenter));
    }

    pub fn register_message_presenter(
        &mut self,
        owner: PluginId,
        presenter: Arc<dyn crate::MessagePresenter>,
    ) {
        self.message_presenters.push((owner, presenter));
    }

    /// Registers a feature-independent generation extension under a named slot.
    pub fn register_extension(
        &mut self,
        owner: PluginId,
        slot: &'static str,
        value: Arc<dyn std::any::Any + Send + Sync>,
    ) {
        self.extensions
            .push(RegisteredExtension { owner, slot, value });
    }

    pub(crate) fn register_provider(
        &mut self,
        owner: PluginId,
        provider: Arc<dyn Provider>,
    ) -> Result<()> {
        let id = provider.id();
        if self.providers.contains_key(&id) {
            return Err(CoreError::DuplicateProvider(id.to_string()));
        }
        self.provider_order.push(id.clone());
        self.providers.insert(id, (owner, provider));
        Ok(())
    }

    pub(crate) fn provider(&self, id: &ProviderId) -> Option<Arc<dyn Provider>> {
        self.providers
            .get(id)
            .map(|(_, provider)| Arc::clone(provider))
    }

    pub(crate) fn register_provider_override(
        &mut self,
        owner: PluginId,
        provider: Arc<dyn Provider>,
    ) -> Result<()> {
        let id = provider.id();
        if !self.provider_overrides.insert(id.clone()) {
            return Err(CoreError::DuplicateProviderOverride(id.to_string()));
        }
        if !self.providers.contains_key(&id) {
            self.provider_order.push(id.clone());
        }
        self.providers.insert(id, (owner, provider));
        Ok(())
    }

    pub(crate) fn register_model(&mut self, owner: PluginId, model: ModelSpec) -> Result<()> {
        if !self.providers.contains_key(&model.provider) {
            return Err(CoreError::ModelProviderNotFound {
                provider: model.provider.to_string(),
                model: model.id.to_string(),
            });
        }
        let key = (model.provider.clone(), model.id.clone());
        if self.models.contains_key(&key) {
            return Err(CoreError::DuplicateModel(format!(
                "{}/{}",
                model.provider, model.id
            )));
        }
        self.model_order.push(key.clone());
        self.models.insert(key, (owner, model));
        Ok(())
    }

    pub(crate) fn models_for_provider(&self, provider: &ProviderId) -> Vec<ModelSpec> {
        self.model_order
            .iter()
            .filter(|(candidate, _)| candidate == provider)
            .filter_map(|key| self.models.get(key).map(|(_, model)| model.clone()))
            .collect()
    }

    pub(crate) fn register_model_override(
        &mut self,
        owner: PluginId,
        model: ModelSpec,
    ) -> Result<()> {
        let key = (model.provider.clone(), model.id.clone());
        let display = format!("{}/{}", model.provider, model.id);
        if !self.models.contains_key(&key) {
            return Err(CoreError::ModelOverrideTargetNotFound(display));
        }
        if !self.model_overrides.insert(key.clone()) {
            return Err(CoreError::DuplicateModelOverride(display));
        }
        self.models.insert(key, (owner, model));
        Ok(())
    }

    pub(crate) fn replace_provider_models(
        &mut self,
        owner: PluginId,
        provider: ProviderId,
        models: Vec<ModelSpec>,
    ) -> Result<()> {
        if !self.providers.contains_key(&provider) {
            return Err(CoreError::ProviderNotFound(provider.to_string()));
        }
        if !self.model_catalog_replacements.insert(provider.clone()) {
            return Err(CoreError::DuplicateModelCatalogReplacement(
                provider.to_string(),
            ));
        }
        let mut seen = HashSet::new();
        for model in &models {
            if model.provider != provider {
                return Err(CoreError::ModelProviderNotFound {
                    provider: model.provider.to_string(),
                    model: model.id.to_string(),
                });
            }
            if !seen.insert(model.id.clone()) {
                return Err(CoreError::DuplicateModel(format!(
                    "{}/{}",
                    provider, model.id
                )));
            }
        }
        self.models
            .retain(|(candidate, _), _| candidate != &provider);
        self.model_order
            .retain(|(candidate, _)| candidate != &provider);
        self.model_overrides
            .retain(|(candidate, _)| candidate != &provider);
        for model in models {
            let key = (provider.clone(), model.id.clone());
            self.model_order.push(key.clone());
            self.models.insert(key, (owner.clone(), model));
        }
        Ok(())
    }

    pub fn register_plugins(
        mut self,
        plugins: Vec<Arc<dyn Plugin>>,
    ) -> Result<(PluginDriver, FrozenRegistries)> {
        let driver = PluginDriver::new(plugins)?;
        driver.register_all(&mut self)?;
        Ok((driver, self.freeze()))
    }

    pub fn register_plugin_sets(
        self,
        plugins: Vec<Arc<dyn Plugin>>,
        provider_plugins: Vec<Arc<dyn ProviderPlugin>>,
    ) -> Result<(PluginDriver, ProviderPluginDriver, FrozenRegistries)> {
        self.register_plugin_sets_with_context(
            plugins,
            provider_plugins,
            PluginContextEpoch::unavailable(),
        )
    }

    pub fn register_plugin_sets_with_context(
        mut self,
        plugins: Vec<Arc<dyn Plugin>>,
        provider_plugins: Vec<Arc<dyn ProviderPlugin>>,
        context_epoch: PluginContextEpoch,
    ) -> Result<(PluginDriver, ProviderPluginDriver, FrozenRegistries)> {
        let plugin_driver = PluginDriver::new_with_context(plugins, context_epoch.clone())?;
        plugin_driver.register_all(&mut self)?;
        let provider_plugin_driver =
            ProviderPluginDriver::new_with_context(provider_plugins, context_epoch)?;
        provider_plugin_driver.register_all(&mut self)?;
        Ok((plugin_driver, provider_plugin_driver, self.freeze()))
    }

    pub fn freeze(self) -> FrozenRegistries {
        FrozenRegistries {
            tools: self.tools,
            tool_order: self.tool_order,
            tool_discovery: self.tool_discovery,
            commands: self.commands,
            command_order: self.command_order,
            models: ModelRuntime::new(
                self.providers,
                self.models,
                self.typed_models,
                self.provider_order,
                self.model_order,
                self.typed_model_order,
            ),
            presenters: Arc::new(crate::PresentationRegistry::from_registered(
                self.tool_presenters,
                self.message_presenters,
            )),
            extensions: self.extensions.into(),
        }
    }
}

pub struct FrozenRegistries {
    tools: HashMap<String, (PluginId, Arc<dyn Tool>)>,
    tool_order: Vec<String>,
    tool_discovery: HashMap<String, crate::ToolDiscovery>,
    commands: HashMap<(crate::CommandSource, String), RegisteredCommand>,
    command_order: Vec<(crate::CommandSource, String)>,
    models: ModelRuntime,
    presenters: Arc<crate::PresentationRegistry>,
    extensions: Arc<[RegisteredExtension]>,
}

impl FrozenRegistries {
    /// Derives a new immutable view with only the selected tools and no
    /// commands. Provider instances and their model/routing snapshot are kept.
    pub fn restrict_tools(&self, names: &[String]) -> Result<Self> {
        let mut tools = HashMap::new();
        for name in names {
            let entry = self
                .tools
                .get(name)
                .ok_or_else(|| CoreError::ToolNotFound(name.clone()))?;
            tools.insert(name.clone(), entry.clone());
        }
        Ok(Self {
            tools,
            tool_order: self.tool_order.clone(),
            tool_discovery: self
                .tool_discovery
                .iter()
                .filter(|(name, _)| names.contains(name))
                .map(|(name, discovery)| (name.clone(), discovery.clone()))
                .collect(),
            commands: HashMap::new(),
            command_order: Vec::new(),
            models: self.models.clone(),
            presenters: Arc::clone(&self.presenters),
            extensions: Arc::clone(&self.extensions),
        })
    }

    pub fn tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).map(|(_, tool)| Arc::clone(tool))
    }

    /// Narrows a generation's tool catalog while preserving commands and providers.
    /// Missing names are ignored so a reload can withdraw formerly allowed tools.
    pub fn with_allowed_tools(&self, names: &[String]) -> Self {
        let allowed = names.iter().collect::<HashSet<_>>();
        Self {
            tool_order: self.tool_order.clone(),
            tools: self
                .tools
                .iter()
                .filter(|(name, _)| allowed.contains(name))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
            tool_discovery: self
                .tool_discovery
                .iter()
                .filter(|(name, _)| allowed.contains(name))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
            commands: self.commands.clone(),
            command_order: self.command_order.clone(),
            models: self.models.clone(),
            presenters: Arc::clone(&self.presenters),
            extensions: Arc::clone(&self.extensions),
        }
    }

    /// A new immutable registry with identical schemas and run-local dispatch guards.
    pub fn scope_tool_execution(&self, allowed: &[String], origin: &str) -> Self {
        let origin: Arc<str> = Arc::from(origin);
        Self {
            tool_order: self.tool_order.clone(),
            tools: self
                .tools
                .iter()
                .map(|(name, (owner, tool))| {
                    let scoped: Arc<dyn Tool> = Arc::new(crate::tool::ScopedTool {
                        inner: Arc::clone(tool),
                        allowed: allowed.contains(name),
                        origin: Arc::clone(&origin),
                    });
                    (name.clone(), (owner.clone(), scoped))
                })
                .collect(),
            // Denied tools retain their schema and execution guard, but cannot
            // be discovered or activated from this scoped run.
            tool_discovery: self
                .tool_discovery
                .iter()
                .filter(|(name, _)| allowed.contains(name))
                .map(|(name, discovery)| (name.clone(), discovery.clone()))
                .collect(),
            commands: HashMap::new(),
            command_order: Vec::new(),
            models: self.models.clone(),
            presenters: Arc::clone(&self.presenters),
            extensions: Arc::clone(&self.extensions),
        }
    }

    pub fn presenters(&self) -> Arc<crate::PresentationRegistry> {
        Arc::clone(&self.presenters)
    }

    /// Returns all registered extensions matching `slot` in registration order.
    pub fn extensions_for_slot<'a>(
        &'a self,
        slot: &'a str,
    ) -> impl Iterator<Item = &'a RegisteredExtension> + 'a {
        self.extensions.iter().filter(move |ext| ext.slot == slot)
    }

    /// Returns the last registered typed extension matching `slot`.
    pub fn extension_for_slot<T: Send + Sync + 'static>(&self, slot: &str) -> Option<Arc<T>> {
        self.extensions
            .iter()
            .rev()
            .filter(|ext| ext.slot == slot)
            .find_map(|ext| Arc::downcast::<T>(Arc::clone(&ext.value)).ok())
    }

    /// Looks up a command registered under an exact [`CommandSource`].
    pub fn command_for_source(
        &self,
        source: crate::CommandSource,
        name: &str,
    ) -> Option<Arc<dyn Command>> {
        self.commands
            .get(&(source, name.to_string()))
            .map(|entry| Arc::clone(&entry.command))
    }

    /// Looks up a command by name using Pi's source priority (`Extension` > `Skill` > `Prompt`).
    pub fn command(&self, name: &str) -> Option<Arc<dyn Command>> {
        self.command_entry(name)
            .map(|entry| Arc::clone(&entry.command))
    }

    fn command_entry(&self, name: &str) -> Option<&RegisteredCommand> {
        COMMAND_SOURCE_PRIORITY
            .iter()
            .find_map(|source| self.commands.get(&(*source, name.to_string())))
    }

    /// Unique command specs sorted by name, resolving cross-source collisions
    /// by Pi's source priority (`Extension` > `Skill` > `Prompt`).
    pub fn command_specs(&self) -> Vec<crate::CommandSpec> {
        let mut names = HashSet::new();
        for (_, name) in &self.command_order {
            names.insert(name.as_str());
        }
        let mut specs = names
            .into_iter()
            .filter_map(|name| self.command_entry(name).map(|entry| entry.command.spec()))
            .collect::<Vec<_>>();
        specs.sort_by(|left, right| left.name.cmp(&right.name));
        specs
    }

    /// Returns detached metadata snapshots in command and candidate registration order.
    pub fn command_completions(&self) -> Vec<crate::CommandCompletions> {
        let mut emitted = HashSet::new();
        self.command_order
            .iter()
            .filter_map(|(source, name)| {
                let winner = self.command_entry(name)?;
                if command_source(winner.command.as_ref()) != *source {
                    return None;
                }
                if !emitted.insert(name.as_str()) {
                    return None;
                }
                (!winner.completions.is_empty()).then(|| crate::CommandCompletions {
                    name: name.clone(),
                    items: winner.completions.to_vec(),
                })
            })
            .collect()
    }

    pub fn command_catalog(&self) -> Vec<crate::CommandCatalogEntry> {
        self.command_order
            .iter()
            .filter_map(|key| self.commands.get(key))
            .map(|entry| crate::CommandCatalogEntry {
                spec: entry.command.spec(),
                metadata: entry
                    .command
                    .metadata()
                    .unwrap_or_else(|| crate::CommandMetadata {
                        source: crate::CommandSource::Extension,
                        source_info: crate::CommandSourceInfo {
                            path: format!("builtin:{}", entry.owner),
                            source: "builtin".to_string(),
                            scope: crate::CommandSourceScope::Temporary,
                            origin: crate::CommandSourceOrigin::TopLevel,
                            base_dir: None,
                            changelog_path: None,
                        },
                    }),
            })
            .collect()
    }

    /// Source metadata without cloning schema bodies.
    pub fn tool_discoveries(&self) -> impl Iterator<Item = (&str, &crate::ToolDiscovery)> {
        self.tool_discovery
            .iter()
            .map(|(name, info)| (name.as_str(), info))
    }

    pub fn all_tool_specs(&self) -> Vec<crate::ToolSpec> {
        let mut specs = self
            .tools
            .values()
            .map(|(_, tool)| tool.spec())
            .collect::<Vec<_>>();
        specs.sort_by(|left, right| left.name.cmp(&right.name));
        specs
    }

    pub fn default_tool_specs(&self) -> Vec<crate::ToolSpec> {
        self.all_tool_specs()
            .into_iter()
            .filter(|tool| {
                self.tool_discovery
                    .get(&tool.name)
                    .is_some_and(|discovery| discovery.exposure == crate::ToolExposure::Direct)
            })
            .collect()
    }

    /// The immutable generation catalog, including discovery metadata.
    pub fn tool_infos(&self) -> Vec<crate::ToolInfo> {
        self.all_tool_specs()
            .into_iter()
            .filter_map(|spec| {
                let discovery = self.tool_discovery.get(&spec.name)?.clone();
                Some(crate::ToolInfo { spec, discovery })
            })
            .collect()
    }

    pub fn discoverable_tools(&self, active: &[String]) -> Vec<crate::ToolInfo> {
        let mut tools = self
            .tool_discovery
            .iter()
            .filter(|(name, discovery)| {
                discovery.exposure == crate::ToolExposure::Deferred && !active.contains(name)
            })
            .filter_map(|(name, discovery)| {
                Some(crate::ToolInfo {
                    spec: self.tool(name)?.spec(),
                    discovery: discovery.clone(),
                })
            })
            .collect::<Vec<_>>();
        tools.sort_by(|left, right| left.spec.name.cmp(&right.spec.name));
        tools
    }

    /// Callable inventory for nested execution; denied metadata is absent in
    /// scoped registries, so discovery cannot widen an execution ceiling.
    pub fn nested_tools(&self, active: &[String]) -> Vec<crate::ToolInfo> {
        self.tool_order
            .iter()
            .filter_map(|name| {
                let discovery = self.tool_discovery.get(name)?;
                if discovery.exposure != crate::ToolExposure::Deferred && !active.contains(name) {
                    return None;
                }
                let tool = self.tool(name)?;
                (!tool.model_only()).then(|| crate::ToolInfo {
                    spec: tool.spec(),
                    discovery: discovery.clone(),
                })
            })
            .collect()
    }

    /// Registration metadata visible within this immutable execution scope.
    pub fn tool_discovery(&self, name: &str) -> Option<&crate::ToolDiscovery> {
        self.tool_discovery.get(name)
    }

    /// Keep only deferred identities this immutable execution scope can load.
    pub fn tool_additions(&self, names: &[String], active: &[String]) -> Vec<String> {
        let mut seen: HashSet<_> = active.iter().cloned().collect();
        names
            .iter()
            .filter(|name| {
                self.tool_discovery
                    .get(*name)
                    .is_some_and(|discovery| discovery.exposure == crate::ToolExposure::Deferred)
                    && seen.insert((*name).clone())
            })
            .cloned()
            .collect()
    }

    pub fn provider(&self, id: &ProviderId) -> Option<Arc<dyn Provider>> {
        self.models.provider(id)
    }

    pub fn provider_name(&self, id: &ProviderId) -> Option<String> {
        self.models.provider_name(id)
    }

    pub fn has_providers(&self) -> bool {
        self.models.has_providers()
    }

    pub fn model_runtime(&self) -> &ModelRuntime {
        &self.models
    }

    pub fn model(&self, provider: &ProviderId, id: &ModelId) -> Option<&ModelSpec> {
        self.models.model(provider, id)
    }

    pub fn model_specs(&self) -> Vec<ModelSpec> {
        self.models.models()
    }

    pub fn tool_specs(&self, active: &[String]) -> Result<Vec<crate::ToolSpec>> {
        active
            .iter()
            .map(|name| {
                self.tool(name)
                    .map(|tool| tool.spec())
                    .ok_or_else(|| CoreError::ToolNotFound(name.clone()))
            })
            .collect()
    }

    /// Build a request-local declaration set from immutable original tool metadata.
    pub fn prepare_tool_loadout(&self, active: &[String]) -> Result<crate::PreparedToolLoadout> {
        let specs = self.tool_specs(active)?;
        let loadout = crate::ToolLoadout {
            declared: specs
                .iter()
                .map(|spec| crate::ToolInfo {
                    spec: spec.clone(),
                    discovery: self.tool_discovery(&spec.name).cloned().unwrap_or_default(),
                })
                .collect(),
            callable: self.nested_tools(active),
        };
        let mut descriptions = std::collections::BTreeMap::new();
        let mut hidden_tools = Vec::new();
        for name in active {
            let changes = self
                .tool(name)
                .ok_or_else(|| CoreError::ToolNotFound(name.clone()))?
                .prepare_loadout(&loadout);
            descriptions.extend(changes.descriptions);
            for name in changes.hidden_declarations {
                if active.contains(&name) && !hidden_tools.contains(&name) {
                    hidden_tools.push(name);
                }
            }
        }
        let declarations: Vec<_> = specs
            .into_iter()
            .map(|mut spec| {
                if let Some(description) = descriptions.remove(&spec.name) {
                    spec.description = description;
                }
                spec
            })
            .collect();
        let tools = declarations
            .iter()
            .filter(|spec| !hidden_tools.contains(&spec.name))
            .cloned()
            .collect();
        Ok(crate::PreparedToolLoadout {
            declarations,
            tools,
            hidden_tools,
        })
    }

    pub fn tool_owner(&self, name: &str) -> Option<&PluginId> {
        self.tools.get(name).map(|(owner, _)| owner)
    }

    pub fn command_owner(&self, name: &str) -> Option<&PluginId> {
        self.command_entry(name).map(|entry| &entry.owner)
    }

    pub fn command_owner_for_source(
        &self,
        source: crate::CommandSource,
        name: &str,
    ) -> Option<&PluginId> {
        self.commands
            .get(&(source, name.to_string()))
            .map(|entry| &entry.owner)
    }

    pub fn provider_owner(&self, id: &ProviderId) -> Option<&PluginId> {
        self.models.provider_owner(id)
    }

    pub fn model_owner(&self, provider: &ProviderId, id: &ModelId) -> Option<&PluginId> {
        self.models.model_owner(provider, id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CommandContext, CommandError, CommandMetadata, CommandOutcome, CommandSource,
        CommandSourceInfo, CommandSourceOrigin, CommandSourceScope, CommandSpec,
    };
    use async_trait::async_trait;

    struct StubCommand {
        name: &'static str,
        description: &'static str,
        source: CommandSource,
    }

    #[async_trait]
    impl Command for StubCommand {
        fn spec(&self) -> CommandSpec {
            CommandSpec {
                name: self.name.to_string(),
                description: self.description.to_string(),
                argument_hint: None,
            }
        }

        fn metadata(&self) -> Option<CommandMetadata> {
            Some(CommandMetadata {
                source: self.source,
                source_info: CommandSourceInfo {
                    path: format!("/{}", self.name),
                    source: "local".to_string(),
                    scope: CommandSourceScope::User,
                    origin: CommandSourceOrigin::TopLevel,
                    base_dir: None,
                    changelog_path: None,
                },
            })
        }

        async fn execute(
            &self,
            _context: CommandContext,
            _arguments: String,
        ) -> std::result::Result<CommandOutcome, CommandError> {
            Ok(CommandOutcome::TransformInput(self.description.to_string()))
        }
    }

    #[test]
    fn commands_allow_cross_source_coexistence_and_reject_same_source_duplicates() {
        let mut builder = RegistriesBuilder::new();
        builder
            .register_command(
                PluginId::new("prompt-templates"),
                Arc::new(StubCommand {
                    name: "review",
                    description: "prompt review",
                    source: CommandSource::Prompt,
                }),
            )
            .expect("register prompt command");
        builder
            .register_command(
                PluginId::new("ext-a"),
                Arc::new(StubCommand {
                    name: "review",
                    description: "extension review",
                    source: CommandSource::Extension,
                }),
            )
            .expect("cross-source extension command may coexist with prompt");

        let duplicate = builder.register_command(
            PluginId::new("ext-b"),
            Arc::new(StubCommand {
                name: "review",
                description: "duplicate extension review",
                source: CommandSource::Extension,
            }),
        );
        assert!(matches!(duplicate, Err(CoreError::DuplicateCommand(name)) if name == "review"));

        let frozen = builder.freeze();
        assert_eq!(
            frozen.command("review").unwrap().spec().description,
            "extension review"
        );
        assert_eq!(
            frozen
                .command_for_source(CommandSource::Prompt, "review")
                .unwrap()
                .spec()
                .description,
            "prompt review"
        );
        assert_eq!(
            frozen.command_owner("review"),
            Some(&PluginId::new("ext-a"))
        );
        assert_eq!(
            frozen.command_owner_for_source(CommandSource::Prompt, "review"),
            Some(&PluginId::new("prompt-templates"))
        );
        assert_eq!(frozen.command_catalog().len(), 2);
        assert_eq!(frozen.command_specs().len(), 1);
        assert_eq!(frozen.command_specs()[0].description, "extension review");
    }

    struct StubTool {
        name: &'static str,
        description: &'static str,
    }

    #[async_trait]
    impl Tool for StubTool {
        fn spec(&self) -> pi_core::ToolSpec {
            pi_core::ToolSpec {
                name: self.name.to_string(),
                label: self.name.to_string(),
                description: self.description.to_string(),
                parameters: pi_core::json::parse_raw_value(br#"{"type":"object"}"#)
                    .expect("valid object schema"),
                output_schema: None,
                constrained_sampling: None,
                execution_mode: crate::ToolExecutionMode::Sequential,
                prompt_snippet: None,
                prompt_guidelines: Vec::new(),
            }
        }

        async fn execute(
            &self,
            _context: crate::ToolContext,
            _tool_call_id: crate::ToolCallId,
            _input: Arc<serde_json::value::RawValue>,
            _updates: crate::ToolUpdateSink,
        ) -> std::result::Result<pi_core::ToolResult, crate::ToolError> {
            Ok(pi_core::ToolResult::text(self.description))
        }
    }

    fn namespace(name: &str) -> crate::ToolNamespace {
        crate::ToolNamespace {
            name: name.to_string(),
            aliases: Vec::new(),
            description: None,
            instructions: None,
        }
    }

    #[test]
    fn tool_override_replaces_existing_tool_in_place_while_regular_register_rejects_duplicates() {
        let mut builder = RegistriesBuilder::new();
        builder
            .register_tool(
                PluginId::new("builtin-a"),
                Arc::new(StubTool {
                    name: "read",
                    description: "builtin read",
                }),
            )
            .expect("register read");
        builder
            .register_tool_with_discovery(
                PluginId::new("builtin-memory"),
                Arc::new(StubTool {
                    name: "memory",
                    description: "builtin memory",
                }),
                crate::ToolDiscovery {
                    namespace: Some(namespace("builtin")),
                    ..Default::default()
                },
            )
            .expect("register memory");
        builder
            .register_tool(
                PluginId::new("builtin-b"),
                Arc::new(StubTool {
                    name: "write",
                    description: "builtin write",
                }),
            )
            .expect("register write");

        let duplicate = builder.register_tool(
            PluginId::new("other-rust-plugin"),
            Arc::new(StubTool {
                name: "memory",
                description: "duplicate memory",
            }),
        );
        assert!(matches!(duplicate, Err(CoreError::DuplicateTool(name)) if name == "memory"));

        builder.register_tool_with_discovery_override(
            PluginId::new("js-extension"),
            Arc::new(StubTool {
                name: "memory",
                description: "override memory",
            }),
            crate::ToolDiscovery {
                namespace: Some(namespace("sikemux")),
                ..Default::default()
            },
        );
        builder.register_tool_override(
            PluginId::new("js-extension"),
            Arc::new(StubTool {
                name: "custom_only",
                description: "new custom tool",
            }),
        );

        let frozen = builder.freeze();
        let active = vec![
            "read".to_string(),
            "memory".to_string(),
            "write".to_string(),
            "custom_only".to_string(),
        ];
        let ordered_names: Vec<String> = frozen
            .nested_tools(&active)
            .into_iter()
            .map(|info| info.spec.name)
            .collect();
        assert_eq!(
            ordered_names,
            vec!["read", "memory", "write", "custom_only"]
        );
        assert_eq!(
            frozen.tool("memory").unwrap().spec().description,
            "override memory"
        );
        assert_eq!(
            frozen.tool_owner("memory"),
            Some(&PluginId::new("js-extension"))
        );
        assert_eq!(
            frozen
                .tool_discovery("memory")
                .and_then(|d| d.namespace.as_ref())
                .map(|ns| ns.name.as_str()),
            Some("sikemux")
        );
        assert_eq!(
            frozen.tool_owner("custom_only"),
            Some(&PluginId::new("js-extension"))
        );
    }
}
