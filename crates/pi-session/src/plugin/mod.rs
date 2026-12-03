//! Session lifecycle values are defined by pi-plugin.
pub use pi_plugin::{
    PluginError, SessionBeforeCompactEvent, SessionBeforeCompactResult, SessionBeforeForkEvent,
    SessionBeforeForkResult, SessionBeforeSwitchEvent, SessionBeforeSwitchResult,
    SessionBeforeTreeEvent, SessionBeforeTreeResult, SessionCompactEvent,
    SessionCompactFailedEvent, SessionForkPosition, SessionHook, SessionIdentity,
    SessionInfoChangedEvent, SessionPluginContext, SessionShutdownEvent, SessionShutdownReason,
    SessionStartEvent, SessionStartReason, SessionSwitchReason, SessionTreeEvent,
    SessionTreeSummary, TreePreparation,
};

mod context;
mod models;
mod session;
mod ui;
pub use context::{
    PiPluginContext, PluginContextBinding, PluginMcpMutation, PluginMcpMutationAccess,
    PluginProviderAuthAccess, PluginProviderMutation, PluginProviderMutationAccess, PluginUiBridge,
};
