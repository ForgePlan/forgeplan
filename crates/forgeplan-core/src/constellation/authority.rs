//! Local semantic authorization. Configuration describes a model; it is not consent.
//!
//! A policy is derived from the exact, confirmed capture rather than by reopening
//! configuration or hashing unrelated YAML and credentials.

use super::capture::CanonicalSourceCapture;
use crate::config::types::EmbeddingConfig;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::facade::MaintainCapability;

const GRANT_VERSION: u32 = 1;
const MAX_RECORD_BYTES: usize = 16 * 1024;

/// Independently granted effects. A setting is not itself a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    pub cached_maintenance: bool,
    pub model_obtain: bool,
    pub layout_migration: bool,
}

const SEMANTIC_SETUP_CAPABILITIES: Capabilities = Capabilities {
    cached_maintenance: true,
    model_obtain: true,
    layout_migration: false,
};

/// The effect that the caller intends to perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    CachedMaintenance,
    ModelObtain,
    LayoutMigration,
}

impl Capabilities {
    fn permits(self, operation: Operation) -> bool {
        match operation {
            Operation::CachedMaintenance => self.cached_maintenance,
            Operation::ModelObtain => self.model_obtain,
            Operation::LayoutMigration => self.layout_migration,
        }
    }
}

/// A validated grant and the exact held workspace it names.
///
/// This value is never deserialized and its fields cannot be supplied by a
/// caller. It is not a wire capability.
#[derive(Debug, Clone)]
pub struct AuthorizedWorkspace {
    capability: MaintainCapability,
    identity: String,
    capabilities: Capabilities,
    model_policy: ModelPolicy,
}

impl AuthorizedWorkspace {
    pub fn maintenance_capability(&self) -> &MaintainCapability {
        &self.capability
    }
    pub fn workspace_identity(&self) -> &str {
        &self.identity
    }
    pub fn capabilities(&self) -> Capabilities {
        self.capabilities
    }
    pub fn model_policy(&self) -> &ModelPolicy {
        &self.model_policy
    }
    pub fn authorize(&self, operation: Operation) -> Result<(), AuthorityError> {
        if self.capabilities.permits(operation) {
            Ok(())
        } else {
            Err(AuthorityError::PermissionDenied)
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantRecord {
    version: u32,
    workspace: PathBuf,
    identity: String,
    capabilities: Capabilities,
    model_policy: ModelPolicy,
}

/// Failure to prove an existing local authorization.
#[derive(Debug)]
pub enum AuthorityError {
    MissingGrant,
    InvalidGrant,
    WorkspaceMismatch,
    PolicyMismatch,
    PermissionDenied,
    InvalidPolicy(ModelPolicyError),
    Io(std::io::Error),
}

impl std::fmt::Display for AuthorityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingGrant => {
                f.write_str("semantic setup required; run `forgeplan setup --semantic`")
            }
            Self::InvalidGrant => f.write_str("invalid or unsupported local semantic grant"),
            Self::WorkspaceMismatch => {
                f.write_str("local semantic grant does not match the held workspace")
            }
            Self::PolicyMismatch => {
                f.write_str("local semantic grant does not match the captured model policy")
            }
            Self::PermissionDenied => {
                f.write_str("local semantic grant does not authorize the requested operation")
            }
            Self::InvalidPolicy(error) => write!(f, "{error}"),
            Self::Io(error) => write!(f, "local semantic grant I/O: {error}"),
        }
    }
}
impl std::error::Error for AuthorityError {}

fn decode_record(bytes: &[u8]) -> Result<GrantRecord, AuthorityError> {
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(AuthorityError::InvalidGrant);
    }
    let record: GrantRecord =
        serde_json::from_slice(bytes).map_err(|_| AuthorityError::InvalidGrant)?;
    if record.version != GRANT_VERSION || record.identity.is_empty() {
        return Err(AuthorityError::InvalidGrant);
    }
    Ok(record)
}

fn checked_root_identity(capability: &MaintainCapability) -> Result<String, AuthorityError> {
    use super::capture::CaptureBudget;
    use super::source_root::OpenedSourceRoot;
    let held = capability
        .opened_root()
        .map_err(|_| AuthorityError::WorkspaceMismatch)?;
    let identity = held.persistent_identity().map_err(AuthorityError::Io)?;
    let current =
        OpenedSourceRoot::open_registered(capability.workspace(), &mut CaptureBudget::default())
            .map_err(|_| AuthorityError::WorkspaceMismatch)?;
    if current.persistent_identity().map_err(AuthorityError::Io)? != identity {
        return Err(AuthorityError::WorkspaceMismatch);
    }
    Ok(identity)
}

// Call only after bytes have been obtained from the verified private store.
fn validate_record(
    record: GrantRecord,
    capability: MaintainCapability,
    capture: &CanonicalSourceCapture,
    operation: Operation,
) -> Result<AuthorizedWorkspace, AuthorityError> {
    let root = capability
        .opened_root()
        .map_err(|_| AuthorityError::WorkspaceMismatch)?;
    if !capture.matches_root(root) || capture.workspace() != capability.workspace() {
        return Err(AuthorityError::WorkspaceMismatch);
    }
    let canonical = std::fs::canonicalize(capability.workspace()).map_err(AuthorityError::Io)?;
    if canonical != capability.workspace() || record.workspace != canonical {
        return Err(AuthorityError::WorkspaceMismatch);
    }
    let identity = checked_root_identity(&capability)?;
    if identity != record.identity {
        return Err(AuthorityError::WorkspaceMismatch);
    }
    let model_policy = ModelPolicy::from_capture(capture).map_err(AuthorityError::InvalidPolicy)?;
    if model_policy != record.model_policy {
        return Err(AuthorityError::PolicyMismatch);
    }
    if !record.capabilities.permits(operation) {
        return Err(AuthorityError::PermissionDenied);
    }
    Ok(AuthorizedWorkspace {
        capability,
        identity,
        capabilities: record.capabilities,
        model_policy,
    })
}

const STORE_DIR: &str = "semantic-authority";
const LOCK_FILE: &str = "authority.lock";
static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(windows)]
fn require_durable_mutation() -> Result<(), AuthorityError> {
    Err(AuthorityError::Io(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "durable handle-relative semantic grant replacement is unavailable",
    )))
}

#[cfg(not(windows))]
fn require_durable_mutation() -> Result<(), AuthorityError> {
    Ok(())
}

fn record_name(workspace: &std::path::Path) -> Result<String, AuthorityError> {
    let path = workspace.to_str().ok_or(AuthorityError::InvalidGrant)?;
    Ok(format!("{}.json", super::sha256_hex(path.as_bytes())))
}

fn open_store(
    parent: &std::path::Path,
    workspace: &std::path::Path,
    create: bool,
) -> Result<Option<super::source_root::WriteDir>, AuthorityError> {
    use super::capture::CaptureBudget;
    use super::source_root::OpenedSourceRoot;

    let canonical = match std::fs::canonicalize(parent) {
        Ok(path) => path,
        Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(AuthorityError::Io(error)),
    };
    let checkout = workspace
        .parent()
        .ok_or(AuthorityError::WorkspaceMismatch)?;
    if canonical != parent || canonical.join(STORE_DIR).starts_with(checkout) {
        return Err(AuthorityError::WorkspaceMismatch);
    }
    let root = OpenedSourceRoot::open_registered(parent, &mut CaptureBudget::default())
        .map_err(|_| AuthorityError::InvalidGrant)?;
    let parent = root.write_dir().map_err(AuthorityError::Io)?;
    open_store_at(&parent, create)
}

fn open_store_at(
    parent: &super::source_root::WriteDir,
    create: bool,
) -> Result<Option<super::source_root::WriteDir>, AuthorityError> {
    parent
        .verify_private_user_dir()
        .map_err(AuthorityError::Io)?;
    open_private_child(parent, STORE_DIR, create)
}

pub(super) fn open_private_child(
    parent: &super::source_root::WriteDir,
    name: &str,
    create: bool,
) -> Result<Option<super::source_root::WriteDir>, AuthorityError> {
    let name = std::ffi::OsStr::new(name);
    let directory = match parent.open_dir(name).map_err(AuthorityError::Io)? {
        Some(directory) => directory,
        None if !create => return Ok(None),
        None => match parent.create_private_user_dir_new(name) {
            Ok(directory) => {
                parent.sync().map_err(AuthorityError::Io)?;
                directory
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => parent
                .open_dir(name)
                .map_err(AuthorityError::Io)?
                .ok_or(AuthorityError::InvalidGrant)?,
            Err(error) => return Err(AuthorityError::Io(error)),
        },
    };
    directory
        .verify_private_user_dir()
        .map_err(AuthorityError::Io)?;
    Ok(Some(directory))
}

fn lock_store(
    store: &super::source_root::WriteDir,
    create: bool,
) -> Result<std::fs::File, AuthorityError> {
    use super::source_root::{opened_file_identity, verify_private_user_file};
    use std::ffi::OsStr;
    let name = OsStr::new(LOCK_FILE);
    let file = match store.open_lock_file(name).map_err(AuthorityError::Io)? {
        Some(file) => file,
        None if !create => return Err(AuthorityError::InvalidGrant),
        None => match store.create_private_user_lock_file_new(name) {
            Ok(file) => {
                file.sync_all().map_err(AuthorityError::Io)?;
                store.sync().map_err(AuthorityError::Io)?;
                file
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => store
                .open_lock_file(name)
                .map_err(AuthorityError::Io)?
                .ok_or(AuthorityError::InvalidGrant)?,
            Err(error) => return Err(AuthorityError::Io(error)),
        },
    };
    verify_private_user_file(&file).map_err(AuthorityError::Io)?;
    fs2::FileExt::lock_exclusive(&file).map_err(AuthorityError::Io)?;
    let current = store
        .open_lock_file(name)
        .map_err(AuthorityError::Io)?
        .ok_or(AuthorityError::InvalidGrant)?;
    verify_private_user_file(&current).map_err(AuthorityError::Io)?;
    if opened_file_identity(&file).map_err(AuthorityError::Io)?
        != opened_file_identity(&current).map_err(AuthorityError::Io)?
    {
        return Err(AuthorityError::InvalidGrant);
    }
    Ok(file)
}

fn read_record(
    store: &super::source_root::WriteDir,
    name: &str,
) -> Result<GrantRecord, AuthorityError> {
    use std::io::Read;
    let file = store
        .open_file(std::ffi::OsStr::new(name), false)
        .map_err(AuthorityError::Io)?
        .ok_or(AuthorityError::MissingGrant)?;
    super::source_root::verify_private_user_file(&file).map_err(AuthorityError::Io)?;
    let mut bytes = Vec::new();
    file.take((MAX_RECORD_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(AuthorityError::Io)?;
    decode_record(&bytes)
}

/// Load and validate a grant without creating a directory, lock or file.
pub fn load_grant(
    user_config_parent: &std::path::Path,
    capability: MaintainCapability,
    capture: &CanonicalSourceCapture,
    operation: Operation,
) -> Result<AuthorizedWorkspace, AuthorityError> {
    let store = open_store(user_config_parent, capability.workspace(), false)?
        .ok_or(AuthorityError::MissingGrant)?;
    authorize_from_store(&store, capability, capture, operation)
}

/// Load from the private state directory held by runtime home discovery.
pub(super) fn load_grant_at(
    private_parent: &super::source_root::WriteDir,
    capability: MaintainCapability,
    capture: &CanonicalSourceCapture,
    operation: Operation,
) -> Result<AuthorizedWorkspace, AuthorityError> {
    let store = open_store_at(private_parent, false)?.ok_or(AuthorityError::MissingGrant)?;
    authorize_from_store(&store, capability, capture, operation)
}

fn authorize_from_store(
    store: &super::source_root::WriteDir,
    capability: MaintainCapability,
    capture: &CanonicalSourceCapture,
    operation: Operation,
) -> Result<AuthorizedWorkspace, AuthorityError> {
    let name = record_name(capability.workspace())?;
    validate_record(read_record(store, &name)?, capability, capture, operation)
}

/// Persist an explicit setup decision. This does not obtain a model or modify the workspace.
pub fn create_grant(
    user_config_parent: &std::path::Path,
    capability: &MaintainCapability,
    capture: &CanonicalSourceCapture,
    capabilities: Capabilities,
) -> Result<(), AuthorityError> {
    write_grant(user_config_parent, capability, capture, capabilities, false)
}

/// Record semantic setup without revoking an independently approved migration grant.
///
/// An existing record must bind this exact held workspace and model policy.
pub fn grant_semantic_setup(
    user_config_parent: &std::path::Path,
    capability: &MaintainCapability,
    capture: &CanonicalSourceCapture,
) -> Result<(), AuthorityError> {
    write_grant(
        user_config_parent,
        capability,
        capture,
        SEMANTIC_SETUP_CAPABILITIES,
        true,
    )
}

/// Record and validate setup through the same held store.
pub(super) fn setup_grant_at(
    private_parent: &super::source_root::WriteDir,
    capability: MaintainCapability,
    capture: &CanonicalSourceCapture,
) -> Result<AuthorizedWorkspace, AuthorityError> {
    require_durable_mutation()?;
    let record = grant_record(&capability, capture, SEMANTIC_SETUP_CAPABILITIES)?;
    let store = open_store_at(private_parent, true)?.ok_or(AuthorityError::InvalidGrant)?;
    write_record(&store, record, true)?;
    authorize_from_store(&store, capability, capture, Operation::ModelObtain)
}

fn write_grant(
    user_config_parent: &std::path::Path,
    capability: &MaintainCapability,
    capture: &CanonicalSourceCapture,
    capabilities: Capabilities,
    preserve_migration: bool,
) -> Result<(), AuthorityError> {
    require_durable_mutation()?;
    let record = grant_record(capability, capture, capabilities)?;
    let store = open_store(user_config_parent, &record.workspace, true)?
        .ok_or(AuthorityError::InvalidGrant)?;
    write_record(&store, record, preserve_migration)
}

fn grant_record(
    capability: &MaintainCapability,
    capture: &CanonicalSourceCapture,
    capabilities: Capabilities,
) -> Result<GrantRecord, AuthorityError> {
    let root = capability
        .opened_root()
        .map_err(|_| AuthorityError::WorkspaceMismatch)?;
    if !capture.matches_root(root) || capture.workspace() != capability.workspace() {
        return Err(AuthorityError::WorkspaceMismatch);
    }
    let workspace = std::fs::canonicalize(capability.workspace()).map_err(AuthorityError::Io)?;
    if workspace != capability.workspace() {
        return Err(AuthorityError::WorkspaceMismatch);
    }
    Ok(GrantRecord {
        version: GRANT_VERSION,
        workspace,
        identity: checked_root_identity(capability)?,
        capabilities,
        model_policy: ModelPolicy::from_capture(capture).map_err(AuthorityError::InvalidPolicy)?,
    })
}

fn write_record(
    store: &super::source_root::WriteDir,
    mut record: GrantRecord,
    preserve_migration: bool,
) -> Result<(), AuthorityError> {
    use std::ffi::OsStr;
    use std::io::Write;
    use std::sync::atomic::Ordering;

    let _lock = lock_store(store, true)?;
    let name = record_name(&record.workspace)?;
    if let Some(existing) = store
        .open_file(OsStr::new(&name), false)
        .map_err(AuthorityError::Io)?
    {
        super::source_root::verify_private_user_file(&existing).map_err(AuthorityError::Io)?;
        drop(existing);
        let prior = read_record(store, &name)?;
        if preserve_migration {
            if prior.workspace != record.workspace || prior.identity != record.identity {
                return Err(AuthorityError::WorkspaceMismatch);
            }
            if prior.model_policy != record.model_policy {
                return Err(AuthorityError::PolicyMismatch);
            }
            record.capabilities.layout_migration = prior.capabilities.layout_migration;
        }
    }
    let bytes = serde_json::to_vec(&record).map_err(|_| AuthorityError::InvalidGrant)?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(AuthorityError::InvalidGrant);
    }
    let temporary = format!(
        ".grant-{}-{}",
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    let mut file = store
        .create_private_user_file_new(OsStr::new(&temporary))
        .map_err(AuthorityError::Io)?;
    let result = (|| {
        file.write_all(&bytes).map_err(AuthorityError::Io)?;
        file.sync_all().map_err(AuthorityError::Io)?;
        drop(file);
        store
            .rename_to(OsStr::new(&temporary), store, OsStr::new(&name), true)
            .map_err(AuthorityError::Io)?;
        store.sync().map_err(AuthorityError::Io)
    })();
    if result.is_err() {
        let _ = store.remove_file(OsStr::new(&temporary));
    }
    result
}

/// Revoke a workspace's grant without changing its configuration or index.
pub fn revoke_grant(
    user_config_parent: &std::path::Path,
    capability: &MaintainCapability,
) -> Result<(), AuthorityError> {
    require_durable_mutation()?;
    let store = open_store(user_config_parent, capability.workspace(), false)?
        .ok_or(AuthorityError::MissingGrant)?;
    let _lock = lock_store(&store, false)?;
    let name = record_name(capability.workspace())?;
    let file = store
        .open_file(std::ffi::OsStr::new(&name), false)
        .map_err(AuthorityError::Io)?
        .ok_or(AuthorityError::MissingGrant)?;
    super::source_root::verify_private_user_file(&file).map_err(AuthorityError::Io)?;
    drop(file);
    store
        .remove_file(std::ffi::OsStr::new(&name))
        .map_err(AuthorityError::Io)?;
    store.sync().map_err(AuthorityError::Io)
}

/// The model settings which an explicit local grant must bind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPolicy {
    model: String,
    repository: String,
    chunk_size: usize,
}

impl ModelPolicy {
    /// Decode the complete captured configuration and resolve its model using
    /// the same repository mapping as the embedding engine.
    pub fn from_capture(capture: &CanonicalSourceCapture) -> Result<Self, ModelPolicyError> {
        let result = Self::from_config_bytes(capture.config_bytes());
        #[cfg(all(
            feature = "semantic-search",
            any(test, all(feature = "test-helpers", debug_assertions))
        ))]
        if matches!(result, Err(ModelPolicyError::UnsupportedModel))
            && let Some(bytes) = capture.config_bytes()
        {
            let config = crate::workspace::init::decode_config(bytes)
                .map_err(|_| ModelPolicyError::InvalidConfig)?;
            if let Some(embedding) = config.embedding
                && embedding.model == "forgeplan-test"
                && crate::db::store::semantic_backend_for_test(capture.workspace())
                    .map_err(|_| ModelPolicyError::UnsupportedModel)?
                    .is_some()
            {
                return Ok(Self {
                    model: embedding.model,
                    repository: "test-only".into(),
                    chunk_size: embedding.chunk_size,
                });
            }
        }
        result
    }

    fn from_config_bytes(bytes: Option<&[u8]>) -> Result<Self, ModelPolicyError> {
        let embedding = match bytes {
            None => EmbeddingConfig::default(),
            Some(bytes) => {
                let value: serde_yaml::Value =
                    serde_yaml::from_slice(bytes).map_err(|_| ModelPolicyError::InvalidConfig)?;
                let serde_yaml::Value::Mapping(mapping) = &value else {
                    return Err(ModelPolicyError::InvalidConfig);
                };
                if matches!(
                    mapping.get(serde_yaml::Value::String("embedding".into())),
                    Some(serde_yaml::Value::Null)
                ) {
                    return Err(ModelPolicyError::InvalidConfig);
                }
                let config = crate::workspace::init::decode_config(bytes)
                    .map_err(|_| ModelPolicyError::InvalidConfig)?;
                config.embedding.unwrap_or_default()
            }
        };
        if embedding.model.is_empty() || embedding.chunk_size == 0 {
            return Err(ModelPolicyError::InvalidConfig);
        }
        let repository = resolve_repository(&embedding.model)?;
        Ok(Self {
            model: embedding.model,
            repository: repository.to_owned(),
            chunk_size: embedding.chunk_size,
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }
    pub fn repository(&self) -> &str {
        &self.repository
    }
    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }
}

#[cfg(feature = "tract-engine")]
fn resolve_repository(model: &str) -> Result<&'static str, ModelPolicyError> {
    crate::embed::resolve_repo(model).ok_or(ModelPolicyError::UnsupportedModel)
}

#[cfg(not(feature = "tract-engine"))]
fn resolve_repository(model: &str) -> Result<&'static str, ModelPolicyError> {
    if model == super::jobs::DEFAULT_MODEL_NAME {
        Ok(super::jobs::DEFAULT_MODEL_REPO)
    } else {
        Err(ModelPolicyError::UnsupportedModel)
    }
}

/// A configuration or engine limitation, never an implicit default grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelPolicyError {
    InvalidConfig,
    UnsupportedModel,
    SemanticFeatureUnavailable,
}

impl std::fmt::Display for ModelPolicyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidConfig => "invalid captured workspace configuration",
            Self::UnsupportedModel => "configured embedding model is unsupported",
            Self::SemanticFeatureUnavailable => "semantic search feature is unavailable",
        })
    }
}
impl std::error::Error for ModelPolicyError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "tract-engine")]
    async fn fixture() -> (
        tempfile::TempDir,
        PathBuf,
        MaintainCapability,
        CanonicalSourceCapture,
    ) {
        use super::super::capture::{
            CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
        };
        use super::super::source_root::OpenedSourceRoot;
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let workspace = base.join("checkout").join(".forgeplan");
        let user = base.join("user");
        std::fs::create_dir_all(&workspace).unwrap();
        let base_root =
            OpenedSourceRoot::open_registered(&base, &mut CaptureBudget::default()).unwrap();
        base_root
            .write_dir()
            .unwrap()
            .create_private_user_dir_new(std::ffi::OsStr::new("user"))
            .unwrap();
        let mut budget = CaptureBudget::default();
        let root = OpenedSourceRoot::open_registered(&workspace, &mut budget).unwrap();
        let capture = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(&workspace),
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await
        .unwrap();
        let capability = MaintainCapability::from_opened_root(workspace, root).unwrap();
        (temp, user, capability, capture)
    }

    #[cfg(feature = "tract-engine")]
    fn setup_capabilities() -> Capabilities {
        Capabilities {
            cached_maintenance: true,
            model_obtain: true,
            layout_migration: false,
        }
    }

    #[cfg(feature = "tract-engine")]
    #[tokio::test]
    async fn grant_lifecycle_requires_explicit_consent_and_does_not_change_workspace() {
        let (_temp, user, capability, capture) = fixture().await;
        let workspace = capability.workspace().to_path_buf();
        assert!(matches!(
            load_grant(
                &user,
                capability.clone(),
                &capture,
                Operation::CachedMaintenance
            ),
            Err(AuthorityError::MissingGrant)
        ));
        assert!(!user.join(STORE_DIR).exists());
        create_grant(&user, &capability, &capture, setup_capabilities()).unwrap();
        let authorized = load_grant(
            &user,
            capability.clone(),
            &capture,
            Operation::CachedMaintenance,
        )
        .unwrap();
        assert_eq!(authorized.maintenance_capability(), &capability);
        assert!(!authorized.workspace_identity().is_empty());
        assert_eq!(authorized.capabilities(), setup_capabilities());
        assert_eq!(authorized.model_policy().model(), "bge-m3");
        assert!(authorized.authorize(Operation::ModelObtain).is_ok());
        assert!(matches!(
            authorized.authorize(Operation::LayoutMigration),
            Err(AuthorityError::PermissionDenied)
        ));
        assert!(matches!(
            load_grant(
                &user,
                capability.clone(),
                &capture,
                Operation::LayoutMigration
            ),
            Err(AuthorityError::PermissionDenied)
        ));
        assert!(!workspace.join("config.yaml").exists());
        assert!(!workspace.join("lance").exists());
        revoke_grant(&user, &capability).unwrap();
        assert!(matches!(
            load_grant(&user, capability, &capture, Operation::CachedMaintenance),
            Err(AuthorityError::MissingGrant)
        ));
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn test_model_requires_installed_workspace_backend_and_real_grant() {
        use super::super::capture::{
            CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
        };
        let (_temp, user, capability, _) = fixture().await;
        std::fs::write(
            capability.workspace().join("config.yaml"),
            b"embedding:\n  model: forgeplan-test\n  chunk_size: 2000\n",
        )
        .unwrap();
        let capture = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(capability.workspace()),
            CaptureLimits::default(),
            &mut CaptureBudget::default(),
            capability.opened_root().unwrap(),
        )
        .await
        .unwrap();
        assert!(matches!(
            ModelPolicy::from_capture(&capture),
            Err(ModelPolicyError::UnsupportedModel)
        ));
        let guard = crate::db::store::install_semantic_backend_for_test(
            capability.workspace(),
            std::sync::Arc::new(|_| Ok(vec![0.0; 1024])),
        )
        .unwrap();
        assert!(matches!(
            load_grant(
                &user,
                capability.clone(),
                &capture,
                Operation::CachedMaintenance
            ),
            Err(AuthorityError::MissingGrant)
        ));
        grant_semantic_setup(&user, &capability, &capture).unwrap();
        let authorized = load_grant(
            &user,
            capability.clone(),
            &capture,
            Operation::CachedMaintenance,
        )
        .unwrap();
        assert_eq!(authorized.model_policy().repository(), "test-only");
        drop(guard);
        assert!(matches!(
            load_grant(&user, capability, &capture, Operation::CachedMaintenance),
            Err(AuthorityError::InvalidPolicy(
                ModelPolicyError::UnsupportedModel
            ))
        ));
    }

    #[cfg(feature = "tract-engine")]
    #[tokio::test]
    async fn semantic_setup_preserves_migration_and_rejects_policy_drift() {
        use super::super::capture::{
            CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
        };
        let (_temp, user, capability, capture) = fixture().await;
        let migration = Capabilities {
            cached_maintenance: false,
            model_obtain: false,
            layout_migration: true,
        };
        create_grant(&user, &capability, &capture, migration).unwrap();
        grant_semantic_setup(&user, &capability, &capture).unwrap();
        let authorized = load_grant(
            &user,
            capability.clone(),
            &capture,
            Operation::LayoutMigration,
        )
        .unwrap();
        assert_eq!(
            authorized.capabilities(),
            Capabilities {
                cached_maintenance: true,
                model_obtain: true,
                layout_migration: true,
            }
        );
        let record_path = user
            .join(STORE_DIR)
            .join(record_name(capability.workspace()).unwrap());
        let original = std::fs::read(&record_path).unwrap();
        std::fs::write(
            capability.workspace().join("config.yaml"),
            b"embedding:\n  chunk_size: 123\n",
        )
        .unwrap();
        let changed = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(capability.workspace()),
            CaptureLimits::default(),
            &mut CaptureBudget::default(),
            capability.opened_root().unwrap(),
        )
        .await
        .unwrap();
        assert!(matches!(
            grant_semantic_setup(&user, &capability, &changed),
            Err(AuthorityError::PolicyMismatch)
        ));
        assert_eq!(std::fs::read(&record_path).unwrap(), original);
        std::fs::write(&record_path, b"{").unwrap();
        assert!(matches!(
            grant_semantic_setup(&user, &capability, &capture),
            Err(AuthorityError::InvalidGrant)
        ));
        assert_eq!(std::fs::read(&record_path).unwrap(), b"{");
    }

    #[cfg(feature = "tract-engine")]
    #[tokio::test]
    async fn capability_flags_are_independent_and_clone_store_is_refused() {
        let (_temp, user, capability, capture) = fixture().await;
        let checkout = capability.workspace().parent().unwrap();
        assert!(matches!(
            create_grant(checkout, &capability, &capture, setup_capabilities()),
            Err(AuthorityError::WorkspaceMismatch)
        ));
        assert!(!checkout.join(STORE_DIR).exists());
        let flags = Capabilities {
            cached_maintenance: true,
            model_obtain: false,
            layout_migration: false,
        };
        create_grant(&user, &capability, &capture, flags).unwrap();
        assert!(
            load_grant(
                &user,
                capability.clone(),
                &capture,
                Operation::CachedMaintenance
            )
            .is_ok()
        );
        assert!(matches!(
            load_grant(&user, capability.clone(), &capture, Operation::ModelObtain),
            Err(AuthorityError::PermissionDenied)
        ));
        assert!(matches!(
            load_grant(&user, capability, &capture, Operation::LayoutMigration),
            Err(AuthorityError::PermissionDenied)
        ));
    }

    #[cfg(feature = "tract-engine")]
    #[tokio::test]
    async fn copied_or_replaced_workspace_and_changed_policy_are_denied() {
        use super::super::capture::{
            CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
        };
        use super::super::source_root::OpenedSourceRoot;
        let (_temp, user, capability, capture) = fixture().await;
        create_grant(&user, &capability, &capture, setup_capabilities()).unwrap();
        let workspace = capability.workspace().to_path_buf();
        let copy = workspace.parent().unwrap().join("copy");
        std::fs::create_dir(&copy).unwrap();
        let copy_root =
            OpenedSourceRoot::open_registered(&copy, &mut CaptureBudget::default()).unwrap();
        let copy_capture = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(&copy),
            CaptureLimits::default(),
            &mut CaptureBudget::default(),
            &copy_root,
        )
        .await
        .unwrap();
        let copy_capability = MaintainCapability::from_opened_root(&copy, copy_root).unwrap();
        let store = user.join(STORE_DIR);
        std::fs::copy(
            store.join(record_name(&workspace).unwrap()),
            store.join(record_name(&copy).unwrap()),
        )
        .unwrap();
        assert!(matches!(
            load_grant(
                &user,
                copy_capability,
                &copy_capture,
                Operation::CachedMaintenance
            ),
            Err(AuthorityError::WorkspaceMismatch)
        ));
        let config = workspace.join("config.yaml");
        std::fs::write(
            &config,
            b"# keep\nembedding:\n  model: bge-m3\n  chunk_size: 123\n",
        )
        .unwrap();
        let root = capability.opened_root().unwrap();
        let updated = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(&workspace),
            CaptureLimits::default(),
            &mut CaptureBudget::default(),
            root,
        )
        .await
        .unwrap();
        assert!(matches!(
            load_grant(
                &user,
                capability.clone(),
                &updated,
                Operation::CachedMaintenance
            ),
            Err(AuthorityError::PolicyMismatch)
        ));
        assert_eq!(
            std::fs::read(&config).unwrap(),
            b"# keep\nembedding:\n  model: bge-m3\n  chunk_size: 123\n"
        );
        drop(updated);
        drop(capture);
        drop(capability);
        let moved = workspace.with_file_name("old-forgeplan");
        std::fs::rename(&workspace, &moved).unwrap();
        std::fs::create_dir(&workspace).unwrap();
        let new_root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let new_capture = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(&workspace),
            CaptureLimits::default(),
            &mut CaptureBudget::default(),
            &new_root,
        )
        .await
        .unwrap();
        let replacement = MaintainCapability::from_opened_root(&workspace, new_root).unwrap();
        assert!(matches!(
            load_grant(
                &user,
                replacement,
                &new_capture,
                Operation::CachedMaintenance
            ),
            Err(AuthorityError::WorkspaceMismatch)
        ));
        let moved_root =
            OpenedSourceRoot::open_registered(&moved, &mut CaptureBudget::default()).unwrap();
        let moved_capture = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(&moved),
            CaptureLimits::default(),
            &mut CaptureBudget::default(),
            &moved_root,
        )
        .await
        .unwrap();
        let moved_capability = MaintainCapability::from_opened_root(moved, moved_root).unwrap();
        assert!(matches!(
            load_grant(
                &user,
                moved_capability,
                &moved_capture,
                Operation::CachedMaintenance
            ),
            Err(AuthorityError::MissingGrant)
        ));
    }

    #[cfg(all(feature = "tract-engine", unix))]
    #[tokio::test]
    async fn held_root_cannot_authorize_after_path_replacement() {
        let (_temp, user, capability, capture) = fixture().await;
        create_grant(&user, &capability, &capture, setup_capabilities()).unwrap();
        let workspace = capability.workspace();
        std::fs::rename(workspace, workspace.with_file_name("moved")).unwrap();
        std::fs::create_dir(workspace).unwrap();
        assert!(matches!(
            load_grant(
                &user,
                capability.clone(),
                &capture,
                Operation::CachedMaintenance
            ),
            Err(AuthorityError::WorkspaceMismatch)
        ));
    }

    #[cfg(feature = "tract-engine")]
    #[tokio::test]
    async fn malformed_version_and_corrupted_records_are_refused() {
        let (_temp, user, capability, capture) = fixture().await;
        create_grant(&user, &capability, &capture, setup_capabilities()).unwrap();
        let path = user
            .join(STORE_DIR)
            .join(record_name(capability.workspace()).unwrap());
        let original = std::fs::read(&path).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&original).unwrap();
        value["version"] = serde_json::json!(99);
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(matches!(
            load_grant(
                &user,
                capability.clone(),
                &capture,
                Operation::CachedMaintenance
            ),
            Err(AuthorityError::InvalidGrant)
        ));
        std::fs::write(&path, b"{").unwrap();
        assert!(matches!(
            load_grant(&user, capability, &capture, Operation::CachedMaintenance),
            Err(AuthorityError::InvalidGrant)
        ));
    }

    #[cfg(all(feature = "tract-engine", unix))]
    #[tokio::test]
    async fn symlink_and_unsafe_permissions_are_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (_temp, user, capability, capture) = fixture().await;
        create_grant(&user, &capability, &capture, setup_capabilities()).unwrap();
        let path = user
            .join(STORE_DIR)
            .join(record_name(capability.workspace()).unwrap());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            load_grant(
                &user,
                capability.clone(),
                &capture,
                Operation::CachedMaintenance
            )
            .is_err()
        );
        std::fs::remove_file(&path).unwrap();
        let foreign = user.join("foreign");
        std::fs::write(&foreign, b"untouched").unwrap();
        symlink(&foreign, &path).unwrap();
        assert!(load_grant(&user, capability, &capture, Operation::CachedMaintenance).is_err());
        assert_eq!(std::fs::read(&foreign).unwrap(), b"untouched");
    }

    #[test]
    fn invalid_config_is_not_defaulted() {
        for bytes in [
            b"[]".as_slice(),
            b"embedding: [".as_slice(),
            b"embedding: null".as_slice(),
            b"embedding:\n  chunk_size: 0".as_slice(),
        ] {
            assert_eq!(
                ModelPolicy::from_config_bytes(Some(bytes)),
                Err(ModelPolicyError::InvalidConfig)
            );
        }
    }

    #[cfg(feature = "tract-engine")]
    #[test]
    fn captured_policy_uses_defaults_and_rejects_custom_unknown_models() {
        let default = ModelPolicy::from_config_bytes(None).unwrap();
        assert_eq!(default.model(), "bge-m3");
        assert_eq!(default.repository(), "BAAI/bge-m3");
        assert_eq!(default.chunk_size(), 2000);
        let custom = b"embedding:\n  model: unknown-model\n  chunk_size: 123\n";
        assert_eq!(
            ModelPolicy::from_config_bytes(Some(custom)),
            Err(ModelPolicyError::UnsupportedModel)
        );
        let changed = ModelPolicy::from_config_bytes(Some(
            b"embedding:\n  model: bge-m3\n  chunk_size: 123\n",
        ))
        .unwrap();
        assert_eq!(changed.chunk_size(), 123);
        assert_ne!(default, changed);
    }

    #[cfg(feature = "tract-engine")]
    #[test]
    fn unrelated_yaml_and_comments_do_not_change_policy() {
        let first = ModelPolicy::from_config_bytes(Some(
            b"project_name: first\n# comment\nembedding:\n  model: bge-m3\n",
        ))
        .unwrap();
        let second = ModelPolicy::from_config_bytes(Some(
            b"project_name: second\nembedding:\n  model: bge-m3\n",
        ))
        .unwrap();
        assert_eq!(first, second);
    }

    #[cfg(not(feature = "tract-engine"))]
    #[test]
    fn model_identity_does_not_require_inference_feature() {
        let policy = ModelPolicy::from_config_bytes(None).unwrap();
        assert_eq!(policy.model(), super::super::jobs::DEFAULT_MODEL_NAME);
        assert_eq!(policy.repository(), super::super::jobs::DEFAULT_MODEL_REPO);
        assert_eq!(
            ModelPolicy::from_config_bytes(Some(b"embedding:\n  model: other\n")),
            Err(ModelPolicyError::UnsupportedModel)
        );
    }
}
