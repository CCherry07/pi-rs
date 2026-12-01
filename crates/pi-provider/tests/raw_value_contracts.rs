use std::collections::BTreeMap;
use std::sync::Arc;

use pi_core::json::parse_raw_value;
use pi_provider::{CredentialKind, ProviderCredential};
use serde_json::value::RawValue;

fn assert_raw_map(_: &BTreeMap<String, Arc<RawValue>>) {}

#[test]
fn provider_credential_metadata_uses_raw_values() {
    let credential = ProviderCredential {
        secret: "fixture".into(),
        kind: CredentialKind::ApiKey,
        metadata: BTreeMap::from([(
            "vendor".into(),
            parse_raw_value(br#"{ "n": 1e+02, "n": 2 }"#).unwrap(),
        )]),
    };

    assert_raw_map(&credential.metadata);
    assert_eq!(
        credential.metadata["vendor"].get(),
        r#"{ "n": 1e+02, "n": 2 }"#
    );
}
