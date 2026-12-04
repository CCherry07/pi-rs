//! Built-in provider composition, catalog refresh, and transactional dynamic overlays.

mod builtin;
mod dynamic;
mod refresh;
#[cfg(test)]
mod tests;

pub(crate) use builtin::BuiltinProviderSet;
pub(crate) use dynamic::{
    DynamicProviderCandidate, DynamicProviderOverlay, DynamicProviderPreparation,
};
