//! Coding-specific session adapters selected by each product generation.

mod compaction;
mod shell;

pub use compaction::CodingCompactionPolicy;
pub use shell::CodingShellExecutor;
