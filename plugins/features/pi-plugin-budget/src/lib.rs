#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Self-contained ABI 45 spend budget gate plugin for `pi-rs`.

pub mod clock;
pub mod command;
pub mod config;
pub mod plugin;
pub mod service;
pub mod store;
pub mod subscription;
pub mod window;

pub use clock::{Clock, ManualClock, SystemClock};
pub use command::BudgetCommand;
#[cfg(feature = "sqlite")]
pub use config::FileBudgetConfigStore;
pub use config::{
    BudgetConfig, BudgetConfigStore, BudgetRule, ConfigLoadState, InMemoryBudgetConfigStore,
    UnpricedPolicy, WindowDuration, WindowRule,
};
pub use plugin::{BudgetPlugin, BudgetPluginOptions};
pub use service::{
    BudgetAlert, BudgetAlertSink, BudgetCheckRequest, BudgetPostUsageOutcome, BudgetRejection,
    BudgetService,
};
#[cfg(feature = "sqlite")]
pub use store::SqliteBudgetStore;
pub use store::{
    AlertKind, BudgetStore, CalibrationEntry, FailingBudgetStore, InMemoryBudgetStore,
    ProviderOriginBreakdown, SpendEvent,
};
#[cfg(feature = "sqlite")]
pub use subscription::AgentDirSubscriptionClassifier;
pub use subscription::{
    FnSubscriptionClassifier, StaticSubscriptionClassifier, SubscriptionClassifier,
    is_static_subscription_provider,
};
pub use window::{
    ActiveCycle, BudgetTimezone, ResolvedCycle, resolve_rule_cycle, resolve_timezone,
};

/// Canonical plugin identifier for `pi-plugin-budget`.
pub const BUDGET_PLUGIN_ID: &str = "pi-plugin-budget";
