#![forbid(unsafe_code)]
#![warn(unreachable_pub)]

//! Pi-compatible current-format settings loading and persistence.
//!
//! The manager keeps raw JSON documents so newer and UI-only fields survive
//! writes, while callers consume an immutable, typed snapshot for one runtime
//! generation. Historical setting names and migrations are intentionally not
//! supported.

mod compaction;
mod document;
mod error;
mod manager;
mod model;
mod schema;
mod snapshot;
mod store;

pub use compaction::{CompactionSettingError, CompactionTokenSettings};
pub use error::{SettingsDiagnostic, SettingsDiagnosticKind, SettingsError};
pub use manager::SettingsManager;
pub use model::{
    BranchSummarySettings, CodemodeModeSetting, CodemodeSettings, CompactionSettings,
    DefaultProjectTrust, DoubleEscapeActionSetting, FeatureSettings, FeatureSettingsPatch,
    FullscreenExitOutputSetting, FullscreenScrollbarSetting, ImageSettings, MarkdownSettings,
    MermaidModeSetting, PackageFilter, PackageSource, PresentationDensitySetting,
    PresentationIconSetSetting, ProviderRetrySettings, QueueModeSetting, QuietStartupSetting,
    RetrySettings, SessionPreference, SettingsContext, SettingsScope, SettingsValues,
    TerminalSettings, ThinkingBudgetsSettings, ThinkingLevelSetting, TidySettings,
    TidySettingsPatch, TidyStyleSetting, TransportSetting, TreeFilterModeSetting, TuiModeSetting,
    UiSettingUpdate, WorkspaceSettingsOverlay,
};
pub use schema::{SETTINGS_SCHEMA_FILE_NAME, settings_json_schema};
pub use snapshot::SettingsSnapshot;
