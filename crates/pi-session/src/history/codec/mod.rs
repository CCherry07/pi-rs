//! Private raw session-wire codec prototypes.
//!
//! Production replay and persistence continue to use `history::journal`; this module prepares the
//! depth-independent boundary without changing that behavior in Stage 2.

#![allow(dead_code)]

mod decode;
mod encode;

#[cfg(test)]
use decode::{LineFraming, SessionCodecErrorKind, SessionCodecPolicies, SessionLineCodec};
#[cfg(test)]
use encode::{append_batch_jsonl, encode_noop_stream, write_main_branch_jsonl};

#[cfg(test)]
mod tests;
