//! Per-selection, read-only Lance object store rooted in an opened source.
//!
//! Lance's local-file fast path bypasses ObjectStore. Both `file` and
//! `file-object-store` providers therefore return a `file-object-store` store.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use async_trait::async_trait;
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use lance_io::object_store::{ObjectStoreParams, ObjectStoreProvider, ObjectStoreRegistry};
use object_store::{
    GetOptions, GetResult, GetResultPayload, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, path::Path as ObjectPath,
};
use reqwest::Url;

use super::source_root::{DirEntries, DirRead, DirReadFile, OpenedSourceRoot};
use super::{ConstellationError, storage};

const STORE: &str = "confined-lance-reader";
const READ_CHUNK: usize = 64 * 1024;

#[derive(Debug)]
struct SourceDeadlineMarker {
    elapsed_ms: u64,
}

impl fmt::Display for SourceDeadlineMarker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("source selection deadline expired")
    }
}

impl std::error::Error for SourceDeadlineMarker {}

fn io_error(error: io::Error) -> object_store::Error {
    object_store::Error::Generic {
        store: STORE,
        source: Box::new(error),
    }
}

fn not_found(path: &ObjectPath) -> object_store::Error {
    object_store::Error::NotFound {
        path: path.to_string(),
        source: Box::new(io::Error::new(io::ErrorKind::NotFound, "object not found")),
    }
}

fn unsupported() -> object_store::Error {
    object_store::Error::NotSupported {
        source: Box::new(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "read-only source capability",
        )),
    }
}

/// Selection uses the capture deadline; later independent queries do not.
#[derive(Debug)]
pub(crate) struct ReadStage {
    deadline: RwLock<Option<Instant>>,
    started_at: Instant,
}

impl ReadStage {
    pub(crate) fn new(deadline: Instant) -> Self {
        Self {
            deadline: RwLock::new(Some(deadline)),
            started_at: Instant::now(),
        }
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis().min(u64::MAX as u128) as u64
    }

    pub(crate) fn finish_selection(&self) {
        if let Ok(mut deadline) = self.deadline.write() {
            *deadline = None;
        }
    }

    pub(crate) fn map_error(
        &self,
        error: &(dyn std::error::Error + 'static),
        stage: &'static str,
    ) -> Option<ConstellationError> {
        let mut source = Some(error);
        while let Some(error) = source {
            let marker = error.downcast_ref::<SourceDeadlineMarker>().or_else(|| {
                error
                    .downcast_ref::<io::Error>()
                    .and_then(|io_error| io_error.get_ref())
                    .and_then(|cause| cause.downcast_ref::<SourceDeadlineMarker>())
            });
            if let Some(marker) = marker {
                return Some(ConstellationError::SourceDeadline {
                    stage,
                    elapsed_ms: marker.elapsed_ms,
                });
            }
            source = error.source();
        }
        None
    }

    pub(crate) fn check(&self) -> io::Result<()> {
        let deadline = self
            .deadline
            .read()
            .map_err(|_| io::Error::other("selection guard poisoned"))?;
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                SourceDeadlineMarker {
                    elapsed_ms: self.elapsed_ms(),
                },
            ))
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ConfinedReadBackend {
    root: OpenedSourceRoot,
    index: Arc<DirRead>,
    index_path: ObjectPath,
    stage: Arc<ReadStage>,
    datasets: ReadDatasets,
}

#[derive(Debug, Clone, Copy)]
enum ReadDatasets {
    Managed,
    LegacyV5,
    LegacyPreV5,
}

/// The only legacy rebuild namespaces addressable by the confined backend.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LegacyRebuildTree {
    UnpublishedStage,
    PublishedBackup,
}

impl fmt::Display for ConfinedReadBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(STORE)
    }
}

impl ConfinedReadBackend {
    #[cfg(test)]
    pub(crate) fn open(
        root: &OpenedSourceRoot,
        workspace: &Path,
        stage: Arc<ReadStage>,
    ) -> Result<Self, ConstellationError> {
        if !root.matches_request(workspace) {
            return Err(ConstellationError::SourceUnavailable {
                detail: "source root does not match requested workspace".into(),
            });
        }
        let index = root
            .dir()
            .open_dir_checked(OsStr::new("lance"), &|| stage.check())
            .map_err(|error| ConstellationError::IndexGenerationUnavailable {
                detail: format!("cannot open index through source root: {error}"),
            })?
            .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                detail: "index directory is absent".into(),
            })?;
        Self::from_index(root, workspace, &index, stage)
    }

    pub(crate) fn from_index(
        root: &OpenedSourceRoot,
        workspace: &Path,
        index: &DirRead,
        stage: Arc<ReadStage>,
    ) -> Result<Self, ConstellationError> {
        if !root.matches_request(workspace) {
            return Err(ConstellationError::SourceUnavailable {
                detail: "source root does not match requested workspace".into(),
            });
        }
        let index =
            index
                .try_clone()
                .map_err(|error| ConstellationError::IndexGenerationUnavailable {
                    detail: format!("cannot retain opened index capability: {error}"),
                })?;
        let index_path =
            ObjectPath::from_absolute_path(workspace.join("lance")).map_err(|error| {
                ConstellationError::IndexGenerationUnavailable {
                    detail: format!("invalid index path: {error}"),
                }
            })?;
        Ok(Self {
            root: root.clone(),
            index: Arc::new(index),
            index_path,
            stage,
            datasets: ReadDatasets::Managed,
        })
    }

    /// Confine a legacy writer's reads to the three fixed published v5 datasets.
    pub(crate) fn from_index_legacy(
        root: &OpenedSourceRoot,
        workspace: &Path,
        index: &DirRead,
        stage: Arc<ReadStage>,
    ) -> Result<Self, ConstellationError> {
        let mut backend = Self::from_index(root, workspace, index, stage)?;
        backend.datasets = ReadDatasets::LegacyV5;
        Ok(backend)
    }

    /// Read the pre-v5 tables only while an explicit journal proof is held.
    pub(crate) fn from_legacy_repair_pre_v5(
        proof: &crate::artifact::identity_repair::RootedValidatedLegacyRepair<'_, '_>,
        guard: &crate::workspace::lock::RootedIndexWorkspaceLock<'_>,
        stage: Arc<ReadStage>,
    ) -> Result<Self, ConstellationError> {
        proof
            .revalidate()
            .map_err(|error| ConstellationError::IndexGenerationUnavailable {
                detail: error.to_string(),
            })?;
        guard
            .validate_repair(proof.root(), proof.journal_id(), proof.journal_digest())
            .map_err(|error| ConstellationError::IndexGenerationUnavailable {
                detail: error.to_string(),
            })?;
        let index = guard
            .index_dir()
            .and_then(|dir| dir.as_read_dir().map_err(Into::into))
            .map_err(|error| ConstellationError::IndexGenerationUnavailable {
                detail: error.to_string(),
            })?;
        let mut backend = Self::from_index(proof.root(), proof.workspace(), &index, stage)?;
        backend.datasets = ReadDatasets::LegacyPreV5;
        Ok(backend)
    }

    /// Bind a held v5 rebuild directory to its fixed transaction namespace.
    pub(crate) fn from_legacy_rebuild_tree(
        root: &OpenedSourceRoot,
        workspace: &Path,
        index: &DirRead,
        transaction: &str,
        tree: LegacyRebuildTree,
        stage: Arc<ReadStage>,
    ) -> Result<Self, ConstellationError> {
        if transaction.len() != 32
            || !transaction
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "invalid legacy rebuild transaction".into(),
            });
        }
        let mut backend = Self::from_index_legacy(root, workspace, index, stage)?;
        let index_path = workspace.join("lance");
        let path = match tree {
            LegacyRebuildTree::UnpublishedStage => index_path
                .join(format!(".semantic-rebuild-{transaction}"))
                .join("staged"),
            LegacyRebuildTree::PublishedBackup => index_path
                .join("legacy-semantic-rebuild")
                .join(transaction)
                .join("backup"),
        };
        backend.index_path = ObjectPath::from_absolute_path(path).map_err(|error| {
            ConstellationError::IndexGenerationUnavailable {
                detail: format!("invalid legacy rebuild path: {error}"),
            }
        })?;
        Ok(backend)
    }

    /// Bind explicit legacy repair reads to an already-held plan child.
    pub(crate) fn from_legacy_repair_tree(
        root: &OpenedSourceRoot,
        workspace: &Path,
        held: &DirRead,
        plan_dir: &str,
        child: &str,
        stage: Arc<ReadStage>,
    ) -> Result<Self, ConstellationError> {
        let hex = |value: &str| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        };
        let valid_plan = plan_dir
            .strip_prefix("legacy-repair-")
            .is_some_and(|suffix| {
                let mut parts = suffix.split('-');
                parts.next().is_some_and(hex)
                    && parts.next().is_none_or(hex)
                    && parts.next().is_none()
            });
        if !valid_plan || !(child == "backup" || child.strip_prefix("stage-").is_some_and(hex)) {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "invalid legacy repair tree namespace".into(),
            });
        }
        if !root.matches_request(workspace) {
            return Err(ConstellationError::SourceUnavailable {
                detail: "source root does not match requested workspace".into(),
            });
        }
        let open = |dir: &DirRead, name: &str| -> Result<DirRead, ConstellationError> {
            dir.open_dir_checked(OsStr::new(name), &|| stage.check())
                .map_err(|error| ConstellationError::IndexGenerationUnavailable {
                    detail: format!("cannot open legacy repair tree: {error}"),
                })?
                .ok_or_else(|| ConstellationError::IndexGenerationUnavailable {
                    detail: "legacy repair tree is missing".into(),
                })
        };
        let index = open(root.dir(), "lance")?;
        let plan = open(&index, plan_dir)?;
        let actual = open(&plan, child)?;
        if actual
            .identity()
            .map_err(|error| ConstellationError::IndexGenerationUnavailable {
                detail: error.to_string(),
            })?
            != held
                .identity()
                .map_err(|error| ConstellationError::IndexGenerationUnavailable {
                    detail: error.to_string(),
                })?
        {
            return Err(ConstellationError::IndexGenerationUnavailable {
                detail: "held legacy repair tree was replaced".into(),
            });
        }
        let mut backend = Self::from_index_legacy(root, workspace, held, stage)?;
        backend.index_path =
            ObjectPath::from_absolute_path(workspace.join("lance").join(plan_dir).join(child))
                .map_err(|error| ConstellationError::IndexGenerationUnavailable {
                    detail: format!("invalid legacy repair path: {error}"),
                })?;
        Ok(backend)
    }

    pub(crate) fn stage(&self) -> Arc<ReadStage> {
        Arc::clone(&self.stage)
    }

    pub(crate) fn session(self: &Arc<Self>) -> Arc<lance::session::Session> {
        let registry = Arc::new(ObjectStoreRegistry::empty());
        let provider: Arc<dyn ObjectStoreProvider> = Arc::new(ConfinedProvider {
            backend: self.clone(),
        });
        registry.insert("file", provider.clone());
        registry.insert("file-object-store", provider);
        Arc::new(lance::session::Session::new(0, 0, registry))
    }

    fn components<'a>(&self, path: &'a ObjectPath) -> object_store::Result<&'a str> {
        if !path.prefix_matches(&self.index_path) {
            return Err(io_error(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "object is outside the bound index",
            )));
        }
        let rest = path
            .as_ref()
            .strip_prefix(self.index_path.as_ref())
            .unwrap_or("");
        let rest = if rest.is_empty() {
            ""
        } else {
            rest.strip_prefix('/').ok_or_else(|| {
                io_error(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "invalid index boundary",
                ))
            })?
        };
        if rest.is_empty() {
            return Ok(rest);
        }
        let mut parts = rest.split('/');
        let first = parts.next().expect("non-empty path has a first component");
        let name = first.strip_suffix(".lance");
        let allowed = match self.datasets {
            ReadDatasets::LegacyV5 => matches!(
                name,
                Some("artifacts_identity_v5" | "relations_identity_v5" | "evidence_identity_v5")
            ),
            ReadDatasets::LegacyPreV5 => {
                matches!(name, Some("artifacts" | "relations" | "evidence"))
            }
            ReadDatasets::Managed => storage::ACTIVE_TABLES
                .iter()
                .any(|(_, candidate)| name == Some(*candidate)),
        };
        if !allowed {
            return Err(io_error(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "object is outside the bound datasets",
            )));
        }
        if first.contains('\\')
            || first.contains('\0')
            || parts.any(|part| {
                part.is_empty()
                    || part == "."
                    || part == ".."
                    || part.contains('\\')
                    || part.contains('\0')
            })
        {
            return Err(io_error(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid object path",
            )));
        }
        Ok(rest)
    }

    fn directory(&self, components: &str) -> object_store::Result<Option<DirRead>> {
        let mut dir = self.index.try_clone().map_err(io_error)?;
        for part in components.split('/').filter(|part| !part.is_empty()) {
            match dir
                .open_dir_checked(OsStr::new(part), &|| self.stage.check())
                .map_err(io_error)?
            {
                Some(next) => dir = next,
                None => return Ok(None),
            }
        }
        Ok(Some(dir))
    }

    fn open_file(&self, path: &ObjectPath) -> object_store::Result<DirReadFile> {
        let parts = self.components(path)?;
        let (parents, name) = parts.rsplit_once('/').ok_or_else(|| not_found(path))?;
        let dir = self.directory(parents)?.ok_or_else(|| not_found(path))?;
        dir.open_file_checked(OsStr::new(name), &|| self.stage.check())
            .map_err(io_error)?
            .ok_or_else(|| not_found(path))
    }

    fn metadata(&self, path: ObjectPath, file: &DirReadFile) -> object_store::Result<ObjectMeta> {
        self.stage.check().map_err(io_error)?;
        let metadata = file.metadata().map_err(io_error)?;
        self.stage.check().map_err(io_error)?;
        Ok(ObjectMeta {
            location: path,
            last_modified: metadata.modified.into(),
            size: metadata.len,
            e_tag: None,
            version: None,
        })
    }
}

#[derive(Debug)]
struct ConfinedProvider {
    backend: Arc<ConfinedReadBackend>,
}

impl ConfinedProvider {
    fn bound_path(&self, url: &Url) -> lance::Result<ObjectPath> {
        if !matches!(url.scheme(), "file" | "file-object-store")
            || url.host_str().is_some_and(|host| !host.is_empty())
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
            || url.query().is_some_and(|query| !query.is_empty())
            || url.fragment().is_some()
        {
            return Err(lance::Error::invalid_input("invalid confined file URL"));
        }
        let path = ObjectPath::from_url_path(url.path()).map_err(|error| {
            lance::Error::invalid_input(format!("invalid confined URL path: {error}"))
        })?;
        self.backend
            .components(&path)
            .map_err(|error| lance::Error::invalid_input(error.to_string()))?;
        Ok(path)
    }
}

#[async_trait]
impl ObjectStoreProvider for ConfinedProvider {
    async fn new_store(
        &self,
        base_path: Url,
        params: &ObjectStoreParams,
    ) -> lance::Result<lance_io::object_store::ObjectStore> {
        // Lance passes the namespace root as its store base, then supplies a
        // dataset URL to extract_path. The exact held root is valid here, but
        // remains invalid as an object URL.
        self.bound_path(&base_path)?;
        let location = Url::parse("file-object-store:///")
            .map_err(|error| lance::Error::invalid_input(error.to_string()))?;
        Ok(lance_io::object_store::ObjectStore::new(
            self.backend.clone(),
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
        // Lance calls extract_path for the database namespace as well as for
        // dataset URLs. Namespace extraction remains confined by bound_path;
        // actual reads are separately restricted by components/open_file.
        self.bound_path(url)
    }
}

#[async_trait]
impl ObjectStore for ConfinedReadBackend {
    async fn put_opts(
        &self,
        _: &ObjectPath,
        _: PutPayload,
        _: PutOptions,
    ) -> object_store::Result<PutResult> {
        Err(unsupported())
    }
    async fn put_multipart_opts(
        &self,
        _: &ObjectPath,
        _: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        Err(unsupported())
    }
    async fn delete(&self, _: &ObjectPath) -> object_store::Result<()> {
        Err(unsupported())
    }
    async fn copy(&self, _: &ObjectPath, _: &ObjectPath) -> object_store::Result<()> {
        Err(unsupported())
    }
    async fn copy_if_not_exists(&self, _: &ObjectPath, _: &ObjectPath) -> object_store::Result<()> {
        Err(unsupported())
    }

    async fn get_opts(
        &self,
        location: &ObjectPath,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        if options.version.is_some() {
            return Err(unsupported());
        }
        let file = self.open_file(location)?;
        let meta = self.metadata(location.clone(), &file)?;
        options.check_preconditions(&meta)?;
        let range = match options.range {
            Some(range) => range
                .as_range(meta.size)
                .map_err(|error| io_error(io::Error::new(io::ErrorKind::InvalidInput, error)))?,
            None => 0..meta.size,
        };
        let payload = if options.head {
            GetResultPayload::Stream(stream::empty().boxed())
        } else {
            let stage = self.stage.clone();
            let root = self.root.clone();
            let end = range.end;
            let stream = stream::unfold(
                Some((file, stage, root, range.start)),
                move |state| async move {
                    let (file, stage, root, offset) = state?;
                    if offset >= end {
                        return None;
                    }
                    let result = (|| {
                        stage.check()?;
                        let size = (end - offset).min(READ_CHUNK as u64) as usize;
                        let mut bytes = vec![0; size];
                        let read = file.read_at(offset, &mut bytes)?;
                        stage.check()?;
                        if read == 0 {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "object shortened during read",
                            ));
                        }
                        bytes.truncate(read);
                        Ok((bytes, read))
                    })();
                    match result {
                        Ok((bytes, read)) => Some((
                            Ok(bytes.into()),
                            Some((file, stage, root, offset + read as u64)),
                        )),
                        Err(error) => Some((Err(io_error(error)), None)),
                    }
                },
            );
            GetResultPayload::Stream(stream.boxed())
        };
        Ok(GetResult {
            payload,
            meta,
            range,
            attributes: Default::default(),
        })
    }

    fn list(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let prefix = prefix.cloned().unwrap_or_else(|| self.index_path.clone());
        let parts = match self.components(&prefix) {
            Ok(parts) => parts,
            Err(error) => return stream::once(async { Err(error) }).boxed(),
        };
        let start = match self.directory(parts) {
            Ok(Some(dir)) => dir,
            Ok(None) => return stream::empty().boxed(),
            Err(error) => return stream::once(async { Err(error) }).boxed(),
        };
        let entries = match start.entries_checked(&|| self.stage.check()) {
            Ok(entries) => entries,
            Err(error) => return stream::once(async { Err(io_error(error)) }).boxed(),
        };
        let state = Listing {
            backend: self.clone(),
            stack: vec![(start, entries, prefix)],
        };
        stream::unfold(Some(state), |state| async move {
            let mut state = state?;
            match state.next() {
                Ok(Some(meta)) => Some((Ok(meta), Some(state))),
                Ok(None) => None,
                Err(error) => Some((Err(error), None)),
            }
        })
        .boxed()
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjectPath>,
    ) -> object_store::Result<ListResult> {
        let prefix = prefix.cloned().unwrap_or_else(|| self.index_path.clone());
        let parts = self.components(&prefix)?;
        let Some(dir) = self.directory(parts)? else {
            return Ok(ListResult {
                common_prefixes: Vec::new(),
                objects: Vec::new(),
            });
        };
        let mut entries = dir
            .entries_checked(&|| self.stage.check())
            .map_err(io_error)?;
        let mut result = ListResult {
            common_prefixes: Vec::new(),
            objects: Vec::new(),
        };
        while let Some(name) = entries.next_checked(&|| self.stage.check()) {
            let name = name.map_err(io_error)?;
            let name = name.to_str().ok_or_else(|| {
                io_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "non-Unicode object name",
                ))
            })?;
            let child = ObjectPath::parse(format!("{}/{}", prefix, name))
                .map_err(|error| io_error(io::Error::new(io::ErrorKind::InvalidData, error)))?;
            if self.components(&child).is_err() && prefix == self.index_path {
                continue;
            }
            self.components(&child)?;
            match dir.open_dir_checked(OsStr::new(name), &|| self.stage.check()) {
                Ok(Some(_)) => result.common_prefixes.push(child),
                Ok(None) => return Err(not_found(&child)),
                Err(_) => {
                    let file = dir
                        .open_file_checked(OsStr::new(name), &|| self.stage.check())
                        .map_err(io_error)?
                        .ok_or_else(|| not_found(&child))?;
                    result.objects.push(self.metadata(child, &file)?);
                }
            }
        }
        Ok(result)
    }
}

struct Listing {
    backend: ConfinedReadBackend,
    stack: Vec<(DirRead, DirEntries, ObjectPath)>,
}

impl Listing {
    fn next(&mut self) -> object_store::Result<Option<ObjectMeta>> {
        loop {
            let Some((dir, entries, prefix)) = self.stack.last_mut() else {
                return Ok(None);
            };
            let Some(name) = entries.next_checked(&|| self.backend.stage.check()) else {
                self.stack.pop();
                continue;
            };
            let name = name.map_err(io_error)?;
            let name = name.to_str().ok_or_else(|| {
                io_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "non-Unicode object name",
                ))
            })?;
            let child = ObjectPath::parse(format!("{}/{}", prefix, name))
                .map_err(|error| io_error(io::Error::new(io::ErrorKind::InvalidData, error)))?;
            if self.backend.components(&child).is_err() && *prefix == self.backend.index_path {
                continue;
            }
            self.backend.components(&child)?;
            match dir.open_dir_checked(OsStr::new(name), &|| self.backend.stage.check()) {
                Ok(Some(next)) => {
                    let entries = next
                        .entries_checked(&|| self.backend.stage.check())
                        .map_err(io_error)?;
                    self.stack.push((next, entries, child));
                }
                Ok(None) => return Err(not_found(&child)),
                Err(_) => {
                    let file = dir
                        .open_file_checked(OsStr::new(name), &|| self.backend.stage.check())
                        .map_err(io_error)?
                        .ok_or_else(|| not_found(&child))?;
                    return self.backend.metadata(child, &file).map(Some);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constellation::capture::CaptureBudget;
    use futures::TryStreamExt;

    #[cfg(unix)]
    #[tokio::test]
    async fn reads_are_root_bound_and_mutations_refused() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("a");
        let dataset = root.join("lance/constellation_artifacts_v1.lance/_versions");
        std::fs::create_dir_all(&dataset).unwrap();
        std::fs::write(dataset.join("1.manifest"), b"old bytes").unwrap();
        let root = root.canonicalize().unwrap();
        let mut budget = CaptureBudget::default();
        let opened = OpenedSourceRoot::open_registered(&root, &mut budget).unwrap();
        let backend = ConfinedReadBackend::open(
            &opened,
            &root,
            Arc::new(ReadStage::new(
                Instant::now() + std::time::Duration::from_secs(60),
            )),
        )
        .unwrap();
        let path = ObjectPath::from_absolute_path(
            root.join("lance/constellation_artifacts_v1.lance/_versions/1.manifest"),
        )
        .unwrap();
        let read = backend
            .get_opts(&path, GetOptions::default())
            .await
            .unwrap();
        let moved = parent.path().join("moved");
        std::fs::rename(&root, &moved).unwrap();
        std::fs::create_dir_all(root.join("lance/constellation_artifacts_v1.lance/_versions"))
            .unwrap();
        std::fs::write(
            root.join("lance/constellation_artifacts_v1.lance/_versions/1.manifest"),
            b"new bytes",
        )
        .unwrap();
        assert_eq!(read.bytes().await.unwrap().as_ref(), b"old bytes");
        assert_eq!(
            backend.get_range(&path, 0..3).await.unwrap().as_ref(),
            b"old"
        );
        assert!(matches!(
            backend.delete(&path).await,
            Err(object_store::Error::NotSupported { .. })
        ));
        let rows: Vec<_> = backend
            .list(Some(
                &ObjectPath::from_absolute_path(
                    root.join("lance/constellation_artifacts_v1.lance"),
                )
                .unwrap(),
            ))
            .try_collect()
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
    }
    #[tokio::test]
    async fn confined_read_io_preserves_typed_source_deadline() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("source");
        let dataset = root.join("lance/constellation_artifacts_v1.lance/data");
        std::fs::create_dir_all(&dataset).unwrap();
        std::fs::write(dataset.join("part"), b"payload").unwrap();
        let root = root.canonicalize().unwrap();
        let opened =
            OpenedSourceRoot::open_registered(&root, &mut CaptureBudget::default()).unwrap();
        let index = opened.dir().open_dir(OsStr::new("lance")).unwrap().unwrap();
        let stage = Arc::new(ReadStage::new(
            Instant::now() - std::time::Duration::from_millis(1),
        ));
        let backend =
            ConfinedReadBackend::from_index(&opened, &root, &index, stage.clone()).unwrap();
        let path = ObjectPath::from_absolute_path(
            root.join("lance/constellation_artifacts_v1.lance/data/part"),
        )
        .unwrap();

        let error = backend
            .get_range(&path, 0..7)
            .await
            .expect_err("the expired stage must stop this confined read");
        assert!(matches!(
            stage.map_error(&error, "confined_table_stream"),
            Some(ConstellationError::SourceDeadline {
                stage: "confined_table_stream",
                ..
            })
        ));
    }

    #[tokio::test]
    async fn native_unicode_root_supports_head_range_and_listing() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("источник");
        let dataset = root.join("lance/constellation_artifacts_v1.lance/data");
        std::fs::create_dir_all(&dataset).unwrap();
        std::fs::write(dataset.join("part.lance"), b"abcdef").unwrap();
        let root = root.canonicalize().unwrap();
        let mut budget = CaptureBudget::default();
        let opened = OpenedSourceRoot::open_registered(&root, &mut budget).unwrap();
        let backend = ConfinedReadBackend::open(
            &opened,
            &root,
            Arc::new(ReadStage::new(
                Instant::now() + std::time::Duration::from_secs(60),
            )),
        )
        .unwrap();
        let path = ObjectPath::from_absolute_path(
            root.join("lance/constellation_artifacts_v1.lance/data/part.lance"),
        )
        .unwrap();
        assert_eq!(backend.head(&path).await.unwrap().size, 6);
        assert_eq!(
            backend.get_range(&path, 1..4).await.unwrap().as_ref(),
            b"bcd"
        );
        let prefix =
            ObjectPath::from_absolute_path(root.join("lance/constellation_artifacts_v1.lance"))
                .unwrap();
        let rows: Vec<_> = backend.list(Some(&prefix)).try_collect().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].location, path);
    }

    #[tokio::test]
    async fn legacy_backend_reads_only_fixed_identity_v5_datasets() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("source");
        std::fs::create_dir_all(root.join("lance/artifacts_identity_v5.lance/data")).unwrap();
        std::fs::write(
            root.join("lance/artifacts_identity_v5.lance/data/part"),
            b"v5 bytes",
        )
        .unwrap();
        let root = root.canonicalize().unwrap();
        let opened =
            OpenedSourceRoot::open_registered(&root, &mut CaptureBudget::default()).unwrap();
        let stage = Arc::new(ReadStage::new(
            Instant::now() + std::time::Duration::from_secs(60),
        ));
        let index = opened.dir().open_dir(OsStr::new("lance")).unwrap().unwrap();
        let backend =
            ConfinedReadBackend::from_index_legacy(&opened, &root, &index, stage).unwrap();
        let object = ObjectPath::from_absolute_path(
            root.join("lance/artifacts_identity_v5.lance/data/part"),
        )
        .unwrap();
        assert_eq!(
            backend.get_range(&object, 0..2).await.unwrap().as_ref(),
            b"v5"
        );
        for dataset in ["relations_identity_v5", "evidence_identity_v5"] {
            let object = ObjectPath::from_absolute_path(
                root.join(format!("lance/{dataset}.lance/data/part")),
            )
            .unwrap();
            assert!(backend.components(&object).is_ok());
        }
        for dataset in [
            "artifacts",
            "constellation_artifacts_v1",
            "artifacts_identity_v5_extra",
        ] {
            let object = ObjectPath::from_absolute_path(
                root.join(format!("lance/{dataset}.lance/data/part")),
            )
            .unwrap();
            assert!(backend.components(&object).is_err());
        }
    }

    #[test]
    fn pre_v5_namespace_does_not_admit_v5_or_unrelated_tables() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("source");
        std::fs::create_dir_all(root.join("lance")).unwrap();
        let root = root.canonicalize().unwrap();
        let opened =
            OpenedSourceRoot::open_registered(&root, &mut CaptureBudget::default()).unwrap();
        let stage = Arc::new(ReadStage::new(
            Instant::now() + std::time::Duration::from_secs(60),
        ));
        let index = opened.dir().open_dir(OsStr::new("lance")).unwrap().unwrap();
        let mut backend = ConfinedReadBackend::from_index(&opened, &root, &index, stage).unwrap();
        backend.datasets = ReadDatasets::LegacyPreV5;
        for table in ["artifacts", "relations", "evidence"] {
            let object =
                ObjectPath::from_absolute_path(root.join(format!("lance/{table}.lance/data/part")))
                    .unwrap();
            assert!(backend.components(&object).is_ok());
        }
        for table in [
            "artifacts_identity_v5",
            "constellation_artifacts_v1",
            "artifacts_extra",
        ] {
            let object =
                ObjectPath::from_absolute_path(root.join(format!("lance/{table}.lance/data/part")))
                    .unwrap();
            assert!(backend.components(&object).is_err());
        }
    }

    #[tokio::test]
    async fn legacy_rebuild_backend_limits_transaction_and_namespace() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("source");
        let transaction = "a".repeat(32);
        let stage_dir = root
            .join("lance")
            .join(format!(".semantic-rebuild-{transaction}"))
            .join("staged");
        std::fs::create_dir_all(stage_dir.join("artifacts_identity_v5.lance/data")).unwrap();
        std::fs::write(
            stage_dir.join("artifacts_identity_v5.lance/data/part"),
            b"stage",
        )
        .unwrap();
        let root = root.canonicalize().unwrap();
        let opened =
            OpenedSourceRoot::open_registered(&root, &mut CaptureBudget::default()).unwrap();
        let lance = opened.dir().open_dir(OsStr::new("lance")).unwrap().unwrap();
        let txn_dir = lance
            .open_dir(OsStr::new(&format!(".semantic-rebuild-{transaction}")))
            .unwrap()
            .unwrap();
        let held = txn_dir.open_dir(OsStr::new("staged")).unwrap().unwrap();
        let stage = Arc::new(ReadStage::new(
            Instant::now() + std::time::Duration::from_secs(60),
        ));
        let backend = ConfinedReadBackend::from_legacy_rebuild_tree(
            &opened,
            &root,
            &held,
            &transaction,
            LegacyRebuildTree::UnpublishedStage,
            stage.clone(),
        )
        .unwrap();
        let object = ObjectPath::from_absolute_path(
            root.join("lance")
                .join(format!(".semantic-rebuild-{transaction}"))
                .join("staged/artifacts_identity_v5.lance/data/part"),
        )
        .unwrap();
        assert_eq!(
            backend.get_range(&object, 0..5).await.unwrap().as_ref(),
            b"stage"
        );
        let foreign = ObjectPath::from_absolute_path(
            root.join("lance/artifacts_identity_v5.lance/data/part"),
        )
        .unwrap();
        assert!(backend.components(&foreign).is_err());
        assert!(
            ConfinedReadBackend::from_legacy_rebuild_tree(
                &opened,
                &root,
                &held,
                "../other",
                LegacyRebuildTree::UnpublishedStage,
                stage
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn legacy_repair_backend_binds_exact_held_tree_and_fixed_tables() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("source");
        let plan = format!("legacy-repair-{}-{}", "a".repeat(64), "b".repeat(64));
        let child = format!("stage-{}", "c".repeat(64));
        let target = root.join("lance").join(&plan).join(&child);
        std::fs::create_dir_all(target.join("artifacts_identity_v5.lance/data")).unwrap();
        std::fs::write(
            target.join("artifacts_identity_v5.lance/data/part"),
            b"repair",
        )
        .unwrap();
        let root = root.canonicalize().unwrap();
        let opened =
            OpenedSourceRoot::open_registered(&root, &mut CaptureBudget::default()).unwrap();
        let index = opened.dir().open_dir(OsStr::new("lance")).unwrap().unwrap();
        let plan_dir = index.open_dir(OsStr::new(&plan)).unwrap().unwrap();
        let held = plan_dir.open_dir(OsStr::new(&child)).unwrap().unwrap();
        let stage = Arc::new(ReadStage::new(
            Instant::now() + std::time::Duration::from_secs(60),
        ));
        let backend = ConfinedReadBackend::from_legacy_repair_tree(
            &opened,
            &root,
            &held,
            &plan,
            &child,
            stage.clone(),
        )
        .unwrap();
        let object = ObjectPath::from_absolute_path(
            root.join("lance")
                .join(&plan)
                .join(&child)
                .join("artifacts_identity_v5.lance/data/part"),
        )
        .unwrap();
        assert_eq!(
            backend.get_range(&object, 0..6).await.unwrap().as_ref(),
            b"repair"
        );
        assert!(
            ConfinedReadBackend::from_legacy_repair_tree(
                &opened,
                &root,
                &index,
                &plan,
                &child,
                stage.clone()
            )
            .is_err()
        );
        assert!(
            ConfinedReadBackend::from_legacy_repair_tree(
                &opened,
                &root,
                &held,
                "../foreign",
                &child,
                stage.clone()
            )
            .is_err()
        );
        let foreign = ObjectPath::from_absolute_path(
            root.join("lance")
                .join(&plan)
                .join(&child)
                .join("artifacts.lance/data/part"),
        )
        .unwrap();
        assert!(backend.components(&foreign).is_err());
    }

    #[tokio::test]
    async fn provider_rejects_foreign_authorities_and_outside_datasets() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("source");
        std::fs::create_dir_all(root.join("lance/constellation_artifacts_v1.lance")).unwrap();
        let root = root.canonicalize().unwrap();
        let mut budget = CaptureBudget::default();
        let opened = OpenedSourceRoot::open_registered(&root, &mut budget).unwrap();
        let backend = Arc::new(
            ConfinedReadBackend::open(
                &opened,
                &root,
                Arc::new(ReadStage::new(
                    Instant::now() + std::time::Duration::from_secs(60),
                )),
            )
            .unwrap(),
        );
        let provider = ConfinedProvider { backend };
        assert!(
            provider
                .extract_path(&Url::parse("file://remote/etc/passwd").unwrap())
                .is_err()
        );
        let foreign = Url::from_file_path(root.join("lance/foreign.lance")).unwrap();
        assert!(provider.bound_path(&foreign).is_err());
        let base = Url::from_file_path(root.join("lance")).unwrap();
        let empty_query = Url::parse(&format!("{base}?")).unwrap();
        let namespace = provider.extract_path(&empty_query).unwrap();
        assert_eq!(namespace, provider.backend.index_path);
        assert!(
            provider
                .backend
                .get_opts(&namespace, GetOptions::default())
                .await
                .is_err()
        );
        let permitted =
            Url::from_file_path(root.join("lance/constellation_artifacts_v1.lance")).unwrap();
        let empty_dataset_query = Url::parse(&format!("{permitted}?")).unwrap();
        assert_eq!(
            provider.extract_path(&empty_dataset_query).unwrap(),
            provider.extract_path(&permitted).unwrap()
        );
        let mut nonempty_query = permitted.clone();
        nonempty_query.set_query(Some("unexpected=1"));
        assert!(provider.extract_path(&nonempty_query).is_err());
        assert_eq!(
            provider.extract_path(&base).unwrap(),
            provider.backend.index_path
        );
    }
}
