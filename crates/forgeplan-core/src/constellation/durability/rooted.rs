//! Handle-relative object storage for an authorized local index publisher.
//!
//! Constructing this store is not authorization. Its caller must first bind
//! the opened root to an explicit local maintenance grant and hold the owner.

use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;

use async_trait::async_trait;
use futures::{FutureExt, future::BoxFuture, stream::BoxStream};
use lance_io::object_store::{ObjectStoreParams, ObjectStoreProvider, ObjectStoreRegistry};
use object_store::{
    GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, PutMode,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, path::Path as ObjectPath,
};
use reqwest::Url;

use crate::constellation::read_backend::{ConfinedReadBackend, ReadStage};
use crate::constellation::source_root::{OpenedSourceRoot, WriteDir};
use crate::constellation::{ConstellationError, storage};

const STORE: &str = "rooted-lance-writer";
static STAGE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn io_error(error: io::Error) -> object_store::Error {
    object_store::Error::Generic {
        store: STORE,
        source: Box::new(error),
    }
}

fn path_error(path: &ObjectPath, error: io::Error) -> object_store::Error {
    match error.kind() {
        io::ErrorKind::NotFound => object_store::Error::NotFound {
            path: path.to_string(),
            source: Box::new(error),
        },
        io::ErrorKind::AlreadyExists => object_store::Error::AlreadyExists {
            path: path.to_string(),
            source: Box::new(error),
        },
        _ => io_error(error),
    }
}

fn unsupported(message: &'static str) -> object_store::Error {
    object_store::Error::NotSupported {
        source: Box::new(io::Error::new(io::ErrorKind::Unsupported, message)),
    }
}

/// One writer store, bound to the same held root as its reader.
#[derive(Debug)]
pub(crate) struct RootedWriteBackend {
    _root: OpenedSourceRoot,
    index: Arc<WriteDir>,
    index_path: ObjectPath,
    legacy_v5: bool,
    reader: Arc<ConfinedReadBackend>,
}

impl fmt::Display for RootedWriteBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(STORE)
    }
}

impl RootedWriteBackend {
    /// Open an existing index through the supplied root. Never creates it.
    pub(crate) fn open(
        root: &OpenedSourceRoot,
        workspace: &Path,
    ) -> Result<Arc<Self>, ConstellationError> {
        Self::open_inner(root, workspace, false, false, None)
    }

    /// Create the index namespace only after the authorized owner is held.
    pub(crate) fn open_or_create(
        root: &OpenedSourceRoot,
        workspace: &Path,
    ) -> Result<Arc<Self>, ConstellationError> {
        Self::open_inner(root, workspace, true, false, None)
    }

    pub(crate) fn open_or_create_with_check(
        root: &OpenedSourceRoot,
        workspace: &Path,
        check: &dyn Fn() -> Result<(), ConstellationError>,
    ) -> Result<Arc<Self>, ConstellationError> {
        Self::open_inner(root, workspace, true, false, Some(check))
    }

    pub(crate) fn open_legacy(
        root: &OpenedSourceRoot,
        workspace: &Path,
    ) -> Result<Arc<Self>, ConstellationError> {
        Self::open_inner(root, workspace, false, true, None)
    }

    pub(crate) fn open_legacy_tree(
        root: &OpenedSourceRoot,
        workspace: &Path,
        owner_index: &super::super::source_root::PhysicalIdentity,
        held: &WriteDir,
        transaction: &str,
        tree: super::super::read_backend::LegacyRebuildTree,
    ) -> Result<Arc<Self>, ConstellationError> {
        use super::super::read_backend::LegacyRebuildTree;
        if !root.matches_request(workspace)
            || transaction.len() != 32
            || !transaction
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "invalid legacy rebuild binding".into(),
            });
        }
        let parts: Vec<String> = match tree {
            LegacyRebuildTree::UnpublishedStage => {
                vec![format!(".semantic-rebuild-{transaction}"), "staged".into()]
            }
            LegacyRebuildTree::PublishedBackup => vec![
                "legacy-semantic-rebuild".into(),
                transaction.into(),
                "backup".into(),
            ],
        };
        let io_failure = |error: io::Error| ConstellationError::IndexGenerationUnavailable {
            detail: format!("cannot bind legacy rebuild tree: {error}"),
        };
        let workspace_dir = root.write_dir().map_err(io_failure)?;
        workspace_dir
            .ensure_durable_namespace()
            .map_err(io_failure)?;
        let mut expected = workspace_dir
            .open_dir(OsStr::new("lance"))
            .map_err(io_failure)?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "index directory is absent".into(),
            })?;
        if &expected.identity().map_err(io_failure)? != owner_index {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "legacy index changed after owner acquisition".into(),
            });
        }
        let mut logical = workspace.join("lance");
        for part in &parts {
            expected = expected
                .open_dir(OsStr::new(part))
                .map_err(io_failure)?
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: "legacy rebuild directory is absent".into(),
                })?;
            logical.push(part);
        }
        if expected.identity().map_err(io_failure)? != held.identity().map_err(io_failure)? {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "held legacy rebuild directory does not match its transaction".into(),
            });
        }
        let index = held.try_clone().map_err(io_failure)?;
        let read_index = index.as_read_dir().map_err(io_failure)?;
        let stage = Arc::new(ReadStage::new(Instant::now()));
        stage.finish_selection();
        let reader = Arc::new(ConfinedReadBackend::from_legacy_rebuild_tree(
            root,
            workspace,
            &read_index,
            transaction,
            tree,
            stage,
        )?);
        let index_path =
            ObjectPath::from_absolute_path(logical).map_err(|error| ConstellationError::Io {
                detail: error.to_string(),
            })?;
        Ok(Arc::new(Self {
            _root: root.clone(),
            index: Arc::new(index),
            index_path,
            legacy_v5: true,
            reader,
        }))
    }

    /// Bind a fixed-table v5 repair tree already held by an admitted repair.
    pub(crate) fn open_legacy_repair_tree(
        root: &OpenedSourceRoot,
        workspace: &Path,
        owner_index: &super::super::source_root::PhysicalIdentity,
        held: &WriteDir,
        plan_dir: &str,
        child: &str,
    ) -> Result<Arc<Self>, ConstellationError> {
        let hex = |value: &str| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        };
        let plan = plan_dir.strip_prefix("legacy-repair-").ok_or_else(|| {
            ConstellationError::IndexGenerationUnavailable {
                detail: "invalid legacy repair plan directory".into(),
            }
        })?;
        let mut parts = plan.split('-');
        let valid_plan =
            parts.next().is_some_and(hex) && parts.next().is_none_or(hex) && parts.next().is_none();
        if !root.matches_request(workspace)
            || !valid_plan
            || !(child == "backup" || child.strip_prefix("stage-").is_some_and(hex))
        {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "invalid legacy repair tree binding".into(),
            });
        }
        let fail = |error: io::Error| ConstellationError::IndexGenerationUnavailable {
            detail: format!("cannot bind legacy repair tree: {error}"),
        };
        let workspace_dir = root.write_dir().map_err(fail)?;
        workspace_dir.ensure_durable_namespace().map_err(fail)?;
        let index = workspace_dir
            .open_dir(OsStr::new("lance"))
            .map_err(fail)?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "index directory is absent".into(),
            })?;
        if &index.identity().map_err(fail)? != owner_index {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "legacy index changed after owner acquisition".into(),
            });
        }
        let plan = index
            .open_dir(OsStr::new(plan_dir))
            .map_err(fail)?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "legacy repair plan directory is absent".into(),
            })?;
        let expected = plan
            .open_dir(OsStr::new(child))
            .map_err(fail)?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "legacy repair tree is absent".into(),
            })?;
        if expected.identity().map_err(fail)? != held.identity().map_err(fail)? {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "held legacy repair tree does not match its plan".into(),
            });
        }
        let index = held.try_clone().map_err(fail)?;
        let read_index = index.as_read_dir().map_err(fail)?;
        let stage = Arc::new(ReadStage::new(Instant::now()));
        stage.finish_selection();
        let reader = Arc::new(ConfinedReadBackend::from_legacy_repair_tree(
            root,
            workspace,
            &read_index,
            plan_dir,
            child,
            stage,
        )?);
        let logical = workspace.join("lance").join(plan_dir).join(child);
        let index_path =
            ObjectPath::from_absolute_path(logical).map_err(|error| ConstellationError::Io {
                detail: error.to_string(),
            })?;
        Ok(Arc::new(Self {
            _root: root.clone(),
            index: Arc::new(index),
            index_path,
            legacy_v5: true,
            reader,
        }))
    }

    fn open_inner(
        root: &OpenedSourceRoot,
        workspace: &Path,
        create: bool,
        legacy_v5: bool,
        before_create: Option<&dyn Fn() -> Result<(), ConstellationError>>,
    ) -> Result<Arc<Self>, ConstellationError> {
        if !root.matches_request(workspace) {
            return Err(ConstellationError::SourceUnavailable {
                detail: "writer root does not match its workspace".into(),
            });
        }
        let workspace_dir = root.write_dir().map_err(|e| ConstellationError::Io {
            detail: format!("cannot bind workspace for writing: {e}"),
        })?;
        workspace_dir.ensure_durable_namespace().map_err(|error| {
            ConstellationError::UnsupportedIndexFilesystem {
                detail: format!("rooted workspace namespace is unsupported: {error}"),
            }
        })?;
        workspace_dir.verify_supported_volume().map_err(|error| {
            ConstellationError::UnsupportedIndexFilesystem {
                detail: format!("rooted workspace volume is unsupported: {error}"),
            }
        })?;
        let (index, created) = match workspace_dir.open_dir(OsStr::new("lance")).map_err(|e| {
            ConstellationError::Io {
                detail: format!("cannot open rooted index: {e}"),
            }
        })? {
            Some(index) => (index, false),
            None if create => {
                if let Some(check) = before_create {
                    check()?;
                }
                (
                    workspace_dir.create_dir(OsStr::new("lance")).map_err(|e| {
                        ConstellationError::Io {
                            detail: format!("cannot create rooted index: {e}"),
                        }
                    })?,
                    true,
                )
            }
            None => {
                return Err(ConstellationError::IndexGenerationUnavailable {
                    detail: "rooted index directory is absent".into(),
                });
            }
        };
        if create
            && (created
                || index
                    .open_file(OsStr::new(storage::CURRENT_FILE_NAME), false)
                    .map_err(|e| ConstellationError::Io {
                        detail: format!("cannot inspect rooted CURRENT: {e}"),
                    })?
                    .is_none())
        {
            if let Some(check) = before_create {
                check()?;
            }
            workspace_dir
                .sync()
                .map_err(|e| ConstellationError::DurabilityUnavailable {
                    detail: format!("cannot acknowledge rooted index creation: {e}"),
                })?;
        }
        index.verify_supported_volume().map_err(|error| {
            ConstellationError::UnsupportedIndexFilesystem {
                detail: format!("rooted index volume is unsupported: {error}"),
            }
        })?;
        let read_index = root
            .dir()
            .open_dir(OsStr::new("lance"))
            .map_err(|e| ConstellationError::Io {
                detail: format!("cannot read rooted index: {e}"),
            })?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "rooted index directory disappeared".into(),
            })?;
        if index.identity().map_err(|e| ConstellationError::Io {
            detail: e.to_string(),
        })? != read_index.identity().map_err(|e| ConstellationError::Io {
            detail: e.to_string(),
        })? {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "rooted index changed while opening".into(),
            });
        }
        let stage = Arc::new(ReadStage::new(Instant::now()));
        stage.finish_selection();
        let reader = Arc::new(if legacy_v5 {
            ConfinedReadBackend::from_index_legacy(root, workspace, &read_index, stage)?
        } else {
            ConfinedReadBackend::from_index(root, workspace, &read_index, stage)?
        });
        let index_path = ObjectPath::from_absolute_path(workspace.join("lance")).map_err(|e| {
            ConstellationError::Io {
                detail: format!("invalid rooted index path: {e}"),
            }
        })?;
        Ok(Arc::new(Self {
            _root: root.clone(),
            index: Arc::new(index),
            index_path,
            legacy_v5,
            reader,
        }))
    }

    pub(crate) fn index_identity(
        &self,
    ) -> Result<super::super::source_root::PhysicalIdentity, ConstellationError> {
        self.index
            .identity()
            .map_err(|error| ConstellationError::Io {
                detail: format!("cannot identify rooted index: {error}"),
            })
    }

    /// Private per-publisher registry prevents external-base URIs escaping it.
    pub(crate) fn session(self: &Arc<Self>) -> Arc<lance::session::Session> {
        self.session_with_store(self.clone())
    }

    pub(crate) fn session_with_store(
        self: &Arc<Self>,
        store: Arc<dyn ObjectStore>,
    ) -> Arc<lance::session::Session> {
        let registry = Arc::new(ObjectStoreRegistry::empty());
        let provider: Arc<dyn ObjectStoreProvider> = Arc::new(RootedProvider {
            backend: self.clone(),
            store,
        });
        registry.insert("file", provider.clone());
        registry.insert("file-object-store", provider);
        Arc::new(lance::session::Session::new(0, 0, registry))
    }

    fn components<'a>(&self, path: &'a ObjectPath) -> object_store::Result<&'a str> {
        if !path.prefix_matches(&self.index_path) {
            return Err(unsupported("object outside bound index"));
        }
        let rest = path
            .as_ref()
            .strip_prefix(self.index_path.as_ref())
            .unwrap_or("");
        let rest = if rest.is_empty() {
            ""
        } else {
            rest.strip_prefix('/')
                .ok_or_else(|| unsupported("invalid index boundary"))?
        };
        if rest.is_empty() {
            return Ok(rest);
        }
        let mut parts = rest.split('/');
        let first = parts.next().ok_or_else(|| unsupported("missing dataset"))?;
        let allowed = if self.legacy_v5 {
            [
                crate::db::migrate::IDENTITY_V5_ARTIFACTS_TABLE,
                crate::db::migrate::IDENTITY_V5_RELATIONS_TABLE,
                crate::db::migrate::IDENTITY_V5_EVIDENCE_TABLE,
            ]
            .iter()
            .any(|name| first.strip_suffix(".lance") == Some(*name))
        } else {
            storage::ACTIVE_TABLES
                .iter()
                .any(|(_, name)| first.strip_suffix(".lance") == Some(*name))
        };
        if !allowed
            || first.contains('\\')
            || first.contains('\0')
            || parts.any(|part| {
                part.is_empty()
                    || part == "."
                    || part == ".."
                    || part.contains('\\')
                    || part.contains('\0')
            })
        {
            return Err(unsupported("object outside bound datasets"));
        }
        Ok(rest)
    }

    fn parent(&self, path: &ObjectPath, create: bool) -> object_store::Result<(WriteDir, String)> {
        let rest = self.components(path)?;
        let (parents, name) = rest
            .rsplit_once('/')
            .ok_or_else(|| unsupported("object must be inside a dataset"))?;
        let mut dir = self.index.try_clone().map_err(io_error)?;
        for component in parents.split('/') {
            dir = if create {
                dir.create_dir(OsStr::new(component)).map_err(io_error)?
            } else {
                dir.open_dir(OsStr::new(component))
                    .map_err(io_error)?
                    .ok_or_else(|| path_error(path, io::Error::from(io::ErrorKind::NotFound)))?
            };
        }
        Ok((dir, name.to_owned()))
    }

    /// Flush the tracker's exact closure through the held directory handles.
    pub(crate) fn sync_written_set(
        &self,
        tracker: &super::StageTracker,
        write_set: &super::WriteSet,
    ) -> Result<super::DurableStage, ConstellationError> {
        self.sync_written_set_with_check(tracker, write_set, &|| Ok(()))
    }

    pub(crate) fn sync_written_set_with_check(
        &self,
        tracker: &super::StageTracker,
        write_set: &super::WriteSet,
        check: &dyn Fn() -> Result<(), ConstellationError>,
    ) -> Result<super::DurableStage, ConstellationError> {
        let failure = |error: object_store::Error| ConstellationError::DurabilityUnavailable {
            detail: format!("rooted write closure: {error}"),
        };
        let explained = tracker.explained_disappearances();
        let mut files_synced = 0;
        for key in &write_set.files {
            let path = ObjectPath::parse(key).map_err(|error| failure(error.into()))?;
            let (dir, name) = match self.parent(&path, false) {
                Ok(parent) => parent,
                Err(object_store::Error::NotFound { .. }) if explained.contains(key) => continue,
                Err(error) => return Err(failure(error)),
            };
            match dir.open_file(OsStr::new(&name), true) {
                Ok(Some(file)) => {
                    check()?;
                    file.sync_all().map_err(|error| failure(io_error(error)))?;
                    files_synced += 1;
                }
                Ok(None) if explained.contains(key) => {}
                Ok(None) => {
                    return Err(failure(path_error(
                        &path,
                        io::Error::from(io::ErrorKind::NotFound),
                    )));
                }
                Err(error) => return Err(failure(path_error(&path, error))),
            }
        }
        let mut directories: Vec<&String> = write_set.directories.iter().collect();
        directories.sort_by_key(|name| std::cmp::Reverse(name.matches('/').count()));
        let mut directories_synced = 0;
        for key in directories {
            let path = ObjectPath::parse(key).map_err(|error| failure(error.into()))?;
            if self.index_path.prefix_matches(&path) && path != self.index_path {
                continue;
            }
            let components = self.components(&path).map_err(&failure)?;
            let mut directory = self
                .index
                .try_clone()
                .map_err(|error| failure(io_error(error)))?;
            let mut missing = false;
            for component in components
                .split('/')
                .filter(|component| !component.is_empty())
            {
                match directory
                    .open_dir(OsStr::new(component))
                    .map_err(|error| failure(io_error(error)))?
                {
                    Some(next) => directory = next,
                    None => {
                        missing = true;
                        break;
                    }
                }
            }
            if missing {
                if explained.iter().any(|deleted| {
                    deleted.starts_with(key) && deleted.as_bytes().get(key.len()) == Some(&b'/')
                }) {
                    continue;
                }
                return Err(failure(path_error(
                    &path,
                    io::Error::from(io::ErrorKind::NotFound),
                )));
            }
            check()?;
            directory.sync().map_err(|error| failure(io_error(error)))?;
            directories_synced += 1;
        }
        check()?;
        self.index
            .sync()
            .map_err(|error| failure(io_error(error)))?;
        Ok(super::DurableStage {
            files_synced,
            directories_synced,
        })
    }

    fn stage(&self, destination: &ObjectPath, replace: bool) -> object_store::Result<StagedObject> {
        let (dest, name) = self.parent(destination, true)?;
        for _ in 0..32 {
            let stage_name = format!(
                ".forgeplan-stage-{}-{}",
                std::process::id(),
                STAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            );
            match self.index.create_dir_new(OsStr::new(&stage_name)) {
                Ok(stage) => {
                    let file = match stage.create_file_new(OsStr::new("object")) {
                        Ok(file) => file,
                        Err(error) => {
                            drop(stage);
                            if let Err(cleanup) = self.index.remove_dir(OsStr::new(&stage_name)) {
                                tracing::warn!(%cleanup, "cannot remove failed writer stage");
                            }
                            return Err(io_error(error));
                        }
                    };
                    return Ok(StagedObject {
                        index: self.index.clone(),
                        stage: Some(stage),
                        stage_name,
                        dest,
                        name,
                        file: Some(Arc::new(Mutex::new(file))),
                        replace,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_error(e)),
            }
        }
        Err(io_error(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "cannot allocate private writer stage",
        )))
    }
}

#[derive(Debug)]
struct RootedProvider {
    backend: Arc<RootedWriteBackend>,
    store: Arc<dyn ObjectStore>,
}
impl RootedProvider {
    fn path(&self, url: &Url) -> lance::Result<ObjectPath> {
        let invalid = if !matches!(url.scheme(), "file" | "file-object-store") {
            Some("unsupported scheme")
        } else if url.host_str().is_some_and(|host| !host.is_empty()) {
            Some("non-local authority")
        } else if !url.username().is_empty() || url.password().is_some() {
            Some("userinfo")
        } else if url.port().is_some() {
            Some("port")
        } else if url.query().is_some_and(|query| !query.is_empty()) {
            Some("query")
        } else if url.fragment().is_some() {
            Some("fragment")
        } else {
            None
        };
        if let Some(reason) = invalid {
            return Err(lance::Error::invalid_input(format!(
                "invalid rooted writer URL ({reason}; scheme={}, path={})",
                url.scheme(),
                url.path(),
            )));
        }
        let path = ObjectPath::from_url_path(url.path()).map_err(|error| {
            lance::Error::invalid_input(format!("invalid rooted writer object path: {error}"))
        })?;
        self.backend.components(&path).map_err(|error| {
            lance::Error::invalid_input(format!(
                "rooted writer path is outside its admission: {error}"
            ))
        })?;
        Ok(path)
    }
}

#[async_trait]
impl ObjectStoreProvider for RootedProvider {
    async fn new_store(
        &self,
        base_path: Url,
        params: &ObjectStoreParams,
    ) -> lance::Result<lance_io::object_store::ObjectStore> {
        self.path(&base_path)?;
        let location = Url::parse("file-object-store:///")
            .map_err(|e| lance::Error::invalid_input(e.to_string()))?;
        Ok(lance_io::object_store::ObjectStore::new(
            self.store.clone(),
            location,
            params.block_size,
            None,
            false,
            false,
            lance_io::object_store::DEFAULT_LOCAL_IO_PARALLELISM,
            lance_io::object_store::DEFAULT_DOWNLOAD_RETRY_COUNT,
            None,
        ))
    }
    fn extract_path(&self, url: &Url) -> lance::Result<ObjectPath> {
        self.path(url)
    }
}

#[derive(Debug)]
struct StagedObject {
    index: Arc<WriteDir>,
    stage: Option<WriteDir>,
    stage_name: String,
    dest: WriteDir,
    name: String,
    file: Option<Arc<Mutex<std::fs::File>>>,
    replace: bool,
}
impl StagedObject {
    fn finish(&mut self, path: &ObjectPath) -> object_store::Result<PutResult> {
        let file = self
            .file
            .take()
            .ok_or_else(|| unsupported("upload already closed"))?;
        let file = Arc::try_unwrap(file)
            .map_err(|_| unsupported("multipart parts remain in flight"))?
            .into_inner()
            .map_err(|_| io_error(io::Error::other("upload lock poisoned")))?;
        file.sync_all().map_err(io_error)?;
        drop(file);
        let stage = self
            .stage
            .as_ref()
            .ok_or_else(|| unsupported("upload already closed"))?;
        stage
            .rename_to(
                OsStr::new("object"),
                &self.dest,
                OsStr::new(&self.name),
                self.replace,
            )
            .map_err(|e| path_error(path, e))?;
        self.dest.sync().map_err(io_error)?;
        Ok(PutResult {
            e_tag: None,
            version: None,
        })
    }
}
impl Drop for StagedObject {
    fn drop(&mut self) {
        self.file.take();
        if let Some(stage) = self.stage.take() {
            if let Err(error) = stage.remove_file(OsStr::new("object"))
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "cannot remove staged object");
            }
            drop(stage);
            if let Err(error) = self.index.remove_dir(OsStr::new(&self.stage_name))
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "cannot remove writer stage");
            }
        }
    }
}

#[derive(Debug)]
struct RootedMultipart {
    object: StagedObject,
    path: ObjectPath,
    next: u64,
}
#[async_trait]
impl MultipartUpload for RootedMultipart {
    fn put_part(&mut self, data: PutPayload) -> BoxFuture<'static, object_store::Result<()>> {
        let Some(file) = self.object.file.as_ref().cloned() else {
            return async { Err(unsupported("upload already closed")) }.boxed();
        };
        let offset = self.next;
        let Some(next) = offset.checked_add(data.content_length() as u64) else {
            return async { Err(unsupported("multipart size overflow")) }.boxed();
        };
        self.next = next;
        async move {
            let mut file = file
                .lock()
                .map_err(|_| io_error(io::Error::other("upload lock poisoned")))?;
            file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
            for chunk in data {
                file.write_all(&chunk).map_err(io_error)?;
            }
            Ok(())
        }
        .boxed()
    }
    async fn complete(&mut self) -> object_store::Result<PutResult> {
        self.object.finish(&self.path)
    }
    async fn abort(&mut self) -> object_store::Result<()> {
        if self
            .object
            .file
            .as_ref()
            .is_some_and(|file| Arc::strong_count(file) != 1)
        {
            return Err(unsupported("multipart parts remain in flight"));
        }
        self.object.file.take();
        let stage = self
            .object
            .stage
            .as_ref()
            .ok_or_else(|| unsupported("upload already closed"))?;
        stage.remove_file(OsStr::new("object")).map_err(io_error)?;
        Ok(())
    }
}

#[async_trait]
impl ObjectStore for RootedWriteBackend {
    async fn put_opts(
        &self,
        location: &ObjectPath,
        payload: PutPayload,
        options: PutOptions,
    ) -> object_store::Result<PutResult> {
        if !options.attributes.is_empty() {
            return Err(unsupported("object attributes are unsupported"));
        }
        let replace = match options.mode {
            PutMode::Overwrite => true,
            PutMode::Create => false,
            PutMode::Update(_) => return Err(unsupported("conditional updates are unsupported")),
        };
        let mut staged = self.stage(location, replace)?;
        {
            let mut file = staged
                .file
                .as_ref()
                .ok_or_else(|| unsupported("upload already closed"))?
                .lock()
                .map_err(|_| io_error(io::Error::other("upload lock poisoned")))?;
            for chunk in payload {
                file.write_all(&chunk).map_err(io_error)?;
            }
        }
        staged.finish(location)
    }
    async fn put_multipart_opts(
        &self,
        location: &ObjectPath,
        options: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        if !options.attributes.is_empty() {
            return Err(unsupported("object attributes are unsupported"));
        }
        Ok(Box::new(RootedMultipart {
            object: self.stage(location, true)?,
            path: location.clone(),
            next: 0,
        }))
    }
    async fn get_opts(
        &self,
        location: &ObjectPath,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.reader.get_opts(location, options).await
    }
    async fn delete(&self, location: &ObjectPath) -> object_store::Result<()> {
        let (dir, name) = self.parent(location, false)?;
        dir.remove_file(OsStr::new(&name))
            .map_err(|e| path_error(location, e))
    }
    fn list(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.reader.list(prefix)
    }
    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> object_store::Result<ListResult> {
        self.reader.list_with_delimiter(prefix).await
    }
    async fn copy(&self, from: &ObjectPath, to: &ObjectPath) -> object_store::Result<()> {
        self.copy_inner(from, to, true)
    }
    async fn copy_if_not_exists(
        &self,
        from: &ObjectPath,
        to: &ObjectPath,
    ) -> object_store::Result<()> {
        self.copy_inner(from, to, false)
    }
    async fn rename(&self, from: &ObjectPath, to: &ObjectPath) -> object_store::Result<()> {
        self.rename_inner(from, to, true)
    }
    async fn rename_if_not_exists(
        &self,
        from: &ObjectPath,
        to: &ObjectPath,
    ) -> object_store::Result<()> {
        self.rename_inner(from, to, false)
    }
}
impl RootedWriteBackend {
    fn copy_inner(
        &self,
        from: &ObjectPath,
        to: &ObjectPath,
        replace: bool,
    ) -> object_store::Result<()> {
        let (source, name) = self.parent(from, false)?;
        let mut source = source
            .open_file(OsStr::new(&name), false)
            .map_err(|e| path_error(from, e))?
            .ok_or_else(|| path_error(from, io::Error::from(io::ErrorKind::NotFound)))?;
        let mut staged = self.stage(to, replace)?;
        {
            let mut destination = staged
                .file
                .as_ref()
                .ok_or_else(|| unsupported("upload already closed"))?
                .lock()
                .map_err(|_| io_error(io::Error::other("upload lock poisoned")))?;
            io::copy(&mut source, &mut *destination).map_err(io_error)?;
        }
        staged.finish(to).map(|_| ())
    }
    fn rename_inner(
        &self,
        from: &ObjectPath,
        to: &ObjectPath,
        replace: bool,
    ) -> object_store::Result<()> {
        let (source, source_name) = self.parent(from, false)?;
        let (dest, dest_name) = self.parent(to, true)?;
        source
            .rename_to(
                OsStr::new(&source_name),
                &dest,
                OsStr::new(&dest_name),
                replace,
            )
            .map_err(|e| path_error(to, e))
    }
}

#[cfg(test)]
mod tests {
    fn assert_windows_namespace_refusal(error: ConstellationError) {
        match error {
            ConstellationError::UnsupportedIndexFilesystem { detail } => {
                assert!(
                    detail.contains("Windows namespace operations are unavailable"),
                    "{detail}"
                );
            }
            other => panic!("expected rooted namespace refusal, got {other:?}"),
        }
    }

    use super::*;
    use crate::constellation::capture::CaptureBudget;

    #[test]
    fn index_creation_is_explicit_and_uses_the_held_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let _owner = crate::constellation::owner::acquire_owner_rooted(
            &root,
            &workspace,
            std::time::Duration::from_secs(1),
        )
        .unwrap();
        assert!(RootedWriteBackend::open(&root, &workspace).is_err());
        assert!(!workspace.join("lance").exists());
        if cfg!(windows) {
            let error = RootedWriteBackend::open_or_create(&root, &workspace)
                .expect_err("Windows must refuse rooted namespace creation");
            assert_windows_namespace_refusal(error);
            assert!(!workspace.join("lance").exists());
            return;
        }
        let writer = RootedWriteBackend::open_or_create(&root, &workspace).unwrap();
        assert!(workspace.join("lance").is_dir());
        assert!(
            RootedWriteBackend::open(&root, &workspace)
                .unwrap()
                .index_identity()
                .unwrap()
                == writer.index_identity().unwrap()
        );
    }
    #[test]
    fn rooted_provider_reports_rejected_url_components_without_widening_admission() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("lance")).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        if cfg!(windows) {
            let before = std::fs::read_dir(workspace.join("lance"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>();
            let error = RootedWriteBackend::open_legacy(&root, &workspace)
                .expect_err("Windows must refuse legacy rooted namespace operations");
            assert_windows_namespace_refusal(error);
            let after = std::fs::read_dir(workspace.join("lance"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(after, before);
            return;
        }
        let backend = RootedWriteBackend::open_legacy(&root, &workspace).unwrap();
        let store: Arc<dyn ObjectStore> = backend.clone();
        let provider = RootedProvider { backend, store };
        let admitted = Url::from_file_path(workspace.join("lance")).unwrap();
        assert_eq!(
            provider.path(&admitted).unwrap().as_ref(),
            ObjectPath::from_absolute_path(workspace.join("lance"))
                .unwrap()
                .as_ref(),
        );
        let empty_query = Url::parse(&format!("{admitted}?")).unwrap();
        assert_eq!(
            provider.path(&empty_query).unwrap(),
            provider.path(&admitted).unwrap()
        );

        let mut rejected = admitted.clone();
        rejected.set_query(Some("denied"));
        let error = provider.path(&rejected).unwrap_err().to_string();
        assert!(error.contains("query"), "{error}");
        assert!(error.contains("scheme=file"), "{error}");
        assert!(error.contains("/lance"), "{error}");
    }

    #[tokio::test]
    async fn explicit_legacy_repair_tree_is_held_and_fixed_table_only() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        let plan = format!("legacy-repair-{}", "a".repeat(64));
        let child = format!("stage-{}", "b".repeat(64));
        let tree = workspace.join("lance").join(&plan).join(&child);
        std::fs::create_dir_all(&tree).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let _owner = crate::constellation::owner::acquire_owner_rooted(
            &root,
            &workspace,
            std::time::Duration::from_secs(1),
        )
        .unwrap();
        let index = root
            .write_dir()
            .unwrap()
            .open_dir(OsStr::new("lance"))
            .unwrap()
            .unwrap();
        let parent = index.open_dir(OsStr::new(&plan)).unwrap().unwrap();
        let held = parent.open_dir(OsStr::new(&child)).unwrap().unwrap();
        let identity = index.identity().unwrap();
        assert!(
            RootedWriteBackend::open_legacy_repair_tree(
                &root, &workspace, &identity, &index, &plan, &child
            )
            .is_err()
        );
        assert!(
            RootedWriteBackend::open_legacy_repair_tree(
                &root,
                &workspace,
                &identity,
                &held,
                "../escape",
                &child
            )
            .is_err()
        );
        assert!(
            RootedWriteBackend::open_legacy_repair_tree(
                &root,
                &workspace,
                &held.identity().unwrap(),
                &held,
                &plan,
                &child
            )
            .is_err()
        );
        if cfg!(windows) {
            let error = RootedWriteBackend::open_legacy_repair_tree(
                &root, &workspace, &identity, &held, &plan, &child,
            )
            .expect_err("Windows must refuse rooted legacy repair operations");
            assert!(
                matches!(error, ConstellationError::IndexGenerationUnavailable { .. }),
                "{error:?}"
            );
            assert!(tree.is_dir());
            assert_eq!(std::fs::read_dir(&tree).unwrap().count(), 0);
            return;
        }
        let backend = RootedWriteBackend::open_legacy_repair_tree(
            &root, &workspace, &identity, &held, &plan, &child,
        )
        .unwrap();
        let object =
            ObjectPath::from_absolute_path(tree.join("artifacts_identity_v5.lance/data/one"))
                .unwrap();
        backend
            .put(&object, PutPayload::from_static(b"repair"))
            .await
            .unwrap();
        assert_eq!(
            backend
                .get(&object)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"repair"
        );
        let foreign =
            ObjectPath::from_absolute_path(tree.join("artifacts.lance/data/one")).unwrap();
        assert!(
            backend
                .put(&foreign, PutPayload::from_static(b"no"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn legacy_stage_is_bound_to_the_exact_held_transaction_directory() {
        use super::super::super::read_backend::LegacyRebuildTree;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        let txn = "0123456789abcdef0123456789abcdef";
        let stage_path = workspace
            .join("lance")
            .join(format!(".semantic-rebuild-{txn}"))
            .join("staged");
        std::fs::create_dir_all(&stage_path).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let _owner = crate::constellation::owner::acquire_owner_rooted(
            &root,
            &workspace,
            std::time::Duration::from_secs(1),
        )
        .unwrap();
        let index = root
            .write_dir()
            .unwrap()
            .open_dir(OsStr::new("lance"))
            .unwrap()
            .unwrap();
        let transaction = index
            .open_dir(OsStr::new(&format!(".semantic-rebuild-{txn}")))
            .unwrap()
            .unwrap();
        let stage = transaction.open_dir(OsStr::new("staged")).unwrap().unwrap();
        let owner_index = index.identity().unwrap();
        assert!(
            RootedWriteBackend::open_legacy_tree(
                &root,
                &workspace,
                &owner_index,
                &index,
                txn,
                LegacyRebuildTree::UnpublishedStage
            )
            .is_err()
        );
        assert!(
            RootedWriteBackend::open_legacy_tree(
                &root,
                &workspace,
                &owner_index,
                &stage,
                "invalid",
                LegacyRebuildTree::UnpublishedStage
            )
            .is_err()
        );
        assert!(
            RootedWriteBackend::open_legacy_tree(
                &root,
                &workspace,
                &stage.identity().unwrap(),
                &stage,
                txn,
                LegacyRebuildTree::UnpublishedStage
            )
            .is_err()
        );
        if cfg!(windows) {
            let error = RootedWriteBackend::open_legacy_tree(
                &root,
                &workspace,
                &owner_index,
                &stage,
                txn,
                LegacyRebuildTree::UnpublishedStage,
            )
            .expect_err("Windows must refuse rooted legacy operations");
            assert!(
                matches!(error, ConstellationError::IndexGenerationUnavailable { .. }),
                "{error:?}"
            );
            assert!(stage_path.is_dir());
            assert_eq!(std::fs::read_dir(&stage_path).unwrap().count(), 0);
            return;
        }
        let backend = RootedWriteBackend::open_legacy_tree(
            &root,
            &workspace,
            &owner_index,
            &stage,
            txn,
            LegacyRebuildTree::UnpublishedStage,
        )
        .unwrap();
        let object =
            ObjectPath::from_absolute_path(stage_path.join("artifacts_identity_v5.lance/data/one"))
                .unwrap();
        backend
            .put(&object, PutPayload::from_static(b"stage"))
            .await
            .unwrap();
        assert_eq!(
            backend
                .get(&object)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"stage"
        );
        let outside = ObjectPath::from_absolute_path(
            workspace.join("lance/artifacts_identity_v5.lance/data/one"),
        )
        .unwrap();
        assert!(
            backend
                .put(&outside, PutPayload::from_static(b"outside"))
                .await
                .is_err()
        );
        #[cfg(unix)]
        {
            std::fs::rename(workspace.join("lance"), workspace.join("displaced-index")).unwrap();
            std::fs::create_dir_all(&stage_path).unwrap();
            let replacement_index = root
                .write_dir()
                .unwrap()
                .open_dir(OsStr::new("lance"))
                .unwrap()
                .unwrap();
            let replacement_txn = replacement_index
                .open_dir(OsStr::new(&format!(".semantic-rebuild-{txn}")))
                .unwrap()
                .unwrap();
            let replacement_stage = replacement_txn
                .open_dir(OsStr::new("staged"))
                .unwrap()
                .unwrap();
            assert!(
                RootedWriteBackend::open_legacy_tree(
                    &root,
                    &workspace,
                    &owner_index,
                    &replacement_stage,
                    txn,
                    LegacyRebuildTree::UnpublishedStage
                )
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn legacy_store_allows_only_the_fixed_v5_datasets() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("lance")).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let _owner = crate::constellation::owner::acquire_owner_rooted(
            &root,
            &workspace,
            std::time::Duration::from_secs(1),
        )
        .unwrap();
        if cfg!(windows) {
            let before = std::fs::read_dir(workspace.join("lance"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>();
            let error = RootedWriteBackend::open_legacy(&root, &workspace)
                .expect_err("Windows must refuse legacy rooted namespace operations");
            assert_windows_namespace_refusal(error);
            let after = std::fs::read_dir(workspace.join("lance"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(after, before);
            return;
        }
        let store = RootedWriteBackend::open_legacy(&root, &workspace).unwrap();
        let allowed = ObjectPath::from_absolute_path(
            workspace.join("lance/artifacts_identity_v5.lance/data/one"),
        )
        .unwrap();
        let active = ObjectPath::from_absolute_path(
            workspace.join("lance/constellation_artifacts_v1.lance/data/one"),
        )
        .unwrap();
        let foreign =
            ObjectPath::from_absolute_path(workspace.join("lance/other.lance/data/one")).unwrap();
        store
            .put(&allowed, PutPayload::from_static(b"v5"))
            .await
            .unwrap();
        assert_eq!(
            store
                .get(&allowed)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"v5"
        );
        assert!(
            store
                .put(&active, PutPayload::from_static(b"no"))
                .await
                .is_err()
        );
        assert!(store.get(&foreign).await.is_err());
    }

    #[tokio::test]
    async fn rooted_store_preserves_atomic_create_and_multipart_order() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("lance")).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        if cfg!(windows) {
            let before = std::fs::read_dir(workspace.join("lance"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>();
            let error = RootedWriteBackend::open(&root, &workspace)
                .expect_err("Windows must refuse rooted namespace creation");
            assert_windows_namespace_refusal(error);
            let after = std::fs::read_dir(workspace.join("lance"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(after, before);
            return;
        }
        let store = RootedWriteBackend::open(&root, &workspace).unwrap();
        let object = ObjectPath::from_absolute_path(
            workspace.join("lance/constellation_artifacts_v1.lance/data/one"),
        )
        .unwrap();
        store
            .put_opts(
                &object,
                PutPayload::from_static(b"old"),
                PutOptions::from(PutMode::Create),
            )
            .await
            .unwrap();
        assert!(
            store
                .put_opts(
                    &object,
                    PutPayload::from_static(b"other"),
                    PutOptions::from(PutMode::Create)
                )
                .await
                .is_err()
        );
        assert_eq!(
            store
                .get(&object)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"old"
        );
        let mut upload = store.put_multipart(&object).await.unwrap();
        let first = upload.put_part(PutPayload::from_static(b"ab"));
        let second = upload.put_part(PutPayload::from_static(b"cd"));
        futures::try_join!(second, first).unwrap();
        upload.complete().await.unwrap();
        assert_eq!(
            store
                .get(&object)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"abcd"
        );
        let tracker = super::super::StageTracker::default();
        tracker.begin_stage(1);
        tracker.register_intent(object.as_ref());
        tracker.record_write(object.as_ref());
        let closure = tracker.finish_writes().unwrap();
        assert_eq!(
            store
                .sync_written_set(&tracker, &closure)
                .unwrap()
                .files_synced,
            1
        );
        let mut outside_closure = closure;
        outside_closure.files.insert(
            ObjectPath::from_absolute_path(workspace.join("other/file"))
                .unwrap()
                .to_string(),
        );
        assert!(store.sync_written_set(&tracker, &outside_closure).is_err());
        let outside = ObjectPath::from_absolute_path(workspace.join("other/file")).unwrap();
        assert!(
            store
                .put(&outside, PutPayload::from_static(b"bad"))
                .await
                .is_err()
        );
    }
}
