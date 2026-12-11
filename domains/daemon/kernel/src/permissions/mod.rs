//! Unattended permission policy, declarative rules, shell classifier, and durable approval gate.

pub mod approval_types;
pub mod gate_plugin;
mod home_guard;
pub mod policy;
pub mod rules;
pub mod service;
pub mod shell_classifier;
#[cfg(test)]
mod tests;

pub use approval_types::{
    APPROVAL_GATE_PLUGIN_ID, ApprovalGrant, ApprovalResolution, ApprovalStatus,
    DEFAULT_APPROVAL_GRANT_TTL_MS, DEFAULT_PENDING_APPROVAL_TTL_MS,
    DEFAULT_SESSION_APPROVAL_GRANT_TTL_MS, InlineApprovalDecision, InlineApprovalRequest,
    InlineApprover, InlineApproverGuard, PendingApproval, RulePersister,
    SESSION_TOOL_WILDCARD_HASH, resume_prompt_for_approval_resolution,
};
pub use gate_plugin::ApprovalGatePlugin;
pub use policy::{
    PolicyDecision, RiskClassifier, UnattendedPolicy, detect_builtin_high_risk, suggest_allow_rule,
};
#[cfg(test)]
pub(crate) use rules::canonical_args_hash_str;
pub use rules::{
    OwnerPermissionMode, PermissionConfig, PermissionRule, PermissionRuleCounts, PermissionRuleSet,
    canonical_args_hash, canonical_json_string,
};
#[cfg(test)]
pub(crate) use service::DeferApprovalParams;
pub use service::{ApprovalService, ApprovalStore};
pub use shell_classifier::is_safe_readonly_shell_command;
