use std::collections::BTreeMap;

use indexmap::IndexMap;
use rmcp::transport::auth::{AuthError, StoredAuthorizationState, StoredCredentials};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, Error as _, MapAccess, Visitor},
};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
struct SecretString(String);

impl SecretString {
    fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

#[derive(Clone, Serialize)]
pub(crate) struct StoredTokenRecord {
    access_token: SecretString,
    token_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_in: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_token: Option<SecretString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(flatten)]
    vendor_fields: IndexMap<String, Box<RawValue>>,
}

impl<'de> Deserialize<'de> for StoredTokenRecord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TokenVisitor;

        impl<'de> Visitor<'de> for TokenVisitor {
            type Value = StoredTokenRecord;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an OAuth token record")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut access_token = None;
                let mut token_type = None;
                let mut expires_in = None;
                let mut refresh_token = None;
                let mut scope = None;
                let mut vendor_fields = IndexMap::new();
                while let Some(name) = map.next_key::<String>()? {
                    match name.as_str() {
                        "access_token" => {
                            if access_token.is_some() {
                                return Err(A::Error::duplicate_field("access_token"));
                            }
                            access_token = Some(map.next_value()?);
                        }
                        "token_type" => {
                            if token_type.is_some() {
                                return Err(A::Error::duplicate_field("token_type"));
                            }
                            token_type = Some(map.next_value()?);
                        }
                        "expires_in" => {
                            if expires_in.is_some() {
                                return Err(A::Error::duplicate_field("expires_in"));
                            }
                            expires_in = Some(map.next_value::<Option<u64>>()?);
                        }
                        "refresh_token" => {
                            if refresh_token.is_some() {
                                return Err(A::Error::duplicate_field("refresh_token"));
                            }
                            refresh_token = Some(map.next_value::<Option<SecretString>>()?);
                        }
                        "scope" => {
                            if scope.is_some() {
                                return Err(A::Error::duplicate_field("scope"));
                            }
                            scope = Some(map.next_value::<Option<String>>()?);
                        }
                        _ => {
                            let value = map.next_value::<Box<RawValue>>()?;
                            vendor_fields.insert(name, value);
                        }
                    }
                }
                Ok(StoredTokenRecord {
                    access_token: access_token
                        .ok_or_else(|| A::Error::missing_field("access_token"))?,
                    token_type: token_type.ok_or_else(|| A::Error::missing_field("token_type"))?,
                    expires_in: expires_in.flatten(),
                    refresh_token: refresh_token.flatten(),
                    scope: scope.flatten(),
                    vendor_fields,
                })
            }
        }

        deserializer.deserialize_map(TokenVisitor)
    }
}

impl std::fmt::Debug for StoredTokenRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoredTokenRecord")
            .field("access_token", &"[REDACTED]")
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("scope", &self.scope)
            .field(
                "vendor_fields",
                &self.vendor_fields.keys().collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl StoredTokenRecord {
    pub(crate) fn access_token(&self) -> &str {
        self.access_token.expose()
    }

    pub(crate) fn refresh_token(&self) -> Option<&str> {
        self.refresh_token.as_ref().map(SecretString::expose)
    }

    pub(crate) fn expires_in(&self) -> Option<u64> {
        self.expires_in
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCredentialsRecord {
    client_id: String,
    token_response: Option<StoredTokenRecord>,
    #[serde(default)]
    granted_scopes: Vec<String>,
    #[serde(default)]
    token_received_at: Option<u64>,
    #[serde(default)]
    issuer: Option<String>,
}

impl std::fmt::Debug for StoredCredentialsRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoredCredentialsRecord")
            .field("client_id", &self.client_id)
            .field(
                "token_response",
                &self.token_response.as_ref().map(|_| "[REDACTED]"),
            )
            .field("granted_scopes", &self.granted_scopes)
            .field("token_received_at", &self.token_received_at)
            .field("issuer", &self.issuer)
            .finish()
    }
}

impl StoredCredentialsRecord {
    pub(crate) fn from_tokens(
        client_id: String,
        tokens: super::McpOAuthTokens,
        granted_scopes: Vec<String>,
        token_received_at: Option<u64>,
    ) -> Self {
        Self {
            client_id,
            token_response: Some(StoredTokenRecord {
                access_token: SecretString(tokens.access_token),
                token_type: tokens.token_type.to_ascii_lowercase(),
                expires_in: tokens.expires_in,
                refresh_token: tokens.refresh_token.map(SecretString),
                scope: tokens.scope,
                vendor_fields: IndexMap::new(),
            }),
            granted_scopes,
            token_received_at,
            issuer: None,
        }
    }

    pub(crate) fn token_response(&self) -> Option<&StoredTokenRecord> {
        self.token_response.as_ref()
    }

    pub(crate) fn token_received_at(&self) -> Option<u64> {
        self.token_received_at
    }

    pub(crate) fn granted_scopes(&self) -> Vec<String> {
        let mut scopes = self.granted_scopes.clone();
        if let Some(token_scope) = self
            .token_response
            .as_ref()
            .and_then(|token| token.scope.as_deref())
        {
            for item in token_scope.split_whitespace() {
                if !scopes.iter().any(|existing| existing == item) {
                    scopes.push(item.to_owned());
                }
            }
        }
        scopes
    }

    #[cfg(test)]
    pub(crate) fn revision(&self) -> Result<[u8; 32], AuthError> {
        credential_revision(Some(self))
    }

    pub(crate) fn from_rmcp(credentials: &StoredCredentials) -> Result<Self, AuthError> {
        project(credentials)
    }

    pub(crate) fn into_rmcp(self) -> Result<StoredCredentials, AuthError> {
        project(&self)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredAuthorizationRecord {
    pkce_verifier: SecretString,
    csrf_token: SecretString,
    #[serde(default)]
    expected_issuer: Option<String>,
    #[serde(default)]
    require_issuer: bool,
    created_at: u64,
    #[serde(default)]
    requested_scopes: Vec<String>,
}

impl std::fmt::Debug for StoredAuthorizationRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoredAuthorizationRecord")
            .field("pkce_verifier", &"[REDACTED]")
            .field("csrf_token", &"[REDACTED]")
            .field("expected_issuer", &self.expected_issuer)
            .field("require_issuer", &self.require_issuer)
            .field("created_at", &self.created_at)
            .field("requested_scopes", &self.requested_scopes)
            .finish()
    }
}

impl StoredAuthorizationRecord {
    pub(crate) fn from_rmcp(state: &StoredAuthorizationState) -> Result<Self, AuthError> {
        project(state)
    }

    pub(crate) fn into_rmcp(self) -> Result<StoredAuthorizationState, AuthError> {
        project(&self)
    }
}

pub(super) const STORE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AuthDocument {
    version: u32,
    pub(super) servers: BTreeMap<String, ServerAuthState>,
}

impl Default for AuthDocument {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            servers: BTreeMap::new(),
        }
    }
}

impl AuthDocument {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        let document: Self = serde_json::from_slice(bytes)?;
        if document.has_current_version() {
            Ok(document)
        } else {
            Err(<serde_json::Error as serde::de::Error>::custom(
                "unsupported MCP credential document version",
            ))
        }
    }

    pub(super) fn has_current_version(&self) -> bool {
        self.version == STORE_VERSION
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ServerAuthState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) credentials: Option<StoredCredentialsRecord>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) pending: BTreeMap<String, StoredAuthorizationRecord>,
}

pub(crate) fn credential_revision(
    credentials: Option<&StoredCredentialsRecord>,
) -> Result<[u8; 32], AuthError> {
    serde_json::to_vec(&credentials)
        .map(|bytes| Sha256::digest(bytes).into())
        .map_err(|_| AuthError::CredentialStoreError("MCP OAuth credential revision failed".into()))
}

fn project<T: Serialize, U: DeserializeOwned>(value: &T) -> Result<U, AuthError> {
    let bytes = serde_json::to_vec(value).map_err(|_| {
        AuthError::CredentialStoreError("MCP OAuth credential projection failed".into())
    })?;
    serde_json::from_slice(&bytes).map_err(|_| {
        AuthError::CredentialStoreError("MCP OAuth credential projection failed".into())
    })
}

#[cfg(test)]
pub(super) const LATEST_DOCUMENT: &str = r#"{
  "version": 1,
  "servers": {
    "alpha|https://server.example/mcp": {
      "credentials": {
        "client_id": "client-one",
        "token_response": {
          "access_token": "access-secret",
          "token_type": "bearer",
          "expires_in": 3600,
          "refresh_token": "refresh-secret",
          "scope": "alpha beta",
          "vendor_z": 1.00,
          "vendor_a": "opaque"
        },
        "granted_scopes": [
          "alpha",
          "beta"
        ],
        "token_received_at": 1700000000,
        "issuer": "https://issuer.example/"
      },
      "pending": {
        "csrf-b": {
          "pkce_verifier": "pkce-secret",
          "csrf_token": "csrf-secret",
          "expected_issuer": "https://issuer.example/",
          "require_issuer": true,
          "created_at": 1700000001,
          "requested_scopes": [
            "alpha",
            "beta"
          ]
        }
      }
    },
    "zeta|https://other.example/mcp": {}
  }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_document_rejects_missing_version() {
        assert!(AuthDocument::parse(br#"{"servers":{}}"#).is_err());
    }

    #[test]
    fn credential_document_rejects_non_v1_version() {
        for version in [0, 2, u32::MAX] {
            let raw = format!(r#"{{"version":{version},"servers":{{}}}}"#);
            assert!(AuthDocument::parse(raw.as_bytes()).is_err(), "{version}");
        }
    }

    #[test]
    fn credential_document_rejects_unversioned_or_foreign_shapes() {
        for raw in [
            r#"{}"#,
            r#"{"version":1,"servers":{},"foreign":true}"#,
            r#"{"version":1,"servers":{"server":{"foreign":true}}}"#,
            r#"{"version":1,"servers":{"server":{"credentials":{"client_id":"id","foreign":true}}}}"#,
            r#"{"version":1,"servers":{"server":{"pending":{"state":{"pkce_verifier":"p","csrf_token":"c","created_at":1,"foreign":true}}}}}"#,
        ] {
            assert!(AuthDocument::parse(raw.as_bytes()).is_err(), "{raw}");
        }
    }

    #[test]
    fn credential_document_v1_golden_round_trip_preserves_vendor_fields_and_pending_state() {
        let document = AuthDocument::parse(LATEST_DOCUMENT.as_bytes()).unwrap();
        let encoded = serde_json::to_vec_pretty(&document).unwrap();
        let decoded = AuthDocument::parse(&encoded).unwrap();
        let encoded_again = serde_json::to_vec_pretty(&decoded).unwrap();
        assert_eq!(encoded, encoded_again);
        let text = String::from_utf8(encoded).unwrap();
        assert!(text.find("vendor_z").unwrap() < text.find("vendor_a").unwrap());
        assert!(text.contains("pkce_verifier"));
        assert!(text.contains("requested_scopes"));
    }

    #[test]
    fn credential_document_version_one_round_trips_without_rmcp_projection() {
        let document = AuthDocument::parse(LATEST_DOCUMENT.as_bytes()).unwrap();
        let encoded = serde_json::to_vec(&document).unwrap();
        assert!(AuthDocument::parse(&encoded).unwrap().has_current_version());
    }

    #[test]
    fn latest_document_preserves_raw_vendor_values_and_order() {
        let document: AuthDocument = serde_json::from_str(LATEST_DOCUMENT).unwrap();
        let mut bytes = serde_json::to_vec_pretty(&document).unwrap();
        bytes.push(b'\n');
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("\"vendor_z\": 1.00"));
        assert!(text.find("\"vendor_z\"").unwrap() < text.find("\"vendor_a\"").unwrap());
    }

    #[test]
    fn credential_revision_changes_with_the_private_record() {
        let document: AuthDocument = serde_json::from_str(LATEST_DOCUMENT).unwrap();
        let mut credentials = document.servers["alpha|https://server.example/mcp"]
            .credentials
            .clone()
            .unwrap();
        let before = credentials.revision().unwrap();
        credentials.token_response.as_mut().unwrap().access_token = SecretString("rotated".into());
        assert_ne!(before, credentials.revision().unwrap());
    }

    #[test]
    fn private_debug_redacts_credential_and_authorization_secrets() {
        let document: AuthDocument = serde_json::from_str(LATEST_DOCUMENT).unwrap();
        let server = &document.servers["alpha|https://server.example/mcp"];
        let debug = format!("{:?} {:?}", server.credentials, server.pending);
        assert!(!debug.contains("access-secret"));
        assert!(!debug.contains("refresh-secret"));
        assert!(!debug.contains("pkce-secret"));
        assert!(!debug.contains("csrf-secret"));
    }

    #[test]
    fn document_without_the_current_schema_version_is_rejected() {
        let unversioned = LATEST_DOCUMENT.replacen("  \"version\": 1,\n", "", 1);
        assert!(serde_json::from_str::<AuthDocument>(&unversioned).is_err());
    }
}
