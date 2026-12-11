//! Read-only, handle-bound source roots.

use super::{ConstellationError, capture::CaptureBudget};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) use platform::{
    DirEntries, DirRead, DirReadFile, PhysicalIdentity, WriteDir, opened_file_identity,
    verify_private_user_file,
};

/// No-follow classification for a name enumerated under a held source directory.
pub(super) enum SourceEntryKind {
    Directory(PhysicalIdentity),
    File,
    Symlink,
    Other,
}

/// The outcome of opening a published file name through a held directory.
///
/// `Remnant` is only ever produced by the Unix implementation: the shipped
/// 0.39.0 Unix writers could leave a documented two-name publication after
/// a crash between hard-link publication and temporary-name removal, while
/// Windows shipped no such state, so the Windows implementation keeps the
/// native single-link checks unchanged.
#[derive(Debug)]
pub(crate) enum OpenedPublication {
    /// No entry exists under the published name.
    Absent,
    /// A regular singly linked file — the unchanged single-link path.
    Single(std::fs::File),
    /// A documented two-name 0.39.0 publication remnant, opened read-only
    /// after proving both names are the same regular physical file with
    /// exactly two links in this held directory.
    #[cfg_attr(not(unix), allow(dead_code))]
    Remnant(std::fs::File),
}

impl OpenedPublication {
    /// True only when no entry exists under the published name.
    pub(crate) fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }
    /// The opened handle for `Single` and proven `Remnant` states.
    pub(crate) fn into_file(self) -> Option<std::fs::File> {
        match self {
            Self::Absent => None,
            Self::Single(file) | Self::Remnant(file) => Some(file),
        }
    }
}

/// Read a publication handle to completion, checking `gate` between chunks.
pub(crate) fn read_gated(
    file: &mut std::fs::File,
    gate: &dyn Fn() -> std::io::Result<()>,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        gate()?;
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    Ok(bytes)
}

/// A gate that fails with `TimedOut` once `deadline` has passed.
pub(crate) fn deadline_gate(deadline: std::time::Instant) -> impl Fn() -> std::io::Result<()> {
    move || {
        if std::time::Instant::now() >= deadline {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "publication read deadline expired",
            ))
        } else {
            Ok(())
        }
    }
}

/// Upper bound on directory entries examined while proving a documented
/// publication remnant; matches the operation-scale candidate bound.
#[cfg(unix)]
const PUBLICATION_SCAN_LIMIT: usize = 4096;

/// Documented final names of the 0.39.0 Unix publication protocol.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PublicationShape {
    Header,
    Plan,
    Marker,
    Diagnostic,
}

/// The documented publication shape for `final_name`, if any.
///
/// Only these four shipped names are ever admitted as two-name remnants;
/// every other name keeps the generic single-link refusal.
#[cfg(unix)]
pub(crate) fn publication_shape(final_name: &std::ffi::OsStr) -> Option<PublicationShape> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = final_name.as_bytes();
    if bytes == b"header.json" {
        Some(PublicationShape::Header)
    } else if bytes == b"plan.json" {
        Some(PublicationShape::Plan)
    } else if bytes == b"IDENTITY_V5.json" {
        Some(PublicationShape::Marker)
    } else if bytes == b"legacy-diagnostic.json" {
        Some(PublicationShape::Diagnostic)
    } else {
        None
    }
}

#[cfg(unix)]
impl PublicationShape {
    /// Match the exact documented temporary name for this publication.
    ///
    /// * `header.json` ↔ `header-tmp-` + 64 lowercase hex
    ///   (`random_component("header-tmp-")` = prefix + SHA-256 hex)
    /// * `plan.json` ↔ `plan-tmp-` + 64 lowercase hex
    /// * `IDENTITY_V5.json` ↔ `IDENTITY_V5.json.` + 32 lowercase hex + `.tmp`
    ///   (16-byte nonce hex from `write_identity_v5_marker`)
    /// * `legacy-diagnostic.json` ↔ `.tmp` + 6 alphanumeric — verified in
    ///   pinned tempfile 3.27.0: `NamedTempFile::new_in` uses prefix `.tmp`,
    ///   `NUM_RAND_CHARS = 6`, fastrand `alphanumeric` = `A-Za-z0-9`, and
    ///   `persist_noclobber` falls back to `hard_link` + `unlink`, whose
    ///   crash window leaves both names linked.
    pub(crate) fn matches_sibling(self, entry: &[u8]) -> bool {
        fn hex_len(bytes: &[u8], len: usize) -> bool {
            bytes.len() == len
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        }
        fn alnum_len(bytes: &[u8], len: usize) -> bool {
            bytes.len() == len && bytes.iter().all(u8::is_ascii_alphanumeric)
        }
        match self {
            Self::Header => entry
                .strip_prefix(b"header-tmp-")
                .is_some_and(|rest| hex_len(rest, 64)),
            Self::Plan => entry
                .strip_prefix(b"plan-tmp-")
                .is_some_and(|rest| hex_len(rest, 64)),
            Self::Marker => entry
                .strip_prefix(b"IDENTITY_V5.json.")
                .and_then(|rest| rest.strip_suffix(b".tmp"))
                .is_some_and(|middle| hex_len(middle, 32)),
            Self::Diagnostic => entry
                .strip_prefix(b".tmp")
                .is_some_and(|rest| alnum_len(rest, 6)),
        }
    }
}

pub(crate) fn open_activity_home(home: &Path) -> std::io::Result<std::fs::File> {
    if !home.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "home must be absolute",
        ));
    }
    platform::open_activity_home(home)
}

pub(crate) fn open_activity_root(
    home: &std::fs::File,
    global_name: &std::ffi::OsStr,
) -> std::io::Result<std::fs::File> {
    platform::open_activity_root(home, global_name)
}

/// Bind the global activity root once, relative to the captured home.
///
/// A missing root is created relative to the held home when `create` is set.
/// The final open never follows a replacement link, including one installed
/// between directory creation and the open.
/// The caller reuses the returned handle for every later append/read, so a
/// root swapped out after the initial bind can never receive a write.
pub(crate) fn bind_activity_root(
    home: &std::fs::File,
    global_name: &std::ffi::OsStr,
    create: bool,
) -> std::io::Result<std::fs::File> {
    platform::bind_activity_root(home, global_name, create)
}

/// Open a global activity file through the bound root handle.
pub(crate) fn open_activity_file(
    root: &std::fs::File,
    relative: &Path,
) -> std::io::Result<std::fs::File> {
    if !relative
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid activity path",
        ));
    }
    platform::open_activity_file(root, relative)
}

/// Open a global activity journal for reading through the bound root handle.
pub(crate) fn open_activity_read(
    root: &std::fs::File,
    relative: &Path,
) -> std::io::Result<std::fs::File> {
    if !relative
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid activity path",
        ));
    }
    platform::open_activity_read(root, relative)
}

fn root_error(error: std::io::Error) -> ConstellationError {
    ConstellationError::SourceUnavailable {
        detail: format!("cannot open registered source: {error}"),
    }
}

/// Bind a physical user-state path without applying project registration rules.
/// Every component of this resolved path is opened without following links.
pub(super) fn open_authority_dir(
    path: &Path,
    budget: &mut CaptureBudget,
) -> Result<WriteDir, ConstellationError> {
    let root = platform::Root::open(path, budget)?.root;
    #[cfg(unix)]
    {
        Ok(WriteDir::from_held_dir(root))
    }
    #[cfg(windows)]
    {
        root.write_dir().map_err(|error| ConstellationError::Io {
            detail: format!("cannot bind semantic user state parent: {error}"),
        })
    }
}

fn check_budget(budget: &mut CaptureBudget) -> Result<(), ConstellationError> {
    budget.snapshot_source().check_read_admission()
}

/// The treatment of one extended-ACL text line for user-state trust.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum AclClass {
    /// No new writer is granted: a `deny` entry, the `!#acl` header, an
    /// empty line, or an `allow` entry for the file's owner matched by
    /// directory-services UUID.
    Accept,
    /// The entry would grant a principal we cannot prove harmless, or its
    /// shape is unprovable; the string names the entry for the refusal.
    Refuse(String),
}

/// Parse the UUID text form Darwin prints as an ACL qualifier
/// (`5E76EF2D-D45F-41F6-9002-AB841D4400F9`), returning its raw bytes.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_acl_uuid(text: &str) -> Option<[u8; 16]> {
    let hex: String = text.chars().filter(|&c| c != '-').collect();
    if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut uuid = [0u8; 16];
    for (index, pair) in hex.as_bytes().chunks(2).enumerate() {
        uuid[index] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(uuid)
}

/// Classify one line of `acl_to_text` output for a held user-state file.
///
/// `owner_uuid` is the directory-services UUID of the file's owner
/// (`mbr_uid_to_uuid(geteuid())`), or `None` when the membership database
/// cannot resolve it — then no `allow` entry can be proven harmless and
/// everything fails closed. Owner matching is by UUID because Darwin keys
/// ACL principals by UUID: a rendered uid can be shared by a foreign
/// directory-services record, which must never pass as "the owner".
///
/// Pure string logic so the fail-closed branches are unit-testable on
/// every platform; the Darwin caller is macOS-only.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn classify_acl_entry(line: &str, owner_uuid: Option<&[u8; 16]>) -> AclClass {
    if line.is_empty() || line.starts_with("!#acl") {
        return AclClass::Accept;
    }
    // `tag:uuid:name:id:allow|deny:perms` — anything else is not a shape
    // we can prove safe.
    let fields: Vec<&str> = line.split(':').collect();
    if fields.len() < 6 {
        return AclClass::Refuse(line.to_string());
    }
    let rendered = {
        let who = if fields[2].is_empty() {
            fields[3]
        } else {
            fields[2]
        };
        format!(
            "{}:{} {} {}",
            fields[0],
            who,
            fields[4],
            fields[5..].join(":")
        )
    };
    match fields[4] {
        "deny" => AclClass::Accept,
        "allow" => {
            let owner = fields[0] == "user"
                && owner_uuid.is_some_and(|owner| parse_acl_uuid(fields[1]) == Some(*owner));
            if owner {
                AclClass::Accept
            } else {
                AclClass::Refuse(rendered)
            }
        }
        _ => AclClass::Refuse(line.to_string()),
    }
}

fn persistent_identity(
    identity: &PhysicalIdentity,
    created: std::io::Result<std::time::SystemTime>,
) -> std::io::Result<String> {
    let created = created?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "birth time predates the supported epoch",
            )
        })?;
    // `wire_id` carries the format version and the identity basis, so a
    // binding stored by an older computation can never spell the same
    // string as a fresh one — stale rows fail closed at verification.
    Ok(format!(
        "{}:{:016x}:{:08x}",
        identity.wire_id(),
        created.as_secs(),
        created.subsec_nanos()
    ))
}

/// An opened registered source and its checkout, kept alive together.
#[derive(Debug, Clone)]
pub struct OpenedSourceRoot {
    path: PathBuf,
    inner: Arc<platform::Root>,
}

impl OpenedSourceRoot {
    /// Open the saved canonical path without following a replacement root link.
    pub fn open_registered(
        path: &Path,
        budget: &mut CaptureBudget,
    ) -> Result<Self, ConstellationError> {
        let registry =
            crate::constellation::registry::default_registry_path().map_err(|error| {
                ConstellationError::SourceUnavailable {
                    detail: error.to_string(),
                }
            })?;
        let global = registry
            .parent()
            .ok_or_else(|| ConstellationError::SourceUnavailable {
                detail: "registry has no parent directory".to_string(),
            })?;
        Self::open_registered_in(path, budget, global)
    }

    fn open_registered_in(
        path: &Path,
        budget: &mut CaptureBudget,
        global: &Path,
    ) -> Result<Self, ConstellationError> {
        crate::workspace::init::ensure_project_workspace_dir_in(path, global).map_err(|error| {
            ConstellationError::SourceUnavailable {
                detail: format!("cannot open registered source: {error}"),
            }
        })?;
        budget.snapshot_source().check_read_admission()?;
        let inner = platform::Root::open(path, budget)?;
        budget.snapshot_source().check_read_admission()?;
        Ok(Self {
            path: path.to_path_buf(),
            inner: Arc::new(inner),
        })
    }

    /// Compare against the saved spelling, never against a freshly resolved target.
    pub fn matches_request(&self, path: &Path) -> bool {
        self.path == path
    }

    pub(crate) fn dir(&self) -> &platform::DirRead {
        &self.inner.root
    }

    /// Persistent grant discriminator from this held object; not authorization.
    pub(crate) fn persistent_identity(&self) -> std::io::Result<String> {
        self.inner.root.persistent_identity()
    }

    /// Mechanism only; the caller must first establish maintenance authority.
    pub(crate) fn write_dir(&self) -> std::io::Result<platform::WriteDir> {
        self.inner.root.write_dir()
    }

    /// Configure a Git child to start in the held checkout.
    pub fn configure_git_cwd(
        &self,
        command: &mut std::process::Command,
    ) -> Result<(), ConstellationError> {
        self.inner.configure_git_cwd(command).map_err(|error| {
            ConstellationError::SourceUnavailable {
                detail: format!("cannot bind Git checkout: {error}"),
            }
        })
    }

    pub(crate) fn same_binding(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

#[cfg(unix)]
mod platform {
    use std::ffi::CString;
    use std::ffi::{CStr, OsStr, OsString};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{FileExt, MetadataExt};

    #[derive(Debug)]
    pub(crate) struct DirRead(pub(crate) File);
    #[derive(Debug)]
    pub(crate) struct WriteDir(File);
    pub(crate) struct DirReadFile(pub(crate) File);
    pub(crate) struct DirEntries(*mut libc::DIR);
    // The stream has exclusive ownership and is only accessed through &mut self.
    // readdir's thread-local errno is obtained afresh on every call.
    unsafe impl Send for DirEntries {}
    /// A file's physical identity: the volume it lives on, plus its inode.
    ///
    /// On macOS the volume component is the filesystem UUID of the volume
    /// holding the file, not `st_dev`: `st_dev` is renumbered when the
    /// machine reboots, which silently invalidated every stored
    /// `root_binding` and grant identity after an upgrade (all sources
    /// failed `source_unavailable` until rebound). Other Unix targets keep
    /// `st_dev`, whose major:minor numbering is stable across reboots
    /// there. Windows already uses a volume serial number.
    #[cfg(target_os = "macos")]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct PhysicalIdentity(pub(crate) [u8; 16], pub(crate) u64);
    #[cfg(not(target_os = "macos"))]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct PhysicalIdentity(pub(crate) u64, pub(crate) u64);
    impl PhysicalIdentity {
        /// The versioned wire prefix stored in `root_binding` and grants.
        ///
        /// `v2:unix-uuid:` names both the format version and the identity
        /// basis, so a stored dev-based `v1:unix:` binding can never equal
        /// a freshly computed macOS identity: old bindings fail closed at
        /// verification instead of matching by accident. The fields stay
        /// fixed width (32-hex UUID, 16-hex inode) so the string remains
        /// positionally parseable.
        #[cfg(target_os = "macos")]
        pub(super) fn wire_id(&self) -> String {
            format!(
                "v2:unix-uuid:{}:{:016x}",
                super::super::hex_encode(&self.0),
                self.1
            )
        }
        #[cfg(not(target_os = "macos"))]
        pub(super) fn wire_id(&self) -> String {
            format!("v1:unix:{:016x}:{:016x}", self.0, self.1)
        }
        /// Identity of an open handle: its volume plus its inode.
        #[cfg(target_os = "macos")]
        fn of(file: &File) -> io::Result<PhysicalIdentity> {
            let metadata = file.metadata()?;
            Ok(PhysicalIdentity(volume_uuid(file)?, metadata.ino()))
        }
        #[cfg(not(target_os = "macos"))]
        fn of(file: &File) -> io::Result<PhysicalIdentity> {
            let metadata = file.metadata()?;
            Ok(PhysicalIdentity(metadata.dev(), metadata.ino()))
        }
    }
    /// The filesystem UUID of the volume holding `file`.
    ///
    /// Read through Darwin's `fgetattrlist` with `ATTR_VOL_INFO|ATTR_VOL_UUID`
    /// in the same raw-FFI style as `acl_get_fd_np` below. The returned
    /// buffer holds one packed record: a little-endian `u32` length (20)
    /// followed by the 16 UUID bytes — verified against `diskutil info`
    /// on both the system Data volume and an external APFS volume. The
    /// UUID belongs to the volume, so it survives reboots; `st_dev` does
    /// not. Any failure is loud (`Unsupported`/`InvalidData`): identity is
    /// fail-closed at `add` and at every grant check, never a fallback
    /// value that would drift from what is already stored.
    #[cfg(target_os = "macos")]
    pub(super) fn volume_uuid(file: &File) -> io::Result<[u8; 16]> {
        #[repr(C)]
        struct AttrList {
            bitmapcount: u16,
            reserved: u16,
            commonattr: u32,
            volattr: u32,
            dirattr: u32,
            fileattr: u32,
            forkattr: u32,
        }
        unsafe extern "C" {
            fn fgetattrlist(
                fd: libc::c_int,
                attrlist: *const AttrList,
                attrbuf: *mut libc::c_void,
                attrbufsize: usize,
                options: u32,
            ) -> libc::c_int;
        }
        // Darwin <sys/attr.h>: ATTR_BIT_MAP_COUNT is 5, and the volume
        // attribute groups are ATTR_VOL_INFO | ATTR_VOL_UUID.
        let attrs = AttrList {
            bitmapcount: 5,
            reserved: 0,
            commonattr: 0,
            volattr: 0x8000_0000 | 0x0004_0000,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        };
        let mut buffer = [0u8; 64];
        let result = unsafe {
            fgetattrlist(
                file.as_raw_fd(),
                &attrs,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                0,
            )
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("volume UUID unavailable: {error}"),
            ));
        }
        let length = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
        if length != 20 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("volume UUID unavailable: unexpected attribute record length {length}"),
            ));
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&buffer[4..20]);
        Ok(uuid)
    }
    pub(crate) fn opened_file_identity(file: &File) -> io::Result<PhysicalIdentity> {
        PhysicalIdentity::of(file)
    }
    /// The directory-services UUID of the file's owner, or `None` when the
    /// membership database cannot resolve it — `classify_acl_entry` then
    /// refuses every `allow` entry, because owner-allow cannot be proven.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn owner_uuid() -> Option<[u8; 16]> {
        unsafe extern "C" {
            // libSystem <membership.h>: kern_return_t, uuid_t = u8[16].
            #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
            fn mbr_uid_to_uuid(uid: libc::uid_t, uuid: *mut u8) -> libc::c_int;
        }
        let mut uuid = [0u8; 16];
        let status = unsafe { mbr_uid_to_uuid(libc::geteuid(), uuid.as_mut_ptr()) };
        (status == 0).then_some(uuid)
    }
    /// Refuse an extended ACL that could grant a *new* writer access.
    ///
    /// `deny` entries only restrict: a default macOS home carries
    /// `group:everyone deny delete`, which must not read as untrusted
    /// user state. An `allow` entry for the file's owner grants nothing
    /// the owner does not already have; an `allow` entry for any other
    /// principal (user, group, everyone) keeps failing closed exactly as
    /// before, now naming the entry that made the state untrusted.
    /// Anything this cannot parse fails closed too — never assume benign.
    #[cfg(target_os = "macos")]
    fn verify_no_extended_acl(file: &File) -> io::Result<()> {
        unsafe extern "C" {
            fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut libc::c_void;
            fn acl_to_text(acl: *mut libc::c_void, len_p: *mut libc::c_long) -> *mut libc::c_char;
            fn acl_free(object: *mut libc::c_void) -> libc::c_int;
        }
        // Darwin's ACL_TYPE_EXTENDED, from <sys/acl.h>. No named lookup.
        let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), 0x100) };
        if acl.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::ENOENT) {
                Ok(())
            } else {
                Err(error)
            };
        }
        // Free the handle on every path below; the text buffer is freed as
        // soon as its bytes are copied out.
        struct AclHandle(*mut libc::c_void);
        impl Drop for AclHandle {
            fn drop(&mut self) {
                unsafe {
                    acl_free(self.0);
                }
            }
        }
        let _handle = AclHandle(acl);
        let mut length: libc::c_long = 0;
        let text = unsafe { acl_to_text(acl, &mut length) };
        if text.is_null() {
            return Err(io::Error::last_os_error());
        }
        let bytes = unsafe { std::ffi::CStr::from_ptr(text) }
            .to_bytes()
            .to_vec();
        unsafe {
            acl_free(text.cast());
        }
        // Text form: `!#acl 1` header, then `tag:uuid:name:id:allow|deny:perms`
        // per entry (observed on APFS: `group:…:everyone:12:deny:delete`).
        // Owner matching runs on the directory-services UUID resolved once
        // here; when it cannot be resolved, no `allow` entry is provable.
        let owner = owner_uuid();
        let mut refused: Option<String> = None;
        for line in bytes.split(|&byte| byte == b'\n') {
            let line = match std::str::from_utf8(line) {
                Ok(line) => line,
                Err(_) => {
                    refused = Some("<unparseable ACL entry>".to_string());
                    break;
                }
            };
            if let super::AclClass::Refuse(entry) = super::classify_acl_entry(line, owner.as_ref())
            {
                refused = Some(entry);
                break;
            }
        }
        match refused {
            Some(entry) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("extended ACL on user state: {entry}"),
            )),
            None => Ok(()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    fn verify_no_extended_acl(_file: &File) -> io::Result<()> {
        Ok(())
    }
    fn verify_private(file: &File, directory: bool) -> io::Result<()> {
        let metadata = file.metadata()?;
        if (if directory {
            !metadata.is_dir()
        } else {
            !metadata.is_file() || metadata.nlink() != 1
        }) || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "user state owner or permissions are not private",
            ));
        }
        verify_no_extended_acl(file)
    }
    pub(crate) fn verify_private_user_file(file: &File) -> io::Result<()> {
        verify_private(file, false)
    }
    pub(crate) struct ReadFileMetadata {
        pub(crate) len: u64,
        pub(crate) modified: std::time::SystemTime,
        pub(crate) identity: PhysicalIdentity,
    }

    fn name_cstr(name: &OsStr) -> io::Result<CString> {
        if name.as_bytes().contains(&b'/')
            || name.as_bytes().contains(&b'\\')
            || Path::new(name).components().count() != 1
            || !matches!(
                Path::new(name).components().next(),
                Some(Component::Normal(_))
            )
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected one normal component",
            ));
        }
        CString::new(name.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in component"))
    }

    fn stat_at(parent: &File, name: &CStr) -> io::Result<libc::stat> {
        let mut stat = std::mem::MaybeUninit::uninit();
        if unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { stat.assume_init() })
    }

    /// Identity of a name enumerated under the held directory `volume_of`.
    ///
    /// The entry's volume is the held directory's volume — only a mount
    /// point could differ, and a source containing one fails the later
    /// identity check instead of trusting a foreign UUID here.
    #[allow(clippy::unnecessary_cast)] // Unix targets use different widths for dev_t and ino_t.
    #[cfg(target_os = "macos")]
    fn stat_identity(volume_of: &File, stat: &libc::stat) -> io::Result<PhysicalIdentity> {
        Ok(PhysicalIdentity(
            volume_uuid(volume_of)?,
            stat.st_ino as u64,
        ))
    }
    #[allow(clippy::unnecessary_cast)] // Unix targets use different widths for dev_t and ino_t.
    #[cfg(not(target_os = "macos"))]
    fn stat_identity(_volume_of: &File, stat: &libc::stat) -> io::Result<PhysicalIdentity> {
        Ok(PhysicalIdentity(stat.st_dev as u64, stat.st_ino as u64))
    }

    fn child(parent: &File, name: &OsStr, flags: i32) -> io::Result<Option<File>> {
        let name = name_cstr(name)?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(error)
            };
        }
        Ok(Some(unsafe { File::from_raw_fd(fd) }))
    }

    impl DirRead {
        pub(crate) fn try_clone(&self) -> io::Result<Self> {
            Ok(Self(self.0.try_clone()?))
        }
        pub(crate) fn open_dir(&self, name: &OsStr) -> io::Result<Option<Self>> {
            child(&self.0, name, libc::O_RDONLY | libc::O_DIRECTORY).map(|v| v.map(Self))
        }
        pub(crate) fn open_dir_checked(
            &self,
            name: &OsStr,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<Option<Self>> {
            gate()?;
            let opened = self.open_dir(name);
            gate()?;
            opened
        }
        pub(in crate::constellation) fn entry_kind_checked(
            &self,
            name: &OsStr,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<super::SourceEntryKind> {
            // `name` comes from this directory's entry stream. On Unix a
            // backslash is a literal character, not a path separator.
            if Path::new(name).file_name() != Some(name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected one normal component",
                ));
            }
            let name = CString::new(name.as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in component"))?;
            gate()?;
            let stat = stat_at(&self.0, &name);
            gate()?;
            let stat = stat?;
            use super::SourceEntryKind::*;
            Ok(match stat.st_mode & libc::S_IFMT {
                libc::S_IFDIR => Directory(stat_identity(&self.0, &stat)?),
                libc::S_IFREG => File,
                libc::S_IFLNK => Symlink,
                _ => Other,
            })
        }
        pub(crate) fn open_file(&self, name: &OsStr) -> io::Result<Option<DirReadFile>> {
            self.open_file_checked(name, &|| Ok(()))
        }
        pub(crate) fn open_file_checked(
            &self,
            name: &OsStr,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<Option<DirReadFile>> {
            gate()?;
            let opened = child(&self.0, name, libc::O_RDONLY);
            gate()?;
            let Some(file) = opened? else { return Ok(None) };
            gate()?;
            let metadata = file.metadata();
            gate()?;
            if !metadata?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "not a regular file",
                ));
            }
            Ok(Some(DirReadFile(file)))
        }
        pub(crate) fn identity(&self) -> io::Result<PhysicalIdentity> {
            PhysicalIdentity::of(&self.0)
        }
        pub(super) fn persistent_identity(&self) -> io::Result<String> {
            let metadata = self.0.metadata()?;
            super::persistent_identity(&PhysicalIdentity::of(&self.0)?, metadata.created())
        }
        pub(crate) fn entries(&self) -> io::Result<DirEntries> {
            self.entries_checked(&|| Ok(()))
        }
        pub(crate) fn entries_checked(
            &self,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<DirEntries> {
            gate()?;
            let fd = unsafe {
                libc::openat(
                    self.0.as_raw_fd(),
                    c".".as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            let opened = if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(unsafe { File::from_raw_fd(fd) })
            };
            gate()?;
            let file = opened?;
            gate()?;
            use std::os::fd::IntoRawFd;
            let fd = file.into_raw_fd();
            let dir = unsafe { libc::fdopendir(fd) };
            if dir.is_null() {
                let error = io::Error::last_os_error();
                unsafe {
                    libc::close(fd);
                }
                gate()?;
                return Err(error);
            }
            let entries = DirEntries(dir);
            gate()?;
            Ok(entries)
        }
    }

    impl DirRead {
        pub(super) fn write_dir(&self) -> io::Result<WriteDir> {
            Ok(WriteDir(self.0.try_clone()?))
        }
    }

    pub(super) fn open_activity_home(home: &Path) -> io::Result<File> {
        let file = File::open(home)?;
        if !file.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "home is not a directory",
            ));
        }
        Ok(file)
    }

    pub(super) fn open_activity_root(home: &File, name: &OsStr) -> io::Result<File> {
        let name = name_cstr(name)?;
        let fd = unsafe {
            libc::openat(
                home.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    pub(super) fn bind_activity_root(home: &File, name: &OsStr, create: bool) -> io::Result<File> {
        if create {
            return create_relative_dir(home, name);
        }
        child(home, name, libc::O_RDONLY | libc::O_DIRECTORY)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    fn create_relative_dir(parent: &File, name: &OsStr) -> io::Result<File> {
        let name_c = name_cstr(name)?;
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name_c.as_ptr(), 0o700) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        child(parent, name, libc::O_RDONLY | libc::O_DIRECTORY)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "created directory disappeared"))
    }

    pub(super) fn open_activity_read(root: &File, relative: &Path) -> io::Result<File> {
        let mut dir = root.try_clone()?;
        let mut parts = relative.components().peekable();
        while let Some(Component::Normal(name)) = parts.next() {
            let flags = if parts.peek().is_some() {
                libc::O_RDONLY | libc::O_DIRECTORY
            } else {
                libc::O_RDONLY
            };
            let next = child(&dir, name, flags)?
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "activity path missing"))?;
            if parts.peek().is_none() {
                if !next.metadata()?.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "activity log is not a regular file",
                    ));
                }
                return Ok(next);
            }
            dir = next;
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing activity filename",
        ))
    }

    pub(super) fn open_activity_file(root: &File, relative: &Path) -> io::Result<File> {
        let mut dir = WriteDir(root.try_clone()?);
        let mut parts = relative.components().peekable();
        while let Some(Component::Normal(name)) = parts.next() {
            if parts.peek().is_some() {
                dir = dir.create_dir(name)?;
            } else {
                let name = name_cstr(name)?;
                let fd = unsafe {
                    libc::openat(
                        dir.0.as_raw_fd(),
                        name.as_ptr(),
                        libc::O_WRONLY
                            | libc::O_APPEND
                            | libc::O_CREAT
                            | libc::O_NOFOLLOW
                            | libc::O_CLOEXEC
                            | libc::O_NONBLOCK,
                        0o600,
                    )
                };
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                let file = unsafe { File::from_raw_fd(fd) };
                let metadata = file.metadata()?;
                if !metadata.is_file() || metadata.nlink() != 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "activity log is not a singly linked regular file",
                    ));
                }
                return Ok(file);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing activity filename",
        ))
    }

    impl WriteDir {
        #[cfg(test)]
        pub(super) fn from_test_file(file: File) -> Self {
            Self(file)
        }
        pub(crate) fn try_clone(&self) -> io::Result<Self> {
            Ok(Self(self.0.try_clone()?))
        }
        pub(crate) fn as_read_dir(&self) -> io::Result<DirRead> {
            Ok(DirRead(self.0.try_clone()?))
        }
        pub(crate) fn identity(&self) -> io::Result<PhysicalIdentity> {
            PhysicalIdentity::of(&self.0)
        }
        pub(super) fn from_held_dir(dir: DirRead) -> Self {
            Self(dir.0)
        }
        #[cfg(test)]
        pub(crate) fn persistent_identity(&self) -> io::Result<String> {
            let metadata = self.0.metadata()?;
            super::persistent_identity(&PhysicalIdentity::of(&self.0)?, metadata.created())
        }
        pub(crate) fn verify_supported_volume(&self) -> io::Result<()> {
            // Match the POSIX durability policy: barriers determine support.
            Ok(())
        }
        pub(crate) fn verify_trusted_user_parent(&self) -> io::Result<()> {
            let metadata = self.0.metadata()?;
            if !metadata.is_dir()
                || metadata.uid() != unsafe { libc::geteuid() }
                || metadata.mode() & 0o022 != 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "user state parent is not owned and protected from other writers",
                ));
            }
            verify_no_extended_acl(&self.0)
        }
        pub(crate) fn ensure_durable_namespace(&self) -> io::Result<()> {
            Ok(())
        }
        pub(crate) fn verify_private_user_dir(&self) -> io::Result<()> {
            verify_private(&self.0, true)
        }
        pub(crate) fn create_private_user_dir_new(&self, name: &OsStr) -> io::Result<Self> {
            let dir = self.create_dir_new(name)?;
            dir.verify_private_user_dir()?;
            Ok(dir)
        }
        pub(crate) fn create_private_user_file_new(&self, name: &OsStr) -> io::Result<File> {
            let file = self.create_file_new(name)?;
            verify_private_user_file(&file)?;
            Ok(file)
        }
        pub(crate) fn create_private_user_lock_file_new(&self, name: &OsStr) -> io::Result<File> {
            self.create_private_user_file_new(name)
        }
        pub(crate) fn open_dir(&self, name: &OsStr) -> io::Result<Option<Self>> {
            child(&self.0, name, libc::O_RDONLY | libc::O_DIRECTORY).map(|value| value.map(Self))
        }
        pub(crate) fn create_dir(&self, name: &OsStr) -> io::Result<Self> {
            create_relative_dir(&self.0, name).map(Self)
        }
        pub(crate) fn create_dir_new(&self, name: &OsStr) -> io::Result<Self> {
            let name_c = name_cstr(name)?;
            if unsafe { libc::mkdirat(self.0.as_raw_fd(), name_c.as_ptr(), 0o700) } != 0 {
                return Err(io::Error::last_os_error());
            }
            self.open_dir(name)?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "created directory disappeared")
            })
        }
        pub(crate) fn open_file(&self, name: &OsStr, write: bool) -> io::Result<Option<File>> {
            let flags = if write { libc::O_RDWR } else { libc::O_RDONLY };
            let Some(file) = child(&self.0, name, flags)? else {
                return Ok(None);
            };
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.nlink() != 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected a singly linked regular file",
                ));
            }
            Ok(Some(file))
        }
        pub(crate) fn create_file_new(&self, name: &OsStr) -> io::Result<File> {
            let name = name_cstr(name)?;
            let fd = unsafe {
                libc::openat(
                    self.0.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { File::from_raw_fd(fd) })
        }
        pub(crate) fn open_lock_file(&self, name: &OsStr) -> io::Result<Option<File>> {
            self.open_file(name, true)
        }
        pub(crate) fn create_lock_file_new(&self, name: &OsStr) -> io::Result<File> {
            self.create_file_new(name)
        }
        /// Open a published file name through this held directory for reading.
        ///
        /// Single-link and absent outcomes are exactly `open_file`'s, so the
        /// generic checks are unchanged. Only when that generic open refuses
        /// may a documented two-name 0.39.0 Unix publication remnant be
        /// admitted, and only after `gate`-checked, bounded enumeration
        /// proves both names are the same regular physical file with exactly
        /// two links in this held directory; the admitted handle is always
        /// read-only. Every other state keeps the original refusal.
        pub(crate) fn open_publication_read(
            &self,
            name: &OsStr,
            write: bool,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<super::OpenedPublication> {
            match self.open_file(name, write) {
                Ok(None) => Ok(super::OpenedPublication::Absent),
                Ok(Some(file)) => Ok(super::OpenedPublication::Single(file)),
                Err(open_error) => match self.prove_documented_remnant(name, gate)? {
                    Some((file, _, _)) => Ok(super::OpenedPublication::Remnant(file)),
                    None => Err(open_error),
                },
            }
        }

        /// Replace `final_name` from `from` only when the destination is the
        /// documented two-name marker remnant whose current bytes are exactly
        /// `expected_preimage`. The old inode survives under its temporary
        /// name as link evidence; no temporary name is ever removed here.
        pub(crate) fn rename_marker_over_documented_remnant(
            &self,
            from: &OsStr,
            final_name: &OsStr,
            expected_preimage: &[u8],
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<()> {
            if super::publication_shape(final_name) != Some(super::PublicationShape::Marker) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "documented remnant replacement is limited to the identity-v5 marker",
                ));
            }
            let (mut destination, sibling, destination_id) = self
                .prove_documented_remnant(final_name, gate)?
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "marker destination is not a documented two-name publication remnant",
                    )
                })?;
            let actual = super::read_gated(&mut destination, gate)?;
            if actual != expected_preimage {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "marker preimage changed before documented remnant replacement",
                ));
            }
            let from_name = name_cstr(from)?;
            let to = name_cstr(final_name)?;
            let sibling = name_cstr(&sibling)?;
            gate()?;
            self.check_named_type(from, false, false)?;
            // Both names must still point to the inode whose bytes we read.
            // Like the generic rename, this cannot exclude a same-UID change
            // between the last namespace check and the syscall.
            for name in [&sibling, &to] {
                let stat = stat_at(&self.0, name)?;
                if stat.st_mode & libc::S_IFMT != libc::S_IFREG
                    || stat.st_nlink != 2
                    || stat_identity(&self.0, &stat)? != destination_id
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "marker publication pair changed before replacement",
                    ));
                }
            }
            gate()?;
            if unsafe {
                libc::renameat(
                    self.0.as_raw_fd(),
                    from_name.as_ptr(),
                    self.0.as_raw_fd(),
                    to.as_ptr(),
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            self.sync()
        }

        /// Prove the documented two-name publication pair for `name` and
        /// return the published name's read-only handle.
        ///
        /// Structural failures — unknown name, absent, symlink, non-file,
        /// link count other than two, a foreign or undocumented second link,
        /// a mismatched or ambiguous sibling — return `Ok(None)` so the
        /// caller keeps the original generic refusal. Gate and enumeration
        /// errors propagate.
        fn prove_documented_remnant(
            &self,
            name: &OsStr,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<Option<(File, OsString, PhysicalIdentity)>> {
            let Some(shape) = super::publication_shape(name) else {
                return Ok(None);
            };
            gate()?;
            let destination = match child(&self.0, name, libc::O_RDONLY) {
                Ok(Some(file)) => file,
                Ok(None) | Err(_) => return Ok(None),
            };
            let destination_meta = destination.metadata()?;
            if !destination_meta.is_file() || destination_meta.nlink() != 2 {
                return Ok(None);
            }
            let destination_id = PhysicalIdentity::of(&destination)?;
            let read = self.as_read_dir()?;
            let mut entries = read.entries_checked(gate)?;
            let mut scanned = 0usize;
            let mut sibling = None;
            while let Some(entry) = entries.next_checked(gate) {
                let entry = entry?;
                scanned += 1;
                if scanned > super::PUBLICATION_SCAN_LIMIT {
                    return Ok(None);
                }
                if !shape.matches_sibling(entry.as_bytes()) {
                    continue;
                }
                let candidate = match child(&self.0, &entry, libc::O_RDONLY) {
                    Ok(Some(file)) => file,
                    Ok(None) | Err(_) => return Ok(None),
                };
                let candidate_meta = candidate.metadata()?;
                if !candidate_meta.is_file() {
                    return Ok(None);
                }
                if PhysicalIdentity::of(&candidate)? == destination_id {
                    if sibling.is_some() || candidate_meta.nlink() != 2 {
                        return Ok(None);
                    }
                    sibling = Some(entry);
                }
                // A documented-shaped name with another inode is an orphan
                // temporary from an earlier attempt, not a link to the
                // destination; it is not part of this pair.
            }
            let Some(sibling) = sibling else {
                return Ok(None);
            };
            let destination_meta = destination.metadata()?;
            if !destination_meta.is_file()
                || destination_meta.nlink() != 2
                || PhysicalIdentity::of(&destination)? != destination_id
            {
                return Ok(None);
            }
            gate()?;
            Ok(Some((destination, sibling, destination_id)))
        }

        fn check_named_type(
            &self,
            name: &OsStr,
            directory: bool,
            absent_ok: bool,
        ) -> io::Result<()> {
            let name = name_cstr(name)?;
            let stat = match stat_at(&self.0, &name) {
                Ok(stat) => stat,
                Err(error) if absent_ok && error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            let expected = if directory {
                libc::S_IFDIR
            } else {
                libc::S_IFREG
            };
            if stat.st_mode & libc::S_IFMT != expected || (!directory && stat.st_nlink != 1) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unsafe namespace entry",
                ));
            }
            Ok(())
        }
        /// Names stay relative to held directories. Entry checks cannot exclude
        /// same-UID replacement between inspection and the atomic rename.
        pub(crate) fn rename_to(
            &self,
            from: &OsStr,
            dest: &Self,
            to: &OsStr,
            replace: bool,
        ) -> io::Result<()> {
            self.rename_kind(from, dest, to, replace, false)
        }
        pub(crate) fn rename_dir_to(
            &self,
            from: &OsStr,
            dest: &Self,
            to: &OsStr,
            replace: bool,
        ) -> io::Result<()> {
            self.rename_kind(from, dest, to, replace, true)
        }
        fn rename_kind(
            &self,
            from: &OsStr,
            dest: &Self,
            to: &OsStr,
            replace: bool,
            directory: bool,
        ) -> io::Result<()> {
            self.check_named_type(from, directory, false)?;
            dest.check_named_type(to, directory, true)?;
            let from = name_cstr(from)?;
            let to = name_cstr(to)?;
            let result = if replace {
                unsafe {
                    libc::renameat(
                        self.0.as_raw_fd(),
                        from.as_ptr(),
                        dest.0.as_raw_fd(),
                        to.as_ptr(),
                    )
                }
            } else {
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                {
                    unsafe {
                        libc::renameatx_np(
                            self.0.as_raw_fd(),
                            from.as_ptr(),
                            dest.0.as_raw_fd(),
                            to.as_ptr(),
                            libc::RENAME_EXCL,
                        )
                    }
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                {
                    unsafe {
                        libc::renameat2(
                            self.0.as_raw_fd(),
                            from.as_ptr(),
                            dest.0.as_raw_fd(),
                            to.as_ptr(),
                            libc::RENAME_NOREPLACE as _,
                        )
                    }
                }
                #[cfg(not(any(
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "linux",
                    target_os = "android"
                )))]
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "exclusive rename unavailable",
                    ));
                }
            };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        pub(crate) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
            self.check_named_type(name, false, false)?;
            let name = name_cstr(name)?;
            if unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        pub(crate) fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
            self.check_named_type(name, true, false)?;
            let name = name_cstr(name)?;
            if unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        pub(crate) fn sync(&self) -> io::Result<()> {
            self.0.sync_all()
        }
        pub(crate) fn entries(&self) -> io::Result<DirEntries> {
            DirRead(self.0.try_clone()?).entries()
        }
    }

    impl DirReadFile {
        pub(crate) fn metadata(&self) -> io::Result<ReadFileMetadata> {
            let m = self.0.metadata()?;
            Ok(ReadFileMetadata {
                len: m.len(),
                modified: m.modified()?,
                identity: PhysicalIdentity::of(&self.0)?,
            })
        }
        pub(crate) fn identity(&self) -> io::Result<PhysicalIdentity> {
            PhysicalIdentity::of(&self.0)
        }
        pub(crate) fn try_lock_shared(&self) -> io::Result<()> {
            fs2::FileExt::try_lock_shared(&self.0)
        }
        pub(crate) fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read_at(buf, offset)
        }
    }

    impl Drop for DirEntries {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }

    unsafe extern "C" {
        #[cfg_attr(
            any(
                target_os = "macos",
                target_os = "ios",
                target_os = "tvos",
                target_os = "watchos",
                target_os = "visionos",
                target_os = "freebsd"
            ),
            link_name = "__error"
        )]
        #[cfg_attr(
            any(
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "android",
                target_os = "espidf",
                target_os = "vxworks",
                target_os = "cygwin",
                target_env = "newlib"
            ),
            link_name = "__errno"
        )]
        #[cfg_attr(
            any(target_os = "solaris", target_os = "illumos"),
            link_name = "___errno"
        )]
        #[cfg_attr(target_os = "haiku", link_name = "_errnop")]
        #[cfg_attr(
            any(
                target_os = "linux",
                target_os = "hurd",
                target_os = "redox",
                target_os = "dragonfly",
                target_os = "emscripten"
            ),
            link_name = "__errno_location"
        )]
        #[cfg_attr(target_os = "aix", link_name = "_Errno")]
        #[cfg_attr(target_os = "nto", link_name = "__get_errno_ptr")]
        fn errno_location() -> *mut libc::c_int;
    }

    impl DirEntries {
        #[cfg(test)]
        pub(crate) fn raw_fd(&self) -> std::os::fd::RawFd {
            unsafe { libc::dirfd(self.0) }
        }
        pub(crate) fn next_checked(
            &mut self,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> Option<io::Result<OsString>> {
            loop {
                if let Err(error) = gate() {
                    return Some(Err(error));
                }
                unsafe {
                    *errno_location() = 0;
                    let entry = libc::readdir(self.0);
                    let errno = *errno_location();
                    if let Err(error) = gate() {
                        return Some(Err(error));
                    }
                    if entry.is_null() {
                        return if errno == 0 {
                            None
                        } else {
                            Some(Err(io::Error::from_raw_os_error(errno)))
                        };
                    }
                    let name = CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes();
                    if name == b"." || name == b".." {
                        continue;
                    }
                    return Some(Ok(OsString::from_vec(name.to_vec())));
                }
            }
        }
    }
    impl Iterator for DirEntries {
        type Item = io::Result<OsString>;
        fn next(&mut self) -> Option<Self::Item> {
            self.next_checked(&|| Ok(()))
        }
    }
    use std::path::{Component, Path};

    #[derive(Debug)]
    pub(super) struct Root {
        checkout: File,
        pub(super) root: DirRead,
    }

    fn open_child(parent: &File, name: &std::ffi::OsStr) -> io::Result<File> {
        let name = CString::new(name.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in component"))?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    impl Root {
        pub(super) fn configure_git_cwd(
            &self,
            command: &mut std::process::Command,
        ) -> io::Result<()> {
            use std::os::unix::process::CommandExt;
            let checkout = self.checkout.try_clone()?;
            unsafe {
                command.pre_exec(move || {
                    if libc::fchdir(checkout.as_raw_fd()) == 0 {
                        Ok(())
                    } else {
                        Err(io::Error::last_os_error())
                    }
                });
            }
            Ok(())
        }
        pub(super) fn open(
            path: &Path,
            budget: &mut super::CaptureBudget,
        ) -> Result<Self, super::ConstellationError> {
            if !path.is_absolute() || path.file_name().is_none() {
                return Err(super::root_error(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "registered source must be absolute",
                )));
            }
            let parent = path.parent().ok_or_else(|| {
                super::root_error(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "missing checkout",
                ))
            })?;
            super::check_budget(budget)?;
            let opened = File::open("/");
            super::check_budget(budget)?;
            let mut current = opened.map_err(super::root_error)?;
            for part in parent.components() {
                super::check_budget(budget)?;
                match part {
                    Component::RootDir => {}
                    Component::Normal(name) => {
                        let opened = open_child(&current, name);
                        super::check_budget(budget)?;
                        current = opened.map_err(super::root_error)?;
                    }
                    _ => {
                        return Err(super::root_error(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "non-canonical source path",
                        )));
                    }
                }
            }
            super::check_budget(budget)?;
            let opened = open_child(&current, path.file_name().unwrap());
            super::check_budget(budget)?;
            let root = opened.map_err(super::root_error)?;
            Ok(Self {
                checkout: current,
                root: DirRead(root),
            })
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::{OsStr, OsString};
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
    use std::os::windows::io::OwnedHandle;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::{Component, Path, PathBuf};
    use std::sync::Arc;
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NAMES_INFORMATION, FILE_NON_DIRECTORY_FILE,
        FILE_OPEN, FILE_OPEN_IF, FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION,
        FILE_RENAME_INFORMATION_0, FILE_SYNCHRONOUS_IO_NONALERT, FileNamesInformation,
        FileRenameInformation, NtCreateFile, NtQueryDirectoryFile, NtSetInformationFile,
    };
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Foundation::{
        HANDLE, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError,
        STATUS_NO_MORE_FILES, STATUS_NO_SUCH_FILE, STATUS_OBJECT_NAME_NOT_FOUND, UNICODE_STRING,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION,
        EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl, GetTokenInformation,
        INHERIT_ONLY_ACE, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_ID_INFO, FILE_LIST_DIRECTORY,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo, FileIdInfo,
        GetFileInformationByHandle, GetFileInformationByHandleEx, SYNCHRONIZE,
        SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct PhysicalIdentity(u64, [u8; 16]);
    impl PhysicalIdentity {
        pub(super) fn wire_id(&self) -> String {
            format!(
                "v1:windows:{:016x}:{}",
                self.0,
                super::super::hex_encode(&self.1)
            )
        }
    }
    pub(crate) struct ReadFileMetadata {
        pub(crate) len: u64,
        pub(crate) modified: std::time::SystemTime,
        pub(crate) identity: PhysicalIdentity,
    }
    #[derive(Debug)]
    pub(crate) struct DirRead {
        file: Arc<File>,
        parent: Arc<File>,
        name: OsString,
        _parents: Arc<Vec<Arc<File>>>,
    }
    #[derive(Debug)]
    pub(crate) struct WriteDir(DirRead);
    pub(crate) struct DirReadFile {
        file: File,
        _parents: Arc<Vec<Arc<File>>>,
        _parent: Arc<File>,
        read_lock: std::sync::Mutex<()>,
    }
    pub(crate) struct DirEntries {
        file: File,
        done: bool,
    }
    #[derive(Debug)]
    pub(super) struct Root {
        checkout: PathBuf,
        pub(super) root: DirRead,
    }

    fn identity(file: &File) -> io::Result<PhysicalIdentity> {
        let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
        let result = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle() as _,
                FileIdInfo,
                (&mut info as *mut FILE_ID_INFO).cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(PhysicalIdentity(
            info.VolumeSerialNumber,
            info.FileId.Identifier,
        ))
    }
    pub(crate) fn opened_file_identity(file: &File) -> io::Result<PhysicalIdentity> {
        identity(file)
    }
    fn check_single_link(file: &File) -> io::Result<()> {
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.nNumberOfLinks != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected singly linked file",
            ));
        }
        Ok(())
    }
    struct LocalAllocation(*mut std::ffi::c_void);
    impl Drop for LocalAllocation {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }
    struct CurrentUser(Vec<u64>);
    impl CurrentUser {
        fn get() -> io::Result<Self> {
            let mut raw = std::ptr::null_mut();
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = unsafe { OwnedHandle::from_raw_handle(raw as _) };
            let mut length = 0;
            unsafe {
                GetTokenInformation(
                    token.as_raw_handle() as _,
                    TokenUser,
                    std::ptr::null_mut(),
                    0,
                    &mut length,
                );
            }
            if length < std::mem::size_of::<TOKEN_USER>() as u32 || length > 65536 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid token user length",
                ));
            }
            let mut buffer = vec![0u64; (length as usize).div_ceil(std::mem::size_of::<u64>())];
            if unsafe {
                GetTokenInformation(
                    token.as_raw_handle() as _,
                    TokenUser,
                    buffer.as_mut_ptr().cast(),
                    length,
                    &mut length,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(buffer))
        }
        fn sid(&self) -> PSID {
            unsafe { (*(self.0.as_ptr().cast::<TOKEN_USER>())).User.Sid }
        }
        fn private_descriptor(&self) -> io::Result<LocalAllocation> {
            let mut sid_string = std::ptr::null_mut();
            if unsafe { ConvertSidToStringSidW(self.sid(), &mut sid_string) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let sid_allocation = LocalAllocation(sid_string.cast());
            let mut len = 0;
            while unsafe { *sid_string.add(len) } != 0 {
                len += 1;
            }
            let sid = String::from_utf16(unsafe { std::slice::from_raw_parts(sid_string, len) })
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid user SID"))?;
            drop(sid_allocation);
            let text: Vec<u16> = format!("O:{sid}D:P(A;OICI;FA;;;{sid})")
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    text.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(LocalAllocation(descriptor))
        }
    }
    fn verify_private(file: &File, directory: bool) -> io::Result<()> {
        let metadata = file.metadata()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || if directory {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            }
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "wrong private state type",
            ));
        }
        if !directory {
            check_single_link(file)?;
        }
        let user = CurrentUser::get()?;
        let mut owner = std::ptr::null_mut();
        let mut dacl = std::ptr::null_mut();
        let mut descriptor = std::ptr::null_mut();
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle() as _,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let descriptor = LocalAllocation(descriptor);
        let mut control = 0;
        let mut revision = 0;
        let mut info = ACL_SIZE_INFORMATION::default();
        if owner.is_null()
            || dacl.is_null()
            || unsafe { EqualSid(owner, user.sid()) } == 0
            || unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) }
                == 0
            || control & SE_DACL_PROTECTED == 0
            || unsafe {
                GetAclInformation(
                    dacl,
                    (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                    std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            } == 0
            || info.AceCount != 1
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "user state owner or DACL is not private",
            ));
        }
        let mut ace = std::ptr::null_mut();
        if unsafe { GetAce(dacl, 0, &mut ace) } == 0 || ace.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid user state DACL",
            ));
        }
        let ace = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
        if ace.Header.AceType as u32 != ACCESS_ALLOWED_ACE_TYPE
            || ace.Header.AceFlags as u32 & INHERIT_ONLY_ACE != 0
            || ace.Mask != FILE_ALL_ACCESS
            || unsafe { EqualSid((&ace.SidStart as *const u32).cast_mut().cast(), user.sid()) } == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "user state DACL is not private",
            ));
        }
        Ok(())
    }
    pub(crate) fn verify_private_user_file(file: &File) -> io::Result<()> {
        verify_private(file, false)
    }
    fn check_name(name: &OsStr) -> io::Result<()> {
        if name.is_empty()
            || name == OsStr::new(".")
            || name == OsStr::new("..")
            || name
                .encode_wide()
                .any(|unit| matches!(unit, 0 | 47 | 58 | 92))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected one normal component",
            ));
        }
        Ok(())
    }
    fn status_error(status: i32) -> io::Error {
        io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)
    }
    fn open_relative(
        parent: &File,
        name: &OsStr,
        directory: bool,
        gate: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<File> {
        let access = if directory {
            FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE
        } else {
            FILE_GENERIC_READ
        };
        open_relative_with(parent, name, directory, gate, access, FILE_OPEN)
    }
    fn open_relative_with(
        parent: &File,
        name: &OsStr,
        directory: bool,
        gate: &dyn Fn() -> io::Result<()>,
        access: u32,
        disposition: u32,
    ) -> io::Result<File> {
        let share = if directory {
            FILE_SHARE_READ | FILE_SHARE_WRITE
        } else {
            FILE_SHARE_READ
        };
        open_relative_shared(parent, name, directory, gate, access, disposition, share)
    }
    fn open_relative_shared(
        parent: &File,
        name: &OsStr,
        directory: bool,
        gate: &dyn Fn() -> io::Result<()>,
        access: u32,
        disposition: u32,
        share: u32,
    ) -> io::Result<File> {
        open_relative_with_descriptor(
            parent,
            name,
            directory,
            gate,
            access,
            disposition,
            share,
            std::ptr::null(),
            false,
        )
    }
    fn open_relative_with_descriptor(
        parent: &File,
        name: &OsStr,
        directory: bool,
        gate: &dyn Fn() -> io::Result<()>,
        access: u32,
        disposition: u32,
        share: u32,
        descriptor: *const windows_sys::Win32::Security::SECURITY_DESCRIPTOR,
        follow_root: bool,
    ) -> io::Result<File> {
        let options = if directory && (follow_root || disposition != FILE_OPEN) {
            FILE_DIRECTORY_FILE
        } else {
            FILE_OPEN_REPARSE_POINT
                | if directory {
                    0
                } else {
                    FILE_NON_DIRECTORY_FILE
                }
        };
        let file = open_relative_entry(
            parent,
            name,
            gate,
            access,
            disposition,
            share,
            descriptor,
            follow_root,
            options,
        )?;
        gate()?;
        let metadata = file.metadata();
        gate()?;
        let metadata = metadata?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "wrong file type or reparse point",
            ));
        }
        if directory && !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "directory entry is not a directory",
            ));
        }
        if !directory && !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "wrong file type or reparse point",
            ));
        }
        Ok(file)
    }

    fn open_relative_entry(
        parent: &File,
        name: &OsStr,
        gate: &dyn Fn() -> io::Result<()>,
        access: u32,
        disposition: u32,
        share: u32,
        descriptor: *const windows_sys::Win32::Security::SECURITY_DESCRIPTOR,
        follow_root: bool,
        options: u32,
    ) -> io::Result<File> {
        check_name(name)?;
        let mut name: Vec<u16> = name.encode_wide().collect();
        let length = u16::try_from(
            name.len()
                .checked_mul(2)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "name too long"))?,
        )
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name too long"))?;
        let unicode = UNICODE_STRING {
            Length: length,
            MaximumLength: length,
            Buffer: name.as_mut_ptr(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: parent.as_raw_handle() as HANDLE,
            ObjectName: &unicode,
            Attributes: OBJ_CASE_INSENSITIVE | if follow_root { 0 } else { OBJ_DONT_REPARSE },
            SecurityDescriptor: descriptor,
            SecurityQualityOfService: std::ptr::null(),
        };
        let mut handle: HANDLE = std::ptr::null_mut();
        let mut status_block = IO_STATUS_BLOCK::default();
        gate()?;
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &attributes,
                &mut status_block,
                std::ptr::null(),
                0,
                share,
                disposition,
                options | FILE_SYNCHRONOUS_IO_NONALERT,
                std::ptr::null(),
                0,
            )
        };
        let opened = if status < 0 {
            let error = status_error(status);
            if status != STATUS_OBJECT_NAME_NOT_FOUND && error.kind() == io::ErrorKind::NotFound {
                Err(io::Error::other(format!("relative open failed: {error}")))
            } else {
                Err(error)
            }
        } else {
            Ok(unsafe { File::from_raw_handle(handle as _) })
        };
        gate()?;
        opened
    }
    fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
    impl DirRead {
        pub(crate) fn try_clone(&self) -> io::Result<Self> {
            Ok(Self {
                file: self.file.clone(),
                parent: self.parent.clone(),
                name: self.name.clone(),
                _parents: self._parents.clone(),
            })
        }
        pub(crate) fn open_dir(&self, name: &OsStr) -> io::Result<Option<Self>> {
            self.open_dir_checked(name, &|| Ok(()))
        }
        pub(crate) fn open_dir_checked(
            &self,
            name: &OsStr,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<Option<Self>> {
            let Some(file) = optional(open_relative(&self.file, name, true, gate))? else {
                return Ok(None);
            };
            Ok(Some(Self {
                file: Arc::new(file),
                parent: self.file.clone(),
                name: name.to_os_string(),
                _parents: self._parents.clone(),
            }))
        }
        pub(in crate::constellation) fn entry_kind_checked(
            &self,
            name: &OsStr,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<super::SourceEntryKind> {
            let file = open_relative_entry(
                &self.file,
                name,
                gate,
                FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_OPEN,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                false,
                FILE_OPEN_REPARSE_POINT,
            )?;
            let metadata = file.metadata()?;
            gate()?;
            use super::SourceEntryKind::*;
            Ok(
                if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    Symlink
                } else if metadata.is_dir() {
                    let id = identity(&file)?;
                    gate()?;
                    Directory(id)
                } else if metadata.is_file() {
                    File
                } else {
                    Other
                },
            )
        }
        pub(crate) fn open_file(&self, name: &OsStr) -> io::Result<Option<DirReadFile>> {
            self.open_file_checked(name, &|| Ok(()))
        }
        pub(crate) fn open_file_checked(
            &self,
            name: &OsStr,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<Option<DirReadFile>> {
            let Some(file) = optional(open_relative(&self.file, name, false, gate))? else {
                return Ok(None);
            };
            Ok(Some(DirReadFile {
                file,
                _parents: self._parents.clone(),
                _parent: self.file.clone(),
                read_lock: std::sync::Mutex::new(()),
            }))
        }
        pub(crate) fn entries(&self) -> io::Result<DirEntries> {
            self.entries_checked(&|| Ok(()))
        }
        pub(crate) fn entries_checked(
            &self,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<DirEntries> {
            let file = open_relative(&self.parent, &self.name, true, gate)?;
            gate()?;
            let actual = identity(&file);
            gate()?;
            let actual = actual?;
            gate()?;
            let expected = identity(&self.file);
            gate()?;
            if actual != expected? {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "directory was replaced",
                ));
            }
            Ok(DirEntries { file, done: false })
        }
        pub(crate) fn identity(&self) -> io::Result<PhysicalIdentity> {
            identity(&self.file)
        }
        pub(super) fn persistent_identity(&self) -> io::Result<String> {
            super::persistent_identity(&identity(&self.file)?, self.file.metadata()?.created())
        }
        pub(super) fn write_dir(&self) -> io::Result<WriteDir> {
            let file = open_relative_with(
                &self.parent,
                &self.name,
                true,
                &|| Ok(()),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                FILE_OPEN,
            )?;
            if identity(&file)? != identity(&self.file)? {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "source root was replaced",
                ));
            }
            Ok(WriteDir(DirRead {
                file: Arc::new(file),
                parent: self.parent.clone(),
                name: self.name.clone(),
                _parents: self._parents.clone(),
            }))
        }
    }

    pub(super) fn open_activity_home(home: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .access_mode(FILE_GENERIC_READ)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(home)?;
        if !file.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "home is not a directory",
            ));
        }
        Ok(file)
    }

    pub(super) fn open_activity_root(home: &File, name: &OsStr) -> io::Result<File> {
        open_relative_with_descriptor(
            home,
            name,
            true,
            &|| Ok(()),
            FILE_GENERIC_READ,
            FILE_OPEN,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            true,
        )
    }

    pub(super) fn bind_activity_root(home: &File, name: &OsStr, create: bool) -> io::Result<File> {
        open_relative_with_descriptor(
            home,
            name,
            true,
            &|| Ok(()),
            FILE_GENERIC_READ,
            if create { FILE_OPEN_IF } else { FILE_OPEN },
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            false,
        )
    }

    pub(super) fn open_activity_read(root: &File, relative: &Path) -> io::Result<File> {
        let mut dir = root.try_clone()?;
        let mut parts = relative.components().peekable();
        while let Some(Component::Normal(name)) = parts.next() {
            if parts.peek().is_none() {
                // The journal leaf shares read AND write: the observer opens
                // it for append concurrently, and Windows rejects a handle
                // whose share mode excludes another open handle's access.
                // Registered-source readers keep their stricter share.
                return open_relative_shared(
                    &dir,
                    name,
                    false,
                    &|| Ok(()),
                    FILE_GENERIC_READ,
                    FILE_OPEN,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                );
            }
            dir = open_relative(&dir, name, true, &|| Ok(()))?;
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing activity filename",
        ))
    }

    pub(super) fn open_activity_file(root: &File, relative: &Path) -> io::Result<File> {
        let mut dir = root.try_clone()?;
        let mut parts = relative.components().peekable();
        while let Some(Component::Normal(name)) = parts.next() {
            if parts.peek().is_some() {
                dir = open_relative_with(
                    &dir,
                    name,
                    true,
                    &|| Ok(()),
                    FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                    FILE_OPEN_IF,
                )?;
            } else {
                let file = open_relative_shared(
                    &dir,
                    name,
                    false,
                    &|| Ok(()),
                    FILE_APPEND_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                    FILE_OPEN_IF,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                )?;
                check_single_link(&file)?;
                return Ok(file);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing activity filename",
        ))
    }

    impl WriteDir {
        pub(crate) fn try_clone(&self) -> io::Result<Self> {
            Ok(Self(self.0.try_clone()?))
        }
        pub(crate) fn as_read_dir(&self) -> io::Result<DirRead> {
            Ok(DirRead {
                file: Arc::new(self.0.file.try_clone()?),
                parent: self.0.parent.clone(),
                name: self.0.name.clone(),
                _parents: self.0._parents.clone(),
            })
        }
        pub(crate) fn identity(&self) -> io::Result<PhysicalIdentity> {
            self.0.identity()
        }
        #[cfg(test)]
        pub(crate) fn persistent_identity(&self) -> io::Result<String> {
            self.0.persistent_identity()
        }
        pub(crate) fn verify_supported_volume(&self) -> io::Result<()> {
            super::super::durability::verify_local_ntfs_handle(self.0.file.as_raw_handle() as _)
                .map_err(io::Error::other)
        }
        pub(crate) fn verify_trusted_user_parent(&self) -> io::Result<()> {
            self.verify_private_user_dir()
        }
        pub(crate) fn ensure_durable_namespace(&self) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "durable handle-relative Windows namespace operations are unavailable",
            ))
        }
        pub(crate) fn verify_private_user_dir(&self) -> io::Result<()> {
            verify_private(&self.0.file, true)
        }
        pub(crate) fn create_private_user_dir_new(&self, name: &OsStr) -> io::Result<Self> {
            let descriptor = CurrentUser::get()?.private_descriptor()?;
            let file = open_relative_with_descriptor(
                &self.0.file,
                name,
                true,
                &|| Ok(()),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                FILE_CREATE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                descriptor.0.cast(),
                false,
            )?;
            verify_private(&file, true)?;
            let mut parents = self.0._parents.as_ref().clone();
            parents.push(self.0.parent.clone());
            Ok(Self(DirRead {
                file: Arc::new(file),
                parent: self.0.file.clone(),
                name: name.to_os_string(),
                _parents: Arc::new(parents),
            }))
        }
        pub(crate) fn create_private_user_file_new(&self, name: &OsStr) -> io::Result<File> {
            self.create_private_file(name, FILE_SHARE_READ)
        }
        pub(crate) fn create_private_user_lock_file_new(&self, name: &OsStr) -> io::Result<File> {
            self.create_private_file(name, FILE_SHARE_READ | FILE_SHARE_WRITE)
        }
        fn create_private_file(&self, name: &OsStr, share: u32) -> io::Result<File> {
            let descriptor = CurrentUser::get()?.private_descriptor()?;
            let file = open_relative_with_descriptor(
                &self.0.file,
                name,
                false,
                &|| Ok(()),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                FILE_CREATE,
                share,
                descriptor.0.cast(),
                false,
            )?;
            verify_private_user_file(&file)?;
            Ok(file)
        }
        pub(crate) fn open_dir(&self, name: &OsStr) -> io::Result<Option<Self>> {
            self.child_dir(name, FILE_OPEN)
        }
        fn child_dir(&self, name: &OsStr, disposition: u32) -> io::Result<Option<Self>> {
            let Some(file) = optional(open_relative_with(
                &self.0.file,
                name,
                true,
                &|| Ok(()),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                disposition,
            ))?
            else {
                return Ok(None);
            };
            let mut parents = self.0._parents.as_ref().clone();
            parents.push(self.0.parent.clone());
            Ok(Some(Self(DirRead {
                file: Arc::new(file),
                parent: self.0.file.clone(),
                name: name.to_os_string(),
                _parents: Arc::new(parents),
            })))
        }
        pub(crate) fn create_dir(&self, name: &OsStr) -> io::Result<Self> {
            self.child_dir(name, FILE_OPEN_IF)?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "created directory disappeared")
            })
        }
        pub(crate) fn create_dir_new(&self, name: &OsStr) -> io::Result<Self> {
            self.child_dir(name, FILE_CREATE)?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "created directory disappeared")
            })
        }
        pub(crate) fn open_file(&self, name: &OsStr, write: bool) -> io::Result<Option<File>> {
            let access = if write {
                FILE_GENERIC_READ | FILE_GENERIC_WRITE
            } else {
                FILE_GENERIC_READ
            };
            let Some(file) = optional(open_relative_with(
                &self.0.file,
                name,
                false,
                &|| Ok(()),
                access,
                FILE_OPEN,
            ))?
            else {
                return Ok(None);
            };
            check_single_link(&file)?;
            Ok(Some(file))
        }
        pub(crate) fn create_file_new(&self, name: &OsStr) -> io::Result<File> {
            open_relative_with(
                &self.0.file,
                name,
                false,
                &|| Ok(()),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                FILE_CREATE,
            )
        }
        /// Windows shipped no two-name publication state; keep the native
        /// single-link checks unchanged.
        pub(crate) fn open_publication_read(
            &self,
            name: &OsStr,
            write: bool,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<super::OpenedPublication> {
            gate()?;
            match self.open_file(name, write) {
                Ok(None) => Ok(super::OpenedPublication::Absent),
                Ok(Some(file)) => Ok(super::OpenedPublication::Single(file)),
                Err(error) => Err(error),
            }
        }
        /// Windows shipped no two-name publication state; the native
        /// replacement checks stay in force.
        pub(crate) fn rename_marker_over_documented_remnant(
            &self,
            from: &OsStr,
            final_name: &OsStr,
            _expected_preimage: &[u8],
            gate: &dyn Fn() -> io::Result<()>,
        ) -> io::Result<()> {
            gate()?;
            self.rename_to(from, self, final_name, true)?;
            self.sync()
        }
        pub(crate) fn open_lock_file(&self, name: &OsStr) -> io::Result<Option<File>> {
            let Some(file) = optional(open_relative_shared(
                &self.0.file,
                name,
                false,
                &|| Ok(()),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                FILE_OPEN,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
            ))?
            else {
                return Ok(None);
            };
            check_single_link(&file)?;
            Ok(Some(file))
        }
        pub(crate) fn create_lock_file_new(&self, name: &OsStr) -> io::Result<File> {
            let file = open_relative_shared(
                &self.0.file,
                name,
                false,
                &|| Ok(()),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                FILE_CREATE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
            )?;
            check_single_link(&file)?;
            Ok(file)
        }
        /// Relative destination is bound to the held directory; replacement
        /// does not follow a target reparse point.
        pub(crate) fn rename_to(
            &self,
            from: &OsStr,
            dest: &Self,
            to: &OsStr,
            replace: bool,
        ) -> io::Result<()> {
            self.rename_kind(from, dest, to, replace, false)
        }
        pub(crate) fn rename_dir_to(
            &self,
            from: &OsStr,
            dest: &Self,
            to: &OsStr,
            replace: bool,
        ) -> io::Result<()> {
            self.rename_kind(from, dest, to, replace, true)
        }
        fn rename_kind(
            &self,
            from: &OsStr,
            dest: &Self,
            to: &OsStr,
            replace: bool,
            directory: bool,
        ) -> io::Result<()> {
            check_name(to)?;
            if directory {
                if let Some(entry) = dest.open_dir(to)? {
                    drop(entry);
                }
            } else if let Some(entry) = dest.open_file(to, false)? {
                drop(entry);
            }
            let file = open_relative_with(
                &self.0.file,
                from,
                directory,
                &|| Ok(()),
                DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_OPEN,
            )?;
            // Use the native rename operation for the held, relative root.
            // The Win32 wrapper rejected this form on Windows Server 2022.
            let bytes = to
                .encode_wide()
                .count()
                .checked_mul(std::mem::size_of::<u16>())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "name too long"))?;
            let length = std::mem::size_of::<FILE_RENAME_INFORMATION>()
                .checked_add(bytes)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "name too long"))?;
            let length_u32 = u32::try_from(length)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name too long"))?;
            let mut buffer = vec![0u64; length.div_ceil(std::mem::size_of::<u64>())];
            let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
            let mut status_block = IO_STATUS_BLOCK::default();
            let status = unsafe {
                (*info).Anonymous = FILE_RENAME_INFORMATION_0 {
                    ReplaceIfExists: replace,
                };
                (*info).RootDirectory = dest.0.file.as_raw_handle() as _;
                (*info).FileNameLength = bytes as u32;
                let offset = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
                let name = info.cast::<u8>().add(offset).cast::<u16>();
                for (i, code_unit) in to.encode_wide().enumerate() {
                    name.add(i).write(code_unit);
                }
                NtSetInformationFile(
                    file.as_raw_handle() as _,
                    &mut status_block,
                    info.cast(),
                    length_u32,
                    FileRenameInformation,
                )
            };
            if status < 0 {
                return Err(status_error(status));
            }
            Ok(())
        }
        fn remove(&self, name: &OsStr, directory: bool) -> io::Result<()> {
            let file = open_relative_with(
                &self.0.file,
                name,
                directory,
                &|| Ok(()),
                DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_OPEN,
            )?;
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            if unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle() as _,
                    FileDispositionInfo,
                    (&info as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of_val(&info) as u32,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        pub(crate) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
            self.remove(name, false)
        }
        pub(crate) fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
            self.remove(name, true)
        }
        pub(crate) fn sync(&self) -> io::Result<()> {
            self.ensure_durable_namespace()
        }
        pub(crate) fn entries(&self) -> io::Result<DirEntries> {
            self.0.entries()
        }
    }
    impl DirEntries {
        pub(crate) fn next_checked(
            &mut self,
            gate: &dyn Fn() -> io::Result<()>,
        ) -> Option<io::Result<OsString>> {
            if self.done {
                return None;
            }
            loop {
                if let Err(error) = gate() {
                    return Some(Err(error));
                }
                let mut buffer = [0u64; 1024];
                let mut block = IO_STATUS_BLOCK::default();
                let status = unsafe {
                    NtQueryDirectoryFile(
                        self.file.as_raw_handle() as _,
                        std::ptr::null_mut(),
                        None,
                        std::ptr::null(),
                        &mut block,
                        buffer.as_mut_ptr().cast(),
                        std::mem::size_of_val(&buffer) as u32,
                        FileNamesInformation,
                        true,
                        std::ptr::null(),
                        false,
                    )
                };
                if let Err(error) = gate() {
                    return Some(Err(error));
                }
                if status == STATUS_NO_MORE_FILES || status == STATUS_NO_SUCH_FILE {
                    self.done = true;
                    return None;
                }
                if status != 0 {
                    return Some(Err(status_error(status)));
                }
                let length = block.Information;
                let offset = std::mem::offset_of!(FILE_NAMES_INFORMATION, FileName);
                if length < offset || length > std::mem::size_of_val(&buffer) {
                    return Some(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid directory record",
                    )));
                }
                let record = unsafe { &*(buffer.as_ptr().cast::<FILE_NAMES_INFORMATION>()) };
                let bytes = record.FileNameLength as usize;
                if bytes % 2 != 0
                    || offset.checked_add(bytes).is_none_or(|end| end > length)
                    || record.NextEntryOffset != 0
                {
                    return Some(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid directory name",
                    )));
                }
                let name = unsafe {
                    std::slice::from_raw_parts(
                        (buffer.as_ptr() as *const u8).add(offset).cast::<u16>(),
                        bytes / 2,
                    )
                };
                if name == [b'.' as u16] || name == [b'.' as u16, b'.' as u16] {
                    continue;
                }
                return Some(Ok(OsString::from_wide(name)));
            }
        }
    }
    impl Iterator for DirEntries {
        type Item = io::Result<OsString>;
        fn next(&mut self) -> Option<Self::Item> {
            self.next_checked(&|| Ok(()))
        }
    }
    impl DirReadFile {
        pub(crate) fn metadata(&self) -> io::Result<ReadFileMetadata> {
            let m = self.file.metadata()?;
            Ok(ReadFileMetadata {
                len: m.len(),
                modified: m.modified()?,
                identity: identity(&self.file)?,
            })
        }
        pub(crate) fn identity(&self) -> io::Result<PhysicalIdentity> {
            identity(&self.file)
        }
        pub(crate) fn try_lock_shared(&self) -> io::Result<()> {
            fs2::FileExt::try_lock_shared(&self.file)
        }
        pub(crate) fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            let _guard = self
                .read_lock
                .lock()
                .map_err(|_| io::Error::other("file read lock poisoned"))?;
            self.file.seek_read(buf, offset)
        }
    }
    impl Root {
        pub(super) fn open(
            path: &Path,
            budget: &mut super::CaptureBudget,
        ) -> Result<Self, super::ConstellationError> {
            if !path.is_absolute() {
                return Err(super::root_error(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "registered path must be absolute",
                )));
            }
            let checkout = path
                .parent()
                .ok_or_else(|| {
                    super::root_error(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "missing checkout",
                    ))
                })?
                .to_path_buf();
            let mut root_path = PathBuf::new();
            let mut components = path.components();
            match components.next() {
                Some(Component::Prefix(prefix)) => root_path.push(prefix.as_os_str()),
                _ => {
                    return Err(super::root_error(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "missing volume",
                    )));
                }
            }
            match components.next() {
                Some(Component::RootDir) => root_path.push(std::path::MAIN_SEPARATOR.to_string()),
                _ => {
                    return Err(super::root_error(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "missing volume root",
                    )));
                }
            }
            super::check_budget(budget)?;
            let opened = OpenOptions::new()
                .read(true)
                .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&root_path);
            super::check_budget(budget)?;
            let volume = opened.map_err(super::root_error)?;
            super::check_budget(budget)?;
            let metadata = volume.metadata();
            super::check_budget(budget)?;
            let metadata = metadata.map_err(super::root_error)?;
            if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            {
                return Err(super::root_error(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unsafe volume root",
                )));
            }
            let mut parent = Arc::new(volume);
            let mut pins = Vec::new();
            let mut last = None;
            for component in components {
                let Component::Normal(name) = component else {
                    return Err(super::root_error(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "non-canonical source path",
                    )));
                };
                let opened = {
                    let budget = std::cell::RefCell::new(&mut *budget);
                    open_relative(&parent, name, true, &|| {
                        super::check_budget(&mut budget.borrow_mut())
                            .map_err(|e| io::Error::other(e.to_string()))
                    })
                };
                super::check_budget(budget)?;
                let file = Arc::new(opened.map_err(super::root_error)?);
                pins.push(parent.clone());
                last = Some((parent, name.to_os_string(), file.clone()));
                parent = file;
            }
            let (parent, name, file) = last.ok_or_else(|| {
                super::root_error(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "missing source root",
                ))
            })?;
            Ok(Self {
                checkout,
                root: DirRead {
                    file,
                    parent,
                    name,
                    _parents: Arc::new(pins),
                },
            })
        }
        pub(super) fn configure_git_cwd(
            &self,
            command: &mut std::process::Command,
        ) -> io::Result<()> {
            command.current_dir(&self.checkout);
            Ok(())
        }
    }
    #[cfg(test)]
    mod private_security_tests {
        use super::*;

        #[test]
        fn private_verifier_refuses_an_everyone_writable_dacl() {
            let temp = tempfile::tempdir().unwrap();
            let workspace = temp.path().canonicalize().unwrap().join("state");
            std::fs::create_dir(&workspace).unwrap();
            let root = super::super::OpenedSourceRoot::open_registered(
                &workspace,
                &mut super::super::CaptureBudget::default(),
            )
            .unwrap();
            let dir = root.write_dir().unwrap();
            let sddl: Vec<u16> = "D:P(A;;FA;;;WD)\0".encode_utf16().collect();
            let mut descriptor = std::ptr::null_mut();
            assert_ne!(
                unsafe {
                    ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        sddl.as_ptr(),
                        SDDL_REVISION_1,
                        &mut descriptor,
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            let descriptor = LocalAllocation(descriptor);
            let file = open_relative_with_descriptor(
                &dir.0.file,
                OsStr::new("public"),
                false,
                &|| Ok(()),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                FILE_CREATE,
                FILE_SHARE_READ,
                descriptor.0.cast(),
                false,
            )
            .unwrap();
            assert!(verify_private_user_file(&file).is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn opening_regular_file_as_directory_reports_not_a_directory() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(".forgeplan");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("record.md"), b"record").unwrap();
        let root = OpenedSourceRoot::open_registered(&path, &mut CaptureBudget::default()).unwrap();

        let error = match root.dir().open_dir(std::ffi::OsStr::new("record.md")) {
            Err(error) => error,
            Ok(_) => panic!("a regular file must not open as a directory"),
        };
        assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);

        let file = root
            .dir()
            .open_file(std::ffi::OsStr::new("record.md"))
            .unwrap()
            .unwrap();
        let mut bytes = [0; 6];
        assert_eq!(file.read_at(0, &mut bytes).unwrap(), bytes.len());
        assert_eq!(&bytes, b"record");
    }

    #[cfg(unix)]
    #[test]
    fn source_open_refuses_global_subtree_and_alias_without_writes() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let global = temp.path().join("home/.forgeplan");
        let nested = global.join("nested/.forgeplan");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(global.join("config.yaml"), b"global config").unwrap();
        std::fs::write(nested.join("config.yaml"), b"nested config").unwrap();
        let alias = temp.path().join("alias");
        symlink(&global, &alias).unwrap();
        for path in [&global, &nested, &alias] {
            assert!(
                OpenedSourceRoot::open_registered_in(path, &mut CaptureBudget::default(), &global)
                    .is_err()
            );
        }
        assert_eq!(
            std::fs::read(global.join("config.yaml")).unwrap(),
            b"global config"
        );
        assert_eq!(
            std::fs::read(nested.join("config.yaml")).unwrap(),
            b"nested config"
        );
        let project = temp.path().join("project/.forgeplan");
        std::fs::create_dir_all(&project).unwrap();
        assert!(
            OpenedSourceRoot::open_registered_in(
                &project.canonicalize().unwrap(),
                &mut CaptureBudget::default(),
                &global
            )
            .is_ok()
        );
    }

    #[test]
    fn registered_root_matches_only_saved_path() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().canonicalize().unwrap();
        let source = checkout.join(".forgeplan");
        std::fs::create_dir(&source).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        assert!(root.matches_request(&source));
        assert!(!root.matches_request(&checkout.join("other")));
        assert!(root.same_binding(&root.clone()));
    }

    #[cfg(unix)]
    #[test]
    fn replaced_root_symlink_is_refused_and_existing_handle_stays_bound() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().canonicalize().unwrap();
        let source = checkout.join(".forgeplan");
        let moved = checkout.join("original");
        let other = checkout.join("other");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(source.join("marker"), b"original").unwrap();
        std::fs::write(other.join("marker"), b"foreign").unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        std::fs::rename(&source, &moved).unwrap();
        symlink(&other, &source).unwrap();
        assert!(OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).is_err());
        let file = root
            .dir()
            .open_file(std::ffi::OsStr::new("marker"))
            .unwrap()
            .unwrap();
        let mut bytes = [0u8; 8];
        let count = file.read_at(0, &mut bytes).unwrap();
        assert_eq!(&bytes[..count], b"original");
    }

    #[cfg(unix)]
    #[test]
    fn child_and_ancestor_replacements_cannot_redirect_pinned_handle() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let checkout = base.join("checkout");
        let root_path = checkout.join(".forgeplan");
        std::fs::create_dir_all(root_path.join("notes")).unwrap();
        std::fs::write(root_path.join("notes/a.md"), b"original").unwrap();
        let foreign = base.join("foreign");
        std::fs::create_dir_all(foreign.join("notes")).unwrap();
        std::fs::write(foreign.join("notes/a.md"), b"foreign").unwrap();
        let root =
            OpenedSourceRoot::open_registered(&root_path, &mut CaptureBudget::default()).unwrap();
        let notes = root
            .dir()
            .open_dir(std::ffi::OsStr::new("notes"))
            .unwrap()
            .unwrap();
        std::fs::rename(root_path.join("notes"), root_path.join("old-notes")).unwrap();
        symlink(foreign.join("notes"), root_path.join("notes")).unwrap();
        std::fs::rename(&checkout, base.join("moved")).unwrap();
        symlink(&foreign, &checkout).unwrap();
        let file = notes
            .open_file(std::ffi::OsStr::new("a.md"))
            .unwrap()
            .unwrap();
        let mut bytes = [0u8; 8];
        assert_eq!(file.read_at(0, &mut bytes).unwrap(), 8);
        assert_eq!(&bytes, b"original");
        assert!(root.dir().open_dir(std::ffi::OsStr::new("notes")).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn root_replacement_aba_does_not_redirect_opened_root() {
        use std::sync::mpsc;
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let source = base.join(".forgeplan");
        let saved = base.join("saved");
        let foreign = base.join("foreign");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&foreign).unwrap();
        std::fs::write(source.join("marker"), b"A").unwrap();
        std::fs::write(foreign.join("marker"), b"B").unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let source2 = source.clone();
            scope.spawn(move || {
                let swapped = std::fs::rename(&source2, &saved)
                    .and_then(|_| std::fs::rename(&foreign, &source2));
                let success = swapped.is_ok();
                ready_tx.send(swapped).unwrap();
                if resume_rx.recv().is_ok() && success {
                    std::fs::rename(&source2, &foreign).unwrap();
                    std::fs::rename(&saved, &source2).unwrap();
                }
            });
            let swapped = ready_rx.recv().unwrap();
            let result = root
                .dir()
                .open_file(std::ffi::OsStr::new("marker"))
                .and_then(|file| file.ok_or_else(|| std::io::Error::other("marker missing")))
                .and_then(|file| {
                    let mut bytes = [0; 1];
                    file.read_at(0, &mut bytes).map(|count| (count, bytes))
                });
            resume_tx.send(()).unwrap();
            swapped.unwrap();
            let (count, bytes) = result.unwrap();
            assert_eq!(count, 1);
            assert_eq!(&bytes, b"A");
        });
        let file = root
            .dir()
            .open_file(std::ffi::OsStr::new("marker"))
            .unwrap()
            .unwrap();
        let mut bytes = [0; 1];
        assert_eq!(file.read_at(0, &mut bytes).unwrap(), 1);
        assert_eq!(&bytes, b"A");
    }

    #[cfg(unix)]
    #[test]
    fn ancestor_and_child_aba_cannot_redirect_held_directory() {
        use std::sync::mpsc;
        for ancestor in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let checkout = base.join("checkout");
            let source = checkout.join(".forgeplan");
            std::fs::create_dir_all(source.join("notes")).unwrap();
            std::fs::write(source.join("notes/marker"), b"A").unwrap();
            let target = if ancestor {
                checkout.clone()
            } else {
                source.join("notes")
            };
            let foreign = base.join("foreign");
            let foreign_notes = if ancestor {
                foreign.join(".forgeplan/notes")
            } else {
                foreign.clone()
            };
            std::fs::create_dir_all(&foreign_notes).unwrap();
            std::fs::write(foreign_notes.join("marker"), b"B").unwrap();
            let root =
                OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
            let notes = root
                .dir()
                .open_dir(std::ffi::OsStr::new("notes"))
                .unwrap()
                .unwrap();
            let saved = base.join("saved");
            let (ready_tx, ready_rx) = mpsc::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    let swapped = std::fs::rename(&target, &saved)
                        .and_then(|_| std::fs::rename(&foreign, &target));
                    let success = swapped.is_ok();
                    ready_tx.send(swapped).unwrap();
                    if resume_rx.recv().is_ok() && success {
                        std::fs::rename(&target, &foreign).unwrap();
                        std::fs::rename(&saved, &target).unwrap();
                    }
                });
                let swapped = ready_rx.recv().unwrap();
                let read = notes
                    .open_file(std::ffi::OsStr::new("marker"))
                    .and_then(|f| {
                        let file = f.ok_or_else(|| std::io::Error::other("marker missing"))?;
                        let mut bytes = [0; 1];
                        file.read_at(0, &mut bytes).map(|count| (count, bytes))
                    });
                resume_tx.send(()).unwrap();
                swapped.unwrap();
                let (count, bytes) = read.unwrap();
                assert_eq!(count, 1);
                assert_eq!(&bytes, b"A");
            });
        }
    }

    #[cfg(windows)]
    #[test]
    fn held_windows_root_denies_replacement_until_released() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let source = base.join(".forgeplan");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("marker"), b"A").unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        assert!(std::fs::rename(&source, base.join("moved")).is_err());
        let file = root
            .dir()
            .open_file(std::ffi::OsStr::new("marker"))
            .unwrap()
            .unwrap();
        let mut bytes = [0; 1];
        assert_eq!(file.read_at(0, &mut bytes).unwrap(), 1);
        assert_eq!(&bytes, b"A");
        drop(file);
        drop(root);
        std::fs::rename(&source, base.join("moved")).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn windows_exclusive_file_handle_refuses_read_until_released() {
        use std::os::windows::fs::OpenOptionsExt;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&source).unwrap();
        let path = source.join("marker");
        std::fs::write(&path, b"A").unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        let exclusive = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(
            root.dir()
                .open_file(std::ffi::OsStr::new("marker"))
                .is_err()
        );
        drop(exclusive);
        let file = root
            .dir()
            .open_file(std::ffi::OsStr::new("marker"))
            .unwrap()
            .unwrap();
        let mut bytes = [0; 1];
        assert_eq!(file.read_at(0, &mut bytes).unwrap(), 1);
        assert_eq!(&bytes, b"A");
    }

    #[cfg(windows)]
    #[test]
    fn windows_pins_reject_existing_delete_access_and_hold_ancestor_and_kind() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let checkout = base.join("checkout");
        let source = checkout.join(".forgeplan");
        let notes = source.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("a.md"), b"A").unwrap();
        let conflicting = std::fs::OpenOptions::new()
            .read(true)
            .access_mode(DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&checkout)
            .unwrap();
        assert!(OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).is_err());
        drop(conflicting);
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        let kind = root
            .dir()
            .open_dir(std::ffi::OsStr::new("notes"))
            .unwrap()
            .unwrap();
        assert!(std::fs::rename(&checkout, base.join("other")).is_err());
        assert!(std::fs::rename(&notes, source.join("other")).is_err());
        let file = kind
            .open_file(std::ffi::OsStr::new("a.md"))
            .unwrap()
            .unwrap();
        let mut bytes = [0; 1];
        assert_eq!(file.read_at(0, &mut bytes).unwrap(), 1);
        assert_eq!(&bytes, b"A");
        drop(file);
        drop(kind);
        drop(root);
        std::fs::rename(&checkout, base.join("other")).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_rejects_raw_leaf_aliases_before_native_open() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&source).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        for name in ["", ".", "..", "a/", "a\\", "a:b", "a\0b"] {
            let calls = std::cell::Cell::new(0);
            let result = root
                .dir()
                .open_file_checked(std::ffi::OsStr::new(name), &|| {
                    calls.set(calls.get() + 1);
                    Ok(())
                });
            assert!(
                matches!(result, Err(error) if error.kind() == std::io::ErrorKind::InvalidInput),
                "{name:?}"
            );
            assert_eq!(calls.get(), 0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_root_and_child_junctions_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let source = base.join(".forgeplan");
        let foreign = base.join("foreign");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&foreign).unwrap();
        std::fs::write(foreign.join("marker"), b"B").unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        let child = source.join("notes");
        let junction = |link: &std::path::Path| {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(&foreign)
                .status()
                .unwrap();
            assert!(status.success());
        };
        junction(&child);
        assert!(root.dir().open_dir(std::ffi::OsStr::new("notes")).is_err());
        drop(root);
        std::fs::remove_dir(&child).unwrap();
        std::fs::remove_dir(&source).unwrap();
        junction(&source);
        assert!(OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).is_err());
    }

    #[test]
    fn deadline_between_open_and_metadata_stops_file_admission() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("marker"), b"A").unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        let calls = std::cell::Cell::new(0);
        let result = root
            .dir()
            .open_file_checked(std::ffi::OsStr::new("marker"), &|| {
                calls.set(calls.get() + 1);
                if calls.get() == 2 {
                    Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "expired"))
                } else {
                    Ok(())
                }
            });
        assert!(matches!(result, Err(error) if error.kind() == std::io::ErrorKind::TimedOut));
        assert_eq!(calls.get(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn concurrent_windows_offset_reads_do_not_share_a_cursor() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("marker"), b"AAAABBBB").unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        let file = std::sync::Arc::new(
            root.dir()
                .open_file(std::ffi::OsStr::new("marker"))
                .unwrap()
                .unwrap(),
        );
        std::thread::scope(|scope| {
            for (offset, expected) in [(0, b"AAAA"), (4, b"BBBB")] {
                let file = file.clone();
                scope.spawn(move || {
                    for _ in 0..100 {
                        let mut bytes = [0; 4];
                        assert_eq!(file.read_at(offset, &mut bytes).unwrap(), 4);
                        assert_eq!(&bytes, expected);
                    }
                });
            }
        });
    }
    #[cfg(unix)]
    #[test]
    fn directory_stream_can_move_between_threads_without_stale_errno() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("marker"), b"A").unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        let entries = root.dir().entries().unwrap();
        let names = std::thread::spawn(move || entries.collect::<std::io::Result<Vec<_>>>())
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(names, vec![std::ffi::OsString::from("marker")]);
    }
    #[test]
    fn repeated_and_parallel_directory_streams_each_see_every_entry() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&source).unwrap();
        for n in 0..64 {
            std::fs::write(source.join(format!("{n:03}.md")), b"x").unwrap();
        }
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        let expected: std::collections::BTreeSet<_> = (0..64)
            .map(|n| std::ffi::OsString::from(format!("{n:03}.md")))
            .collect();
        let collect = |entries: DirEntries| {
            entries
                .collect::<std::io::Result<std::collections::BTreeSet<_>>>()
                .unwrap()
        };
        assert_eq!(collect(root.dir().entries().unwrap()), expected);
        assert_eq!(collect(root.dir().entries().unwrap()), expected);
        let first = root.dir().entries().unwrap();
        let second = root.dir().entries().unwrap();
        std::thread::scope(|scope| {
            let a = scope.spawn(move || collect(first));
            let b = scope.spawn(move || collect(second));
            assert_eq!(a.join().unwrap(), expected);
            assert_eq!(b.join().unwrap(), expected);
        });
    }

    #[cfg(windows)]
    #[test]
    fn windows_stream_keeps_its_directory_open_until_drop() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let source = base.join(".forgeplan");
        let notes = source.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("a.md"), b"A").unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        let dir = root
            .dir()
            .open_dir(std::ffi::OsStr::new("notes"))
            .unwrap()
            .unwrap();
        let stream = dir.entries().unwrap();
        drop(dir);
        drop(root);
        assert!(std::fs::rename(&notes, source.join("renamed")).is_err());
        drop(stream);
        std::fs::rename(&notes, source.join("renamed")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dropping_directory_stream_closes_its_native_descriptor() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&source).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        let stream = root.dir().entries().unwrap();
        let fd = stream.raw_fd();
        let mut before: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(fd, &mut before) }, 0);
        drop(stream);
        let mut after: libc::stat = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::fstat(fd, &mut after) };
        if result == 0 {
            assert_ne!((before.st_dev, before.st_ino), (after.st_dev, after.st_ino));
        } else {
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EBADF)
            );
        }
    }
    #[test]
    fn writable_namespace_creates_exclusively_and_atomically_replaces() {
        use std::ffi::OsStr;
        use std::io::{Read, Write};
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let write = root.write_dir().unwrap();
        let stage = write.create_dir_new(OsStr::new("stage")).unwrap();
        assert!(write.create_dir_new(OsStr::new("stage")).is_err());
        let index = write.create_dir(OsStr::new("index")).unwrap();
        let mut first = stage.create_file_new(OsStr::new("first")).unwrap();
        first.write_all(b"A").unwrap();
        first.sync_all().unwrap();
        drop(first);
        stage
            .rename_to(OsStr::new("first"), &index, OsStr::new("CURRENT"), false)
            .unwrap();
        let mut second = stage.create_file_new(OsStr::new("second")).unwrap();
        second.write_all(b"B").unwrap();
        second.sync_all().unwrap();
        drop(second);
        stage
            .rename_to(OsStr::new("second"), &index, OsStr::new("CURRENT"), true)
            .unwrap();
        let mut read = index
            .open_file(OsStr::new("CURRENT"), false)
            .unwrap()
            .unwrap();
        let mut bytes = Vec::new();
        read.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"B");
        drop(read);
        index.remove_file(OsStr::new("CURRENT")).unwrap();
        drop(index);
        write.remove_dir(OsStr::new("index")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn writable_handles_stay_in_original_namespace_after_root_replacement() {
        use std::ffi::OsStr;
        use std::io::Write;
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let workspace = base.join(".forgeplan");
        let original = base.join("original");
        let foreign = base.join("foreign");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&foreign).unwrap();
        std::fs::write(foreign.join("outside"), b"foreign").unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let write = root.write_dir().unwrap();
        let index = write.create_dir_new(OsStr::new("index")).unwrap();
        std::fs::rename(&workspace, &original).unwrap();
        symlink(&foreign, &workspace).unwrap();
        let mut file = index.create_file_new(OsStr::new("CURRENT")).unwrap();
        file.write_all(b"original").unwrap();
        drop(file);
        assert_eq!(
            std::fs::read(original.join("index/CURRENT")).unwrap(),
            b"original"
        );
        assert!(!foreign.join("index").exists());
        symlink(foreign.join("outside"), original.join("index/link")).unwrap();
        assert!(index.open_file(OsStr::new("link"), true).is_err());
        assert!(
            index
                .rename_to(OsStr::new("CURRENT"), &index, OsStr::new("link"), true)
                .is_err()
        );
        assert_eq!(std::fs::read(foreign.join("outside")).unwrap(), b"foreign");
    }

    #[cfg(unix)]
    #[test]
    fn held_index_directory_cannot_be_redirected_to_replacement() {
        use std::ffi::OsStr;
        use std::io::Write;
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let workspace = base.join(".forgeplan");
        let foreign = base.join("foreign");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&foreign).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let write = root.write_dir().unwrap();
        let index = write.create_dir_new(OsStr::new("lance")).unwrap();
        std::fs::rename(workspace.join("lance"), workspace.join("old-lance")).unwrap();
        symlink(&foreign, workspace.join("lance")).unwrap();
        assert!(write.open_dir(OsStr::new("lance")).is_err());
        let mut file = index.create_file_new(OsStr::new("CURRENT")).unwrap();
        file.write_all(b"held").unwrap();
        drop(file);
        assert_eq!(
            std::fs::read(workspace.join("old-lance/CURRENT")).unwrap(),
            b"held"
        );
        assert!(!foreign.join("CURRENT").exists());
    }

    #[cfg(unix)]
    #[test]
    fn writable_directory_sync_surfaces_native_failure() {
        use std::os::fd::FromRawFd;
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let write = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        let directory = WriteDir::from_test_file(read);
        assert!(directory.sync().is_err());
        drop(write);
    }
    #[test]
    fn persistent_grant_identity_refuses_missing_or_unrepresentable_birth_time() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&source).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        let identity = root.dir().identity().unwrap();
        let missing =
            std::io::Error::new(std::io::ErrorKind::Unsupported, "birth time unavailable");
        assert_eq!(
            persistent_identity(&identity, Err(missing))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::Unsupported
        );
        let before_epoch = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        assert_eq!(
            persistent_identity(&identity, Ok(before_epoch))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        let first = std::time::UNIX_EPOCH + std::time::Duration::new(25, 123);
        // Windows SystemTime represents whole 100 ns ticks.
        let tick_ns = if cfg!(windows) { 100 } else { 1 };
        let later = first + std::time::Duration::from_nanos(tick_ns);
        let encoded = persistent_identity(&identity, Ok(first)).unwrap();
        // Versioned spelling: `v2:unix-uuid:` on macOS, `v1:` elsewhere.
        let expected_prefix = if cfg!(target_os = "macos") {
            "v2:unix-uuid:"
        } else {
            "v1:"
        };
        assert!(encoded.starts_with(expected_prefix), "{encoded}");
        assert_eq!(encoded, persistent_identity(&identity, Ok(first)).unwrap());
        assert_ne!(encoded, persistent_identity(&identity, Ok(later)).unwrap());
    }

    #[test]
    fn persistent_grant_identity_matches_held_write_handle_or_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&source).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        let write = root.write_dir().unwrap();
        match root.persistent_identity() {
            Ok(id) => {
                assert_eq!(write.persistent_identity().unwrap(), id);
                assert_eq!(root.clone().persistent_identity().unwrap(), id);
            }
            Err(_) => assert!(write.persistent_identity().is_err()),
        }
    }

    /// The reboot-persistent macOS identity: the volume UUID is the only
    /// volume component, so no `st_dev` value can enter the stored
    /// spelling — identical uuid/ino/birth always spells one identity,
    /// and a dev-based `v1:` binding from before a reboot can never match.
    #[cfg(target_os = "macos")]
    #[test]
    fn persistent_identity_is_pinned_to_the_volume_uuid_not_the_device() {
        let birth = || -> std::io::Result<std::time::SystemTime> {
            Ok(std::time::UNIX_EPOCH + std::time::Duration::new(25, 123))
        };
        let volume = [0xab; 16];
        let encoded = persistent_identity(&PhysicalIdentity(volume, 42), birth()).unwrap();
        assert_eq!(
            encoded,
            format!(
                "v2:unix-uuid:{}:000000000000002a:0000000000000019:0000007b",
                "ab".repeat(16)
            )
        );
        // Simulated dev change: `st_dev` is not an input at all, so the
        // identity stays stable where the old dev-based spelling did not.
        assert_eq!(
            encoded,
            persistent_identity(&PhysicalIdentity(volume, 42), birth()).unwrap()
        );
        // Same ino and birth on a different volume is a different identity.
        assert_ne!(
            encoded,
            persistent_identity(&PhysicalIdentity([0xcd; 16], 42), birth()).unwrap()
        );
        // The exact spelling the pre-reboot registry stored for this
        // directory (real dev, ino and birth) can never match either.
        assert_ne!(
            encoded,
            "v1:unix:0000000001000011:000000000000002a:0000000000000019:0000007b"
        );
    }

    /// macOS volume-UUID extraction: one UUID per volume, read from any
    /// handle on it, and embedded verbatim in the file's identity.
    #[cfg(target_os = "macos")]
    #[test]
    fn volume_uuid_reads_the_files_volume_and_matches_identity() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let first = std::fs::File::create(temp.path().join("first")).unwrap();
        let second = std::fs::File::create(temp.path().join("second")).unwrap();
        let uuid = platform::volume_uuid(&first).unwrap();
        // Two files on one volume report one UUID.
        assert_eq!(uuid, platform::volume_uuid(&second).unwrap());
        // Readable and real — not a zero placeholder.
        assert_ne!(uuid, [0u8; 16]);
        // The opened file's identity embeds exactly this UUID.
        let metadata = first.metadata().unwrap();
        assert_eq!(
            opened_file_identity(&first).unwrap(),
            PhysicalIdentity(uuid, metadata.ino())
        );
    }

    /// The grants decision: a stored dev-based identity from before the
    /// upgrade is never re-granted silently. Every semantic-grant check is
    /// plain string equality against `persistent_identity`, so this
    /// mismatch denies until explicit setup recomputes the grant.
    #[cfg(target_os = "macos")]
    #[test]
    fn legacy_dev_based_grant_identity_fails_closed_after_the_upgrade() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&source).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&source, &mut CaptureBudget::default()).unwrap();
        // Exactly what the pre-upgrade binary stored for THIS directory:
        // dev, inode and birth time of the held root, in the v1 format.
        let metadata = std::fs::metadata(&source).unwrap();
        let created = metadata
            .created()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let legacy = format!(
            "v1:unix:{:016x}:{:016x}:{:016x}:{:08x}",
            metadata.dev(),
            metadata.ino(),
            created.as_secs(),
            created.subsec_nanos()
        );
        let current = root.persistent_identity().unwrap();
        assert!(current.starts_with("v2:unix-uuid:"), "{current}");
        assert_ne!(current, legacy);
    }

    /// The user-state parent check treats a deny-only ACL as restrictive
    /// (a default macOS home carries `group:everyone deny delete`), while
    /// an `allow` entry for another principal keeps failing closed and
    /// names the offending entry. An `allow` entry for the owner grants
    /// nothing the owner lacks and is accepted.
    #[cfg(target_os = "macos")]
    #[test]
    fn deny_only_extended_acl_is_trusted_but_allow_entry_for_others_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let temp = tempfile::tempdir().unwrap();
        // Registered sources are canonical by construction; the held-root
        // opener refuses symlinked path components (`/var` on macOS).
        let base = temp.path().canonicalize().unwrap();
        let apply = |path: &std::path::Path, entry: &str| {
            let status = Command::new("chmod")
                .arg("+a")
                .arg(entry)
                .arg(path)
                .status()
                .unwrap();
            status.success()
        };
        let bind = |path: &std::path::Path| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
            OpenedSourceRoot::open_registered(path, &mut CaptureBudget::default())
                .unwrap()
                .write_dir()
                .unwrap()
                .verify_trusted_user_parent()
        };

        let deny = base.join("deny");
        std::fs::create_dir(&deny).unwrap();
        if !apply(&deny, "group:everyone deny delete") {
            eprintln!("skipping: chmod +a unsupported");
            return; // filesystem without extended-ACL support: nothing to prove
        }
        bind(&deny).expect("a deny-only ACL is restrictive, not untrusted user state");

        let owner = base.join("owner");
        std::fs::create_dir(&owner).unwrap();
        let who = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_string();
        if !apply(&owner, &format!("user:{who} allow read")) {
            eprintln!("skipping: chmod +a unsupported");
            return;
        }
        bind(&owner).expect("an allow entry for the owner grants nothing the owner lacks");

        let allow = base.join("allow");
        std::fs::create_dir(&allow).unwrap();
        if !apply(&allow, "group:staff allow read") {
            eprintln!("skipping: chmod +a unsupported");
            return;
        }
        let error = bind(&allow)
            .expect_err("an allow entry for another principal must keep failing closed");
        let message = error.to_string();
        assert!(message.contains("extended ACL on user state"), "{message}");
        assert!(message.contains("group:staff allow read"), "{message}");
    }

    /// `classify_acl_entry` is pure string logic, so every platform's CI
    /// exercises the fail-closed branches the macOS-only Darwin caller
    /// depends on — including the shapes that previously had no tests.
    #[test]
    fn acl_entry_classification_fails_closed_and_accepts_only_owner_allow_by_uuid() {
        let owner_hex = "5E76EF2D-D45F-41F6-9002-AB841D4400F9";
        let owner = parse_acl_uuid(owner_hex).unwrap();
        let foreign_hex = "ABCDEFAB-CDEF-ABCD-EFAB-CDEF0000000C";
        let classify = |line: &str, owner: Option<&[u8; 16]>| classify_acl_entry(line, owner);

        // The header and empty lines are not entries.
        assert_eq!(classify("", Some(&owner)), AclClass::Accept);
        assert_eq!(classify("!#acl 1", Some(&owner)), AclClass::Accept);
        // A line too short to be an entry shape fails closed, naming itself.
        assert_eq!(
            classify("user:only:three", Some(&owner)),
            AclClass::Refuse("user:only:three".into())
        );
        // The type must be exactly `deny` or `allow` — wrong case refuses.
        let wrong_case = format!("user:{owner_hex}:alice:501:Allow:read");
        assert_eq!(
            classify(&wrong_case, Some(&owner)),
            AclClass::Refuse(wrong_case)
        );
        // An unknown type tag refuses, naming the entry.
        let unknown = format!("group:{foreign_hex}:staff:20:grant:read");
        assert_eq!(classify(&unknown, Some(&owner)), AclClass::Refuse(unknown));
        // Owner-allow with an unparseable UUID and an empty name refuses,
        // rendered with the numeric id it does carry.
        assert_eq!(
            classify("user:not-a-uuid::501:allow:read", Some(&owner)),
            AclClass::Refuse("user:501 allow read".into())
        );
        // Embedded colons beyond the perms field do not break the shape:
        // deny stays accepted, owner-allow stays accepted.
        assert_eq!(
            classify(
                &format!("group:{foreign_hex}:everyone:12:deny:delete:extra"),
                Some(&owner)
            ),
            AclClass::Accept
        );
        assert_eq!(
            classify(
                &format!("user:{owner_hex}:alice:501:allow:read:write"),
                Some(&owner)
            ),
            AclClass::Accept
        );
        // Deny entries restrict: always accepted.
        assert_eq!(
            classify(
                &format!("group:{foreign_hex}:everyone:12:deny:delete"),
                Some(&owner)
            ),
            AclClass::Accept
        );
        // Allow for another principal refuses and names the entry — the
        // rendered uid is never the comparison, the UUID is.
        assert_eq!(
            classify(
                &format!("group:{foreign_hex}:staff:20:allow:read"),
                Some(&owner)
            ),
            AclClass::Refuse("group:staff allow read".into())
        );
        assert_eq!(
            classify(
                &format!("user:{foreign_hex}:bob:502:allow:read"),
                Some(&owner)
            ),
            AclClass::Refuse("user:bob allow read".into())
        );
        // Allow for the owner, matched by directory-services UUID, accepts.
        assert_eq!(
            classify(
                &format!("user:{owner_hex}:alice:501:allow:read"),
                Some(&owner)
            ),
            AclClass::Accept
        );
        // The same line when the owner's UUID cannot be resolved: refused.
        assert_eq!(
            classify(&format!("user:{owner_hex}:alice:501:allow:read"), None),
            AclClass::Refuse("user:alice allow read".into())
        );
    }
    #[test]
    fn staged_table_directory_moves_to_live_without_overwriting_backup() {
        use std::ffi::OsStr;
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let write = root.write_dir().unwrap();
        for (name, content) in [("stage", b"new".as_slice()), ("live", b"old".as_slice())] {
            let dir = write.create_dir_new(OsStr::new(name)).unwrap();
            let mut file = dir.create_file_new(OsStr::new("marker")).unwrap();
            file.write_all(content).unwrap();
            drop(file);
            drop(dir);
        }
        assert!(
            write
                .rename_dir_to(OsStr::new("stage"), &write, OsStr::new("live"), false)
                .is_err()
        );
        assert_eq!(
            std::fs::read(workspace.join("live/marker")).unwrap(),
            b"old"
        );
        write
            .rename_dir_to(OsStr::new("live"), &write, OsStr::new("backup"), false)
            .unwrap();
        write
            .rename_dir_to(OsStr::new("stage"), &write, OsStr::new("live"), false)
            .unwrap();
        assert_eq!(
            std::fs::read(workspace.join("live/marker")).unwrap(),
            b"new"
        );
        assert_eq!(
            std::fs::read(workspace.join("backup/marker")).unwrap(),
            b"old"
        );
    }
    #[test]
    fn lock_file_can_be_reopened_for_identity_without_losing_exclusivity() {
        use std::ffi::OsStr;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let dir = root.write_dir().unwrap();
        let name = OsStr::new("owner.lock");
        let locked = dir.create_lock_file_new(name).unwrap();
        fs2::FileExt::try_lock_exclusive(&locked).unwrap();
        let reopened = dir.open_lock_file(name).unwrap().unwrap();
        assert_eq!(
            opened_file_identity(&locked).unwrap(),
            opened_file_identity(&reopened).unwrap()
        );
        assert!(fs2::FileExt::try_lock_exclusive(&reopened).is_err());
        #[cfg(windows)]
        {
            assert!(dir.open_file(name, true).is_err());
            assert!(std::fs::remove_file(workspace.join(name)).is_err());
        }
        drop(locked);
        fs2::FileExt::try_lock_exclusive(&reopened).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_open_refuses_symlink_without_touching_target() {
        use std::ffi::OsStr;
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let workspace = base.join(".forgeplan");
        let foreign = base.join("foreign");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(&foreign, b"unchanged").unwrap();
        symlink(&foreign, workspace.join("owner.lock")).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        assert!(
            root.write_dir()
                .unwrap()
                .open_lock_file(OsStr::new("owner.lock"))
                .is_err()
        );
        assert_eq!(std::fs::read(foreign).unwrap(), b"unchanged");
    }
    #[test]
    fn held_directory_volume_classification_matches_durability_policy() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let result = root.write_dir().unwrap().verify_supported_volume();
        #[cfg(windows)]
        assert_eq!(
            result.is_ok(),
            super::super::durability::verify_local_ntfs(&workspace).is_ok()
        );
        #[cfg(unix)]
        assert!(result.is_ok());
    }
    #[test]
    fn private_user_state_children_are_private_and_exclusively_created() {
        use std::ffi::OsStr;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join("state");
        std::fs::create_dir(&workspace).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let parent = root.write_dir().unwrap();
        let dir = parent
            .create_private_user_dir_new(OsStr::new("private"))
            .unwrap();
        dir.verify_private_user_dir().unwrap();
        assert!(
            parent
                .create_private_user_dir_new(OsStr::new("private"))
                .is_err()
        );
        let file = dir
            .create_private_user_file_new(OsStr::new("record"))
            .unwrap();
        verify_private_user_file(&file).unwrap();
        let locked = dir
            .create_private_user_lock_file_new(OsStr::new("lock"))
            .unwrap();
        verify_private_user_file(&locked).unwrap();
        let reopened = dir.open_lock_file(OsStr::new("lock")).unwrap().unwrap();
        verify_private_user_file(&reopened).unwrap();
        assert_eq!(
            opened_file_identity(&locked).unwrap(),
            opened_file_identity(&reopened).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_user_state_rejects_group_readable_directory_and_file() {
        use std::ffi::OsStr;
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join("state");
        std::fs::create_dir(&workspace).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let dir = root
            .write_dir()
            .unwrap()
            .create_private_user_dir_new(OsStr::new("private"))
            .unwrap();
        let file = dir
            .create_private_user_file_new(OsStr::new("record"))
            .unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o640))
            .unwrap();
        assert!(verify_private_user_file(&file).is_err());
        std::fs::set_permissions(
            workspace.join("private"),
            std::fs::Permissions::from_mode(0o750),
        )
        .unwrap();
        assert!(dir.verify_private_user_dir().is_err());
    }
    #[cfg(unix)]
    #[test]
    fn owned_readable_parent_is_accepted_but_other_writable_parent_is_refused() {
        use std::ffi::OsStr;
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join("config");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::set_permissions(&workspace, std::fs::Permissions::from_mode(0o755)).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let dir = root.write_dir().unwrap();
        dir.verify_trusted_user_parent().unwrap();
        let private = dir
            .create_private_user_dir_new(OsStr::new("private"))
            .unwrap();
        private.verify_private_user_dir().unwrap();
        std::fs::set_permissions(&workspace, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(dir.verify_trusted_user_parent().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn unsupported_windows_namespace_durability_refuses_before_write() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join("state");
        std::fs::create_dir(&workspace).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let dir = root.write_dir().unwrap();
        assert_eq!(
            dir.ensure_durable_namespace().unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
        assert_eq!(
            dir.sync().unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
        assert!(!workspace.join("record").exists());
    }
    #[test]
    fn read_view_stays_bound_to_staged_directory_after_rename_attempt() {
        use std::ffi::OsStr;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join("state");
        std::fs::create_dir(&workspace).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let parent = root.write_dir().unwrap();
        let stage = parent.create_dir_new(OsStr::new("stage")).unwrap();
        std::fs::write(workspace.join("stage/item"), b"original").unwrap();
        let read = stage.as_read_dir().unwrap();
        assert_eq!(stage.identity().unwrap(), read.identity().unwrap());
        #[cfg(unix)]
        {
            std::fs::rename(workspace.join("stage"), workspace.join("moved")).unwrap();
            std::fs::create_dir(workspace.join("stage")).unwrap();
            std::fs::write(workspace.join("stage/item"), b"replacement").unwrap();
        }
        #[cfg(windows)]
        assert!(std::fs::rename(workspace.join("stage"), workspace.join("moved")).is_err());
        let file = read.open_file(OsStr::new("item")).unwrap().unwrap();
        let mut bytes = [0; 8];
        assert_eq!(file.read_at(0, &mut bytes).unwrap(), bytes.len());
        assert_eq!(&bytes, b"original");
    }

    fn held_publication_dir(temp: &tempfile::TempDir) -> (std::path::PathBuf, WriteDir) {
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        let root =
            OpenedSourceRoot::open_registered(&workspace, &mut CaptureBudget::default()).unwrap();
        let dir = root.write_dir().unwrap();
        (workspace, dir)
    }

    #[test]
    fn single_link_and_absent_publication_reads_are_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let (workspace, dir) = held_publication_dir(&temp);
        let gate = || Ok::<(), std::io::Error>(());
        assert!(
            dir.open_publication_read(std::ffi::OsStr::new("header.json"), false, &gate)
                .unwrap()
                .is_absent()
        );
        std::fs::write(workspace.join("header.json"), b"single").unwrap();
        let opened = dir
            .open_publication_read(std::ffi::OsStr::new("header.json"), false, &gate)
            .unwrap();
        assert!(matches!(&opened, OpenedPublication::Single(_)));
        let mut file = opened.into_file().unwrap();
        assert_eq!(read_gated(&mut file, &gate).unwrap(), b"single");
        assert!(
            dir.open_publication_read(std::ffi::OsStr::new("missing.json"), false, &gate)
                .unwrap()
                .is_absent()
        );
    }

    #[cfg(unix)]
    #[test]
    fn documented_header_remnant_is_recovered_read_only() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let (workspace, dir) = held_publication_dir(&temp);
        let payload = br#"{"version":1,"workspace":"/w"}"#;
        std::fs::write(workspace.join("header.json"), payload).unwrap();
        let sibling = workspace.join(format!("header-tmp-{}", "0123456789abcdef".repeat(4)));
        std::fs::hard_link(workspace.join("header.json"), &sibling).unwrap();
        // The generic single-link check keeps refusing the two-name state.
        assert!(
            dir.open_file(std::ffi::OsStr::new("header.json"), false)
                .is_err()
        );
        let gate = || Ok::<(), std::io::Error>(());
        let opened = dir
            .open_publication_read(std::ffi::OsStr::new("header.json"), false, &gate)
            .unwrap();
        assert!(matches!(&opened, OpenedPublication::Remnant(_)));
        let mut file = opened.into_file().unwrap();
        assert_eq!(read_gated(&mut file, &gate).unwrap(), payload);
        // Both input names and their bytes are untouched by the recovery.
        assert_eq!(
            std::fs::read(workspace.join("header.json")).unwrap(),
            payload
        );
        assert_eq!(std::fs::read(&sibling).unwrap(), payload);
        assert_eq!(
            std::fs::metadata(workspace.join("header.json"))
                .unwrap()
                .nlink(),
            2
        );
    }

    #[cfg(unix)]
    #[test]
    fn documented_plan_marker_and_diagnostic_remnants_are_recovered() {
        let temp = tempfile::tempdir().unwrap();
        let (workspace, dir) = held_publication_dir(&temp);
        let cases = [
            ("plan.json", format!("plan-tmp-{}", "ab".repeat(32))),
            (
                "IDENTITY_V5.json",
                format!("IDENTITY_V5.json.{}.tmp", "cd".repeat(16)),
            ),
            ("legacy-diagnostic.json", ".tmpZ9k2Lm".to_string()),
        ];
        let gate = || Ok::<(), std::io::Error>(());
        for (final_name, sibling_name) in cases {
            let payload = format!("payload for {final_name}").into_bytes();
            std::fs::write(workspace.join(final_name), &payload).unwrap();
            std::fs::hard_link(workspace.join(final_name), workspace.join(&sibling_name)).unwrap();
            let opened = dir
                .open_publication_read(std::ffi::OsStr::new(final_name), false, &gate)
                .unwrap();
            assert!(
                matches!(&opened, OpenedPublication::Remnant(_)),
                "{final_name}"
            );
            let mut file = opened.into_file().unwrap();
            assert_eq!(
                read_gated(&mut file, &gate).unwrap(),
                payload,
                "{final_name}"
            );
            assert_eq!(std::fs::read(workspace.join(final_name)).unwrap(), payload);
            assert_eq!(
                std::fs::read(workspace.join(&sibling_name)).unwrap(),
                payload
            );
            std::fs::remove_file(workspace.join(final_name)).unwrap();
            std::fs::remove_file(workspace.join(&sibling_name)).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn foreign_mismatched_and_extra_link_states_are_refused_unchanged() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let gate = || Ok::<(), std::io::Error>(());

        // The second link is a foreign name, not the documented temporary.
        let temp = tempfile::tempdir().unwrap();
        let (workspace, dir) = held_publication_dir(&temp);
        std::fs::write(workspace.join("header.json"), b"foreign").unwrap();
        std::fs::hard_link(workspace.join("header.json"), workspace.join("other-name")).unwrap();
        assert!(
            dir.open_publication_read(std::ffi::OsStr::new("header.json"), false, &gate)
                .is_err()
        );
        assert_eq!(
            std::fs::read(workspace.join("header.json")).unwrap(),
            b"foreign"
        );
        assert_eq!(
            std::fs::read(workspace.join("other-name")).unwrap(),
            b"foreign"
        );

        // An extra third link is refused and nothing is unlinked.
        let temp = tempfile::tempdir().unwrap();
        let (workspace, dir) = held_publication_dir(&temp);
        std::fs::write(workspace.join("plan.json"), b"extra").unwrap();
        let documented = workspace.join(format!("plan-tmp-{}", "ef".repeat(32)));
        std::fs::hard_link(workspace.join("plan.json"), &documented).unwrap();
        std::fs::hard_link(workspace.join("plan.json"), workspace.join("third-name")).unwrap();
        assert_eq!(
            std::fs::metadata(workspace.join("plan.json"))
                .unwrap()
                .nlink(),
            3
        );
        assert!(
            dir.open_publication_read(std::ffi::OsStr::new("plan.json"), false, &gate)
                .is_err()
        );
        assert_eq!(
            std::fs::read(workspace.join("plan.json")).unwrap(),
            b"extra"
        );
        assert_eq!(std::fs::read(&documented).unwrap(), b"extra");
        assert_eq!(
            std::fs::metadata(workspace.join("plan.json"))
                .unwrap()
                .nlink(),
            3
        );

        // A documented-shaped sibling with a different inode is a mismatch.
        let temp = tempfile::tempdir().unwrap();
        let (workspace, dir) = held_publication_dir(&temp);
        std::fs::write(workspace.join("IDENTITY_V5.json"), b"marker").unwrap();
        std::fs::hard_link(
            workspace.join("IDENTITY_V5.json"),
            workspace.join("elsewhere"),
        )
        .unwrap();
        let impostor = workspace.join(format!("IDENTITY_V5.json.{}.tmp", "00".repeat(16)));
        std::fs::write(&impostor, b"different").unwrap();
        assert!(
            dir.open_publication_read(std::ffi::OsStr::new("IDENTITY_V5.json"), false, &gate)
                .is_err()
        );
        assert_eq!(
            std::fs::read(workspace.join("IDENTITY_V5.json")).unwrap(),
            b"marker"
        );
        assert_eq!(std::fs::read(&impostor).unwrap(), b"different");

        // A non-file under the published name keeps the generic refusal.
        let temp = tempfile::tempdir().unwrap();
        let (workspace, dir) = held_publication_dir(&temp);
        std::fs::create_dir(workspace.join("plan.json")).unwrap();
        assert!(
            dir.open_publication_read(std::ffi::OsStr::new("plan.json"), false, &gate)
                .is_err()
        );
        assert!(workspace.join("plan.json").is_dir());

        // A symlink under the published name is refused without touching it.
        let temp = tempfile::tempdir().unwrap();
        let (workspace, dir) = held_publication_dir(&temp);
        std::fs::write(workspace.join("target"), b"target").unwrap();
        symlink(workspace.join("target"), workspace.join("header.json")).unwrap();
        assert!(
            dir.open_publication_read(std::ffi::OsStr::new("header.json"), false, &gate)
                .is_err()
        );
        assert_eq!(std::fs::read(workspace.join("target")).unwrap(), b"target");

        // An undocumented name is never admitted even with two links.
        let temp = tempfile::tempdir().unwrap();
        let (workspace, dir) = held_publication_dir(&temp);
        std::fs::write(workspace.join("manifest.json"), b"undocumented").unwrap();
        std::fs::hard_link(
            workspace.join("manifest.json"),
            workspace.join(format!("manifest-tmp-{}", "12".repeat(32))),
        )
        .unwrap();
        assert!(
            dir.open_publication_read(std::ffi::OsStr::new("manifest.json"), false, &gate)
                .is_err()
        );
        assert_eq!(
            std::fs::read(workspace.join("manifest.json")).unwrap(),
            b"undocumented"
        );
    }

    #[cfg(unix)]
    #[test]
    fn publication_proof_stops_at_the_deadline_gate() {
        let temp = tempfile::tempdir().unwrap();
        let (workspace, dir) = held_publication_dir(&temp);
        std::fs::write(workspace.join("header.json"), b"gated").unwrap();
        std::fs::hard_link(
            workspace.join("header.json"),
            workspace.join(format!("header-tmp-{}", "0".repeat(64))),
        )
        .unwrap();
        let gate = || Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "expired"));
        let error = dir
            .open_publication_read(std::ffi::OsStr::new("header.json"), false, &gate)
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(
            std::fs::read(workspace.join("header.json")).unwrap(),
            b"gated"
        );
        assert!(
            workspace
                .join(format!("header-tmp-{}", "0".repeat(64)))
                .exists()
        );
    }

    #[cfg(unix)]
    #[test]
    fn marker_remnant_replacement_preserves_old_link_evidence() {
        use std::io::Write;
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let (workspace, dir) = held_publication_dir(&temp);
        let preimage = br#"{"version":5,"completed":true}"#;
        let final_name = std::ffi::OsStr::new("IDENTITY_V5.json");
        std::fs::write(workspace.join("IDENTITY_V5.json"), preimage).unwrap();
        let sibling = workspace.join(format!("IDENTITY_V5.json.{}.tmp", "ab".repeat(16)));
        std::fs::hard_link(workspace.join("IDENTITY_V5.json"), &sibling).unwrap();
        let gate = || Ok::<(), std::io::Error>(());
        let mut from = dir
            .create_file_new(std::ffi::OsStr::new(".identity-v5-test.tmp"))
            .unwrap();
        let replacement = br#"{"version":5,"completed":true,"next":1}"#;
        from.write_all(replacement).unwrap();
        from.sync_all().unwrap();
        drop(from);
        // The generic rename still refuses the multi-link destination.
        assert!(
            dir.rename_to(
                std::ffi::OsStr::new(".identity-v5-test.tmp"),
                &dir,
                final_name,
                true,
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read(workspace.join("IDENTITY_V5.json")).unwrap(),
            preimage
        );
        // A preimage that is not the exact current bytes is refused first.
        assert!(
            dir.rename_marker_over_documented_remnant(
                std::ffi::OsStr::new(".identity-v5-test.tmp"),
                final_name,
                b"other",
                &gate,
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read(workspace.join("IDENTITY_V5.json")).unwrap(),
            preimage
        );
        assert!(workspace.join(".identity-v5-test.tmp").exists());
        // The proven pair may be replaced; the old inode survives under the
        // documented temporary name as link evidence.
        dir.rename_marker_over_documented_remnant(
            std::ffi::OsStr::new(".identity-v5-test.tmp"),
            final_name,
            preimage,
            &gate,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(workspace.join("IDENTITY_V5.json")).unwrap(),
            replacement
        );
        assert_eq!(std::fs::read(&sibling).unwrap(), preimage);
        assert_eq!(
            std::fs::metadata(workspace.join("IDENTITY_V5.json"))
                .unwrap()
                .nlink(),
            1
        );
        assert_eq!(std::fs::metadata(&sibling).unwrap().nlink(), 1);
        // Only the documented marker shape may take this path.
        assert!(
            dir.rename_marker_over_documented_remnant(
                std::ffi::OsStr::new(".identity-v5-other.tmp"),
                std::ffi::OsStr::new("header.json"),
                preimage,
                &gate,
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn marker_remnant_fence_rechecks_both_names_links_and_deadline_after_read() {
        use std::cell::Cell;
        use std::ffi::OsStr;
        use std::fs;
        use std::io::ErrorKind;
        use std::os::unix::fs::MetadataExt;
        use std::time::Instant;

        for change in ["final", "sibling", "third-link", "expired"] {
            let temp = tempfile::tempdir().unwrap();
            let (workspace, dir) = held_publication_dir(&temp);
            let final_name = OsStr::new("IDENTITY_V5.json");
            let from = OsStr::new(".identity-v5-test.tmp");
            let marker = workspace.join(final_name);
            let sibling = workspace.join(format!("IDENTITY_V5.json.{}.tmp", "ab".repeat(16)));
            let preimage = b"old marker";
            fs::write(&marker, preimage).unwrap();
            fs::hard_link(&marker, &sibling).unwrap();
            fs::write(workspace.join(from), b"new marker").unwrap();
            let old_inode = fs::metadata(&marker).unwrap().ino();

            // The deliberate mismatch counts the gates through the read
            // without entering the namespace fence.
            let calls = Cell::new(0);
            let count = || {
                calls.set(calls.get() + 1);
                Ok(())
            };
            assert_eq!(
                dir.rename_marker_over_documented_remnant(from, final_name, b"mismatch", &count)
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidData
            );
            let checked_read = calls.replace(0);
            let moved = workspace.join("moved-original");
            let gate = || {
                count()?;
                if calls.get() == checked_read + 1 {
                    match change {
                        "final" | "sibling" => {
                            let path = if change == "final" { &marker } else { &sibling };
                            fs::rename(path, &moved)?;
                            fs::write(path, preimage)?;
                        }
                        "third-link" => fs::hard_link(&marker, &moved)?,
                        _ => {}
                    }
                }
                if change == "expired" && calls.get() == checked_read + 2 {
                    return deadline_gate(Instant::now())();
                }
                Ok(())
            };
            let error = dir
                .rename_marker_over_documented_remnant(from, final_name, preimage, &gate)
                .unwrap_err();
            assert_eq!(
                error.kind(),
                if change == "expired" {
                    ErrorKind::TimedOut
                } else {
                    ErrorKind::InvalidData
                },
                "{change}"
            );
            assert_eq!(fs::read(&marker).unwrap(), preimage);
            assert_eq!(fs::read(&sibling).unwrap(), preimage);
            assert_eq!(fs::read(workspace.join(from)).unwrap(), b"new marker");
            if change != "expired" {
                assert_eq!(fs::metadata(&moved).unwrap().ino(), old_inode);
            }
        }
    }
}
