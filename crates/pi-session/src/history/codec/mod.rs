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
use encode::{
    append_batch_jsonl, append_batch_jsonl_with_clock, encode_noop_stream,
    encode_noop_stream_with_clock, write_main_branch_jsonl, write_main_branch_jsonl_with_clock,
    write_main_branch_jsonl_with_fault,
};

#[cfg(test)]
mod tests;
