use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .to_path_buf()
}

fn compile_fixture(name: &str, source: &str) -> std::process::Output {
    let root = workspace_root();
    let fixture = std::env::temp_dir().join(format!(
        "pi-core-json-contract-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&fixture);
    fs::create_dir_all(fixture.join("src")).unwrap();
    fs::write(
        fixture.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dependencies]\npi-core = {{ path = {:?} }}\nserde = \"1\"\nserde_json = \"1\"\n",
            root.join("crates/pi-core")
        ),
    )
    .unwrap();
    fs::write(fixture.join("src/main.rs"), source).unwrap();

    let output = Command::new(env!("CARGO"))
        .args(["check", "--offline", "--quiet"])
        .current_dir(&fixture)
        .env("CARGO_TARGET_DIR", fixture.join("target"))
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(fixture);
    output
}

#[test]
fn untrusted_boundaries_have_no_default_policy() {
    let output = compile_fixture(
        "json-policy-must-be-named",
        "use pi_core::json::JsonPolicy;\nfn main() { let _ = JsonPolicy::default(); }\n",
    );
    assert!(
        !output.status.success(),
        "JsonPolicy unexpectedly implements Default"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("default"), "{stderr}");
}

#[test]
fn struson_features_and_public_api_remain_private() {
    let root = workspace_root();
    let metadata = Command::new(env!("CARGO"))
        .args(["metadata", "--format-version", "1"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(metadata.status.success());
    let metadata: serde_json::Value = serde_json::from_slice(&metadata.stdout).unwrap();

    let packages = metadata["packages"].as_array().unwrap();
    let struson = packages
        .iter()
        .filter(|package| package["name"] == "struson")
        .collect::<Vec<_>>();
    assert_eq!(struson.len(), 1, "expected exactly one Struson package");
    assert_eq!(struson[0]["version"], "0.8.0");

    let package_id = struson[0]["id"].as_str().unwrap();
    let node = metadata["resolve"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == package_id)
        .unwrap();
    let features = node["features"].as_array().unwrap();
    assert!(
        features.is_empty(),
        "unexpected Struson features: {features:?}"
    );

    let json_dir = root.join("crates/pi-core/src/json");
    for entry in fs::read_dir(&json_dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|value| value.to_str()) == Some("rs") {
            let source = fs::read_to_string(&path).unwrap();
            assert!(
                !source.contains("struson::"),
                "Struson leaked outside the private backend: {}",
                path.display()
            );
        }
    }

    let output = compile_fixture(
        "json-backend-must-be-private",
        "use pi_core::json::backend;\nfn main() {}\n",
    );
    assert!(
        !output.status.success(),
        "JSON backend unexpectedly became public"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("private"),
        "privacy failure was not proven: {stderr}"
    );
}

#[test]
fn validation_backend_does_not_materialize_scalar_strings() {
    let backend =
        fs::read_to_string(workspace_root().join("crates/pi-core/src/json/backend/struson.rs"))
            .unwrap();
    for allocating_call in [".next_name()", ".next_str()", ".next_number_as_str()"] {
        assert!(
            !backend.contains(allocating_call),
            "validation backend uses allocating Struson convenience method {allocating_call}"
        );
    }
}

#[test]
fn json_document_rejects_recursive_dom_convenience_traits_and_conversion() {
    let forbidden = [
        (
            "json-document-partial-eq",
            "use pi_core::json::JsonDocument;\nfn require<T: PartialEq>() {}\nfn main() { require::<JsonDocument>(); }\n",
        ),
        (
            "json-document-deref",
            "use pi_core::json::JsonDocument;\nfn require<T: std::ops::Deref>() {}\nfn main() { require::<JsonDocument>(); }\n",
        ),
        (
            "json-document-index",
            "use pi_core::json::JsonDocument;\nfn require<T: std::ops::Index<&'static str>>() {}\nfn main() { require::<JsonDocument>(); }\n",
        ),
        (
            "json-document-serialize",
            "use pi_core::json::JsonDocument;\nfn require<T: serde::Serialize>() {}\nfn main() { require::<JsonDocument>(); }\n",
        ),
        (
            "json-document-deserialize",
            "use pi_core::json::JsonDocument;\nfn require<T>() where for<'de> T: serde::Deserialize<'de> {}\nfn main() { require::<JsonDocument>(); }\n",
        ),
        (
            "json-document-to-value",
            "use pi_core::json::JsonDocument;\nfn forbidden(document: &JsonDocument) { let _: serde_json::Value = document.to_value(); }\nfn main() {}\n",
        ),
    ];

    for (name, source) in forbidden {
        let output = compile_fixture(name, source);
        assert!(
            !output.status.success(),
            "{name} unexpectedly compiled; JsonDocument gained a forbidden recursive-DOM API"
        );
    }
}
