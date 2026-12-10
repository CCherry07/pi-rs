#![deny(unsafe_op_in_unsafe_fn)]

use std::collections::{HashMap, HashSet};
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use libloading::{Library, Symbol};

use pi_plugin::channel::ChannelPlugin;
use pi_plugin::native::{
    BUILD_FINGERPRINT, CHANNEL_PLUGIN_ABI_VERSION, ChannelPluginCreateV45,
    NATIVE_PLUGIN_ABI_VERSION, NativePluginKind, PluginCreateV45, PluginDescriptorFnV1,
    PluginOptionsValue, ProviderPluginCreateV45,
};
#[cfg(feature = "ratatui")]
use pi_plugin::native::{
    PluginCreateTuiV45, RATATUI_BUILD_FINGERPRINT, RATATUI_LAYOUT_HASH, RATATUI_PLUGIN_ABI_VERSION,
};
use pi_plugin::{Plugin, PrepareContext, ProviderPlugin};
use pi_runtime::PiRuntimeBuilder;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const DESCRIPTOR_SYMBOL: &[u8] = b"pi_plugin_descriptor_v1\0";
const PLUGIN_CONSTRUCTOR_SYMBOL: &[u8] = b"pi_plugin_create_v45\0";
#[cfg(feature = "ratatui")]
const PLUGIN_TUI_CONSTRUCTOR_SYMBOL: &[u8] = b"pi_plugin_create_tui_v45\0";
const PROVIDER_CONSTRUCTOR_SYMBOL: &[u8] = b"pi_provider_plugin_create_v45\0";
const CHANNEL_CONSTRUCTOR_SYMBOL: &[u8] = b"pi_channel_plugin_create_v45\0";
const MANIFEST_FILE_NAME: &str = "pi-plugin.toml";

#[derive(Debug, thiserror::Error)]
pub enum NativePluginError {
    #[error("cannot access native plugin path {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse native plugin manifest {path}: {message}")]
    ManifestParse { path: PathBuf, message: String },
    #[error("unsupported native plugin manifest schema {schema} at {path}")]
    ManifestSchema { path: PathBuf, schema: u32 },
    #[error("native plugin artifact must be a relative path inside {package_dir}: {artifact}")]
    InvalidArtifactPath {
        package_dir: PathBuf,
        artifact: PathBuf,
    },
    #[error("failed to load native plugin {path}: {message}")]
    LibraryLoad { path: PathBuf, message: String },
    #[error("native plugin {path} does not export {symbol}: {message}")]
    MissingSymbol {
        path: PathBuf,
        symbol: &'static str,
        message: String,
    },
    #[error("native plugin {path} returned a null descriptor")]
    NullDescriptor { path: PathBuf },
    #[error("native plugin {path} uses ABI {actual}; host requires ABI {expected}")]
    AbiMismatch {
        path: PathBuf,
        expected: u32,
        actual: u32,
    },
    #[error("native plugin {path} build fingerprint {actual} is incompatible with host {expected}")]
    BuildMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error(
        "native Ratatui plugin {path} uses Ratatui ABI {actual}; host requires Ratatui ABI {expected}"
    )]
    RatatuiAbiMismatch {
        path: PathBuf,
        expected: u32,
        actual: u32,
    },
    #[error(
        "native Ratatui plugin {path} Ratatui fingerprint {actual} is incompatible with host {expected}"
    )]
    RatatuiBuildMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error(
        "native Channel plugin {path} uses Channel ABI {actual}; host requires Channel ABI {expected}"
    )]
    ChannelAbiMismatch {
        path: PathBuf,
        expected: u32,
        actual: u32,
    },
    #[error("native plugin {path} has invalid descriptor field {field}: {message}")]
    InvalidDescriptor {
        path: PathBuf,
        field: &'static str,
        message: String,
    },
    #[error("native plugin manifest {path} declares {field}={declared}, binary reports {actual}")]
    ManifestMismatch {
        path: PathBuf,
        field: &'static str,
        declared: String,
        actual: String,
    },
    #[error("duplicate native {kind} plugin id: {id}")]
    DuplicatePlugin { kind: &'static str, id: String },
    #[error("native plugin {id} failed to initialize: {message}")]
    Initialization { id: String, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativePluginDescriptor {
    pub id: String,
    pub version: String,
    pub kind: NativePluginKind,
    pub artifact: PathBuf,
}

#[derive(Debug, Clone)]
pub struct NativePluginLoaderOptions {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub project_trusted: bool,
    pub explicit_paths: Vec<PathBuf>,
}

impl NativePluginLoaderOptions {
    pub fn new(cwd: impl Into<PathBuf>, agent_dir: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            agent_dir: agent_dir.into(),
            project_trusted: false,
            explicit_paths: Vec::new(),
        }
    }
}

pub struct NativePluginLoader {
    options: NativePluginLoaderOptions,
}

impl NativePluginLoader {
    pub fn new(options: NativePluginLoaderOptions) -> Self {
        Self { options }
    }

    pub fn discover(&self) -> Result<NativePlugins, NativePluginError> {
        let mut sources = discover_manifests(&self.options.agent_dir.join("plugins"))?;
        if self.options.project_trusted {
            let root = self.options.cwd.join(".pi/plugins");
            sources.extend(discover_manifests(&root)?);
        }
        sources.extend(self.options.explicit_paths.iter().cloned());

        let mut plugins = NativePlugins::default();
        let mut identities = HashSet::new();
        for source in sources {
            let loaded = self.load_source(source)?;
            let descriptor = loaded.descriptor().clone();
            let identity = (descriptor.kind, descriptor.id.clone());
            if !identities.insert(identity) {
                return Err(NativePluginError::DuplicatePlugin {
                    kind: kind_name(descriptor.kind),
                    id: descriptor.id,
                });
            }
            match loaded {
                LoadedFactory::Plugin(factory) => plugins.plugins.push(factory),
                LoadedFactory::Provider(factory) => plugins.provider.push(factory),
                LoadedFactory::Channel(factory) => plugins.channel.push(factory),
            }
        }
        Ok(plugins)
    }

    fn load_source(&self, path: PathBuf) -> Result<LoadedFactory, NativePluginError> {
        let path = if path.is_dir() {
            path.join(MANIFEST_FILE_NAME)
        } else {
            path
        };
        let is_manifest = path
            .file_name()
            .is_some_and(|name| name == MANIFEST_FILE_NAME);
        let resolved = if is_manifest {
            resolve_manifest(&path)?
        } else {
            ResolvedPackage {
                artifact: canonicalize(&path)?,
                options: PluginOptionsValue::Object(serde_json::Map::new()),
                expected: None,
            }
        };
        load_library(resolved, &self.options.agent_dir)
    }
}

#[derive(Default)]
pub struct NativePlugins {
    plugins: Vec<NativePluginFactory>,
    provider: Vec<NativeProviderPluginFactory>,
    channel: Vec<NativeChannelPluginFactory>,
}

pub type LoadedNativePlugins = NativePlugins;

impl NativePlugins {
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty() && self.provider.is_empty() && self.channel.is_empty()
    }

    pub fn descriptors(&self) -> Vec<NativePluginDescriptor> {
        self.plugins
            .iter()
            .map(NativePluginFactory::descriptor)
            .chain(
                self.provider
                    .iter()
                    .map(NativeProviderPluginFactory::descriptor),
            )
            .chain(
                self.channel
                    .iter()
                    .map(NativeChannelPluginFactory::descriptor),
            )
            .cloned()
            .collect()
    }

    /// Registers session/agent and provider plugins onto `builder`.
    ///
    /// Daemon-level [`NativeChannelPluginFactory`] entries are intentionally skipped here so
    /// standalone `pi-cli` and per-session runtimes incur zero channel plugin construction or I/O.
    pub fn apply_runtime(&self, mut builder: PiRuntimeBuilder) -> PiRuntimeBuilder {
        for factory in &self.plugins {
            let factory = factory.clone();
            #[cfg(feature = "ratatui")]
            if factory.has_tui() {
                builder =
                    builder.prepare_tui_plugin_with(move |context| factory.create_tui(context));
                continue;
            }
            builder = builder.prepare_plugin_with(move |context| factory.create(context));
        }
        for factory in &self.provider {
            let factory = factory.clone();
            builder = builder.prepare_provider_with(move |context| factory.create(context));
        }
        builder
    }

    pub fn plugin_factories(&self) -> &[NativePluginFactory] {
        &self.plugins
    }

    pub fn provider_factories(&self) -> &[NativeProviderPluginFactory] {
        &self.provider
    }

    pub fn channel_factories(&self) -> &[NativeChannelPluginFactory] {
        &self.channel
    }
}

struct PinnedLibrary {
    _library: ManuallyDrop<Library>,
}

struct FactoryCommon {
    _library: Arc<PinnedLibrary>,
    descriptor: NativePluginDescriptor,
    options: PluginOptionsValue,
}

#[derive(Clone)]
pub struct NativePluginFactory {
    common: Arc<FactoryCommon>,
    create: PluginCreateV45,
    #[cfg(feature = "ratatui")]
    create_tui: Option<PluginCreateTuiV45>,
}

impl NativePluginFactory {
    pub fn descriptor(&self) -> &NativePluginDescriptor {
        &self.common.descriptor
    }

    pub fn create(
        &self,
        context: &PrepareContext,
    ) -> Result<Option<Arc<dyn Plugin>>, NativePluginError> {
        (self.create)(context, &self.common.options).map_err(|error| {
            NativePluginError::Initialization {
                id: self.common.descriptor.id.clone(),
                message: error.to_string(),
            }
        })
    }

    #[cfg(feature = "ratatui")]
    pub fn has_tui(&self) -> bool {
        self.create_tui.is_some()
    }

    #[cfg(feature = "ratatui")]
    pub fn create_tui(
        &self,
        context: &PrepareContext,
    ) -> Result<Option<NativeTuiPluginPair>, NativePluginError> {
        let Some(create_tui) = self.create_tui else {
            return Err(NativePluginError::Initialization {
                id: self.common.descriptor.id.clone(),
                message: "plugin does not export a Ratatui TUI constructor".to_string(),
            });
        };
        create_tui(context, &self.common.options).map_err(|error| {
            NativePluginError::Initialization {
                id: self.common.descriptor.id.clone(),
                message: error.to_string(),
            }
        })
    }
}

#[cfg(feature = "ratatui")]
pub type NativeTuiPluginPair = (Arc<dyn Plugin>, Arc<dyn pi_plugin::ratatui::TuiPlugin>);

#[derive(Clone)]
pub struct NativeProviderPluginFactory {
    common: Arc<FactoryCommon>,
    create: ProviderPluginCreateV45,
}

impl NativeProviderPluginFactory {
    pub fn descriptor(&self) -> &NativePluginDescriptor {
        &self.common.descriptor
    }

    pub fn create(
        &self,
        context: &PrepareContext,
    ) -> Result<Option<Arc<dyn ProviderPlugin>>, NativePluginError> {
        (self.create)(context, &self.common.options).map_err(|error| {
            NativePluginError::Initialization {
                id: self.common.descriptor.id.clone(),
                message: error.to_string(),
            }
        })
    }
}

#[derive(Clone)]
pub struct NativeChannelPluginFactory {
    common: Arc<FactoryCommon>,
    create: ChannelPluginCreateV45,
}

impl NativeChannelPluginFactory {
    pub fn descriptor(&self) -> &NativePluginDescriptor {
        &self.common.descriptor
    }

    pub fn create(
        &self,
        context: &PrepareContext,
    ) -> Result<Option<Arc<dyn ChannelPlugin>>, NativePluginError> {
        (self.create)(context, &self.common.options).map_err(|error| {
            NativePluginError::Initialization {
                id: self.common.descriptor.id.clone(),
                message: error.to_string(),
            }
        })
    }
}

enum LoadedFactory {
    Plugin(NativePluginFactory),
    Provider(NativeProviderPluginFactory),
    Channel(NativeChannelPluginFactory),
}

impl LoadedFactory {
    fn descriptor(&self) -> &NativePluginDescriptor {
        match self {
            Self::Plugin(factory) => factory.descriptor(),
            Self::Provider(factory) => factory.descriptor(),
            Self::Channel(factory) => factory.descriptor(),
        }
    }
}

struct ResolvedPackage {
    artifact: PathBuf,
    options: PluginOptionsValue,
    expected: Option<ExpectedDescriptor>,
}

struct ExpectedDescriptor {
    manifest_path: PathBuf,
    id: String,
    version: String,
    kind: NativePluginKind,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    plugin: ManifestPlugin,
    #[serde(default)]
    options: toml::Table,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestPlugin {
    id: String,
    version: String,
    kind: String,
    artifact: PathBuf,
}

fn resolve_manifest(path: &Path) -> Result<ResolvedPackage, NativePluginError> {
    let contents = std::fs::read_to_string(path).map_err(|source| NativePluginError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let manifest: Manifest =
        toml::from_str(&contents).map_err(|error| NativePluginError::ManifestParse {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    if manifest.schema != 1 {
        return Err(NativePluginError::ManifestSchema {
            path: path.to_path_buf(),
            schema: manifest.schema,
        });
    }
    let kind =
        parse_kind(&manifest.plugin.kind).ok_or_else(|| NativePluginError::ManifestParse {
            path: path.to_path_buf(),
            message: format!(
                "unknown plugin kind {}; expected plugin, provider, or channel",
                manifest.plugin.kind
            ),
        })?;
    let package_dir = canonicalize(path.parent().unwrap_or_else(|| Path::new(".")))?;
    if manifest.plugin.artifact.is_absolute() {
        return Err(NativePluginError::InvalidArtifactPath {
            package_dir,
            artifact: manifest.plugin.artifact,
        });
    }
    let artifact = canonicalize(&package_dir.join(&manifest.plugin.artifact))?;
    if !artifact.starts_with(&package_dir) {
        return Err(NativePluginError::InvalidArtifactPath {
            package_dir,
            artifact,
        });
    }
    let options = serde_json::to_value(toml::Value::Table(manifest.options)).map_err(|error| {
        NativePluginError::ManifestParse {
            path: path.to_path_buf(),
            message: format!("options cannot be represented as JSON: {error}"),
        }
    })?;
    Ok(ResolvedPackage {
        artifact,
        options,
        expected: Some(ExpectedDescriptor {
            manifest_path: path.to_path_buf(),
            id: manifest.plugin.id,
            version: manifest.plugin.version,
            kind,
        }),
    })
}

fn load_library(
    package: ResolvedPackage,
    agent_dir: &Path,
) -> Result<LoadedFactory, NativePluginError> {
    let load_path = snapshot_artifact(&package.artifact, agent_dir)?;
    let pinned = pinned_library(&load_path, &package.artifact)?;
    let raw_descriptor = {
        // SAFETY: Symbol lookup is immediately copied while `pinned` is live.
        let descriptor: Symbol<'_, PluginDescriptorFnV1> = unsafe {
            pinned._library.get(DESCRIPTOR_SYMBOL).map_err(|error| {
                NativePluginError::MissingSymbol {
                    path: package.artifact.clone(),
                    symbol: "pi_plugin_descriptor_v1",
                    message: error.to_string(),
                }
            })?
        };
        // SAFETY: The C-layout descriptor function has no inputs. The returned
        // pointer is validated before dereference.
        let pointer = unsafe { descriptor() };
        if pointer.is_null() {
            return Err(NativePluginError::NullDescriptor {
                path: package.artifact,
            });
        }
        // SAFETY: Read only `abi_version` (offset 0, present in every historical
        // `NativePluginDescriptorV1` revision) before copying the full struct so
        // older ABI artifacts cannot trigger an out-of-bounds read.
        let abi_version = unsafe { std::ptr::addr_of!((*pointer).abi_version).read() };
        verify_abi_version(&package.artifact, abi_version)?;
        // SAFETY: `abi_version` matched `NATIVE_PLUGIN_ABI_VERSION`, and export macros
        // return a pointer to an immutable static descriptor valid while pinned.
        unsafe { *pointer }
    };
    let kind = NativePluginKind::from_u32(raw_descriptor.kind).ok_or_else(|| {
        NativePluginError::InvalidDescriptor {
            path: package.artifact.clone(),
            field: "kind",
            message: raw_descriptor.kind.to_string(),
        }
    })?;
    let id = descriptor_string(&package.artifact, "id", raw_descriptor.id)?;
    validate_plugin_id(&package.artifact, &id)?;
    let version = descriptor_string(&package.artifact, "version", raw_descriptor.version)?;
    let fingerprint = descriptor_string(
        &package.artifact,
        "build_fingerprint",
        raw_descriptor.build_fingerprint,
    )?;
    if fingerprint != BUILD_FINGERPRINT {
        return Err(NativePluginError::BuildMismatch {
            path: package.artifact,
            expected: BUILD_FINGERPRINT.to_string(),
            actual: fingerprint,
        });
    }
    if let Some(expected) = &package.expected {
        verify_manifest(expected, &id, &version, kind)?;
    }

    let descriptor = NativePluginDescriptor {
        id: id.clone(),
        version,
        kind,
        artifact: package.artifact.clone(),
    };
    let common = Arc::new(FactoryCommon {
        _library: Arc::clone(&pinned),
        descriptor,
        options: package.options,
    });

    match kind {
        NativePluginKind::Plugin => {
            #[cfg(feature = "ratatui")]
            let has_ratatui = if raw_descriptor.ratatui_abi_version != 0 {
                if raw_descriptor.ratatui_abi_version != RATATUI_PLUGIN_ABI_VERSION {
                    return Err(NativePluginError::RatatuiAbiMismatch {
                        path: package.artifact,
                        expected: RATATUI_PLUGIN_ABI_VERSION,
                        actual: raw_descriptor.ratatui_abi_version,
                    });
                }
                let ratatui_fingerprint = descriptor_string(
                    &package.artifact,
                    "ratatui_fingerprint",
                    raw_descriptor.ratatui_fingerprint,
                )?;
                if RATATUI_BUILD_FINGERPRINT.is_empty()
                    || ratatui_fingerprint != RATATUI_BUILD_FINGERPRINT
                {
                    return Err(NativePluginError::RatatuiBuildMismatch {
                        path: package.artifact,
                        expected: RATATUI_BUILD_FINGERPRINT.to_string(),
                        actual: ratatui_fingerprint,
                    });
                }
                if raw_descriptor.ratatui_layout_hash != RATATUI_LAYOUT_HASH {
                    return Err(NativePluginError::RatatuiBuildMismatch {
                        path: package.artifact,
                        expected: format!("layout:{RATATUI_LAYOUT_HASH:016x}"),
                        actual: format!("layout:{:016x}", raw_descriptor.ratatui_layout_hash),
                    });
                }
                true
            } else {
                false
            };
            // SAFETY: The exact build fingerprint was verified before resolving
            // this Rust-ABI constructor, and the library remains pinned.
            let create = unsafe {
                load_symbol::<PluginCreateV45>(
                    &pinned._library,
                    &package.artifact,
                    PLUGIN_CONSTRUCTOR_SYMBOL,
                    "pi_plugin_create_v45",
                )?
            };
            #[cfg(feature = "ratatui")]
            let create_tui = if has_ratatui {
                // SAFETY: Both the base build fingerprint and the Ratatui ABI version
                // and fingerprint matched before resolving the Ratatui constructor.
                Some(unsafe {
                    load_symbol::<PluginCreateTuiV45>(
                        &pinned._library,
                        &package.artifact,
                        PLUGIN_TUI_CONSTRUCTOR_SYMBOL,
                        "pi_plugin_create_tui_v45",
                    )?
                })
            } else {
                None
            };
            Ok(LoadedFactory::Plugin(NativePluginFactory {
                common,
                create,
                #[cfg(feature = "ratatui")]
                create_tui,
            }))
        }
        NativePluginKind::Provider => {
            // SAFETY: See the agent constructor branch above.
            let create = unsafe {
                load_symbol::<ProviderPluginCreateV45>(
                    &pinned._library,
                    &package.artifact,
                    PROVIDER_CONSTRUCTOR_SYMBOL,
                    "pi_provider_plugin_create_v45",
                )?
            };
            Ok(LoadedFactory::Provider(NativeProviderPluginFactory {
                common,
                create,
            }))
        }
        NativePluginKind::Channel => {
            if raw_descriptor.channel_abi_version != CHANNEL_PLUGIN_ABI_VERSION {
                return Err(NativePluginError::ChannelAbiMismatch {
                    path: package.artifact,
                    expected: CHANNEL_PLUGIN_ABI_VERSION,
                    actual: raw_descriptor.channel_abi_version,
                });
            }
            // SAFETY: Both the base build fingerprint and the Channel ABI version
            // matched before resolving the Channel constructor.
            let create = unsafe {
                load_symbol::<ChannelPluginCreateV45>(
                    &pinned._library,
                    &package.artifact,
                    CHANNEL_CONSTRUCTOR_SYMBOL,
                    "pi_channel_plugin_create_v45",
                )?
            };
            Ok(LoadedFactory::Channel(NativeChannelPluginFactory {
                common,
                create,
            }))
        }
    }
}

fn verify_abi_version(path: &Path, actual: u32) -> Result<(), NativePluginError> {
    if actual == NATIVE_PLUGIN_ABI_VERSION {
        Ok(())
    } else {
        Err(NativePluginError::AbiMismatch {
            path: path.to_path_buf(),
            expected: NATIVE_PLUGIN_ABI_VERSION,
            actual,
        })
    }
}

fn snapshot_artifact(artifact: &Path, agent_dir: &Path) -> Result<PathBuf, NativePluginError> {
    let contents = std::fs::read(artifact).map_err(|source| NativePluginError::Io {
        path: artifact.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    hasher.update(&contents);
    let digest = format!("{:x}", hasher.finalize());
    let file_name = artifact
        .file_name()
        .ok_or_else(|| NativePluginError::InvalidArtifactPath {
            package_dir: artifact
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf(),
            artifact: artifact.to_path_buf(),
        })?;
    let snapshot_dir = agent_dir.join("cache/plugins/artifacts").join(digest);
    create_dir_all(&snapshot_dir)?;
    let snapshot = snapshot_dir.join(file_name);
    if snapshot.exists() {
        return Ok(snapshot);
    }

    static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);
    let temporary = snapshot_dir.join(format!(
        ".{}.{}.{}.tmp",
        file_name.to_string_lossy(),
        std::process::id(),
        NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&temporary, contents).map_err(|source| NativePluginError::Io {
        path: temporary.clone(),
        source,
    })?;
    if let Err(source) = std::fs::rename(&temporary, &snapshot) {
        if snapshot.exists() {
            let _ = std::fs::remove_file(&temporary);
        } else {
            return Err(NativePluginError::Io {
                path: snapshot,
                source,
            });
        }
    }
    Ok(snapshot)
}

fn pinned_library(
    load_path: &Path,
    source_path: &Path,
) -> Result<Arc<PinnedLibrary>, NativePluginError> {
    static LIBRARIES: OnceLock<Mutex<HashMap<PathBuf, Arc<PinnedLibrary>>>> = OnceLock::new();
    let libraries = LIBRARIES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut libraries = libraries
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(library) = libraries.get(load_path) {
        return Ok(Arc::clone(library));
    }

    // SAFETY: Loading trusted native code is the explicit purpose of this
    // adapter. Only the C-layout descriptor is used before exact-build
    // compatibility has been checked.
    let library =
        unsafe { Library::new(load_path) }.map_err(|error| NativePluginError::LibraryLoad {
            path: source_path.to_path_buf(),
            message: error.to_string(),
        })?;
    let library = Arc::new(PinnedLibrary {
        _library: ManuallyDrop::new(library),
    });
    libraries.insert(load_path.to_path_buf(), Arc::clone(&library));
    Ok(library)
}

unsafe fn load_symbol<T: Copy>(
    library: &Library,
    path: &Path,
    symbol: &[u8],
    symbol_name: &'static str,
) -> Result<T, NativePluginError> {
    // SAFETY: The caller verified the native build fingerprint and supplies
    // the exact symbol type emitted by the matching SDK macro.
    let loaded: Symbol<'_, T> =
        unsafe { library.get(symbol) }.map_err(|error| NativePluginError::MissingSymbol {
            path: path.to_path_buf(),
            symbol: symbol_name,
            message: error.to_string(),
        })?;
    Ok(*loaded)
}

fn descriptor_string(
    path: &Path,
    field: &'static str,
    bytes: pi_plugin::native::NativeBytes,
) -> Result<String, NativePluginError> {
    // SAFETY: Descriptor pointers are read while the owning library is live
    // and the export contract requires static UTF-8 bytes.
    let bytes = unsafe { bytes.as_slice() };
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|error| NativePluginError::InvalidDescriptor {
            path: path.to_path_buf(),
            field,
            message: error.to_string(),
        })
}

fn validate_plugin_id(path: &Path, id: &str) -> Result<(), NativePluginError> {
    if !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Ok(());
    }
    Err(NativePluginError::InvalidDescriptor {
        path: path.to_path_buf(),
        field: "id",
        message: "expected ASCII letters, digits, '.', '_' or '-'".to_string(),
    })
}

fn verify_manifest(
    expected: &ExpectedDescriptor,
    id: &str,
    version: &str,
    kind: NativePluginKind,
) -> Result<(), NativePluginError> {
    verify_manifest_field(&expected.manifest_path, "id", &expected.id, id)?;
    verify_manifest_field(
        &expected.manifest_path,
        "version",
        &expected.version,
        version,
    )?;
    verify_manifest_field(
        &expected.manifest_path,
        "kind",
        kind_name(expected.kind),
        kind_name(kind),
    )
}

fn verify_manifest_field(
    path: &Path,
    field: &'static str,
    declared: &str,
    actual: &str,
) -> Result<(), NativePluginError> {
    if declared == actual {
        Ok(())
    } else {
        Err(NativePluginError::ManifestMismatch {
            path: path.to_path_buf(),
            field,
            declared: declared.to_string(),
            actual: actual.to_string(),
        })
    }
}

fn parse_kind(kind: &str) -> Option<NativePluginKind> {
    match kind {
        "plugin" => Some(NativePluginKind::Plugin),
        "provider" => Some(NativePluginKind::Provider),
        "channel" => Some(NativePluginKind::Channel),
        _ => None,
    }
}

fn kind_name(kind: NativePluginKind) -> &'static str {
    match kind {
        NativePluginKind::Plugin => "plugin",
        NativePluginKind::Provider => "provider",
        NativePluginKind::Channel => "channel",
    }
}

fn discover_manifests(root: &Path) -> Result<Vec<PathBuf>, NativePluginError> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut manifests = Vec::new();
    discover_manifests_at_depth(root, 0, &mut manifests)?;
    manifests.sort();
    Ok(manifests)
}

fn discover_manifests_at_depth(
    directory: &Path,
    depth: usize,
    manifests: &mut Vec<PathBuf>,
) -> Result<(), NativePluginError> {
    if depth > 2 {
        return Ok(());
    }
    let entries = std::fs::read_dir(directory).map_err(|source| NativePluginError::Io {
        path: directory.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| NativePluginError::Io {
            path: directory.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if path.is_dir() {
            if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('.'))
            {
                continue;
            }
            discover_manifests_at_depth(&path, depth + 1, manifests)?;
        } else if path
            .file_name()
            .is_some_and(|name| name == MANIFEST_FILE_NAME)
        {
            manifests.push(path);
        }
    }
    Ok(())
}

fn canonicalize(path: &Path) -> Result<PathBuf, NativePluginError> {
    std::fs::canonicalize(path).map_err(|source| NativePluginError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn create_dir_all(path: &Path) -> Result<(), NativePluginError> {
    std::fs::create_dir_all(path).map_err(|source| NativePluginError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_older_abis_before_loading_a_constructor() {
        let path = Path::new("legacy-plugin.dylib");

        for actual in 1..NATIVE_PLUGIN_ABI_VERSION {
            let error = verify_abi_version(path, actual).unwrap_err();
            assert!(matches!(
                error,
                NativePluginError::AbiMismatch {
                    expected: NATIVE_PLUGIN_ABI_VERSION,
                    actual: rejected,
                    ..
                } if rejected == actual
            ));
        }
        assert!(verify_abi_version(path, NATIVE_PLUGIN_ABI_VERSION).is_ok());
    }

    #[test]
    fn missing_discovery_root_is_empty() {
        let root = tempfile::tempdir().unwrap();
        let options = NativePluginLoaderOptions::new(root.path(), root.path().join("agent"));
        assert!(
            NativePluginLoader::new(options)
                .discover()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn manifest_artifact_cannot_escape_package() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("package");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(root.path().join("outside.dylib"), b"not a library").unwrap();
        let manifest = package.join(MANIFEST_FILE_NAME);
        std::fs::write(
            &manifest,
            r#"schema = 1
[plugin]
id = "escape"
version = "0.1.0"
kind = "plugin"
artifact = "../outside.dylib"
"#,
        )
        .unwrap();

        assert!(matches!(
            resolve_manifest(&manifest),
            Err(NativePluginError::InvalidArtifactPath { .. })
        ));
    }

    #[test]
    fn package_manifest_rejects_runtime_plugin_dependencies() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("package");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("plugin.dylib"), b"fixture").unwrap();
        std::fs::write(
            package.join("pi-plugin.toml"),
            r#"schema = 1
[plugin]
id = "example"
version = "1.0.0"
kind = "plugin"
artifact = "plugin.dylib"

[dependencies]
shared = "^1"
"#,
        )
        .unwrap();

        assert!(matches!(
            resolve_manifest(&package.join("pi-plugin.toml")),
            Err(NativePluginError::ManifestParse { .. })
        ));
    }

    #[test]
    fn discovery_ignores_hidden_transaction_directories() {
        let root = tempfile::tempdir().unwrap();
        for directory in ["installed/0000-live", ".installed-backup/0000-old"] {
            let directory = root.path().join(directory);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("pi-plugin.toml"), "fixture").unwrap();
        }

        let manifests = discover_manifests(root.path()).unwrap();

        assert_eq!(
            manifests,
            [root.path().join("installed/0000-live/pi-plugin.toml")]
        );
    }

    #[test]
    fn project_plugins_are_not_touched_before_trust() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("project/.pi/plugins/untrusted");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("plugin.dylib"), b"not a dynamic library").unwrap();
        std::fs::write(
            package.join(MANIFEST_FILE_NAME),
            r#"schema = 1
[plugin]
id = "untrusted"
version = "0.1.0"
kind = "plugin"
artifact = "plugin.dylib"
"#,
        )
        .unwrap();
        let agent_dir = root.path().join("agent");
        let options = NativePluginLoaderOptions::new(root.path().join("project"), &agent_dir);
        assert!(
            NativePluginLoader::new(options)
                .discover()
                .unwrap()
                .is_empty()
        );

        let mut options = NativePluginLoaderOptions::new(root.path().join("project"), &agent_dir);
        options.project_trusted = true;
        assert!(matches!(
            NativePluginLoader::new(options).discover(),
            Err(NativePluginError::LibraryLoad { .. })
        ));
    }

    #[test]
    fn artifact_snapshots_are_content_addressed() {
        let root = tempfile::tempdir().unwrap();
        let artifact = root.path().join("plugin.dylib");
        let agent_dir = root.path().join("agent");
        std::fs::write(&artifact, b"first build").unwrap();

        let first = snapshot_artifact(&artifact, &agent_dir).unwrap();
        let repeated = snapshot_artifact(&artifact, &agent_dir).unwrap();
        std::fs::write(&artifact, b"second build").unwrap();
        let second = snapshot_artifact(&artifact, &agent_dir).unwrap();

        assert_eq!(first, repeated);
        assert_ne!(first, second);
        assert_eq!(std::fs::read(first).unwrap(), b"first build");
        assert_eq!(std::fs::read(second).unwrap(), b"second build");
    }

    #[tokio::test]
    async fn loads_native_channel_plugin_for_daemon_while_skipping_it_in_session_runtime() {
        use std::process::Command;
        use std::time::Duration;

        use pi_core::AbortHandle;
        use pi_plugin::channel::{
            ChannelPluginDriver, ChannelRuntimeContext, InboundEnvelope, InboxAdmitError,
            InboxReceipt, InboxSink, LiveProgressTarget, OutboundDelivery, OutboundLevel,
            RunProgressStage, RunProgressView, ThreadKey,
        };
        use pi_runtime::PiRuntime;

        #[derive(Default)]
        struct RecordingInbox {
            envelopes: Mutex<Vec<InboundEnvelope>>,
        }

        #[pi_plugin::prelude::async_trait]
        impl InboxSink for RecordingInbox {
            async fn admit(
                &self,
                envelope: InboundEnvelope,
            ) -> Result<InboxReceipt, InboxAdmitError> {
                let mut guard = self.envelopes.lock().unwrap();
                let id = format!("inbox-{}", guard.len() + 1);
                guard.push(envelope);
                Ok(InboxReceipt::accepted(id))
            }
        }

        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("pi-plugin-manager must live under workspace root");
        let cache_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .join("native-channel-example-cache");
        let status = Command::new(env!("CARGO"))
            .args([
                "build",
                "-p",
                "pi-plugin",
                "--example",
                "native-channel",
                "--features",
                "native,channel",
                "--locked",
                "--quiet",
            ])
            .current_dir(workspace_root)
            .arg("--target-dir")
            .arg(&cache_dir)
            .status()
            .expect("spawn cargo build for native-channel example");
        assert!(status.success(), "native-channel example must compile");

        let dylib_name = format!(
            "{}native_channel{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        );
        let built_dylib = cache_dir.join("debug/examples").join(&dylib_name);
        assert!(built_dylib.is_file());

        let temp = tempfile::tempdir().unwrap();
        let agent_dir = temp.path().join("agent");
        let pkg_dir = agent_dir.join("plugins/fixture-channel/0.1.0");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::copy(&built_dylib, pkg_dir.join(&dylib_name)).unwrap();
        std::fs::write(
            pkg_dir.join(MANIFEST_FILE_NAME),
            format!(
                r#"schema = 1
[plugin]
id = "fixture-channel"
version = "{}"
kind = "channel"
artifact = "{}"

[options]
channel_id = "fixture-channel"
greeting = "booted-from-cdylib"
"#,
                env!("CARGO_PKG_VERSION"),
                dylib_name,
            ),
        )
        .unwrap();

        let loaded =
            NativePluginLoader::new(NativePluginLoaderOptions::new(temp.path(), &agent_dir))
                .discover()
                .expect("discover native channel plugin");
        assert_eq!(loaded.channel_factories().len(), 1);
        assert_eq!(loaded.plugin_factories().len(), 0);
        assert_eq!(loaded.provider_factories().len(), 0);
        assert_eq!(loaded.descriptors()[0].kind, NativePluginKind::Channel);

        // Standalone `pi-cli` session runtime ignores `Channel` plugins completely.
        let session_runtime = loaded
            .apply_runtime(PiRuntime::builder())
            .build()
            .expect("session runtime builds while ignoring channel plugins");
        assert!(
            session_runtime.plugin_driver().plugin_order().is_empty(),
            "apply_runtime must register 0 session plugins for Channel libraries"
        );

        // Daemon host prepares and drives the native `ChannelPlugin` across the cdylib ABI boundary.
        let prepare_ctx = PrepareContext::default();
        let driver = ChannelPluginDriver::prepare(
            &prepare_ctx,
            loaded.channel_factories().iter().map(|factory| {
                let factory = factory.clone();
                move |ctx: &PrepareContext| {
                    factory
                        .create(ctx)
                        .map_err(|err| pi_plugin::PrepareError::initialization(err.to_string()))
                }
            }),
        )
        .expect("daemon driver prepares native channel plugin");
        assert_eq!(driver.channel_ids(), vec!["fixture-channel"]);

        let inbox = Arc::new(RecordingInbox::default());
        let runtime_ctx = ChannelRuntimeContext::new(Arc::clone(&inbox) as Arc<dyn InboxSink>);
        driver.start_all(runtime_ctx).await;

        // Wait briefly for the spawned `start` task to admit its greeting into `InboxSink`.
        for _ in 0..50 {
            if !inbox.envelopes.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(inbox.envelopes.lock().unwrap().len(), 1);

        let (_abort, signal) = AbortHandle::new();
        let receipt = driver
            .deliver(
                OutboundDelivery::new(
                    "out-1",
                    ThreadKey::new("fixture-channel", "conv-boot"),
                    OutboundLevel::DirectReply,
                    "reply across cdylib",
                ),
                signal.clone(),
            )
            .await
            .expect("deliver across cdylib succeeds");
        assert_eq!(
            receipt.external_message_id.as_deref(),
            Some("fixture-msg-1")
        );

        driver
            .update_live_progress(
                &LiveProgressTarget {
                    thread: ThreadKey::new("fixture-channel", "conv-boot"),
                    external_message_id: receipt.external_message_id,
                    run_id: "run-1".to_string(),
                },
                &RunProgressView {
                    stage: RunProgressStage::StreamingResponse,
                    ..RunProgressView::default()
                },
                signal.clone(),
            )
            .await
            .expect("live progress across cdylib succeeds");

        let ctx_msgs = driver
            .read_thread_context(&ThreadKey::new("fixture-channel", "conv-boot"), 10, signal)
            .await
            .expect("read_thread_context across cdylib succeeds");
        assert_eq!(ctx_msgs.len(), 1);
        assert_eq!(ctx_msgs[0].text, "reply across cdylib");

        driver.shutdown(Duration::from_secs(1)).await;
    }
}
