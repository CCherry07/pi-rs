//! Daemon-level touchpoint channel contracts and atomic generation driver.
//!
//! `pi_plugin::channel` stays strictly free of HTTP, WebSocket, SQLite, and vendor crates.
//! Concrete transport adapters (such as Phase 1's loopback webhook or external `cdylib` IM
//! plugins) implement [`ChannelPlugin`], while daemon hosts implement [`InboxSink`] and drive
//! singleton channel lifecycles through [`ChannelPluginDriver`].

mod driver;
mod types;

pub use driver::{
    ChannelDiagnostic, ChannelDriverError, ChannelPluginDriver, ChannelPluginFactory,
};
pub use types::{
    ApprovalAction, ChannelCapabilities, ChannelDeliveryError, ChannelPlugin, ChannelPrincipal,
    ChannelRuntimeContext, ControlAction, InboundAttachment, InboundEnvelope, InboundKind,
    InboxAdmitError, InboxReceipt, InboxSink, LiveProgressTarget, OutboundActionButton,
    OutboundAttachment, OutboundAttachmentKind, OutboundButtonStyle, OutboundDelivery,
    OutboundLevel, OutboundReceipt, ReplyPolicy, RunProgressStage, RunProgressView,
    ThreadContextMessage, ThreadKey,
};
