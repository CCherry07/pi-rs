#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Self-contained ABI 45 spend budget gate plugin for `pi-rs`.

pub mod clock;
pub mod config;
pub mod window;

pub use clock::{Clock, ManualClock, SystemClock};
pub use config::{BudgetConfig, BudgetRule, UnpricedPolicy, WindowDuration, WindowRule};
pub use window::{
    ActiveCycle, BudgetTimezone, ResolvedCycle, resolve_rule_cycle, resolve_timezone,
};

/// Canonical plugin identifier for `pi-plugin-budget`.
pub const BUDGET_PLUGIN_ID: &str = "pi-plugin-budget";
