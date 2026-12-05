//! Session-layer Coding workspace extensions (`SessionHeader` & `CreateSessionOptions`).

use std::path::PathBuf;

use pi_session::{CreateSessionOptions, HistoryError, SessionHeader};

use crate::{
    WORKSPACE_METADATA_KEY, WORKSPACE_WIRE_CWD_KEY, WorkspaceSpec, decode_wire_cwd,
    decode_workspace_from_header_parts, encode_wire_cwd, encode_workspace_metadata,
    encode_workspace_metadata_value,
};

/// Extension trait attaching Coding workspace codecs onto domain-neutral [`SessionHeader`].
pub trait SessionHeaderWorkspaceExt {
    /// Decodes and strictly validates the header's [`WorkspaceSpec`].
    ///
    /// Returns `Ok(None)` when neither `"pi-rs.workspace"` metadata nor a top-level `"cwd"`
    /// wire field is present (pure non-Coding SDK session).
    fn workspace(&self) -> Result<Option<WorkspaceSpec>, HistoryError>;

    /// Decodes the header's [`WorkspaceSpec`], returning an error if absent or invalid.
    fn require_workspace(&self) -> Result<WorkspaceSpec, HistoryError> {
        self.workspace()?.ok_or_else(|| {
            HistoryError::InvalidPayload(
                "session header does not contain workspace or cwd metadata".into(),
            )
        })
    }

    /// Reads the top-level Pi v4 `"cwd"` wire field if present.
    fn cwd(&self) -> Result<Option<PathBuf>, HistoryError>;

    /// Writes both the top-level Pi v4 `"cwd"` wire field and `"pi-rs.workspace"` metadata
    /// (preserving all unrelated metadata and wire fields).
    fn set_workspace(&mut self, spec: &WorkspaceSpec) -> Result<(), HistoryError>;

    /// Sets only the top-level Pi v4 `"cwd"` wire field (for single-root Pi v4 headers).
    fn set_cwd(&mut self, cwd: impl Into<PathBuf>) -> Result<(), HistoryError>;

    /// Builder-style variant of [`Self::set_workspace`].
    fn with_workspace(mut self, spec: &WorkspaceSpec) -> Result<Self, HistoryError>
    where
        Self: Sized,
    {
        self.set_workspace(spec)?;
        Ok(self)
    }

    /// Builder-style variant of [`Self::set_cwd`].
    fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Result<Self, HistoryError>
    where
        Self: Sized,
    {
        self.set_cwd(cwd)?;
        Ok(self)
    }
}

impl SessionHeaderWorkspaceExt for SessionHeader {
    fn workspace(&self) -> Result<Option<WorkspaceSpec>, HistoryError> {
        decode_workspace_from_header_parts(self.metadata.as_deref(), &self.extra)
            .map_err(|error| HistoryError::InvalidPayload(error.to_string()))
    }

    fn cwd(&self) -> Result<Option<PathBuf>, HistoryError> {
        decode_wire_cwd(&self.extra)
            .map_err(|error| HistoryError::InvalidPayload(error.to_string()))
    }

    fn set_workspace(&mut self, spec: &WorkspaceSpec) -> Result<(), HistoryError> {
        let encoded_cwd = encode_wire_cwd(spec.cwd())
            .map_err(|error| HistoryError::InvalidPayload(error.to_string()))?;
        self.set_wire_field(WORKSPACE_WIRE_CWD_KEY, Some(encoded_cwd))?;
        let encoded_meta = encode_workspace_metadata(spec)
            .map_err(|error| HistoryError::InvalidPayload(error.to_string()))?;
        self.set_metadata_field(WORKSPACE_METADATA_KEY, Some(encoded_meta))
    }

    fn set_cwd(&mut self, cwd: impl Into<PathBuf>) -> Result<(), HistoryError> {
        let cwd = cwd.into();
        let encoded_cwd = encode_wire_cwd(&cwd)
            .map_err(|error| HistoryError::InvalidPayload(error.to_string()))?;
        self.set_wire_field(WORKSPACE_WIRE_CWD_KEY, Some(encoded_cwd))
    }
}

/// Extension trait attaching Coding workspace & `"cwd"` wire fields onto [`CreateSessionOptions`].
pub trait CreateSessionOptionsWorkspaceExt: Sized {
    /// Records `spec` in durable `"pi-rs.workspace"` metadata and sets the Pi v4 `"cwd"` wire field.
    fn with_workspace(self, spec: &WorkspaceSpec) -> Result<Self, HistoryError>;

    /// Sets the Pi v4 `"cwd"` wire field for a single-root Coding session.
    fn with_cwd(self, cwd: impl Into<PathBuf>) -> Result<Self, HistoryError>;
}

impl CreateSessionOptionsWorkspaceExt for CreateSessionOptions {
    fn with_workspace(mut self, spec: &WorkspaceSpec) -> Result<Self, HistoryError> {
        let encoded_cwd = encode_wire_cwd(spec.cwd())
            .map_err(|error| HistoryError::InvalidPayload(error.to_string()))?;
        self.wire_fields
            .insert(WORKSPACE_WIRE_CWD_KEY.to_string(), encoded_cwd);
        let encoded_meta = encode_workspace_metadata_value(spec)
            .map_err(|error| HistoryError::InvalidPayload(error.to_string()))?;
        self.metadata
            .get_or_insert_with(serde_json::Map::new)
            .insert(WORKSPACE_METADATA_KEY.to_string(), encoded_meta);
        Ok(self)
    }

    fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Result<Self, HistoryError> {
        let cwd = cwd.into();
        let encoded_cwd = encode_wire_cwd(&cwd)
            .map_err(|error| HistoryError::InvalidPayload(error.to_string()))?;
        self.wire_fields
            .insert(WORKSPACE_WIRE_CWD_KEY.to_string(), encoded_cwd);
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use pi_session::{CreateSessionOptions, SessionHeader};
    use serde_json::{json, value::RawValue};

    use super::{CreateSessionOptionsWorkspaceExt, SessionHeaderWorkspaceExt};
    use crate::{WorkspaceRoot, WorkspaceRootId, WorkspaceSpec};

    fn raw_json(value: serde_json::Value) -> Arc<RawValue> {
        Arc::from(serde_json::value::to_raw_value(&value).unwrap())
    }

    fn multi_root(path: &Path, extra: &str) -> WorkspaceSpec {
        WorkspaceSpec::new(
            vec![
                WorkspaceRoot::external("primary", "primary", path),
                WorkspaceRoot::external(extra, extra, path.join(extra)),
            ],
            WorkspaceRootId::new("primary"),
            path,
        )
        .unwrap()
    }

    #[test]
    fn workspace_header_metadata_is_strict_and_preserves_other_extensions() {
        let spec = multi_root(Path::new("/app"), "shared");
        let mut header = SessionHeader::new("session");
        assert_eq!(header.workspace().unwrap(), None);

        header.set_cwd("/app").unwrap();
        assert_eq!(
            header.workspace().unwrap(),
            Some(WorkspaceSpec::from_cwd("/app"))
        );

        header.metadata = Some(raw_json(json!({"other": [1, 2]})));
        header.set_workspace(&spec).unwrap();
        assert_eq!(header.workspace().unwrap(), Some(spec.clone()));
        assert_eq!(header.cwd().unwrap(), Some(PathBuf::from("/app")));

        let metadata: serde_json::Value =
            serde_json::from_str(header.metadata.as_ref().unwrap().get()).unwrap();
        assert_eq!(metadata["other"], json!([1, 2]));

        for bad in [
            json!(null),
            json!({"schemaVersion": 2}),
            json!({"schemaVersion": 1, "roots": []}),
        ] {
            header.metadata = Some(raw_json(json!({
                "other": [1, 2],
                "pi-rs.workspace": bad,
            })));
            assert!(header.workspace().is_err());
        }

        header.set_workspace(&spec).unwrap();
        header.set_cwd("/elsewhere").unwrap();
        assert!(header.workspace().is_err());
    }

    #[test]
    fn create_session_options_workspace_ext_populates_wire_cwd_and_metadata() {
        let spec = multi_root(Path::new("/work"), "docs");
        let options = CreateSessionOptions::ephemeral()
            .with_workspace(&spec)
            .unwrap();
        assert!(options.wire_fields.contains_key("cwd"));
        assert!(
            options
                .metadata
                .as_ref()
                .unwrap()
                .contains_key("pi-rs.workspace")
        );
    }
}
