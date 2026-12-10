#![cfg(feature = "loader")]

use pi_plugin::native::NATIVE_PLUGIN_ABI_VERSION;
use pi_plugin_manager::loader::{NativePluginError, NativePluginLoader, NativePluginLoaderOptions};

#[test]
fn same_abi_stale_fingerprint_is_rejected_before_rust_constructor_lookup() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("stale.rs");
    // Deliberately export only the stable C descriptor. Looking up the missing
    // Rust provider constructor would prove the fingerprint gate ran too late.
    std::fs::write(&source, format!(r#"
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Bytes {{ ptr: *const u8, len: usize }}
unsafe impl Sync for Bytes {{}}
impl Bytes {{ const fn text(s: &'static str) -> Self {{ Self {{ ptr: s.as_ptr(), len: s.len() }} }} }}
#[repr(C)]
pub struct Descriptor {{ abi: u32, kind: u32, id: Bytes, version: Bytes, fingerprint: Bytes, ratatui_abi: u32, ratatui_fingerprint: Bytes, ratatui_layout_hash: u64, channel_abi: u32 }}
static DESCRIPTOR: Descriptor = Descriptor {{
    abi: {NATIVE_PLUGIN_ABI_VERSION}, kind: 2,
    id: Bytes::text("stale-provider"), version: Bytes::text("0.1.0"),
    fingerprint: Bytes::text("before-raw-value-contracts"),
    ratatui_abi: 0,
    ratatui_fingerprint: Bytes::text(""),
    ratatui_layout_hash: 0,
    channel_abi: 0,
}};
#[unsafe(no_mangle)]
pub extern "C" fn pi_plugin_descriptor_v1() -> *const Descriptor {{ &DESCRIPTOR }}
"#)).unwrap();
    let artifact = temp.path().join(format!(
        "{}stale_provider{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    let compiled =
        std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .args(["--edition=2024", "--crate-type=cdylib"])
            .arg(&source)
            .arg("-o")
            .arg(&artifact)
            .output()
            .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let mut options = NativePluginLoaderOptions::new(temp.path(), temp.path().join("agent"));
    options.explicit_paths.push(artifact);
    let error = match NativePluginLoader::new(options).discover() {
        Ok(_) => panic!("stale native provider loaded"),
        Err(error) => error,
    };
    assert!(
        matches!(error, NativePluginError::BuildMismatch { actual, expected, .. }
        if actual == "before-raw-value-contracts" && expected == pi_plugin::native::BUILD_FINGERPRINT)
    );
}

#[test]
fn rejects_mismatched_abi_before_resolving_v37_constructor() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("old_abi.rs");
    let old_abi = NATIVE_PLUGIN_ABI_VERSION - 1;
    std::fs::write(
        &source,
        format!(
            r#"
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Bytes {{ ptr: *const u8, len: usize }}
unsafe impl Sync for Bytes {{}}
impl Bytes {{ const fn text(s: &'static str) -> Self {{ Self {{ ptr: s.as_ptr(), len: s.len() }} }} }}
#[repr(C)]
pub struct Descriptor {{ abi: u32, kind: u32, id: Bytes, version: Bytes, fingerprint: Bytes }}
static DESCRIPTOR: Descriptor = Descriptor {{
    abi: {old_abi}, kind: 2,
    id: Bytes::text("old-abi-provider"), version: Bytes::text("0.1.0"),
    fingerprint: Bytes::text("{fingerprint}"),
}};
#[unsafe(no_mangle)]
pub extern "C" fn pi_plugin_descriptor_v1() -> *const Descriptor {{ &DESCRIPTOR }}
"#,
            fingerprint = pi_plugin::native::BUILD_FINGERPRINT,
        ),
    )
    .unwrap();
    let artifact = temp.path().join(format!(
        "{}old_abi_provider{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    let compiled =
        std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .args(["--edition=2024", "--crate-type=cdylib"])
            .arg(&source)
            .arg("-o")
            .arg(&artifact)
            .output()
            .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let mut options = NativePluginLoaderOptions::new(temp.path(), temp.path().join("agent"));
    options.explicit_paths.push(artifact);
    let error = match NativePluginLoader::new(options).discover() {
        Ok(_) => panic!("old ABI provider loaded"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        NativePluginError::AbiMismatch {
            expected: NATIVE_PLUGIN_ABI_VERSION,
            actual,
            ..
        } if actual == old_abi
    ));
}

#[cfg(feature = "ratatui")]
#[test]
fn stale_ratatui_fingerprint_is_rejected_before_constructor_lookup() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("stale_ratatui.rs");
    std::fs::write(
        &source,
        format!(
            r#"
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Bytes {{ ptr: *const u8, len: usize }}
unsafe impl Sync for Bytes {{}}
impl Bytes {{ const fn text(s: &'static str) -> Self {{ Self {{ ptr: s.as_ptr(), len: s.len() }} }} }}
#[repr(C)]
pub struct Descriptor {{ abi: u32, kind: u32, id: Bytes, version: Bytes, fingerprint: Bytes, ratatui_abi: u32, ratatui_fingerprint: Bytes, ratatui_layout_hash: u64, channel_abi: u32 }}
static DESCRIPTOR: Descriptor = Descriptor {{
    abi: {NATIVE_PLUGIN_ABI_VERSION}, kind: 1,
    id: Bytes::text("stale-ratatui-plugin"), version: Bytes::text("0.1.0"),
    fingerprint: Bytes::text("{fingerprint}"),
    ratatui_abi: {ratatui_abi},
    ratatui_fingerprint: Bytes::text("stale-ratatui-build"),
    ratatui_layout_hash: 0,
    channel_abi: 0,
}};
#[unsafe(no_mangle)]
pub extern "C" fn pi_plugin_descriptor_v1() -> *const Descriptor {{ &DESCRIPTOR }}
"#,
            fingerprint = pi_plugin::native::BUILD_FINGERPRINT,
            ratatui_abi = pi_plugin::native::RATATUI_PLUGIN_ABI_VERSION,
        ),
    )
    .unwrap();
    let artifact = temp.path().join(format!(
        "{}stale_ratatui{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    let compiled =
        std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .args(["--edition=2024", "--crate-type=cdylib"])
            .arg(&source)
            .arg("-o")
            .arg(&artifact)
            .output()
            .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let mut options = NativePluginLoaderOptions::new(temp.path(), temp.path().join("agent"));
    options.explicit_paths.push(artifact);
    let error = match NativePluginLoader::new(options).discover() {
        Ok(_) => panic!("stale Ratatui native plugin loaded"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        NativePluginError::RatatuiBuildMismatch { actual, expected, .. }
        if actual == "stale-ratatui-build" && expected == pi_plugin::native::RATATUI_BUILD_FINGERPRINT
    ));
}

#[test]
fn mismatched_channel_abi_is_rejected_before_constructor_lookup() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("bad_channel_abi.rs");
    let bad_channel_abi = pi_plugin::native::CHANNEL_PLUGIN_ABI_VERSION + 99;
    std::fs::write(
        &source,
        format!(
            r#"
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Bytes {{ ptr: *const u8, len: usize }}
unsafe impl Sync for Bytes {{}}
impl Bytes {{ const fn text(s: &'static str) -> Self {{ Self {{ ptr: s.as_ptr(), len: s.len() }} }} }}
#[repr(C)]
pub struct Descriptor {{ abi: u32, kind: u32, id: Bytes, version: Bytes, fingerprint: Bytes, ratatui_abi: u32, ratatui_fingerprint: Bytes, ratatui_layout_hash: u64, channel_abi: u32 }}
static DESCRIPTOR: Descriptor = Descriptor {{
    abi: {NATIVE_PLUGIN_ABI_VERSION}, kind: 3,
    id: Bytes::text("bad-channel"), version: Bytes::text("0.1.0"),
    fingerprint: Bytes::text("{fingerprint}"),
    ratatui_abi: 0,
    ratatui_fingerprint: Bytes::text(""),
    ratatui_layout_hash: 0,
    channel_abi: {bad_channel_abi},
}};
#[unsafe(no_mangle)]
pub extern "C" fn pi_plugin_descriptor_v1() -> *const Descriptor {{ &DESCRIPTOR }}
"#,
            fingerprint = pi_plugin::native::BUILD_FINGERPRINT,
        ),
    )
    .unwrap();
    let artifact = temp.path().join(format!(
        "{}bad_channel_abi{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    let compiled =
        std::process::Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .args(["--edition=2024", "--crate-type=cdylib"])
            .arg(&source)
            .arg("-o")
            .arg(&artifact)
            .output()
            .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let mut options = NativePluginLoaderOptions::new(temp.path(), temp.path().join("agent"));
    options.explicit_paths.push(artifact);
    let error = match NativePluginLoader::new(options).discover() {
        Ok(_) => panic!("mismatched Channel ABI plugin loaded"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        NativePluginError::ChannelAbiMismatch {
            expected: pi_plugin::native::CHANNEL_PLUGIN_ABI_VERSION,
            actual,
            ..
        } if actual == bad_channel_abi
    ));
}
