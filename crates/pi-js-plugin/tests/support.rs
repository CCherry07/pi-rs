#![allow(dead_code)]

use std::sync::Arc;

use serde_json::Value;
use serde_json::value::RawValue;

pub fn raw_json(value: Value) -> Arc<RawValue> {
    let bytes = serde_json::to_vec(&value).expect("test JSON must serialize");
    pi_core::json::parse_raw_value(&bytes).expect("serialized test JSON must be valid")
}

pub fn raw_json_text(value: &str) -> Arc<RawValue> {
    pi_core::json::parse_raw_value(value.as_bytes()).expect("test JSON must be valid")
}

pub fn raw_option_text(value: Option<&Arc<RawValue>>) -> Option<&str> {
    value.map(|value| value.get())
}
