//! Stable source capture — SPEC-008 "Формальный критерий stable capture".
//!
//! Capture is the only thing in this tree that touches the canonical
//! markdown. It reads, and it reads **twice**.
//!
//! # The criterion
//!
//! 1. Pass one enumerates every artifact path, reads **full bytes**, reads
//!    the config, computes content digests, and builds one immutable set of
//!    [`ParsedArtifact`] plus outgoing sets.
//! 2. Pass two re-enumerates and re-reads bytes and config. The path sets and
//!    **all** digests must match.
//! 3. mtime, size and HEAD are hints. They never participate in identity — a
//!    same-size, same-mtime edit is detected because the bytes differ.
//! 4. Any observable difference discards the attempt. At most
//!    [`CaptureLimits::max_attempts`] attempts inside
//!    [`CaptureLimits::budget`]; then `source_busy`. No old row is deleted on
//!    a busy source.
//! 5. Everything downstream — lexical, graph, pure score, vector eligibility
//!    — is computed from the **first confirmed immutable set**. Nothing
//!    re-reads the files afterwards.
//! 6. Unreadable or invalid source is a per-source diagnostic and incomplete
//!    coverage. It is never a confirmed delete and never a complete-negative.
//! 7. Duplicate canonical identity is `identity_collision`; conflicting rows
//!    are excluded and no automatic winner is chosen.
//!
//! # What this is not
//!
//! It is **not** a promise of an atomic snapshot of an arbitrary mutating
//! directory. External git and editors do not take `WorkspaceLock`, so two
//! agreeing passes do not prove every file existed simultaneously. What they
//! prove — and what `evaluated_at` means — is "these complete bytes matched
//! the control pass". A change after the final check belongs to the next
//! barrier.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use crate::artifact::frontmatter::{self, Frontmatter};
use crate::artifact::types::ArtifactKind;
use crate::embed::tokenizer::{LayoutResolution, MetadataTokenizer, SectionLayout};
use crate::workspace::ARTIFACT_DIRS;

use super::durability::platform_barrier;
use super::jobs::{
    DEFAULT_BODY_PREFIX_CHARS, SemanticState, embedding_input_digest, embedding_input_text,
    section_input_digest, section_input_text, section_key,
};
#[cfg(test)]
use super::manifest::Tombstone;
use super::manifest::{GenerationManifest, TableVersions};
use super::owner::{IndexIdentity, IndexLocation};
use super::{
    ConstellationError, DiagnosticCode, DigestBuilder, SNAPSHOT_DOMAIN, SOURCE_SET_DOMAIN,
    SourceDiagnostic, checked_increment, rfc3339_now, sha256_hex,
};

// Interpreting nested legacy metadata changes edges even when source bytes
// and canonical keys do not change. Bind that interpretation to the capture.
const METADATA_PARSER_REVISION: &str = "legacy-projection-frontmatter-v1";

/// Default attempt count before a moving source is reported as `source_busy`.
pub const DEFAULT_CAPTURE_ATTEMPTS: u32 = 2;

/// Default total barrier budget in milliseconds.
pub const DEFAULT_CAPTURE_BUDGET_MS: u64 = 5000;

const MAX_ARTIFACT_BYTES: u64 = 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const MAX_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SOURCE_CANDIDATES: usize = 2048;
const MAX_CAPTURE_READ_BYTES: u64 = 128 * 1024 * 1024;
const MAX_OPERATION_BYTES: u64 = 32 * 1024 * 1024;
const MAX_OPERATION_CANDIDATES: usize = 4096;

/// Which source-set protocol a rooted pass enumerates.
///
/// The two protocols share every byte, config, aggregate and candidate
/// cap, both passes, the deadline and the no-follow rule. Legacy recovery
/// includes subdirectories and retains the confirmed bytes for the v5 parser.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SourceSetScan {
    /// Ordinary Constellation canonical capture: the immediate children of
    /// each kind directory.
    Canonical,
    /// The 0.39.0 identity source-set protocol that legacy recovery has to
    /// reproduce byte for byte, nested Markdown included.
    LegacyIdentity,
}

#[derive(Debug)]
struct RetainedPool {
    used: AtomicU64,
    limit: u64,
}

static RETAINED_PAYLOAD_POOL: RetainedPool = RetainedPool {
    used: AtomicU64::new(0),
    limit: MAX_CAPTURE_READ_BYTES,
};

#[derive(Debug)]
struct RetainedReservation {
    pool: &'static RetainedPool,
    bytes: u64,
}

impl Default for RetainedReservation {
    fn default() -> Self {
        Self {
            pool: &RETAINED_PAYLOAD_POOL,
            bytes: 0,
        }
    }
}

impl RetainedReservation {
    fn reserve(&mut self, bytes: u64) -> Result<(), ConstellationError> {
        self.pool
            .used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current
                    .checked_add(bytes)
                    .filter(|sum| *sum <= self.pool.limit)
            })
            .map_err(|_| ConstellationError::SourceUnavailable {
                detail: "retained payload byte limit exceeded".to_string(),
            })?;
        self.bytes += bytes;
        Ok(())
    }

    fn release(&mut self, bytes: u64) {
        self.bytes -= bytes;
        self.pool.used.fetch_sub(bytes, Ordering::AcqRel);
    }
}

impl Drop for RetainedReservation {
    fn drop(&mut self) {
        self.pool.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

fn extend_retained(
    bytes: &mut Vec<u8>,
    reservation: &mut RetainedReservation,
    chunk: &[u8],
    limit: u64,
) -> Result<(), ConstellationError> {
    let required = bytes.len() + chunk.len();
    if required > bytes.capacity() {
        let old_capacity = bytes.capacity();
        let capacity = required
            .max(old_capacity.saturating_mul(2))
            .min(limit as usize);
        reservation.reserve(capacity as u64)?;
        let mut replacement = Vec::with_capacity(capacity);
        replacement.extend_from_slice(bytes);
        *bytes = replacement;
        reservation.release(old_capacity as u64);
    }
    bytes.extend_from_slice(chunk);
    Ok(())
}

#[derive(Debug)]
enum PayloadStorage {
    Managed(Vec<u8>),
    ManagedText(String),
    External(Arc<[u8]>),
}

#[derive(Debug)]
struct PayloadBacking {
    storage: PayloadStorage,
    _reservation: RetainedReservation,
}

impl PayloadBacking {
    fn bytes(&self) -> &[u8] {
        match &self.storage {
            PayloadStorage::Managed(bytes) => bytes,
            PayloadStorage::ManagedText(text) => text.as_bytes(),
            PayloadStorage::External(bytes) => bytes,
        }
    }
}

/// Captured bytes with their ownership and retained-byte reservation.
#[derive(Debug, Clone)]
pub struct CapturedBytes(Arc<PayloadBacking>);

impl CapturedBytes {
    /// Copy independent bytes into the shared retained-payload pool.
    pub fn try_copy_from(bytes: &[u8]) -> Result<Self, ConstellationError> {
        let mut reservation = RetainedReservation::default();
        reservation.reserve(bytes.len() as u64)?;
        Ok(Self(Arc::new(PayloadBacking {
            storage: PayloadStorage::Managed(bytes.to_vec()),
            _reservation: reservation,
        })))
    }
}

#[cfg(test)]
#[test]
fn fixture_bytes_preserve_contents() {
    let bytes = CapturedBytes::try_copy_from(b"abc").unwrap();
    assert_eq!(bytes.as_ref(), b"abc");
    assert_eq!(bytes, CapturedBytes::try_copy_from(b"abc").unwrap());
    assert_ne!(bytes, CapturedBytes::try_copy_from(b"abd").unwrap());
}

impl AsRef<[u8]> for CapturedBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.bytes()
    }
}

impl std::ops::Deref for CapturedBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.as_ref()
    }
}

impl PartialEq for CapturedBytes {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}

impl Eq for CapturedBytes {}

/// A UTF-8 range sharing the bytes and reservation of its captured artifact.
#[derive(Debug, Clone)]
pub struct CapturedText {
    backing: CapturedBytes,
    range: std::ops::Range<usize>,
}

impl CapturedText {
    /// Copy independent UTF-8 text into the shared retained-payload pool.
    pub fn try_copy_from(text: &str) -> Result<Self, ConstellationError> {
        let mut reservation = RetainedReservation::default();
        reservation.reserve(text.len() as u64)?;
        Ok(Self {
            backing: CapturedBytes(Arc::new(PayloadBacking {
                storage: PayloadStorage::ManagedText(text.to_owned()),
                _reservation: reservation,
            })),
            range: 0..text.len(),
        })
    }
}

#[cfg(test)]
#[test]
fn fixture_text_preserves_unicode() {
    assert_eq!(
        CapturedText::try_copy_from("тест").unwrap().as_ref(),
        "тест"
    );
}

impl AsRef<str> for CapturedText {
    fn as_ref(&self) -> &str {
        match &self.backing.0.storage {
            PayloadStorage::ManagedText(text) => &text[self.range.clone()],
            _ => std::str::from_utf8(&self.backing[self.range.clone()])
                .expect("captured text range is valid UTF-8"),
        }
    }
}

impl std::ops::Deref for CapturedText {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_ref()
    }
}

impl PartialEq for CapturedText {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}

impl Eq for CapturedText {}

#[cfg(test)]
#[test]
fn captured_text_clones_share_their_backing() {
    let bytes = CapturedBytes(Arc::new(PayloadBacking {
        storage: PayloadStorage::External(Arc::from(&b"hello"[..])),
        _reservation: RetainedReservation::default(),
    }));
    let text = CapturedText {
        backing: bytes,
        range: 1..4,
    };
    let clone = text.clone();
    drop(text);
    assert_eq!(clone.as_ref(), "ell");
}

/// Shared accounting for one operation, including all sources and retries.
#[derive(Debug)]
pub struct CaptureBudget {
    started: Instant,
    /// The true operation deadline. `Some` when the operation was bounded by
    /// an existing deadline (`until`), which this stores verbatim so later
    /// stages never see a silent five-second cap. `None` derives
    /// `started + duration`, keeping `duration` the single source of the
    /// ordinary and fixture operation windows.
    deadline: Option<Instant>,
    read_bytes: u64,
    logical_bytes: u64,
    candidates: usize,
    source_byte_limit: u64,
    source_candidate_limit: usize,
    operation_byte_limit: u64,
    operation_candidate_limit: usize,
    read_byte_limit: u64,
    duration: Duration,
    derived_deadline: Option<Instant>,
    derived_allowance: Option<Duration>,
    expected_raw_source_set_digest: Option<String>,
    // Enabled only by callers that must bind live results to their opening selection.
    #[allow(
        clippy::box_collection,
        reason = "Box keeps the inline HashMap header out of CaptureBudget; witness reads alone allocate it"
    )]
    source_witnesses: Option<Box<std::collections::HashMap<usize, SourceWitnessEntry>>>,
    // Parse hint within this operation only; each pass reselects and hashes the live metadata.
    prepared_tokenizer: Option<Arc<MetadataTokenizer>>,
}

#[derive(Debug)]
enum SourceWitnessEntry {
    Attempted,
    Captured(String),
    Duplicate,
}

/// The witness status for one binding during a single opted-in operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceWitnessState<'a> {
    Unvisited,
    AttemptedNoWitness,
    Captured(&'a str),
    Duplicate,
}

impl Default for CaptureBudget {
    fn default() -> Self {
        let started = Instant::now();
        Self {
            started,
            deadline: None,
            read_bytes: 0,
            logical_bytes: 0,
            candidates: 0,
            source_byte_limit: MAX_SOURCE_BYTES,
            source_candidate_limit: MAX_SOURCE_CANDIDATES,
            operation_byte_limit: MAX_OPERATION_BYTES,
            operation_candidate_limit: MAX_OPERATION_CANDIDATES,
            read_byte_limit: MAX_CAPTURE_READ_BYTES,
            duration: Duration::from_millis(DEFAULT_CAPTURE_BUDGET_MS),
            derived_deadline: None,
            derived_allowance: None,
            expected_raw_source_set_digest: None,
            source_witnesses: None,
            prepared_tokenizer: None,
        }
    }
}

/// Per-source accounting for bounded reads from a pinned Git revision.
pub struct SnapshotSourceBudget<'a> {
    operation: &'a mut CaptureBudget,
    bytes: u64,
    candidates: usize,
    failed: bool,
}

impl CaptureBudget {
    /// Bound the normal capture policy by an existing operation deadline.
    pub fn until(deadline: Instant) -> Self {
        let mut budget = Self::default();
        budget.duration = budget
            .duration
            .min(deadline.saturating_duration_since(budget.started));
        // The passed deadline IS the operation deadline. `duration` keeps the
        // ordinary per-capture policy, but must not hide a farther deadline
        // from later stages — that silent five-second cap is the bug.
        budget.deadline = Some(deadline);
        budget
    }

    pub(crate) fn for_source_admission_until(
        deadline: Instant,
        expected_raw_source_set_digest: Option<&str>,
    ) -> Self {
        let mut budget = Self::until(deadline);
        if let Some(expected) = expected_raw_source_set_digest {
            budget.set_expected_raw_source_set_digest(expected);
        }
        budget
    }

    pub(crate) fn expected_raw_source_set_digest(&self) -> Option<&str> {
        self.expected_raw_source_set_digest.as_deref()
    }

    /// Opt-in operation budget for live federated reads: one aggregate
    /// deadline, started at construction, covering root binding and every
    /// selected source. The total is the ordinary per-source window scaled
    /// by the source count, floored at one window and capped so a huge
    /// selection cannot claim an unbounded clock. Quotas stay at their
    /// defaults; each source's own window is enforced when that source is
    /// selected, so a single source still gets at most one ordinary window
    /// across capture and verified basis selection.
    pub fn for_live_federation(source_count: usize) -> Self {
        let mut budget = Self::default();
        let per_source = Duration::from_millis(DEFAULT_CAPTURE_BUDGET_MS);
        let scaled = per_source.saturating_mul(u32::try_from(source_count).unwrap_or(u32::MAX));
        budget.duration = scaled.clamp(per_source, Duration::from_secs(25));
        budget
    }
    /// Retain exact source digests for a caller that verifies results from this operation.
    pub fn enable_source_witnesses(&mut self) {
        self.source_witnesses
            .get_or_insert_with(|| Box::new(std::collections::HashMap::new()));
    }
    pub fn source_witnesses_enabled(&self) -> bool {
        self.source_witnesses.is_some()
    }

    /// The digest captured by this operation for a normalized bound source.
    pub fn source_witness_state(&self, binding_id: usize) -> SourceWitnessState<'_> {
        match self
            .source_witnesses
            .as_ref()
            .and_then(|witnesses| witnesses.get(&binding_id))
        {
            None => SourceWitnessState::Unvisited,
            Some(SourceWitnessEntry::Attempted) => SourceWitnessState::AttemptedNoWitness,
            Some(SourceWitnessEntry::Captured(digest)) => {
                SourceWitnessState::Captured(digest.as_str())
            }
            Some(SourceWitnessEntry::Duplicate) => SourceWitnessState::Duplicate,
        }
    }

    pub(crate) fn begin_source_witness(&mut self, binding_id: usize) {
        if let Some(witnesses) = &mut self.source_witnesses {
            match witnesses.entry(binding_id) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(SourceWitnessEntry::Attempted);
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry.insert(SourceWitnessEntry::Duplicate);
                }
            }
        }
    }

    pub(crate) fn record_source_witness(&mut self, binding_id: usize, digest: &str) {
        if let Some(witnesses) = &mut self.source_witnesses {
            let entry = if matches!(
                witnesses.get(&binding_id),
                Some(SourceWitnessEntry::Attempted)
            ) {
                SourceWitnessEntry::Captured(digest.to_owned())
            } else {
                SourceWitnessEntry::Duplicate
            };
            witnesses.insert(binding_id, entry);
        }
    }

    /// Resume capture accounting after waiting for work that uses its own
    /// budgets (for example, a semantic settler). Keep all accumulated I/O
    /// charges and the remaining capture time, bounded by the outer deadline.
    pub fn resume_after_non_capture(&mut self, paused_at: Instant, deadline: Instant) {
        let now = Instant::now();
        let active = paused_at.min(now).saturating_duration_since(self.started);
        self.duration = self
            .duration
            .saturating_sub(active)
            .min(deadline.saturating_duration_since(now));
        self.started = now;
        // After a wait the next capture is a fresh stage: it gets its own
        // window bounded by the outer deadline the caller passed, not a
        // remainder of wall-clock time earlier stages already consumed —
        // the same rule the census window follows. Quotas stay charged and
        // `duration` keeps its remaining-capture-time bookkeeping; only the
        // operation deadline is re-bound, and never past `deadline`.
        self.deadline = Some(deadline);
    }

    /// Shared absolute operation deadline: the deadline the operation was
    /// bounded by when one was supplied (`until`), otherwise `started +
    /// duration`. An unrepresentable derived value fails closed by
    /// collapsing to `started`, which is already in the past.
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline.unwrap_or_else(|| {
            self.started
                .checked_add(self.duration)
                .unwrap_or(self.started)
        })
    }

    pub(crate) fn set_derived_deadline(&mut self, deadline: Instant) {
        self.derived_deadline = Some(
            self.derived_deadline
                .map_or(deadline, |current| current.min(deadline)),
        );
    }

    pub(crate) fn set_derived_allowance(&mut self, allowance: Duration) {
        self.derived_allowance = Some(
            self.derived_allowance
                .map_or(allowance, |current| current.min(allowance)),
        );
    }

    pub(crate) fn set_expected_raw_source_set_digest(&mut self, digest: &str) {
        self.expected_raw_source_set_digest = Some(digest.to_owned());
    }
    #[cfg(test)]
    pub(crate) fn set_operation_candidate_limit_for_test(&mut self, limit: usize) {
        self.operation_candidate_limit = limit;
    }

    fn derived_deadline(&self, source_deadline: Instant) -> Instant {
        self.derived_deadline
            .map_or(source_deadline, |deadline| deadline.min(self.deadline()))
    }

    /// Start accounting for one pinned source.
    pub fn snapshot_source(&mut self) -> SnapshotSourceBudget<'_> {
        SnapshotSourceBudget {
            operation: self,
            bytes: 0,
            candidates: 0,
            failed: false,
        }
    }
}

impl SnapshotSourceBudget<'_> {
    /// Check before spawning or opening a pinned-source reader.
    ///
    /// This does not reserve quota. The subsequent read checks it again.
    pub fn check_read_admission(&self) -> Result<(), ConstellationError> {
        if self.failed {
            return Err(ConstellationError::SourceUnavailable {
                detail: "snapshot source is incomplete".to_string(),
            });
        }
        if Instant::now() >= self.operation.deadline() {
            return Err(source_deadline(
                "federated_snapshot",
                self.operation.started,
            ));
        }
        if self.operation.read_bytes > self.operation.read_byte_limit {
            return Err(ConstellationError::SourceUnavailable {
                detail: "cumulative read byte limit exceeded".to_string(),
            });
        }
        Ok(())
    }

    /// Absolute deadline of the shared operation, for child-process watchdogs.
    pub(crate) fn deadline(&self) -> Result<Instant, ConstellationError> {
        match self.operation.deadline {
            Some(deadline) => Ok(deadline),
            None => self
                .operation
                .started
                .checked_add(self.operation.duration)
                .ok_or_else(|| ConstellationError::SourceUnavailable {
                    detail: "capture deadline is not representable".to_string(),
                }),
        }
    }

    /// Maximum next auxiliary read, including one byte to detect overflow.
    pub(crate) fn auxiliary_read_allowance(&self, max: usize) -> Result<usize, ConstellationError> {
        self.check_read_admission()?;
        let remaining = self
            .operation
            .read_byte_limit
            .saturating_sub(self.operation.read_bytes);
        Ok(max.min(usize::try_from(remaining.saturating_add(1)).unwrap_or(usize::MAX)))
    }

    /// Charge bytes already read from Git metadata or diagnostics, even if late.
    pub(crate) fn charge_auxiliary_io(&mut self, n: usize) -> Result<(), ConstellationError> {
        let count = u64::try_from(n).unwrap_or(u64::MAX);
        self.operation.read_bytes = self.operation.read_bytes.saturating_add(count);
        let result = self.check_read_admission();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    /// Read a Git blob from its stream without buffering more than its limit plus one byte.
    pub fn read_blob<R: std::io::Read>(
        &mut self,
        reader: R,
        is_config: bool,
    ) -> Result<CapturedBytes, ConstellationError> {
        let admission = self.check_read_admission();
        self.failed = true;
        admission?;
        if !is_config {
            self.candidates = self.candidates.saturating_add(1);
            self.operation.candidates = self.operation.candidates.saturating_add(1);
            if self.candidates > self.operation.source_candidate_limit
                || self.operation.candidates > self.operation.operation_candidate_limit
            {
                return Err(ConstellationError::SourceUnavailable {
                    detail: "snapshot candidate limit exceeded".to_string(),
                });
            }
        }
        let file_limit = if is_config {
            MAX_CONFIG_BYTES
        } else {
            MAX_ARTIFACT_BYTES
        };
        let limit = file_limit
            .min(self.operation.source_byte_limit.saturating_sub(self.bytes))
            .min(
                self.operation
                    .operation_byte_limit
                    .saturating_sub(self.operation.logical_bytes),
            )
            .min(
                self.operation
                    .read_byte_limit
                    .saturating_sub(self.operation.read_bytes),
            );
        let mut reader = reader.take(limit + 1);
        let mut reservation = RetainedReservation::default();
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut length = 0u64;
        loop {
            if Instant::now() >= self.operation.deadline() {
                return Err(source_deadline(
                    "federated_snapshot",
                    self.operation.started,
                ));
            }
            let count = std::io::Read::read(&mut reader, &mut chunk).map_err(|error| {
                ConstellationError::Io {
                    detail: format!("cannot read snapshot blob: {error}"),
                }
            })?;
            if count == 0 {
                break;
            }
            length = length.saturating_add(count as u64);
            self.bytes = self.bytes.saturating_add(count as u64);
            self.operation.read_bytes = self.operation.read_bytes.saturating_add(count as u64);
            self.operation.logical_bytes =
                self.operation.logical_bytes.saturating_add(count as u64);
            if length > limit {
                break;
            }
            extend_retained(&mut bytes, &mut reservation, &chunk[..count], limit)?;
        }
        if Instant::now() >= self.operation.deadline() {
            return Err(source_deadline(
                "federated_snapshot",
                self.operation.started,
            ));
        }
        if length > limit {
            return Err(ConstellationError::SourceUnavailable {
                detail: format!(
                    "snapshot {} byte limit exceeded",
                    if is_config {
                        "config"
                    } else {
                        "artifact or operation"
                    }
                ),
            });
        }
        self.failed = false;
        Ok(CapturedBytes(Arc::new(PayloadBacking {
            storage: PayloadStorage::Managed(bytes),
            _reservation: reservation,
        })))
    }

    /// Complete one pinned source without refunding work retained from earlier failures.
    pub fn finish(self) -> Result<(), ConstellationError> {
        if self.failed {
            return Err(ConstellationError::SourceUnavailable {
                detail: "snapshot source is incomplete".to_string(),
            });
        }
        if Instant::now() >= self.operation.deadline() {
            return Err(source_deadline(
                "federated_snapshot",
                self.operation.started,
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn snapshot_source_reads_bounded_stream_and_accounts_it() {
    let mut operation = CaptureBudget::default();
    let mut source = operation.snapshot_source();
    assert_eq!(source.read_blob(&b"ok"[..], false).unwrap().as_ref(), b"ok");
    source.finish().unwrap();
    assert_eq!(operation.candidates, 1);
    assert_eq!(operation.read_bytes, 2);
    assert_eq!(operation.logical_bytes, 2);
    let mut retry = operation.snapshot_source();
    assert_eq!(retry.read_blob(&b"ok"[..], false).unwrap().as_ref(), b"ok");
    retry.finish().unwrap();
    assert_eq!(operation.candidates, 2);
    assert_eq!(operation.logical_bytes, 4);
    assert_eq!(operation.read_bytes, 4);
}

#[cfg(test)]
#[test]
fn partial_snapshot_sources_share_the_operation_byte_cap() {
    let mut operation = CaptureBudget {
        source_byte_limit: 16,
        source_candidate_limit: 10,
        operation_byte_limit: 10,
        operation_candidate_limit: 10,
        read_byte_limit: 64,
        ..CaptureBudget::default()
    };
    for bytes in [b"abc".as_slice(), b"defg".as_slice()] {
        let mut source = operation.snapshot_source();
        assert_eq!(source.read_blob(bytes, false).unwrap().as_ref(), bytes);
    }

    let mut final_partial = operation.snapshot_source();
    let error = final_partial.read_blob(&b"hijk"[..], false).unwrap_err();
    assert!(format!("{error}").contains("byte limit"));
    assert_eq!(operation.candidates, 3);
    assert_eq!(operation.logical_bytes, 11);
    assert_eq!(operation.read_bytes, 11);
}

#[cfg(test)]
#[test]
fn partial_snapshot_sources_share_the_operation_candidate_cap() {
    let mut operation = CaptureBudget {
        source_byte_limit: 64,
        source_candidate_limit: 8,
        operation_byte_limit: 64,
        operation_candidate_limit: 2,
        read_byte_limit: 128,
        ..CaptureBudget::default()
    };
    for bytes in [b"first".as_slice(), b"second".as_slice()] {
        let mut source = operation.snapshot_source();
        assert_eq!(source.read_blob(bytes, false).unwrap().as_ref(), bytes);
    }
    let mut final_partial = operation.snapshot_source();
    let error = final_partial.read_blob(&b"third"[..], false).unwrap_err();
    assert!(format!("{error}").contains("candidate limit"));
    assert_eq!(operation.candidates, 3);
    assert_eq!(operation.logical_bytes, 11);
    assert_eq!(operation.read_bytes, 11);
}

#[cfg(test)]
#[test]
fn auxiliary_git_reads_share_cumulative_budget_without_charging_logical_sources() {
    let mut operation = CaptureBudget {
        read_byte_limit: 6,
        ..CaptureBudget::default()
    };
    let mut source = operation.snapshot_source();
    let mut output = [0u8; 16];
    let mut git_output = &b"abc"[..];
    let allowance = source.auxiliary_read_allowance(output.len()).unwrap();
    let count = std::io::Read::read(&mut git_output, &mut output[..allowance]).unwrap();
    source.charge_auxiliary_io(count).unwrap();
    assert_eq!(&output[..count], b"abc");
    assert_eq!(source.read_blob(&b"xy"[..], false).unwrap().as_ref(), b"xy");
    assert_eq!(source.auxiliary_read_allowance(output.len()).unwrap(), 2);
    let mut stderr = &b"zzzz"[..];
    let allowance = source.auxiliary_read_allowance(output.len()).unwrap();
    let count = std::io::Read::read(&mut stderr, &mut output[..allowance]).unwrap();
    assert_eq!(count, 2);
    assert!(source.charge_auxiliary_io(count).is_err());
    assert!(source.auxiliary_read_allowance(output.len()).is_err());
    assert!(source.finish().is_err());
    assert_eq!(operation.read_bytes, 7);
    assert_eq!((operation.logical_bytes, operation.candidates), (2, 1));
    let retry = operation.snapshot_source();
    assert!(retry.auxiliary_read_allowance(output.len()).is_err());
}

#[cfg(test)]
#[test]
fn auxiliary_bytes_read_before_deadline_expiry_are_never_refunded() {
    let mut operation = CaptureBudget::default();
    let mut source = operation.snapshot_source();
    let mut input = &b"late"[..];
    let mut bytes = [0; 8];
    let allowance = source.auxiliary_read_allowance(bytes.len()).unwrap();
    let count = std::io::Read::read(&mut input, &mut bytes[..allowance]).unwrap();
    source.operation.duration = Duration::ZERO;
    assert!(matches!(
        source.charge_auxiliary_io(count),
        Err(ConstellationError::SourceDeadline { .. })
    ));
    assert!(source.finish().is_err());
    assert_eq!(operation.read_bytes, 4);
    assert_eq!((operation.logical_bytes, operation.candidates), (0, 0));
}

#[cfg(test)]
#[test]
fn auxiliary_read_at_exact_cap_allows_only_the_overflow_sentinel() {
    let mut operation = CaptureBudget {
        read_byte_limit: 3,
        ..CaptureBudget::default()
    };
    let mut source = operation.snapshot_source();
    source.charge_auxiliary_io(3).unwrap();
    assert_eq!(source.auxiliary_read_allowance(100).unwrap(), 1);
    assert_eq!(source.auxiliary_read_allowance(0).unwrap(), 0);
    source.finish().unwrap();
    assert_eq!(operation.read_bytes, 3);
    assert_eq!((operation.logical_bytes, operation.candidates), (0, 0));
}

#[cfg(test)]
#[test]
fn snapshot_watchdog_deadline_is_shared_across_sources_and_not_reset() {
    let mut operation = CaptureBudget {
        duration: Duration::from_secs(19),
        ..CaptureBudget::default()
    };
    let expected = operation.started.checked_add(operation.duration).unwrap();
    assert_eq!(operation.deadline(), expected);
    let first = operation.snapshot_source();
    assert_eq!(first.deadline().unwrap(), expected);
    first.finish().unwrap();
    assert_eq!(operation.deadline(), expected);
    let second = operation.snapshot_source();
    assert_eq!(second.deadline().unwrap(), expected);
}

#[cfg(test)]
#[test]
fn git_canonical_parser_retains_metered_bytes_and_reports_invalid_links() {
    let bytes = b"---\nid: NOTE-001\nkind: note\ntitle: Git\n---\n\ncaptured body\n";
    let mut operation = CaptureBudget::default();
    let mut source = operation.snapshot_source();
    let captured = source.read_blob(bytes.as_slice(), false).unwrap();
    let backing = Arc::downgrade(&captured.0);
    let artifact = parse_canonical_captured_artifact("notes/git.md", captured).unwrap();
    assert_eq!(artifact.canonical_key, "NOTE-001");
    assert_eq!(artifact.source_digest, sha256_hex(bytes));
    assert_eq!(artifact.raw_bytes.as_ref(), bytes);
    assert_eq!(artifact.body.as_ref(), "captured body\n");
    let body = artifact.body.clone();
    drop(artifact);
    assert!(backing.upgrade().is_some());
    assert_eq!(body.as_ref(), "captured body\n");
    drop(body);
    assert!(backing.upgrade().is_none());
    source.finish().unwrap();
    assert_eq!(operation.read_bytes, bytes.len() as u64);
    assert_eq!(operation.logical_bytes, bytes.len() as u64);
    assert_eq!(operation.candidates, 1);

    let invalid = b"---\nid: NOTE-002\nkind: note\nlinks: invalid\n---\n";
    let mut next = operation.snapshot_source();
    let captured = next.read_blob(invalid.as_slice(), false).unwrap();
    let error = parse_canonical_captured_artifact("notes/bad.md", captured).unwrap_err();
    assert_eq!(error.code, DiagnosticCode::InvalidLinks);
}

#[cfg(test)]
#[test]
fn git_read_parser_retains_invalid_links_text_without_recharging_blob() {
    let bytes = b"---\nid: NOTE-002\nkind: note\ntitle: Broken\nlinks: invalid\n---\n\nSearchable payload\n";
    let mut operation = CaptureBudget::default();
    let mut source = operation.snapshot_source();
    let captured = source.read_blob(bytes.as_slice(), false).unwrap();
    let backing = Arc::downgrade(&captured.0);
    let CanonicalReadArtifact::InvalidLinks(artifact) =
        parse_read_captured_artifact("notes/bad.md", captured).unwrap()
    else {
        panic!("malformed links must not become graph edges");
    };
    assert_eq!(artifact.link_diagnostic.code, DiagnosticCode::InvalidLinks);
    assert_eq!(artifact.source_digest, sha256_hex(bytes));
    assert_eq!(artifact.raw_bytes.as_ref(), bytes);
    assert!(artifact.body.to_lowercase().contains("searchable"));
    assert!(!artifact.body.to_lowercase().contains("unrelated"));
    let body = artifact.body.clone();
    drop(artifact);
    assert!(backing.upgrade().is_some());
    drop(body);
    assert!(backing.upgrade().is_none());
    source.finish().unwrap();
    assert_eq!(operation.read_bytes, bytes.len() as u64);
    assert_eq!(operation.logical_bytes, bytes.len() as u64);
    assert_eq!(operation.candidates, 1);
}

#[cfg(any(test, feature = "test-helpers"))]
impl CaptureBudget {
    /// Explicit policy for test fixtures; unavailable in production builds.
    pub fn for_fixture(source_bytes: u64, source_candidates: usize, duration: Duration) -> Self {
        Self {
            source_byte_limit: source_bytes,
            source_candidate_limit: source_candidates,
            operation_byte_limit: source_bytes,
            operation_candidate_limit: source_candidates,
            read_byte_limit: source_bytes.saturating_mul(4),
            duration,
            ..Self::default()
        }
    }
}

#[cfg(test)]
#[test]
fn fixture_budget_preserves_explicit_limits() {
    let budget = CaptureBudget::for_fixture(123, 10_000, Duration::from_secs(120));
    assert_eq!(budget.source_byte_limit, 123);
    assert_eq!(budget.operation_candidate_limit, 10_000);
    assert_eq!(budget.read_byte_limit, 492);
    assert_eq!(budget.duration, Duration::from_secs(120));
}

#[cfg(test)]
#[test]
fn capture_budget_starts_empty() {
    let budget = CaptureBudget::default();
    assert_eq!(
        (budget.read_bytes, budget.logical_bytes, budget.candidates),
        (0, 0, 0)
    );
}
#[cfg(test)]
#[test]
fn external_deadline_bounds_capture_without_resetting_standard_limits() {
    let deadline = Instant::now() + Duration::from_millis(100);
    let budget = CaptureBudget::until(deadline);
    if budget.started < deadline {
        assert!(budget.deadline() <= deadline);
    } else {
        assert_eq!(budget.duration, Duration::ZERO);
    }
    assert_eq!(budget.source_byte_limit, MAX_SOURCE_BYTES);
    assert_eq!(budget.source_candidate_limit, MAX_SOURCE_CANDIDATES);
    assert_eq!(budget.operation_byte_limit, MAX_OPERATION_BYTES);
    assert_eq!(budget.operation_candidate_limit, MAX_OPERATION_CANDIDATES);
    assert_eq!(budget.read_byte_limit, MAX_CAPTURE_READ_BYTES);
    assert_eq!(
        (budget.read_bytes, budget.logical_bytes, budget.candidates),
        (0, 0, 0)
    );
    let long = CaptureBudget::until(Instant::now() + Duration::from_secs(60));
    assert!(long.duration <= Duration::from_millis(DEFAULT_CAPTURE_BUDGET_MS));
    let mut expired = CaptureBudget::until(Instant::now());
    assert!(expired.snapshot_source().check_read_admission().is_err());
}

#[cfg(test)]
#[test]
fn derived_work_uses_source_deadline_unless_maintenance_overrides_it() {
    let operation_deadline = Instant::now() + Duration::from_secs(60);
    let capture_started = Instant::now();
    let source_deadline = capture_started + Duration::from_secs(5);
    let mut budget = CaptureBudget::until(operation_deadline);
    assert_eq!(
        budget.derived_deadline(source_deadline),
        source_deadline,
        "ordinary/federated capture keeps its per-source window"
    );

    let stricter_deadline = Instant::now() + Duration::from_secs(3);
    budget.set_derived_deadline(stricter_deadline);
    budget.set_derived_deadline(operation_deadline);
    assert_eq!(
        budget.derived_deadline(source_deadline),
        stricter_deadline,
        "later callers must not extend an existing derived-stage limit"
    );
    budget.set_derived_deadline(operation_deadline);
    assert_eq!(
        budget.derived_deadline(source_deadline),
        stricter_deadline,
        "maintenance may not replace an earlier stricter deadline"
    );
    budget.set_derived_allowance(Duration::from_secs(3));
    budget.set_derived_allowance(Duration::from_secs(1));
    assert_eq!(budget.derived_allowance, Some(Duration::from_secs(1)));
}

#[cfg(test)]
#[test]
fn capture_wait_excludes_settlement_without_refunding_quotas_or_deadline() {
    let now = Instant::now();
    let mut budget = CaptureBudget {
        started: now - Duration::from_secs(15),
        read_bytes: 19,
        logical_bytes: 9,
        candidates: 2,
        ..CaptureBudget::default()
    };
    let paused_at = budget.started + Duration::from_secs(1);
    let before = budget.snapshot_source().check_read_admission();
    assert!(matches!(
        before,
        Err(ConstellationError::SourceDeadline { .. })
    ));
    budget.resume_after_non_capture(paused_at, now + Duration::from_secs(120));
    assert_eq!(
        budget.duration,
        Duration::from_millis(DEFAULT_CAPTURE_BUDGET_MS) - Duration::from_secs(1)
    );
    assert_eq!(
        (budget.read_bytes, budget.logical_bytes, budget.candidates),
        (19, 9, 2)
    );
    budget.resume_after_non_capture(budget.started, now);
    assert!(matches!(
        budget.snapshot_source().check_read_admission(),
        Err(ConstellationError::SourceDeadline { .. })
    ));
}

struct PassBudget<'a> {
    read_bytes: &'a mut u64,
    source_bytes: u64,
    source_byte_limit: u64,
    read_byte_limit: u64,
    source_candidate_limit: usize,
    operation_bytes_available: u64,
    operation_candidates_available: usize,
    candidates: usize,
    started: Instant,
    duration: Duration,
}

impl PassBudget<'_> {
    fn read_open_with_pool(
        &mut self,
        file: &super::source_root::DirReadFile,
        file_limit: u64,
        pool: &'static RetainedPool,
    ) -> Result<CapturedBytes, ConstellationError> {
        self.check_deadline()?;
        self.check_read_budget()?;
        let limit = file_limit
            .min(self.source_byte_limit.saturating_sub(self.source_bytes))
            .min(
                self.operation_bytes_available
                    .saturating_sub(self.source_bytes),
            )
            .min(self.read_byte_limit.saturating_sub(*self.read_bytes));
        let mut reservation = RetainedReservation { pool, bytes: 0 };
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut length = 0u64;
        loop {
            self.check_deadline()?;
            self.check_read_budget()?;
            let capacity = ((limit + 1 - length) as usize).min(chunk.len());
            let result = file.read_at(length, &mut chunk[..capacity]);
            let count = match result {
                Ok(count) => count,
                Err(error) => {
                    self.check_deadline()?;
                    return Err(ConstellationError::Io {
                        detail: format!("cannot read anchored file: {error}"),
                    });
                }
            };
            if count == 0 {
                self.check_deadline()?;
                break;
            }
            length += count as u64;
            self.source_bytes += count as u64;
            *self.read_bytes += count as u64;
            self.check_deadline()?;
            if length > limit {
                break;
            }
            extend_retained(&mut bytes, &mut reservation, &chunk[..count], limit)?;
        }
        if length > limit {
            return Err(ConstellationError::SourceUnavailable {
                detail: "anchored file, source, operation or cumulative byte limit exceeded"
                    .to_string(),
            });
        }
        Ok(CapturedBytes(Arc::new(PayloadBacking {
            storage: PayloadStorage::Managed(bytes),
            _reservation: reservation,
        })))
    }
    fn check_deadline(&self) -> Result<(), ConstellationError> {
        if self.started.elapsed() >= self.duration {
            return Err(source_deadline("capture_pass", self.started));
        }
        Ok(())
    }

    fn anchored<T>(
        &self,
        operation: impl FnOnce(&dyn Fn() -> std::io::Result<()>) -> std::io::Result<T>,
    ) -> Result<T, ConstellationError> {
        let result = operation(&|| self.check_deadline().map_err(std::io::Error::other));
        self.check_deadline()?;
        result.map_err(anchored_io)
    }

    fn check_read_budget(&self) -> Result<(), ConstellationError> {
        if *self.read_bytes > self.read_byte_limit {
            return Err(ConstellationError::SourceUnavailable {
                detail: "cumulative read byte limit exceeded".to_string(),
            });
        }
        Ok(())
    }

    async fn read(
        &mut self,
        path: &Path,
        file_limit: u64,
    ) -> Result<CapturedBytes, ConstellationError> {
        self.check_deadline()?;
        self.check_read_budget()?;
        let remaining_source = self.source_byte_limit.saturating_sub(self.source_bytes);
        let remaining_read = self.read_byte_limit.saturating_sub(*self.read_bytes);
        let remaining_operation = self
            .operation_bytes_available
            .saturating_sub(self.source_bytes);
        let limit = file_limit
            .min(remaining_source)
            .min(remaining_read)
            .min(remaining_operation);
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|e| ConstellationError::Io {
                detail: format!("cannot read {}: {e}", path.display()),
            })?;
        let mut reader = file.take(limit + 1);
        let mut reservation = RetainedReservation::default();
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut length = 0u64;
        loop {
            self.check_deadline()?;
            let count = reader
                .read(&mut chunk)
                .await
                .map_err(|e| ConstellationError::Io {
                    detail: format!("cannot read {}: {e}", path.display()),
                })?;
            if count == 0 {
                break;
            }
            length += count as u64;
            self.source_bytes += count as u64;
            *self.read_bytes += count as u64;
            if length > limit {
                break;
            }
            extend_retained(&mut bytes, &mut reservation, &chunk[..count], limit)?;
        }
        self.check_deadline()?;
        if length > limit {
            let resource = if limit == file_limit {
                "file byte limit"
            } else if limit == remaining_source {
                "source byte limit"
            } else if limit == remaining_operation {
                "operation byte limit"
            } else {
                "cumulative read byte limit"
            };
            return Err(ConstellationError::SourceUnavailable {
                detail: format!("{resource} exceeded while reading {}", path.display()),
            });
        }
        Ok(CapturedBytes(Arc::new(PayloadBacking {
            storage: PayloadStorage::Managed(bytes),
            _reservation: reservation,
        })))
    }
}

/// Bounded envelope for one capture: attempts and total barrier budget.
///
/// Both numbers are project parameters, not an SLA. The budget bounds how
/// long a reader may block on a moving source; the attempt count bounds how
/// often it may look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureLimits {
    pub max_attempts: u32,
    pub budget: Duration,
}

impl Default for CaptureLimits {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_CAPTURE_ATTEMPTS,
            budget: Duration::from_millis(DEFAULT_CAPTURE_BUDGET_MS),
        }
    }
}

/// Whether the index root's filesystem provides a usable durability barrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilesystemSupport {
    /// A supported local filesystem with a real directory barrier.
    Supported,
    /// No supported barrier — ADR-029 forbids acknowledging a write here.
    Unsupported,
}

/// One outgoing edge: `(target bytes, relation)`.
///
/// `target` keeps the **exact bytes** the file declared. Targets are not
/// lower-cased and are not required to resolve locally: a cross-workspace or
/// qualified reference stays an edge with a diagnostic. Lower-casing here
/// would merge `PRD-001` with `prd-001` and silently rewrite somebody's
/// reference.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OutgoingEdge {
    pub target: String,
    pub relation: String,
}

impl OutgoingEdge {
    pub fn new(target: impl Into<String>, relation: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            relation: relation.into(),
        }
    }
}

/// ADR-012 identity triple.
///
/// `slug` is canonical; `predicted_number` / `assigned_number` are the
/// display layer. `assigned_number` is write-once — capture never proposes
/// changing it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityTriple {
    pub slug: Option<String>,
    pub predicted_number: Option<u32>,
    pub assigned_number: Option<u32>,
}

/// Parsed canonical content before any embedding or index identity binding.
#[derive(Debug, Clone)]
pub struct CanonicalArtifact {
    pub canonical_key: String,
    pub display_id: String,
    pub kind: String,
    pub status: String,
    pub title: String,
    pub body: CapturedText,
    pub depth: Option<String>,
    pub author: Option<String>,
    pub parent_epic: Option<String>,
    pub valid_until: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub tags: Vec<String>,
    pub identity: IdentityTriple,
    pub frontmatter: Frontmatter,
    pub relative_path: String,
    pub outgoing: BTreeSet<OutgoingEdge>,
    pub raw_bytes: CapturedBytes,
    pub source_digest: String,
    pub diagnostics: Vec<SourceDiagnostic>,
}

/// Readable canonical text whose malformed links cannot be represented as edges.
#[derive(Debug, Clone)]
pub struct LexicalArtifact {
    pub canonical_key: String,
    pub display_id: String,
    pub kind: String,
    pub status: String,
    pub title: String,
    pub body: CapturedText,
    pub depth: Option<String>,
    pub author: Option<String>,
    pub parent_epic: Option<String>,
    pub valid_until: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub tags: Vec<String>,
    pub identity: IdentityTriple,
    pub frontmatter: Frontmatter,
    pub relative_path: String,
    pub raw_bytes: CapturedBytes,
    pub source_digest: String,
    pub diagnostics: Vec<SourceDiagnostic>,
    pub link_diagnostic: SourceDiagnostic,
}

/// The read parser never substitutes an empty graph for malformed links.
#[derive(Debug, Clone)]
pub enum CanonicalReadArtifact {
    Complete(CanonicalArtifact),
    InvalidLinks(LexicalArtifact),
}

impl CanonicalArtifact {
    /// Bind a canonical artifact to an explicitly validated embedding prefix.
    pub fn into_configured(self, body_prefix_chars: usize) -> ParsedArtifact {
        let input_digest = embedding_input_digest(&self.title, &self.body, body_prefix_chars);
        ParsedArtifact {
            canonical_key: self.canonical_key,
            display_id: self.display_id,
            kind: self.kind,
            status: self.status,
            title: self.title,
            body: self.body,
            depth: self.depth,
            author: self.author,
            parent_epic: self.parent_epic,
            valid_until: self.valid_until,
            created_at: self.created_at,
            updated_at: self.updated_at,
            tags: self.tags,
            identity: self.identity,
            frontmatter: self.frontmatter,
            relative_path: self.relative_path,
            outgoing: self.outgoing,
            raw_bytes: self.raw_bytes,
            source_digest: self.source_digest,
            input_digest,
            profile_id: None,
            semantic_state: SemanticState::Unavailable,
            incarnation: 0,
            row_revision: 0,
            diagnostics: self.diagnostics,
        }
    }
}

/// Full typed projection of one canonical artifact file.
///
/// Carries every field the store's [`crate::db::store::ArtifactRecord`] has
/// **plus** the raw canonical bytes, the complete frontmatter map including
/// unknown keys, the identity triple, the exact outgoing set and the three
/// separately compared digests.
///
/// `body` and `raw_bytes` are `Arc`-shared: a job, a reader and a publisher
/// reference the same capture instead of each holding a copy of the corpus.
#[derive(Debug, Clone)]
pub struct ParsedArtifact {
    /// ADR-012 slug when valid, else the canonical legacy id, else the file
    /// stem (with a `missing_identity` diagnostic).
    pub canonical_key: String,
    /// Rendered reference form (`PRD-074`), kept separate from the key.
    pub display_id: String,
    pub kind: String,
    pub status: String,
    pub title: String,
    /// Exact captured body bytes, including the empty body.
    pub body: CapturedText,
    pub depth: Option<String>,
    pub author: Option<String>,
    pub parent_epic: Option<String>,
    pub valid_until: Option<String>,
    /// Absent stays absent. Capture never substitutes `now` for a missing
    /// timestamp — that would make every scan look like a content change.
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub tags: Vec<String>,
    pub identity: IdentityTriple,
    /// Complete frontmatter map, unknown keys included.
    pub frontmatter: Frontmatter,
    pub relative_path: String,
    /// Sorted, de-duplicated exact outgoing set.
    pub outgoing: BTreeSet<OutgoingEdge>,
    pub raw_bytes: CapturedBytes,
    pub source_digest: String,
    pub input_digest: String,
    /// `None` until P3 reads a real local model snapshot. A guessed revision
    /// would let an unresolved profile publish vectors that later look ready.
    pub profile_id: Option<String>,
    pub semantic_state: SemanticState,
    pub incarnation: u64,
    pub row_revision: u64,
    pub diagnostics: Vec<SourceDiagnostic>,
}

impl ParsedArtifact {
    /// The captured input text, i.e. exactly what a tokenizer would receive.
    pub fn embedding_input(&self, body_prefix_chars: usize) -> String {
        embedding_input_text(&self.title, &self.body, body_prefix_chars)
    }
}

/// One deterministic section row derived from a captured artifact.
///
/// Sections exist so semantic coverage is not capped at the body prefix:
/// the artifact row keeps its `title + body-prefix` vector (one row per
/// canonical key — unchanged), and the body additionally gets its own rows
/// in `constellation_sections_v2`, keyed by `"{parent_key}#s{ordinal}"`.
///
/// A section row borrows its parent's whole binding — `source_digest`,
/// `incarnation`, `row_revision`, checkout and epoch are read from the
/// parent's [`SourceEntry`] at publish time — and adds only what is its own:
/// the section key, ordinal, the UTF-8 byte range it covers, heading, level,
/// and the digest of the exact text the tokenizer sees. An empty heading means
/// the whole-body fallback section (`ordinal == 0`), which is how a markdown
/// file with no headings still gets exactly one section row.
///
/// The byte range is not a convenience: it is what makes "these windows
/// reproduce the body exactly" checkable rather than asserted, and it is what
/// the durable manifest records so a later pass can verify section membership
/// against the same immutable layout instead of against a sampling of hits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedSection {
    /// `{parent_key}#s{ordinal}` — positional and deterministic.
    pub canonical_key: String,
    /// Canonical key of the artifact this section was parsed from.
    pub parent_key: String,
    /// Position in `list_section_spans` order. Reordering sections changes which
    /// content a key binds; `input_digest` detects the change.
    pub ordinal: u32,
    /// Start of this window inside the **parent's body**, as a UTF-8 byte
    /// offset. Body-absolute, never relative to the section: combined with
    /// `byte_end` it names exactly the bytes `content` holds.
    pub byte_start: usize,
    /// End of this window, exclusive.
    pub byte_end: usize,
    /// Heading text, or `None` for the no-headings whole-body fallback.
    ///
    /// The **full** captured heading. It is what a reader displays and what
    /// the row records; only the copy that enters the embedding input is
    /// token-budgeted.
    pub heading: Option<String>,
    /// Markdown heading level (1–6), `None` for the fallback section.
    pub level: Option<u8>,
    /// Exact bytes of **one window** of this section, as captured.
    ///
    /// The unit a section is cut from is the raw run from this heading's `#` to
    /// the next heading of **any** level (`list_section_spans` semantics, not
    /// `list_sections`' nested fold — a `###` gets its own row), so the
    /// heading's own bytes are part of the section rather than sitting in front
    /// of it. A section longer than the body token budget is split across
    /// several rows, however, and so is a heading too long to fit one window:
    /// `content` holds a single window, not the whole section, and a reader
    /// that wants the section assembles the rows by `byte_start..byte_end`.
    /// `Arc`-shared into the artifact body like every other captured text.
    pub content: CapturedText,
    /// SHA-256 of the exact bytes the shared builder handed to the tokenizer
    /// for this window. The section's own input digest — never the parent's.
    pub input_digest: String,
    /// Parent artifact's input digest, carried so the section row records
    /// which artifact-level input its parent was bound to at capture time.
    pub parent_input_digest: String,
}

/// Split one section's content into contiguous **token** windows.
///
/// Windows are cut at token boundaries and then extended so they tile the
/// content exactly: the end of one window is the start of the next, and the
/// last one runs to the end of the content. Every byte therefore lands in
/// exactly one window — including the whitespace and metaspaces between
/// tokens, which a "start here, stop at the token limit" reading would drop —
/// and no byte is embedded twice.
///
/// The previous implementation split by **characters** while the engine
/// truncated by **tokens**, so a 2000-character Russian, CJK or no-space
/// window routinely lost its tail at encode time while the capture believed
/// the whole document was covered. This is the one builder capture, digests,
/// admission and worker recovery all share, so a window's byte range and the
/// bytes actually handed to the tokenizer cannot drift apart.
fn section_windows(
    tokenizer: &crate::embed::tokenizer::MetadataTokenizer,
    budgets: &crate::embed::tokenizer::TokenBudgets,
    content: &str,
) -> Result<Vec<std::ops::Range<usize>>, super::ConstellationError> {
    tokenizer
        .token_windows(content, budgets)
        .map(|ranges| {
            ranges
                .into_iter()
                .map(|range| range.start..range.end)
                .collect::<Vec<_>>()
        })
        .map_err(|e| super::ConstellationError::Io {
            detail: format!("cannot measure section windows: {e}"),
        })
}

struct SectionInput<'a> {
    heading: Option<&'a str>,
    level: Option<u8>,
    content: &'a str,
    content_base: usize,
}

/// Emit one row per window of `content`, continuing the shared ordinal.
///
/// The heading and level repeat on every window so a hit deep inside a long
/// section still names the section it came from. The **display** heading is
/// the full captured text in every row: only the embedding input is
/// header-budgeted, and shortening the stored heading would change what a
/// reader sees rather than what a vector measured.
///
/// # `content_base`
///
/// `content_base` is where `content` begins inside `artifact.body`, and it is
/// what makes the recorded offsets **body-absolute** rather than relative to
/// whichever markdown unit produced the row. A range that only meant something
/// relative to its own unit could not be checked against the body at all, so
/// "the windows reproduce the body" would stay an assertion rather than
/// something [`body_is_fully_covered`] verifies on published data.
fn push_section_rows<F: Fn() -> Result<(), ConstellationError>>(
    out: &mut Vec<CapturedSection>,
    ordinal: &mut u32,
    artifact: &ParsedArtifact,
    SectionInput {
        heading,
        level,
        content,
        content_base,
    }: SectionInput<'_>,
    tokenizer: &crate::embed::tokenizer::MetadataTokenizer,
    budgets: &crate::embed::tokenizer::TokenBudgets,
    check: &F,
) -> Result<(), super::ConstellationError> {
    check()?;
    let ranges = section_windows(tokenizer, budgets, content)?;
    check()?;
    for range in ranges {
        check()?;
        // A range is a byte range into `content`; a tokenizer reporting a
        // non-boundary would make this `None`, and silently skipping the row
        // would leave part of the body uncovered.
        let window = content
            .get(range.clone())
            .ok_or_else(|| super::ConstellationError::Io {
                detail: format!(
                    "section window {}..{} is not a UTF-8 boundary of the captured content",
                    range.start, range.end
                ),
            })?;
        out.push(CapturedSection {
            canonical_key: section_key(&artifact.canonical_key, *ordinal),
            parent_key: artifact.canonical_key.clone(),
            ordinal: *ordinal,
            byte_start: content_base + range.start,
            byte_end: content_base + range.end,
            heading: heading.map(str::to_owned),
            level,
            content: CapturedText {
                backing: artifact.body.backing.clone(),
                range: artifact.body.range.start + content_base + range.start
                    ..artifact.body.range.start + content_base + range.end,
            },
            // Mapped, not converted by a blanket `From`. `section_input_digest`
            // is `anyhow`-typed because the tokenizer library is, but the row
            // this lands in is durable: a capture that could not measure its
            // own input must name the section and the reason in a typed
            // `ConstellationError`, not lose it in an erased conversion.
            input_digest: section_input_digest(
                tokenizer,
                budgets,
                &artifact.title,
                heading,
                window,
            )
            .map_err(|error| super::ConstellationError::Io {
                detail: format!(
                    "cannot build the embedding input for section {} of `{}`: {error:#}",
                    section_key(&artifact.canonical_key, *ordinal),
                    artifact.canonical_key
                ),
            })?,
            parent_input_digest: artifact.input_digest.clone(),
        });
        check()?;
        *ordinal += 1;
    }
    Ok(())
}

/// The deterministic section set for one captured artifact, under `layout`.
///
/// Derived from the **captured bytes** — `list_section_spans` parses
/// `artifact.body`, never the filesystem — and measured by the one tokenizer
/// the whole capture shares.
///
/// Three cases:
///
/// * **No headings at all** — one whole-body section at ordinal 0 with no
///   heading.
/// * **Preamble** — the bytes before the first heading, published **raw** at
///   base `0` when they contain real prose. A whitespace-only prefix gets no
///   row of its own; it joins the first section, whose published range then
///   starts at `0` too.
/// * **Headed sections** — in `list_section_spans` order, flat: every heading
///   opens a new unit, **including its own heading bytes**. Each unit is then
///   windowed by **tokens**, so a section longer than the token budget becomes
///   several contiguous rows and none of its tail is invisible.
///
/// Every byte of the body belongs to exactly one unit, and every unit is
/// published at its body-absolute offset — the verifier
/// [`body_is_fully_covered`] requires that the rows tile the body with no gap
/// and no overlap, and a range derived from a copy of the text could not
/// satisfy it.
///
/// # Errors
///
/// [`super::ConstellationError::Io`] when the tokenizer cannot measure the
/// content or the budgets are unsatisfiable for this layout. That is a real
/// failure — a section set that cannot be measured must not be reported as an
/// empty one, which would read as "this document has no sections".
pub fn sections_for(
    artifact: &ParsedArtifact,
    tokenizer: &crate::embed::tokenizer::MetadataTokenizer,
    budgets: &crate::embed::tokenizer::TokenBudgets,
) -> Result<Vec<CapturedSection>, super::ConstellationError> {
    sections_for_with_check(artifact, tokenizer, budgets, &|| Ok(()))
}

pub(crate) fn sections_for_with_check<F: Fn() -> Result<(), ConstellationError>>(
    artifact: &ParsedArtifact,
    tokenizer: &crate::embed::tokenizer::MetadataTokenizer,
    budgets: &crate::embed::tokenizer::TokenBudgets,
    check: &F,
) -> Result<Vec<CapturedSection>, ConstellationError> {
    check()?;
    let parsed = crate::artifact::sections::list_section_spans(&artifact.body);
    check()?;
    let mut sections = Vec::new();
    let mut ordinal = 0u32;
    if parsed.is_empty() {
        push_section_rows(
            &mut sections,
            &mut ordinal,
            artifact,
            SectionInput {
                heading: None,
                level: None,
                content: &artifact.body,
                content_base: 0,
            },
            tokenizer,
            budgets,
            check,
        )?;
        return Ok(sections);
    }

    let first_heading_start = parsed.first().map(|section| section.raw_range.start);
    // A preamble section is emitted only for real prose before the first
    // heading. It is published **untrimmed** at base `0`, because the blank
    // lines in front of it are body bytes like any other and the windows must
    // tile the body from its very first byte.
    let has_preamble = preamble_span(&artifact.body, first_heading_start).is_some();
    if has_preamble {
        let start = first_heading_start.unwrap_or(0);
        push_section_rows(
            &mut sections,
            &mut ordinal,
            artifact,
            SectionInput {
                heading: None,
                level: None,
                content: &artifact.body[..start],
                content_base: 0,
            },
            tokenizer,
            budgets,
            check,
        )?;
    }

    for (index, section) in parsed.iter().enumerate() {
        let heading = (!section.heading.is_empty()).then_some(section.heading.as_str());
        // With no preamble row of its own, the leading blank run belongs to
        // the first section: its published start is `0`, not the offset of its
        // `#`, so nothing falls between the previous window and this one.
        let base = if index == 0 && !has_preamble {
            0
        } else {
            section.raw_range.start
        };
        push_section_rows(
            &mut sections,
            &mut ordinal,
            artifact,
            SectionInput {
                heading,
                level: Some(section.level),
                content: &artifact.body[base..section.raw_range.end],
                content_base: base,
            },
            tokenizer,
            budgets,
            check,
        )?;
    }
    Ok(sections)
}

/// Whether one artifact's section rows reproduce its body exactly.
///
/// Concatenating the rows' windows, in ordinal order, must give back the
/// whole body: every byte, including inter-window whitespace, metaspaces and a
/// long tail past any former character limit. This is the check ADR-029 §2A.3
/// makes load-bearing — a window scheme that merely *claims* whole-body
/// coverage while dropping a tail is the defect this slice exists to remove.
///
/// Rows are matched to their body by their recorded absolute range rather than
/// by re-parsing, so this verifies the ranges the manifest will publish rather
/// than a second, independent reconstruction.
///
/// Public because the claim it verifies is a claim about **published** rows:
/// the manifest carries the byte ranges, a later pass checks section membership
/// against them, and the section-window tests need to assert the same
/// property the publisher relies on rather than a re-implementation of it. An
/// in-crate-only verifier would leave the integration suite asserting its own
/// weaker version of the rule.
pub fn body_is_fully_covered(
    artifact: &ParsedArtifact,
    sections: &[CapturedSection],
) -> Result<(), super::ConstellationError> {
    body_is_fully_covered_with_check(artifact, sections, || Ok(()))
}

/// Verify whole-body section coverage while cooperatively checking a deadline
/// or cancellation token between bounded units of work.
pub(super) fn body_is_fully_covered_with_check(
    artifact: &ParsedArtifact,
    sections: &[CapturedSection],
    check: impl Fn() -> Result<(), super::ConstellationError>,
) -> Result<(), super::ConstellationError> {
    check()?;
    let mut rows: Vec<&CapturedSection> = Vec::new();
    for row in sections {
        check()?;
        if row.parent_key == artifact.canonical_key {
            rows.push(row);
        }
    }
    body_rows_are_fully_covered_with_check(artifact, &mut rows, &check)
}

fn body_rows_are_fully_covered_with_check(
    artifact: &ParsedArtifact,
    rows: &mut Vec<&CapturedSection>,
    check: &impl Fn() -> Result<(), super::ConstellationError>,
) -> Result<(), super::ConstellationError> {
    rows.sort_by_key(|row| row.ordinal);
    check()?;

    let mut cursor = 0usize;
    for row in rows {
        check()?;
        if row.byte_start != cursor {
            return Err(super::ConstellationError::Io {
                detail: format!(
                    "section {} starts at body byte {} but the previous window ended at {cursor}; the windows do not tile the body",
                    row.canonical_key, row.byte_start
                ),
            });
        }
        let slice = artifact
            .body
            .get(row.byte_start..row.byte_end)
            .ok_or_else(|| super::ConstellationError::Io {
                detail: format!(
                    "section {} claims body bytes {}..{}, which are not a UTF-8 boundary of the captured body",
                    row.canonical_key, row.byte_start, row.byte_end
                ),
            })?;
        if slice != &*row.content {
            return Err(super::ConstellationError::Io {
                detail: format!(
                    "section {} stores text that is not the body slice it claims",
                    row.canonical_key
                ),
            });
        }
        cursor = row.byte_end;
    }

    check()?;
    if cursor != artifact.body.len() {
        return Err(super::ConstellationError::Io {
            detail: format!(
                "the section windows of `{}` cover {cursor} of the body's {} bytes and do not reproduce it exactly; a tail would be unsearchable",
                artifact.canonical_key,
                artifact.body.len()
            ),
        });
    }
    Ok(())
}

/// Every captured artifact's body is reproduced exactly by its section rows.
///
/// Run once over the whole set before the view is returned, so a tokenizer
/// reporting a bad offset fails the capture instead of publishing a generation
/// whose section membership silently drops content.
pub(crate) fn verify_bodies_are_fully_covered_with_check(
    artifacts: &[Arc<ParsedArtifact>],
    sections: &[CapturedSection],
    check: impl Fn() -> Result<(), super::ConstellationError>,
) -> Result<(), super::ConstellationError> {
    let mut rows_by_parent: BTreeMap<&str, Vec<&CapturedSection>> = BTreeMap::new();
    for section in sections {
        check()?;
        rows_by_parent
            .entry(section.parent_key.as_str())
            .or_default()
            .push(section);
    }

    for artifact in artifacts {
        check()?;
        let mut rows = rows_by_parent
            .remove(artifact.canonical_key.as_str())
            .unwrap_or_default();
        body_rows_are_fully_covered_with_check(artifact, &mut rows, &check)?;
    }

    if let Some((parent, _)) = rows_by_parent.first_key_value() {
        return Err(super::ConstellationError::Io {
            detail: format!("sections name unknown parent `{parent}`"),
        });
    }
    check()
}

/// The raw body bytes before the first markdown heading, if non-whitespace,
/// with the offset of their first real byte in the body.
///
/// The boundary comes from the caller — `list_section_spans` already knows
/// where the first heading starts, and reparsing the body here would mean a
/// second `pulldown-cmark` walk of every artifact on every capture. "Before
/// the first heading" therefore means exactly what the section parser calls a
/// heading: fenced code blocks still do not count.
///
/// The **trimmed** run is returned with the offset of its first real byte,
/// because that is the description a reader wants: where the preamble's prose
/// begins, not where the blank lines in front of it do. The section rows
/// publish the untrimmed prefix regardless — the blank lines are body bytes
/// too — so the two deliberately answer different questions.
///
/// Returns `None` when there is no heading or the whole prefix is blank.
fn preamble_span(body: &str, first_heading_start: Option<usize>) -> Option<(usize, &str)> {
    let prefix = body.get(..first_heading_start?)?;
    let leading = prefix.len() - prefix.trim_start().len();
    let trimmed = prefix.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some((leading, trimmed))
}

/// Per-artifact durable source record carried by a [`GenerationManifest`].
///
/// One entry per current artifact. The manifest never carries a second copy
/// of a body — `source_digest` plus the published table row are the record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceEntry {
    pub canonical_key: String,
    pub relative_path: String,
    pub checkout_id: String,
    pub index_epoch: u64,
    pub incarnation: u64,
    pub row_revision: u64,
    pub source_digest: String,
    pub input_digest: Option<String>,
    pub profile_id: Option<String>,
    pub semantic_state: SemanticState,
    pub diagnostic_codes: Vec<String>,
    pub observed_at: String,
}

/// A path that was enumerated but could not become a current row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnusableSource {
    pub relative_path: String,
    pub canonical_key: Option<String>,
    pub code: DiagnosticCode,
    pub detail: String,
}

/// Coverage of one capture, by outcome.
///
/// `expected` counts every enumerated artifact path; the other four partition
/// it, so `read + invalid + unavailable + excluded == expected`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    pub expected: usize,
    pub read: usize,
    pub invalid: usize,
    pub unavailable: usize,
    pub excluded: usize,
}

impl Coverage {
    /// Whether this capture may be treated as complete coverage.
    ///
    /// A complete-negative result is only meaningful when this is true. An
    /// empty result under incomplete coverage means "we could not look", and
    /// reporting it as "nothing matched" is the silent-failure class this
    /// whole protocol exists to remove.
    pub fn is_complete(&self) -> bool {
        self.invalid == 0 && self.unavailable == 0 && self.excluded == 0
    }
}

/// Presence of the exact configuration observed in both capture passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDisposition {
    Absent,
    Present,
}

/// Confirmed canonical bytes, without a published index identity or epoch.
#[derive(Clone)]
pub struct CanonicalSourceCapture {
    root: super::source_root::OpenedSourceRoot,
    workspace: PathBuf,
    evaluated_at: String,
    source_set_digest: String,
    config_digest: String,
    config_disposition: ConfigDisposition,
    config_bytes: Option<CapturedBytes>,
    artifacts: Vec<Arc<CanonicalArtifact>>,
    conflict_artifacts: Vec<Arc<CanonicalArtifact>>,
    lexical_invalid_links: Vec<Arc<LexicalArtifact>>,
    unusable: Vec<UnusableSource>,
    enumerated_paths: Vec<String>,
    path_digests: Vec<Option<String>>,
    legacy_inputs: Option<(Instant, Vec<CapturedBytes>)>,
    coverage: Coverage,
    diagnostics: Vec<SourceDiagnostic>,
    attempts: u32,
}
impl std::fmt::Debug for CanonicalSourceCapture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CanonicalSourceCapture")
            .field("workspace", &self.workspace)
            .field("config_disposition", &self.config_disposition)
            .field("coverage", &self.coverage)
            .field("attempts", &self.attempts)
            .finish_non_exhaustive()
    }
}

impl CanonicalSourceCapture {
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }
    pub fn evaluated_at(&self) -> &str {
        &self.evaluated_at
    }
    pub fn source_set_digest(&self) -> &str {
        &self.source_set_digest
    }
    pub fn config_digest(&self) -> &str {
        &self.config_digest
    }
    pub fn config_disposition(&self) -> ConfigDisposition {
        self.config_disposition
    }
    pub fn config_bytes(&self) -> Option<&[u8]> {
        self.config_bytes.as_deref()
    }
    pub fn artifacts(&self) -> &[Arc<CanonicalArtifact>] {
        &self.artifacts
    }
    pub fn conflict_artifacts(&self) -> &[Arc<CanonicalArtifact>] {
        &self.conflict_artifacts
    }
    pub fn lexical_invalid_links(&self) -> &[Arc<LexicalArtifact>] {
        &self.lexical_invalid_links
    }
    pub fn unusable(&self) -> &[UnusableSource] {
        &self.unusable
    }
    pub fn enumerated_paths(&self) -> &[String] {
        &self.enumerated_paths
    }
    pub(crate) fn path_digests(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.enumerated_paths
            .iter()
            .zip(&self.path_digests)
            .map(|(path, digest)| (path.as_str(), digest.as_deref()))
    }
    /// Recovery-only input, in the same byte-wise path order as the two passes.
    pub(crate) fn legacy_identity_inputs(
        &self,
    ) -> Option<(Instant, impl ExactSizeIterator<Item = (&str, &[u8])>)> {
        let (deadline, bytes) = self.legacy_inputs.as_ref()?;
        Some((
            *deadline,
            self.enumerated_paths
                .iter()
                .zip(bytes)
                .map(|(path, bytes)| (path.as_str(), bytes.as_ref())),
        ))
    }
    /// Recompute managed digests with the validated section layout.
    pub(crate) fn managed_digests(&self, layout_fingerprint: &str) -> (String, String) {
        let config = managed_config_digest(self.config_bytes(), layout_fingerprint);
        let mut digest = DigestBuilder::new(SOURCE_SET_DOMAIN);
        digest.field(b"source-set").field(config.as_bytes());
        for (path, source_digest) in self.path_digests() {
            digest
                .field(b"path")
                .field(path.as_bytes())
                .field(source_digest.unwrap_or("").as_bytes());
        }
        for unusable in &self.unusable {
            if unusable.code != DiagnosticCode::IdentityCollision {
                digest
                    .field(b"unusable")
                    .field(unusable.relative_path.as_bytes())
                    .field(unusable.code.as_str().as_bytes());
            }
        }
        let mut artifacts: Vec<_> = self.artifacts.iter().collect();
        artifacts.sort_by(|a, b| a.relative_path.as_bytes().cmp(b.relative_path.as_bytes()));
        for artifact in artifacts {
            digest
                .field(b"key")
                .field(artifact.canonical_key.as_bytes())
                .field(artifact.source_digest.as_bytes());
        }
        (config, digest.finish_hex())
    }
    pub fn coverage(&self) -> Coverage {
        self.coverage
    }
    pub fn diagnostics(&self) -> &[SourceDiagnostic] {
        &self.diagnostics
    }
    pub fn attempts(&self) -> u32 {
        self.attempts
    }
    pub fn is_complete(&self) -> bool {
        self.coverage.is_complete()
    }
    pub fn into_artifacts(self) -> Vec<Arc<CanonicalArtifact>> {
        self.artifacts
    }
    pub fn artifact(&self, key: &str) -> Option<&CanonicalArtifact> {
        self.artifacts
            .iter()
            .find(|artifact| artifact.canonical_key == key)
            .map(AsRef::as_ref)
    }
    pub fn diagnostic_inventory(&self) -> Option<Vec<super::manifest::ConflictSource>> {
        if self.coverage.invalid != 0
            || self.coverage.unavailable != 0
            || self.coverage.excluded == 0
            || self.coverage.read != self.artifacts.len()
            || self.coverage.excluded != self.conflict_artifacts.len()
            || self.unusable.len() != self.conflict_artifacts.len()
            || self
                .unusable
                .iter()
                .any(|u| u.code != DiagnosticCode::IdentityCollision)
        {
            return None;
        }
        let mut paths = BTreeSet::new();
        let mut ordinary_keys = BTreeSet::new();
        for artifact in &self.artifacts {
            if !paths.insert(artifact.relative_path.as_str())
                || !ordinary_keys.insert(artifact.canonical_key.as_str())
            {
                return None;
            }
        }
        let mut keys = BTreeMap::<&str, usize>::new();
        let mut inventory = Vec::with_capacity(self.conflict_artifacts.len());
        for artifact in &self.conflict_artifacts {
            if !paths.insert(artifact.relative_path.as_str())
                || ordinary_keys.contains(artifact.canonical_key.as_str())
                || !self.unusable.iter().any(|u| {
                    u.relative_path == artifact.relative_path
                        && u.canonical_key.as_deref() == Some(artifact.canonical_key.as_str())
                })
            {
                return None;
            }
            *keys.entry(&artifact.canonical_key).or_default() += 1;
            inventory.push(super::manifest::ConflictSource {
                relative_path: artifact.relative_path.clone(),
                canonical_key: artifact.canonical_key.clone(),
                display_id: artifact.display_id.clone(),
                title: artifact.title.clone(),
                source_digest: artifact.source_digest.clone(),
                declared_outgoing: artifact.outgoing.iter().cloned().collect(),
            });
        }
        let enumerated: BTreeSet<_> = self.enumerated_paths.iter().map(String::as_str).collect();
        if keys.values().any(|count| *count < 2)
            || enumerated.len() != self.enumerated_paths.len()
            || enumerated != paths
            || paths.len() != self.coverage.expected
        {
            return None;
        }
        inventory.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        Some(inventory)
    }
    pub(crate) fn matches_root(&self, root: &super::source_root::OpenedSourceRoot) -> bool {
        self.root.same_binding(root)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureFailureClass {
    InvalidConfiguration,
}

#[derive(Debug)]
pub(crate) struct CaptureFailure {
    pub(crate) error: ConstellationError,
    pub(crate) class: Option<CaptureFailureClass>,
}

impl From<ConstellationError> for CaptureFailure {
    fn from(error: ConstellationError) -> Self {
        Self { error, class: None }
    }
}

fn anchored_io(error: std::io::Error) -> ConstellationError {
    ConstellationError::SourceUnavailable {
        detail: format!("anchored source I/O: {error}"),
    }
}

fn anchored_config_error(error: ConstellationError) -> ConstellationError {
    match error {
        busy @ ConstellationError::SourceBusy { .. }
        | busy @ ConstellationError::SourceDeadline { .. } => busy,
        other => ConstellationError::SourceUnavailable {
            detail: format!("config.yaml: {other}"),
        },
    }
}

fn canonical_config_probe(bytes: &[u8]) -> Result<(), ConstellationError> {
    let invalid = |detail: String| ConstellationError::SourceUnavailable {
        detail: format!("invalid config.yaml: {detail}"),
    };
    let text =
        std::str::from_utf8(bytes).map_err(|_| invalid("config is not UTF-8".to_string()))?;
    if text.trim().is_empty() {
        return Err(invalid("empty config".to_string()));
    }
    let value: serde_yaml::Value = serde_yaml::from_str(text)
        .map_err(|_| invalid("config is not a single YAML document".to_string()))?;
    if !matches!(value, serde_yaml::Value::Mapping(_)) {
        return Err(invalid("config must be a YAML mapping".to_string()));
    }
    Ok(())
}

fn anchored_pass(
    root: &super::source_root::OpenedSourceRoot,
    parse: bool,
    scan: SourceSetScan,
    budget: &mut PassBudget<'_>,
) -> Result<Pass, CaptureFailure> {
    anchored_pass_with_pool(root, parse, scan, budget, &RETAINED_PAYLOAD_POOL)
}

fn anchored_pass_with_pool(
    root: &super::source_root::OpenedSourceRoot,
    parse: bool,
    scan: SourceSetScan,
    budget: &mut PassBudget<'_>,
    pool: &'static RetainedPool,
) -> Result<Pass, CaptureFailure> {
    use std::ffi::OsStr;
    budget.check_deadline()?;
    budget.check_read_budget()?;
    let config = root
        .dir()
        .open_file_checked(OsStr::new("config.yaml"), &|| {
            budget
                .check_deadline()
                .map_err(|e| std::io::Error::other(e.to_string()))
        });
    budget.check_deadline()?;
    let config = config.map_err(|error| anchored_config_error(anchored_io(error)))?;
    let config_bytes = match config {
        Some(file) => Some(
            budget
                .read_open_with_pool(&file, MAX_CONFIG_BYTES, pool)
                .map_err(anchored_config_error)?,
        ),
        None => None,
    };
    let config_disposition = if config_bytes.is_some() {
        ConfigDisposition::Present
    } else {
        ConfigDisposition::Absent
    };
    if let Some(bytes) = config_bytes.as_deref() {
        budget.check_deadline()?;
        let probe = canonical_config_probe(bytes);
        budget.check_deadline()?;
        if let Err(error) = probe {
            return Err(CaptureFailure {
                error,
                class: Some(CaptureFailureClass::InvalidConfiguration),
            });
        }
    }
    // No embedding settings are interpreted by the canonical-only projection.
    let body_prefix_chars = 0;
    budget.check_deadline()?;
    let layout_probe = SectionLayoutProbe::not_requested();
    let config_digest = raw_config_digest(config_bytes.as_deref());
    let mut files = Vec::new();
    for kind in ARTIFACT_DIRS {
        budget.check_deadline()?;
        budget.check_read_budget()?;
        let dir = root.dir().open_dir_checked(OsStr::new(kind), &|| {
            budget
                .check_deadline()
                .map_err(|e| std::io::Error::other(e.to_string()))
        });
        budget.check_deadline()?;
        let Some(dir) = dir.map_err(anchored_io)? else {
            continue;
        };
        if scan == SourceSetScan::LegacyIdentity {
            walk_legacy_source_set(dir, Path::new(kind), parse, budget, pool, &mut files)?;
            continue;
        }
        let entries = dir.entries_checked(&|| {
            budget
                .check_deadline()
                .map_err(|e| std::io::Error::other(e.to_string()))
        });
        budget.check_deadline()?;
        let mut entries = entries.map_err(anchored_io)?;
        loop {
            budget.check_deadline()?;
            let next = entries.next_checked(&|| {
                budget
                    .check_deadline()
                    .map_err(|e| std::io::Error::other(e.to_string()))
            });
            budget.check_deadline()?;
            let Some(name) = next else { break };
            let name = name.map_err(anchored_io)?;
            budget.check_deadline()?;
            if !name.as_encoded_bytes().ends_with(b".md") {
                continue;
            }
            read_anchored_candidate(
                &dir,
                &name,
                Path::new(kind),
                (SourceSetScan::Canonical, parse),
                budget,
                pool,
                &mut files,
            )?;
        }
    }
    files.sort_by(|a, b| a.relative_path.as_bytes().cmp(b.relative_path.as_bytes()));
    budget.check_deadline()?;
    let unusable = files
        .iter()
        .filter_map(|file| {
            file.diagnostic.as_ref().map(|d| UnusableSource {
                relative_path: file.relative_path.clone(),
                canonical_key: file.parsed.as_ref().map(|p| p.canonical_key.clone()),
                code: d.code,
                detail: d.detail.clone(),
            })
        })
        .collect();
    Ok(Pass {
        files,
        unusable,
        config_digest,
        config_disposition,
        config_bytes,
        body_prefix_chars,
        layout_probe,
    })
}

/// Read one anchored Markdown candidate into the pass.
///
/// The candidate cap, the per-document byte limit and every deadline gate
/// live here so both source-set protocols refuse over-budget input the
/// same way, before a partial census can be read as confirmed drift.
fn read_anchored_candidate(
    dir: &super::source_root::DirRead,
    name: &std::ffi::OsStr,
    parent: &Path,
    (scan, parse): (SourceSetScan, bool),
    budget: &mut PassBudget<'_>,
    pool: &'static RetainedPool,
    files: &mut Vec<PassFile>,
) -> Result<(), ConstellationError> {
    budget.check_deadline()?;
    budget.candidates += 1;
    if budget.candidates > budget.source_candidate_limit
        || budget.candidates > budget.operation_candidates_available
    {
        return Err(ConstellationError::SourceUnavailable {
            detail: "source or operation candidate limit exceeded".to_string(),
        });
    }
    let relative_path = parent
        .join(name)
        .to_str()
        .ok_or_else(|| ConstellationError::SourceUnavailable {
            detail: "artifact filename is not valid UTF-8".to_string(),
        })?
        .replace(std::path::MAIN_SEPARATOR, "/");
    budget.check_read_budget()?;
    budget.check_deadline()?;
    let file = dir.open_file_checked(name, &|| {
        budget
            .check_deadline()
            .map_err(|e| std::io::Error::other(e.to_string()))
    });
    budget.check_deadline()?;
    let file = file
        .map_err(anchored_io)?
        .ok_or_else(|| ConstellationError::SourceUnavailable {
            detail: format!("source disappeared during capture: {relative_path}"),
        })?;
    let bytes = budget.read_open_with_pool(&file, MAX_ARTIFACT_BYTES, pool)?;
    budget.check_deadline()?;
    let source_digest = sha256_hex(&bytes);
    budget.check_deadline()?;
    let legacy_bytes = (scan == SourceSetScan::LegacyIdentity && parse).then(|| bytes.clone());
    let (parsed, lexical, diagnostic) =
        match parse_read_artifact(&relative_path, bytes, source_digest.clone()) {
            Ok(CanonicalReadArtifact::Complete(artifact)) => {
                (if parse { Some(artifact) } else { None }, None, None)
            }
            Ok(CanonicalReadArtifact::InvalidLinks(artifact)) => {
                let diagnostic = artifact.link_diagnostic.clone();
                (
                    None,
                    if parse { Some(artifact) } else { None },
                    Some(diagnostic),
                )
            }
            Err(diagnostic) => (None, None, Some(diagnostic)),
        };
    budget.check_deadline()?;
    files.push(PassFile {
        relative_path,
        source_digest: Some(source_digest),
        parsed,
        legacy_bytes,
        lexical,
        diagnostic,
    });
    Ok(())
}

/// Reconstruct the 0.39.0 source set beneath one held kind directory.
///
/// Queue relative directory names and identities, not open descriptors.
/// Descend from the current directory when possible. For another branch,
/// reopen from the held kind directory one no-follow component at a time.
fn walk_legacy_source_set(
    dir: super::source_root::DirRead,
    kind: &Path,
    parse: bool,
    budget: &mut PassBudget<'_>,
    pool: &'static RetainedPool,
    files: &mut Vec<PassFile>,
) -> Result<(), ConstellationError> {
    use super::source_root::SourceEntryKind;

    let mut pending = vec![(PathBuf::new(), None)];
    let mut current = None;
    let mut current_path = PathBuf::new();
    while let Some((relative, expected)) = pending.pop() {
        let parent = kind.join(&relative);
        let (mut opened, remainder) = match relative.strip_prefix(&current_path) {
            Ok(remainder) => (current.take(), remainder),
            Err(_) => {
                drop(current.take());
                (None, relative.as_path())
            }
        };
        for component in remainder.components() {
            let dir = opened.as_ref().unwrap_or(&dir);
            let next = budget.anchored(|gate| dir.open_dir_checked(component.as_os_str(), gate))?;
            opened = Some(next.ok_or_else(|| ConstellationError::SourceUnavailable {
                detail: format!(
                    "source directory disappeared during capture: {}",
                    parent.display()
                ),
            })?);
        }
        let dir = opened.as_ref().unwrap_or(&dir);
        if let Some(expected) = expected
            && budget.anchored(|gate| {
                gate()?;
                dir.identity()
            })? != expected
        {
            return Err(ConstellationError::SourceUnavailable {
                detail: format!(
                    "source directory changed during capture, or the entry is on a different volume than its root: {}",
                    parent.display()
                ),
            });
        }
        let mut entries = budget.anchored(|gate| dir.entries_checked(gate))?;
        while let Some(name) = budget.anchored(|gate| entries.next_checked(gate).transpose())? {
            let entry = budget.anchored(|gate| dir.entry_kind_checked(&name, gate))?;
            match entry {
                SourceEntryKind::Symlink => {
                    return Err(ConstellationError::SourceUnavailable {
                        detail: format!(
                            "artifact source contains a symlink: {}",
                            parent.join(name).display()
                        ),
                    });
                }
                SourceEntryKind::Directory(identity) => {
                    pending.push((relative.join(name), Some(identity)));
                    continue;
                }
                _ if Path::new(&name).extension().and_then(|ext| ext.to_str()) != Some("md") => {
                    continue;
                }
                SourceEntryKind::Other => {
                    return Err(ConstellationError::SourceUnavailable {
                        detail: format!(
                            "artifact source is not a regular file: {}",
                            parent.join(name).display()
                        ),
                    });
                }
                SourceEntryKind::File => {}
            }
            read_anchored_candidate(
                dir,
                &name,
                &parent,
                (SourceSetScan::LegacyIdentity, parse),
                budget,
                pool,
                files,
            )?;
        }
        current = opened;
        current_path = relative;
    }
    Ok(())
}
fn anchored_semantic_pass(
    root: &super::source_root::OpenedSourceRoot,
    parse: bool,
    prepared: Option<&Arc<MetadataTokenizer>>,
    budget: &mut PassBudget<'_>,
) -> Result<Pass, ConstellationError> {
    let mut pass = anchored_pass(root, parse, SourceSetScan::Canonical, budget)
        .map_err(|failure| failure.error)?;
    budget.check_deadline()?;
    pass.body_prefix_chars = match pass.config_bytes.as_deref() {
        None => DEFAULT_BODY_PREFIX_CHARS,
        Some(bytes) => {
            let config = crate::workspace::init::decode_config(bytes).map_err(|error| {
                ConstellationError::SourceUnavailable {
                    detail: format!("invalid full config: {error}"),
                }
            })?;
            config
                .embedding
                .map_or(DEFAULT_BODY_PREFIX_CHARS, |embedding| embedding.chunk_size)
        }
    };
    budget.check_deadline()?;
    let layout_started = Instant::now();
    pass.layout_probe = SectionLayoutProbe::resolve(prepared);
    report_reconcile_timing("layout_resolution", layout_started, 1);
    budget.check_deadline()?;
    pass.config_digest = managed_config_digest(
        pass.config_bytes.as_deref(),
        &pass.layout_probe.layout().fingerprint(),
    );
    budget.check_deadline()?;
    Ok(pass)
}

/// Capture the registered root without probing a published index.
pub async fn capture_canonical_census_at_with_budget(
    request: &CaptureRequest,
    limits: CaptureLimits,
    operation: &mut CaptureBudget,
    root: &super::source_root::OpenedSourceRoot,
) -> Result<CanonicalSourceCapture, ConstellationError> {
    capture_canonical_census_at_with_budget_classified(request, limits, operation, root)
        .await
        .map_err(|failure| failure.error)
}

/// The registered-read variant preserves a typed classification for a config
/// probe failure without changing the public capture error contract.
pub(crate) async fn capture_canonical_census_at_with_budget_classified(
    request: &CaptureRequest,
    limits: CaptureLimits,
    operation: &mut CaptureBudget,
    root: &super::source_root::OpenedSourceRoot,
) -> Result<CanonicalSourceCapture, CaptureFailure> {
    capture_census_at_with_scan(request, limits, operation, root, SourceSetScan::Canonical).await
}

/// Capture the complete source set that legacy recovery has to compare.
///
/// Same two passes, same byte/config/aggregate/candidate caps, deadline
/// and no-follow rules as the canonical census. `SourceSetScan::LegacyIdentity`
/// reconstructs and retains the 0.39.0 nested Markdown set, so an
/// unchanged valid nested document is never mistaken for source drift and
/// an over-budget one is refused before any stage is retired.
/// Ordinary Constellation capture never takes this path.
pub async fn capture_legacy_recovery_census_at_with_budget(
    request: &CaptureRequest,
    limits: CaptureLimits,
    operation: &mut CaptureBudget,
    root: &super::source_root::OpenedSourceRoot,
) -> Result<CanonicalSourceCapture, ConstellationError> {
    capture_census_at_with_scan(
        request,
        limits,
        operation,
        root,
        SourceSetScan::LegacyIdentity,
    )
    .await
    .map_err(|failure| failure.error)
}

async fn capture_census_at_with_scan(
    request: &CaptureRequest,
    limits: CaptureLimits,
    operation: &mut CaptureBudget,
    root: &super::source_root::OpenedSourceRoot,
    scan: SourceSetScan,
) -> Result<CanonicalSourceCapture, CaptureFailure> {
    if !root.matches_request(&request.workspace) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "capture request does not match registered root".to_string(),
        }
        .into());
    }
    // The census window starts here, not at operation entry: one federated
    // operation shares its aggregate deadline across several sources, so
    // each source's capture is bounded by the outer budget's remaining time
    // instead of by time earlier sources already consumed. The outer
    // operation deadline still clamps the window, so an expired operation
    // fails closed exactly as before.
    let started = Instant::now();
    let outer_remaining = operation.deadline().saturating_duration_since(started);
    let duration = limits.budget.min(outer_remaining);
    for attempt in 1..=limits.max_attempts {
        let mut budget = PassBudget {
            read_bytes: &mut operation.read_bytes,
            source_bytes: 0,
            source_byte_limit: operation.source_byte_limit,
            read_byte_limit: operation.read_byte_limit,
            source_candidate_limit: operation.source_candidate_limit,
            operation_bytes_available: operation
                .operation_byte_limit
                .saturating_sub(operation.logical_bytes),
            operation_candidates_available: operation
                .operation_candidate_limit
                .saturating_sub(operation.candidates),
            candidates: 0,
            started,
            duration,
        };
        let first = anchored_pass(root, true, scan, &mut budget)?;
        let first_observation = verify_pass_raw_source_witness(
            operation.expected_raw_source_set_digest.as_deref(),
            &first,
            &|| budget.check_deadline(),
        )?;
        let logical_bytes = budget.source_bytes;
        let logical_candidates = budget.candidates;
        budget.source_bytes = 0;
        budget.candidates = 0;
        let second = anchored_pass(root, false, scan, &mut budget)?;
        verify_pass_observation_matches(first_observation.as_deref(), &second, &|| {
            budget.check_deadline()
        })?;
        if confirmed_passes(&first, &second, &budget)? {
            let result = assemble_canonical(root, request, first, scan, attempt, &budget)?;
            verify_raw_source_witness(
                operation.expected_raw_source_set_digest.as_deref(),
                result.source_set_digest(),
                || budget.check_deadline(),
            )?;
            budget.check_deadline()?;
            operation.logical_bytes += logical_bytes;
            operation.candidates += logical_candidates;
            return Ok(result);
        }
    }
    Err(busy(limits.max_attempts, started).into())
}

fn compute_raw_source_set_digest(
    pass: &Pass,
    config_digest: &str,
    is_unique: impl Fn(&str) -> bool,
    check: impl Fn() -> Result<(), ConstellationError>,
) -> Result<String, ConstellationError> {
    check()?;
    let mut digest = DigestBuilder::new("forgeplan.constellation.raw-source-set.v1");
    digest.field(b"source-set").field(config_digest.as_bytes());
    for file in &pass.files {
        check()?;
        digest
            .field(b"path")
            .field(file.relative_path.as_bytes())
            .field(file.source_digest.as_deref().unwrap_or("").as_bytes());
    }
    for unusable in &pass.unusable {
        check()?;
        digest
            .field(b"unusable")
            .field(unusable.relative_path.as_bytes())
            .field(unusable.code.as_str().as_bytes());
    }
    for file in &pass.files {
        check()?;
        if let Some(artifact) = &file.parsed
            && is_unique(&artifact.canonical_key)
        {
            digest
                .field(b"key")
                .field(artifact.canonical_key.as_bytes())
                .field(artifact.source_digest.as_bytes());
        }
    }
    let source_set_digest = digest.finish_hex();
    check()?;
    Ok(source_set_digest)
}

fn verify_raw_source_witness(
    expected: Option<&str>,
    observed: &str,
    check_capture_deadline: impl Fn() -> Result<(), ConstellationError>,
) -> Result<(), ConstellationError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    check_capture_deadline()?;
    if expected != observed {
        return Err(ConstellationError::SourceUnavailable {
            detail: "confirmed source census differs from the selected canonical basis".to_string(),
        });
    }
    Ok(())
}

fn raw_source_set_digest_for_pass(
    pass: &Pass,
    check: &dyn Fn() -> Result<(), ConstellationError>,
) -> Result<String, ConstellationError> {
    let mut keys = BTreeMap::<&str, usize>::new();
    for file in &pass.files {
        check()?;
        if let Some(artifact) = &file.parsed {
            *keys.entry(&artifact.canonical_key).or_default() += 1;
        }
    }
    let raw_config_digest = raw_config_digest(pass.config_bytes.as_deref());
    compute_raw_source_set_digest(
        pass,
        &raw_config_digest,
        |key| keys.get(key) == Some(&1),
        check,
    )
}

fn source_observation_digest(
    pass: &Pass,
    check: &dyn Fn() -> Result<(), ConstellationError>,
) -> Result<String, ConstellationError> {
    let raw_config_digest = raw_config_digest(pass.config_bytes.as_deref());
    compute_raw_source_set_digest(pass, &raw_config_digest, |_| false, check)
}

fn verify_pass_raw_source_witness(
    expected: Option<&str>,
    pass: &Pass,
    check: &dyn Fn() -> Result<(), ConstellationError>,
) -> Result<Option<String>, ConstellationError> {
    let Some(expected) = expected else {
        return Ok(None);
    };
    let observed = raw_source_set_digest_for_pass(pass, check)?;
    verify_raw_source_witness(Some(expected), &observed, check)?;
    source_observation_digest(pass, check).map(Some)
}

fn verify_pass_observation_matches(
    expected_observation: Option<&str>,
    pass: &Pass,
    check: &dyn Fn() -> Result<(), ConstellationError>,
) -> Result<(), ConstellationError> {
    let Some(expected_observation) = expected_observation else {
        return Ok(());
    };
    let observed = source_observation_digest(pass, check)?;
    if observed != expected_observation {
        return Err(ConstellationError::SourceUnavailable {
            detail: "confirmed source census differs from the selected canonical basis".to_string(),
        });
    }
    Ok(())
}

fn assemble_canonical(
    root: &super::source_root::OpenedSourceRoot,
    request: &CaptureRequest,
    mut pass: Pass,
    scan: SourceSetScan,
    attempts: u32,
    budget: &PassBudget<'_>,
) -> Result<CanonicalSourceCapture, ConstellationError> {
    budget.check_deadline()?;
    let mut keys = BTreeMap::<String, Vec<String>>::new();
    for file in &pass.files {
        budget.check_deadline()?;
        if let Some(artifact) = &file.parsed {
            keys.entry(artifact.canonical_key.clone())
                .or_default()
                .push(file.relative_path.clone());
        }
    }
    let raw_config_digest = raw_config_digest(pass.config_bytes.as_deref());
    let source_set_digest = compute_raw_source_set_digest(
        &pass,
        &raw_config_digest,
        |key| keys.get(key).is_some_and(|paths| paths.len() == 1),
        || budget.check_deadline(),
    )?;
    let enumerated_paths = pass
        .files
        .iter()
        .map(|file| file.relative_path.clone())
        .collect::<Vec<_>>();
    let path_digests = pass
        .files
        .iter_mut()
        .map(|file| file.source_digest.take())
        .collect();
    let legacy_inputs = if scan == SourceSetScan::LegacyIdentity {
        let bytes = pass
            .files
            .iter_mut()
            .map(|file| {
                file.legacy_bytes
                    .take()
                    .ok_or_else(|| ConstellationError::SourceUnavailable {
                        detail: "confirmed legacy census is missing raw input".to_string(),
                    })
            })
            .collect::<Result<_, _>>()?;
        let deadline = budget
            .started
            .checked_add(budget.duration)
            .unwrap_or(budget.started);
        Some((deadline, bytes))
    } else {
        None
    };
    let mut artifacts = Vec::new();
    let mut conflicts = Vec::new();
    let mut lexical_invalid_links = Vec::new();
    let mut diagnostics = Vec::new();
    for file in &mut pass.files {
        budget.check_deadline()?;
        if let Some(artifact) = file.lexical.take() {
            lexical_invalid_links.push(Arc::new(artifact));
        }
        let Some(artifact) = file.parsed.take() else {
            continue;
        };
        if let Some(paths) = keys
            .get(&artifact.canonical_key)
            .filter(|paths| paths.len() > 1)
        {
            pass.unusable.push(UnusableSource {
                relative_path: file.relative_path.clone(),
                canonical_key: Some(artifact.canonical_key.clone()),
                code: DiagnosticCode::IdentityCollision,
                detail: format!("canonical identity has {} claimants", paths.len()),
            });
            conflicts.push(Arc::new(artifact));
        } else {
            diagnostics.extend(artifact.diagnostics.iter().cloned());
            artifacts.push(Arc::new(artifact));
        }
    }
    artifacts.sort_by(|a, b| a.canonical_key.cmp(&b.canonical_key));
    conflicts.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    pass.unusable
        .sort_by(|a, b| a.relative_path.as_bytes().cmp(b.relative_path.as_bytes()));
    budget.check_deadline()?;
    diagnostics.extend(
        pass.unusable.iter().map(|u| {
            SourceDiagnostic::for_source(u.code, u.relative_path.clone(), u.detail.clone())
        }),
    );
    let coverage = Coverage {
        expected: enumerated_paths.len(),
        read: artifacts.len(),
        invalid: pass
            .unusable
            .iter()
            .filter(|u| {
                matches!(
                    u.code,
                    DiagnosticCode::UnreadableSource | DiagnosticCode::InvalidLinks
                )
            })
            .count(),
        unavailable: pass
            .unusable
            .iter()
            .filter(|u| u.code == DiagnosticCode::MissingIdentity)
            .count(),
        excluded: pass
            .unusable
            .iter()
            .filter(|u| u.code == DiagnosticCode::IdentityCollision)
            .count(),
    };
    Ok(CanonicalSourceCapture {
        root: root.clone(),
        workspace: request.workspace.clone(),
        evaluated_at: rfc3339_now(),
        source_set_digest,
        config_digest: pass.config_digest,
        config_disposition: pass.config_disposition,
        config_bytes: pass.config_bytes,
        artifacts,
        conflict_artifacts: conflicts,
        lexical_invalid_links,
        unusable: pass.unusable,
        enumerated_paths,
        path_digests,
        legacy_inputs,
        coverage,
        diagnostics,
        attempts,
    })
}

/// One immutable, confirmed capture of the canonical source.
#[derive(Debug, Clone)]
pub struct CapturedSourceView {
    /// The `.forgeplan` directory that was read.
    pub workspace: PathBuf,
    pub checkout_id: String,
    pub index_epoch: u64,
    /// Identity of this capture. Two captures of identical bytes at
    /// different instants get different ids.
    pub snapshot_id: String,
    pub evaluated_at: String,
    /// SHA-256 over the versioned domain, the config digest, and every
    /// length-prefixed sorted `(relativePath, sourceDigest)` pair.
    pub source_set_digest: String,
    pub config_digest: String,
    /// Confirmed presence; absent config is not the same as invalid config.
    pub config_disposition: ConfigDisposition,
    /// The section layout this capture measured its windows under.
    ///
    /// Held for the capture's life alongside the tokenizer below, and never
    /// re-derived per artifact. Its `max_tokens == 0` form is the fingerprinted
    /// `semantic_unavailable` state, and in that state `sections` is exactly
    /// empty — never a character-window substitute under the previous layout's
    /// identity.
    pub layout: crate::embed::tokenizer::SectionLayout,
    /// The one tokenizer every window in this capture was measured with.
    ///
    /// `None` exactly when [`Self::layout`] is unavailable; the two are set
    /// together by construction, because a section set without a tokenizer
    /// could not have been produced in the first place.
    pub tokenizer: Option<Arc<crate::embed::tokenizer::MetadataTokenizer>>,
    /// Prefix budget read from the same confirmed configuration bytes.
    ///
    /// **Artifact rows only.** It never clips a section window: those are cut
    /// in tokens by the layout above. It stays a field because the artifact
    /// vector is still prefix-bounded and every consumer that builds one needs
    /// it.
    pub body_prefix_chars: usize,
    /// Parsed artifacts, sorted by canonical key, sharing their bytes by
    /// `Arc`.
    pub artifacts: Vec<Arc<ParsedArtifact>>,
    /// All claimants of collided keys, sorted by path. They are never rows.
    pub conflict_artifacts: Vec<Arc<ParsedArtifact>>,
    /// Deterministic section rows derived from `artifacts` — parent key
    /// sorted, then ordinal. One row per section per captured artifact,
    /// always at least one per artifact; this is the sections table's
    /// projection of the same confirmed bytes.
    pub sections: Vec<CapturedSection>,
    /// Durable source records, sorted by relative path.
    pub entries: Vec<SourceEntry>,
    /// Enumerated paths that produced no current row.
    pub unusable: Vec<UnusableSource>,
    /// Every path the two passes saw, sorted. This is what tells "absent"
    /// from "could not read" — the difference between a delete and a
    /// diagnostic.
    pub enumerated_paths: Vec<String>,
    pub coverage: Coverage,
    pub diagnostics: Vec<SourceDiagnostic>,
    /// Whether the two passes agreed. `false` would mean the caller received
    /// a stale view that must not be treated as current.
    pub confirmed: bool,
    pub filesystem_support: FilesystemSupport,
    pub attempts: u32,
}

pub(crate) fn canonical_capture_matches(
    semantic: &CapturedSourceView,
    canonical: &CapturedSourceView,
) -> bool {
    semantic.confirmed
        && canonical.confirmed
        && semantic.workspace == canonical.workspace
        && semantic.checkout_id == canonical.checkout_id
        && semantic.index_epoch == canonical.index_epoch
        && semantic.source_set_digest == canonical.source_set_digest
        && semantic.config_digest == canonical.config_digest
        && semantic.config_disposition == canonical.config_disposition
        && semantic.layout.fingerprint() == canonical.layout.fingerprint()
        && semantic.body_prefix_chars == canonical.body_prefix_chars
        && semantic.enumerated_paths == canonical.enumerated_paths
        && semantic.coverage == canonical.coverage
        && semantic.unusable == canonical.unusable
        && semantic.diagnostics == canonical.diagnostics
        && semantic.entries.len() == canonical.entries.len()
        && semantic
            .entries
            .iter()
            .zip(&canonical.entries)
            .all(|(left, right)| {
                left.canonical_key == right.canonical_key
                    && left.relative_path == right.relative_path
                    && left.checkout_id == right.checkout_id
                    && left.index_epoch == right.index_epoch
                    && left.incarnation == right.incarnation
                    && left.row_revision == right.row_revision
                    && left.source_digest == right.source_digest
                    && left.input_digest == right.input_digest
                    && left.profile_id == right.profile_id
                    && left.semantic_state == right.semantic_state
                    && left.diagnostic_codes == right.diagnostic_codes
            })
        && semantic.artifact_inventory_matches(canonical)
}

impl CapturedSourceView {
    fn artifact_inventory_matches(&self, other: &Self) -> bool {
        self.artifacts.len() == other.artifacts.len()
            && self.conflict_artifacts.len() == other.conflict_artifacts.len()
            && self
                .artifacts
                .iter()
                .zip(&other.artifacts)
                .all(|(left, right)| {
                    left.canonical_key == right.canonical_key
                        && left.relative_path == right.relative_path
                        && left.source_digest == right.source_digest
                        && left.input_digest == right.input_digest
                        && left.identity == right.identity
                        && left.diagnostics == right.diagnostics
                })
            && self
                .conflict_artifacts
                .iter()
                .zip(&other.conflict_artifacts)
                .all(|(left, right)| {
                    left.canonical_key == right.canonical_key
                        && left.relative_path == right.relative_path
                        && left.source_digest == right.source_digest
                        && left.identity == right.identity
                        && left.diagnostics == right.diagnostics
                })
    }

    /// Look up one parsed artifact by canonical key.
    pub fn artifact(&self, canonical_key: &str) -> Option<&ParsedArtifact> {
        // `artifacts` holds `Arc<ParsedArtifact>`; the public accessor hands
        // out a plain reference rather than leaking the `Arc`.
        self.artifacts
            .iter()
            .find(|a| a.canonical_key == canonical_key)
            .map(|artifact| artifact.as_ref())
    }

    /// Look up one captured section by its deterministic key
    /// (`"{parent}#s{ordinal}"`).
    pub fn section(&self, canonical_key: &str) -> Option<&CapturedSection> {
        self.sections
            .iter()
            .find(|s| s.canonical_key == canonical_key)
    }

    /// The captured sections of one artifact, in ordinal order.
    pub fn sections_of(&self, parent_key: &str) -> impl Iterator<Item = &CapturedSection> {
        self.sections
            .iter()
            .filter(move |s| s.parent_key == parent_key)
    }

    /// The token budgets this capture's windows obey.
    ///
    /// Resolved once and shared: capture, digests, admission and worker
    /// recovery all read the same numbers rather than each re-deriving them
    /// from the layout, which is how a window and the encoder could disagree
    /// about the limit.
    pub fn token_budgets(
        &self,
    ) -> Result<crate::embed::tokenizer::TokenBudgets, ConstellationError> {
        crate::embed::tokenizer::TokenBudgets::resolve(&self.layout).map_err(|e| {
            ConstellationError::Io {
                detail: format!(
                    "the section layout {} has no usable token budget: {e}",
                    self.layout.fingerprint()
                ),
            }
        })
    }

    /// The one tokenizer and the budgets together, or why neither exists.
    ///
    /// The single accessor every window and input call goes through, so no
    /// caller can accidentally build a section input against a different
    /// layout from the one that measured the window.
    pub fn section_layout(
        &self,
    ) -> Result<
        (
            &crate::embed::tokenizer::MetadataTokenizer,
            crate::embed::tokenizer::TokenBudgets,
        ),
        ConstellationError,
    > {
        let tokenizer = self.tokenizer.as_deref().ok_or_else(|| ConstellationError::Io {
            detail: format!(
                "this capture has no tokenizer; its layout is `{}` and it publishes no semantic \
                 sections",
                self.layout.fingerprint()
            ),
        })?;
        Ok((tokenizer, self.token_budgets()?))
    }

    /// The captured input text a tokenizer would receive for one section —
    /// exactly the string its `input_digest` was hashed over.
    ///
    /// **No `body_prefix_chars`.** The window arriving here was already cut in
    /// tokens by this capture's layout; clipping it again by characters would
    /// reintroduce the second, unrelated budget this contract removes, and the
    /// mismatch between a capture-time budget and a later re-read of the config
    /// is the shape of bug that loses a tail silently.
    pub fn section_input(&self, section: &CapturedSection) -> Result<String, ConstellationError> {
        let (tokenizer, budgets) = self.section_layout()?;
        let title = self
            .artifact(&section.parent_key)
            .map(|a| a.title.as_str())
            .unwrap_or_default();
        section_input_text(
            tokenizer,
            &budgets,
            title,
            section.heading.as_deref(),
            &section.content,
        )
        .map_err(|e| ConstellationError::Io {
            detail: format!(
                "cannot build the embedding input for section {}: {e}",
                section.canonical_key
            ),
        })
    }

    /// Whether an enumerated path failed to become a current row.
    pub fn is_unusable(&self, relative_path: &str) -> bool {
        self.unusable
            .iter()
            .any(|u| u.relative_path == relative_path)
    }

    /// Whether this capture is a complete observation of the corpus.
    pub fn is_complete(&self) -> bool {
        self.coverage.is_complete()
    }

    /// A collision-only census proves every enumerated path was observed.
    pub fn diagnostic_inventory(&self) -> Option<Vec<super::manifest::ConflictSource>> {
        use std::collections::{BTreeMap, BTreeSet};
        if !self.confirmed
            || self.coverage.invalid != 0
            || self.coverage.unavailable != 0
            || self.coverage.excluded == 0
            || self.coverage.read != self.entries.len()
            || self.artifacts.len() != self.entries.len()
            || self.coverage.excluded != self.conflict_artifacts.len()
            || self.unusable.len() != self.conflict_artifacts.len()
            || self
                .unusable
                .iter()
                .any(|u| u.code != DiagnosticCode::IdentityCollision)
        {
            return None;
        }
        let mut paths = BTreeSet::new();
        let mut keys = BTreeMap::<&str, usize>::new();
        let mut unique_keys = BTreeSet::new();
        for entry in &self.entries {
            if !paths.insert(entry.relative_path.as_str())
                || !unique_keys.insert(entry.canonical_key.as_str())
                || !self.artifacts.iter().any(|artifact| {
                    artifact.relative_path == entry.relative_path
                        && artifact.canonical_key == entry.canonical_key
                        && artifact.source_digest == entry.source_digest
                })
            {
                return None;
            }
        }
        let mut inventory = Vec::with_capacity(self.conflict_artifacts.len());
        for artifact in &self.conflict_artifacts {
            if !paths.insert(artifact.relative_path.as_str())
                || !self.unusable.iter().any(|u| {
                    u.relative_path == artifact.relative_path
                        && u.canonical_key.as_deref() == Some(artifact.canonical_key.as_str())
                })
                || self
                    .entries
                    .iter()
                    .any(|e| e.canonical_key == artifact.canonical_key)
            {
                return None;
            }
            *keys.entry(&artifact.canonical_key).or_default() += 1;
            inventory.push(super::manifest::ConflictSource {
                relative_path: artifact.relative_path.clone(),
                canonical_key: artifact.canonical_key.clone(),
                display_id: artifact.display_id.clone(),
                title: artifact.title.clone(),
                source_digest: artifact.source_digest.clone(),
                declared_outgoing: artifact.outgoing.iter().cloned().collect(),
            });
        }
        let enumerated: BTreeSet<_> = self.enumerated_paths.iter().map(String::as_str).collect();
        if keys.values().any(|count| *count < 2)
            || enumerated.len() != self.enumerated_paths.len()
            || enumerated != paths
            || paths.len() != self.coverage.expected
        {
            return None;
        }
        inventory.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        Some(inventory)
    }

    /// Build the generation manifest this capture would publish, given the
    /// table versions its commits produced.
    ///
    /// Deliberately a *draft*: the descriptor still has to be built and the
    /// publication acknowledged. Nothing here is on disk yet.
    pub fn to_generation_draft(
        &self,
        generation_id: &str,
        table_versions: TableVersions,
    ) -> GenerationManifest {
        GenerationManifest::from_capture(self, generation_id, table_versions)
    }
}

/// What a capture continues its durable identity from.
///
/// Two carriers, one meaning: the **identity records** of the previous
/// observation. Both spellings answer the same two questions — what did the
/// last row for this key look like, and was it retired by a confirmed delete?
///
/// The distinction is *who holds the record*, not what it means. A read-side
/// caller keeps the whole previous view in memory. Production has no such
/// view: the bytes are gone and only the published manifest survives, so its
/// `source_entries` and `tombstones` are the baseline. Reusing one derivation
/// for both is the point — two carriers must never become two identity
/// schemes.
#[derive(Debug, Clone)]
pub enum PreviousObservation {
    /// A previous confirmed capture, held whole.
    Capture(Arc<CapturedSourceView>),
    /// The generation manifest `CURRENT` selects.
    Manifest(Arc<GenerationManifest>),
}

impl PreviousObservation {
    /// The rows the previous observation published, by canonical key.
    pub fn entries(&self) -> &[SourceEntry] {
        match self {
            Self::Capture(view) => &view.entries,
            Self::Manifest(manifest) => &manifest.source_entries,
        }
    }

    /// The incarnations a confirmed delete retired, as `(canonical key,
    /// incarnation)` pairs.
    ///
    /// A capture view carries no tombstones of its own: absence is only ever
    /// *confirmed* by a reconcile that compared two published sets, and the
    /// manifest is where that verdict is durable. Empty for a view, by
    /// construction rather than by a default nobody set.
    pub fn retired(&self) -> impl Iterator<Item = (&str, u64)> {
        let manifest = match self {
            Self::Capture(_) => None,
            Self::Manifest(manifest) => Some(manifest.as_ref()),
        };
        manifest.into_iter().flat_map(|m| {
            m.tombstones
                .iter()
                .map(|t| (t.canonical_key.as_str(), t.incarnation))
                .chain(m.identity_retirements.iter().map(|(k, v)| (k.as_str(), *v)))
        })
    }
}

/// Request for one capture.
#[derive(Debug, Clone)]
pub struct CaptureRequest {
    /// The `.forgeplan` directory of the workspace to read.
    pub workspace: PathBuf,
    /// Previous durable observation, used to derive `incarnation` and
    /// `row_revision`. Without it every artifact is observed for the first
    /// time.
    pub previous: Option<PreviousObservation>,
}

impl CaptureRequest {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            previous: None,
        }
    }

    /// Attach the previous confirmed capture as the incarnation baseline.
    pub fn with_previous(mut self, previous: Arc<CapturedSourceView>) -> Self {
        self.previous = Some(PreviousObservation::Capture(previous));
        self
    }

    /// Attach the published manifest as the incarnation baseline.
    ///
    /// This is what production capture uses. Without it every production pass
    /// re-observed the corpus from nothing: `incarnation` and `row_revision`
    /// came back as `1` on every run, so a delete followed by a recreate with
    /// identical bytes reproduced the retired row's identity exactly and the
    /// splice preserved a vector bound to a document that had been deleted.
    pub fn with_published_manifest(mut self, manifest: Arc<GenerationManifest>) -> Self {
        self.previous = Some(PreviousObservation::Manifest(manifest));
        self
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Parse one artifact file into its full typed projection.
///
/// The bytes have already been read; this never touches the filesystem, which
/// is what lets the control pass skip parsing entirely.
pub fn parse_artifact_file(
    relative_path: &str,
    raw_bytes: Arc<[u8]>,
    body_prefix_chars: usize,
) -> Result<ParsedArtifact, SourceDiagnostic> {
    let raw_bytes = CapturedBytes(Arc::new(PayloadBacking {
        storage: PayloadStorage::External(raw_bytes),
        _reservation: RetainedReservation::default(),
    }));
    parse_captured_artifact(relative_path, raw_bytes, body_prefix_chars)
}

/// Parse metered bytes without discarding their retained-payload reservation.
pub fn parse_captured_artifact(
    relative_path: &str,
    raw_bytes: CapturedBytes,
    body_prefix_chars: usize,
) -> Result<ParsedArtifact, SourceDiagnostic> {
    Ok(parse_canonical_captured_artifact(relative_path, raw_bytes)?
        .into_configured(body_prefix_chars))
}

/// Parse metered canonical bytes without applying an embedding or index binding.
pub(crate) fn parse_canonical_captured_artifact(
    relative_path: &str,
    raw_bytes: CapturedBytes,
) -> Result<CanonicalArtifact, SourceDiagnostic> {
    let source_digest = sha256_hex(&raw_bytes);
    parse_canonical_artifact(relative_path, raw_bytes, source_digest)
}

/// Parse retained bytes for lexical reads, preserving malformed-link text.
pub(crate) fn parse_read_captured_artifact(
    relative_path: &str,
    raw_bytes: CapturedBytes,
) -> Result<CanonicalReadArtifact, SourceDiagnostic> {
    let source_digest = sha256_hex(&raw_bytes);
    parse_read_artifact(relative_path, raw_bytes, source_digest)
}

fn parse_canonical_artifact(
    relative_path: &str,
    raw_bytes: CapturedBytes,
    source_digest: String,
) -> Result<CanonicalArtifact, SourceDiagnostic> {
    match parse_read_artifact(relative_path, raw_bytes, source_digest)? {
        CanonicalReadArtifact::Complete(artifact) => Ok(artifact),
        CanonicalReadArtifact::InvalidLinks(artifact) => Err(artifact.link_diagnostic),
    }
}

fn parse_read_artifact(
    relative_path: &str,
    mut raw_bytes: CapturedBytes,
    source_digest: String,
) -> Result<CanonicalReadArtifact, SourceDiagnostic> {
    if let Some(backing) = Arc::get_mut(&mut raw_bytes.0)
        && matches!(&backing.storage, PayloadStorage::Managed(_))
    {
        let PayloadStorage::Managed(bytes) =
            std::mem::replace(&mut backing.storage, PayloadStorage::Managed(Vec::new()))
        else {
            unreachable!("storage was checked as managed");
        };
        let text = String::from_utf8(bytes).map_err(|error| {
            SourceDiagnostic::for_source(
                DiagnosticCode::UnreadableSource,
                relative_path,
                format!("canonical bytes are not valid UTF-8: {error}"),
            )
        })?;
        backing.storage = PayloadStorage::ManagedText(text);
    }
    let text = match &raw_bytes.0.storage {
        PayloadStorage::ManagedText(text) => text.as_str(),
        _ => std::str::from_utf8(&raw_bytes).map_err(|e| {
            SourceDiagnostic::for_source(
                DiagnosticCode::UnreadableSource,
                relative_path,
                format!("canonical bytes are not valid UTF-8: {e}"),
            )
        })?,
    };

    let (fm, body) = frontmatter::parse_frontmatter_borrowed(text).map_err(|e| {
        SourceDiagnostic::for_source(
            DiagnosticCode::UnreadableSource,
            relative_path,
            format!("frontmatter did not parse: {e}"),
        )
    })?;

    let mut diagnostics = Vec::new();

    let directory = relative_path
        .split_once('/')
        .map(|(directory, _)| directory)
        .ok_or_else(|| {
            SourceDiagnostic::for_source(
                DiagnosticCode::UnreadableSource,
                relative_path,
                "artifact path has no canonical kind directory",
            )
        })?;
    let kind_raw = match fm.get("kind") {
        None => crate::artifact::types::ArtifactKind::from_dir_name(directory)
            .map(|(_, kind_name)| kind_name.to_string())
            .ok_or_else(|| {
                SourceDiagnostic::for_source(
                    DiagnosticCode::UnreadableSource,
                    relative_path,
                    "missing `kind` cannot be inferred from an unknown artifact directory",
                )
            })?,
        Some(value) => {
            let declared = value.as_str().ok_or_else(|| {
                SourceDiagnostic::for_source(
                    DiagnosticCode::UnreadableSource,
                    relative_path,
                    "`kind` must be a non-empty artifact kind string",
                )
            })?;
            if declared.is_empty() {
                return Err(SourceDiagnostic::for_source(
                    DiagnosticCode::UnreadableSource,
                    relative_path,
                    "`kind` must be a non-empty artifact kind string",
                ));
            }
            let parsed = declared.parse::<ArtifactKind>().map_err(|_| {
                SourceDiagnostic::for_source(
                    DiagnosticCode::UnreadableSource,
                    relative_path,
                    format!("`kind: {declared}` is not an artifact kind"),
                )
            })?;
            if parsed.dir_name() != directory {
                return Err(SourceDiagnostic::for_source(
                    DiagnosticCode::UnreadableSource,
                    relative_path,
                    format!("declared kind `{declared}` does not match directory `{directory}`"),
                ));
            }
            declared.to_string()
        }
    };

    // ADR-030: the declared slug is the canonical key when it is one — a
    // minted key (SPEC-009) or a grandfathered slug (SPEC-005). Never guess
    // a key from the title — two artifacts can share one.
    let identity = IdentityTriple {
        slug: frontmatter::slug_from_frontmatter(&fm)
            .filter(|s| crate::artifact::types::is_canonical_key(s))
            .map(str::to_string),
        predicted_number: frontmatter::predicted_number_from_frontmatter(&fm),
        assigned_number: frontmatter::assigned_number_from_frontmatter(&fm),
    };
    let declared_id = string_field(&fm, "id");
    let canonical_key = match (&identity.slug, declared_id.as_ref()) {
        (Some(slug), _) => slug.clone(),
        (None, Some(id)) => id.clone(),
        (None, None) => {
            let stem = relative_path
                .rsplit('/')
                .next()
                .and_then(|f| f.strip_suffix(".md"))
                .unwrap_or(relative_path)
                .to_string();
            diagnostics.push(SourceDiagnostic::for_source(
                DiagnosticCode::MissingIdentity,
                relative_path,
                "frontmatter declares neither `slug` nor `id`; canonical key taken from the filename",
            ));
            stem
        }
    };
    let display_id = declared_id.unwrap_or_else(|| canonical_key.clone());

    let title = string_field(&fm, "title").unwrap_or_default();
    let status = string_field(&fm, "status").unwrap_or_default();
    let depth = string_field(&fm, "depth");
    let author = frontmatter::author_from_frontmatter(&fm);
    let parent_epic = string_field(&fm, "parent_epic");
    let valid_until = string_field(&fm, "valid_until");
    // Old templates use `created` / `updated`, sometimes with date precision
    // only. Keep that exact source value; explicit current fields (even null)
    // win, and neither cache timestamps nor filesystem times fill gaps.
    let created_at = string_field(
        &fm,
        if fm.contains_key("created_at") {
            "created_at"
        } else {
            "created"
        },
    );
    let updated_at = string_field(
        &fm,
        if fm.contains_key("updated_at") {
            "updated_at"
        } else {
            "updated"
        },
    );

    let mut tags = frontmatter::tags_from_frontmatter(&fm);
    tags.sort();
    tags.dedup();

    let links = extract_outgoing(&fm, relative_path);

    let body = CapturedText {
        backing: raw_bytes.clone(),
        range: text.len() - body.len()..text.len(),
    };
    let (outgoing, link_diagnostics) = match links {
        Ok(links) => links,
        Err(link_diagnostic) => {
            return Ok(CanonicalReadArtifact::InvalidLinks(LexicalArtifact {
                canonical_key,
                display_id,
                kind: kind_raw,
                status,
                title,
                body,
                depth,
                author,
                parent_epic,
                valid_until,
                created_at,
                updated_at,
                tags,
                identity,
                frontmatter: fm,
                relative_path: relative_path.to_string(),
                raw_bytes,
                source_digest,
                diagnostics,
                link_diagnostic,
            }));
        }
    };
    diagnostics.extend(link_diagnostics);

    Ok(CanonicalReadArtifact::Complete(CanonicalArtifact {
        canonical_key,
        display_id,
        kind: kind_raw,
        status,
        title,
        body,
        depth,
        author,
        parent_epic,
        valid_until,
        created_at,
        updated_at,
        tags,
        identity,
        frontmatter: fm,
        relative_path: relative_path.to_string(),
        outgoing,
        raw_bytes,
        source_digest,
        diagnostics,
    }))
}

/// Read a scalar frontmatter field. An explicit YAML `null` and an absent
/// key are both `None` — neither becomes an empty string, and neither is
/// back-filled with a current timestamp.
fn string_field(fm: &Frontmatter, key: &str) -> Option<String> {
    fm.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

/// Extract the exact outgoing set from a `links:` block.
///
/// Malformed entries make the whole source unusable: a partial edge set must
/// never be published. Duplicate valid edges collapse into the set and retain
/// a diagnostic without making the source incomplete.
fn extract_outgoing(
    fm: &Frontmatter,
    relative_path: &str,
) -> Result<(BTreeSet<OutgoingEdge>, Vec<SourceDiagnostic>), SourceDiagnostic> {
    let mut edges = BTreeSet::new();
    let mut diagnostics = Vec::new();

    let Some(value) = fm.get("links") else {
        return Ok((edges, diagnostics));
    };
    let serde_yaml::Value::Sequence(seq) = value else {
        return Err(SourceDiagnostic::for_source(
            DiagnosticCode::InvalidLinks,
            relative_path,
            "frontmatter `links:` is present but is not a sequence",
        ));
    };

    for (index, item) in seq.iter().enumerate() {
        let serde_yaml::Value::Mapping(map) = item else {
            return Err(SourceDiagnostic::for_source(
                DiagnosticCode::InvalidLinks,
                relative_path,
                format!("links[{index}] is not a mapping"),
            ));
        };
        let target = map
            .get(serde_yaml::Value::String("target".to_string()))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let relation = map
            .get(serde_yaml::Value::String("relation".to_string()))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (target, relation) {
            (Some(t), Some(r)) => {
                if !edges.insert(OutgoingEdge::new(t, r)) {
                    diagnostics.push(SourceDiagnostic::for_source(
                        DiagnosticCode::InvalidLinks,
                        relative_path,
                        format!("links[{index}] duplicates the edge {t} --{r}-->"),
                    ));
                }
            }
            (target, _relation) => {
                let missing = if target.is_none() {
                    "target"
                } else {
                    "relation"
                };
                return Err(SourceDiagnostic::for_source(
                    DiagnosticCode::InvalidLinks,
                    relative_path,
                    format!("links[{index}] is missing `{missing}`"),
                ));
            }
        }
    }

    Ok((edges, diagnostics))
}

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

/// One file's observation within a single pass.
struct PassFile {
    relative_path: String,
    source_digest: Option<String>,
    legacy_bytes: Option<CapturedBytes>,
    parsed: Option<CanonicalArtifact>,
    lexical: Option<LexicalArtifact>,
    diagnostic: Option<SourceDiagnostic>,
}

/// The result of one full enumerate + bytes + config pass.
struct Pass {
    files: Vec<PassFile>,
    unusable: Vec<UnusableSource>,
    config_digest: String,
    config_disposition: ConfigDisposition,
    config_bytes: Option<CapturedBytes>,
    /// The `embedding.chunk_size` the config resolved to. **Artifact rows
    /// only** — section windows are cut in tokens by `layout_probe`, and a
    /// window re-clipped by this character budget is the double budget this
    /// contract removes.
    body_prefix_chars: usize,
    /// The resolved section layout, carried on the pass so the windows are
    /// measured against the layout the digest already names.
    layout_probe: SectionLayoutProbe,
}

impl Pass {
    /// Whether this pass observed exactly the same source set as `other`.
    ///
    /// Path sets and **all** digests must agree, plus the config and — now —
    /// the **section layout fingerprint**. The layout check is explicit rather
    /// than riding on `config_digest` alone so the reason a pass disagreed is
    /// visible here: a cache that gained or lost tokenizer metadata between
    /// the two passes is a different observation, not a stable one.
    ///
    /// Parsed content is deliberately not compared: identical bytes parse
    /// identically, so a second parse would be pure cost.
    fn agrees_with(&self, other: &Pass) -> bool {
        if self.config_digest != other.config_digest
            || self.config_disposition != other.config_disposition
            || self.files.len() != other.files.len()
            || self.layout_probe.layout().fingerprint() != other.layout_probe.layout().fingerprint()
            || self.body_prefix_chars != other.body_prefix_chars
        {
            return false;
        }
        self.files.iter().zip(&other.files).all(|(a, b)| {
            a.relative_path == b.relative_path
                && a.source_digest == b.source_digest
                && a.diagnostic.as_ref().map(|d| d.code) == b.diagnostic.as_ref().map(|d| d.code)
        })
    }
}

/// Capture the canonical source under the stable-capture criterion.
///
/// # Errors
///
/// [`ConstellationError::SourceBusy`] when the source is still moving after
/// the attempt and budget limits. That is not a defect of the workspace: the
/// old view simply is not current, and no row is deleted because of it.
///
/// [`ConstellationError::Io`] when the config or an artifact directory could
/// not be read at all.
pub async fn capture_source(
    request: &CaptureRequest,
    limits: CaptureLimits,
) -> Result<CapturedSourceView, ConstellationError> {
    let mut budget = CaptureBudget {
        duration: limits.budget,
        ..CaptureBudget::default()
    };
    capture_source_with_budget(request, limits, &mut budget).await
}

/// Capture using the same operation accounting as other sources.
pub async fn capture_source_with_budget(
    request: &CaptureRequest,
    limits: CaptureLimits,
    budget: &mut CaptureBudget,
) -> Result<CapturedSourceView, ConstellationError> {
    capture_with_mode(request, limits, CaptureMode::Semantic, budget).await
}
/// Capture a semantic view from a held source root and caller-verified index identity.
pub(crate) async fn capture_source_at_with_budget(
    request: &CaptureRequest,
    limits: CaptureLimits,
    budget: &mut CaptureBudget,
    root: &super::source_root::OpenedSourceRoot,
    checkout_id: &str,
    index_epoch: u64,
    filesystem_support: FilesystemSupport,
) -> Result<CapturedSourceView, ConstellationError> {
    capture_source_at_with_mode_and_budget(
        request,
        limits,
        budget,
        RootedCaptureOptions::new(
            root,
            checkout_id,
            index_epoch,
            filesystem_support,
            CaptureMode::Semantic,
        ),
    )
    .await
}

/// Capture a rooted view without deriving semantic sections when the caller
/// only needs to revalidate the canonical source and its resolved layout.
pub(crate) async fn capture_source_at_with_mode_and_budget(
    request: &CaptureRequest,
    limits: CaptureLimits,
    budget: &mut CaptureBudget,
    rooted: RootedCaptureOptions<'_>,
) -> Result<CapturedSourceView, ConstellationError> {
    let RootedCaptureOptions {
        root,
        checkout_id,
        index_epoch,
        filesystem_support,
        mode,
    } = rooted;
    if !root.matches_request(&request.workspace) || checkout_id.is_empty() || index_epoch == 0 {
        return Err(ConstellationError::SourceUnavailable {
            detail: "root or verified index identity does not match capture".to_string(),
        });
    }
    let previous_identity = request.previous.as_ref().map(|previous| match previous {
        PreviousObservation::Capture(view) => (view.checkout_id.as_str(), view.index_epoch),
        PreviousObservation::Manifest(manifest) => {
            (manifest.checkout_id.as_str(), manifest.index_epoch)
        }
    });
    if previous_identity.is_some_and(|identity| identity != (checkout_id, index_epoch)) {
        return Err(ConstellationError::SourceUnavailable {
            detail: "previous observation has a different index identity".to_string(),
        });
    }
    capture_with_mode_at(
        request,
        limits,
        mode,
        budget,
        Some((root, checkout_id, index_epoch, filesystem_support)),
    )
    .await
}

#[cfg(test)]
#[test]
fn managed_parser_preserves_borrowed_body_and_bytes() {
    let source = b"---\nid: NOTE-001\nkind: note\ntitle: Test\n---\n\nhello\n";
    let bytes = CapturedBytes::try_copy_from(source).unwrap();
    let artifact = parse_captured_artifact("notes/a.md", bytes, 2000).unwrap();
    let weak = Arc::downgrade(&artifact.raw_bytes.0);
    let body = artifact.body.clone();
    assert_eq!(body.as_ref(), "hello\n");
    assert_eq!(artifact.raw_bytes.as_ref(), source);
    drop(artifact);
    assert!(weak.upgrade().is_some());
    drop(body);
    assert!(weak.upgrade().is_none());
}

#[cfg(test)]
#[test]
fn moved_artifact_and_independent_payload_clones_keep_the_reservation() {
    static POOL: RetainedPool = RetainedPool {
        used: AtomicU64::new(0),
        limit: 256,
    };
    let source = "---\nid: NOTE-001\nkind: note\ntitle: Test\n---\n\nПривет\n";
    let mut reservation = RetainedReservation {
        pool: &POOL,
        bytes: 0,
    };
    reservation.reserve(source.len() as u64).unwrap();
    let bytes = CapturedBytes(Arc::new(PayloadBacking {
        storage: PayloadStorage::Managed(source.as_bytes().to_vec()),
        _reservation: reservation,
    }));
    let mut artifacts = vec![Arc::new(
        parse_captured_artifact("notes/a.md", bytes, 2000).unwrap(),
    )];
    let mut moved = artifacts.pop().unwrap();
    let raw = moved.raw_bytes.clone();
    let body = moved.body.clone();
    let section = CapturedText {
        backing: body.backing.clone(),
        range: body.range.clone(),
    };
    let previous = Arc::clone(&moved);
    Arc::make_mut(&mut moved).row_revision = 9;
    drop(moved);
    drop(previous);
    assert_eq!(body.as_ref(), "Привет\n");
    assert_eq!(raw.as_ref(), source.as_bytes());
    assert_eq!(POOL.used.load(Ordering::Acquire), source.len() as u64);
    drop(raw);
    assert_eq!(POOL.used.load(Ordering::Acquire), source.len() as u64);
    drop(body);
    assert_eq!(section.as_ref(), "Привет\n");
    assert_eq!(POOL.used.load(Ordering::Acquire), source.len() as u64);
    drop(section);
    assert_eq!(POOL.used.load(Ordering::Acquire), 0);
}

#[cfg(test)]
#[test]
fn section_window_keeps_artifact_backing_after_artifact_drop() {
    let (_tmp, tokenizer, budgets) =
        crate::embed::tokenizer::testing::fixture_tokenizer(160).unwrap();
    let source = "---\nid: NOTE-001\nkind: note\ntitle: Test\n---\n\nПривет\n";
    let bytes = CapturedBytes::try_copy_from(source.as_bytes()).unwrap();
    let artifact = parse_captured_artifact("notes/a.md", bytes, 2000).unwrap();
    let expected: &str = artifact.body.as_ref();
    let weak = Arc::downgrade(&artifact.raw_bytes.0);
    let sections = sections_for(&artifact, &tokenizer, &budgets).unwrap();
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].byte_start, 0);
    assert_eq!(sections[0].byte_end, artifact.body.len());
    assert_eq!(sections[0].content.as_ref(), expected);
    let retained = sections[0].content.clone();
    drop(sections);
    drop(artifact);
    assert_eq!(retained.as_ref(), "Привет\n");
    assert!(weak.upgrade().is_some());
    drop(retained);
    assert!(weak.upgrade().is_none());
}

#[cfg(test)]
#[test]
fn coverage_verification_stops_on_injected_derived_deadline() {
    let (_tmp, tokenizer, budgets) =
        crate::embed::tokenizer::testing::fixture_tokenizer(160).unwrap();
    let source = "---\nid: NOTE-001\nkind: note\ntitle: Test\n---\n\nA complete body.\n";
    let bytes = CapturedBytes::try_copy_from(source.as_bytes()).unwrap();
    let artifact = parse_captured_artifact("notes/a.md", bytes, 2000).unwrap();
    let sections = sections_for(&artifact, &tokenizer, &budgets).unwrap();
    let checks = std::cell::Cell::new(0);

    let result = body_is_fully_covered_with_check(&artifact, &sections, || {
        checks.set(checks.get() + 1);
        if checks.get() == 4 {
            Err(ConstellationError::SourceDeadline {
                stage: "derived_sections",
                elapsed_ms: 10,
            })
        } else {
            Ok(())
        }
    });

    assert!(matches!(
        result,
        Err(ConstellationError::SourceDeadline {
            stage: "derived_sections",
            elapsed_ms: 10
        })
    ));
    assert_eq!(
        checks.get(),
        4,
        "coverage must stop when the bounded check expires, not finish and report success"
    );
}

#[cfg(test)]
#[test]
fn capture_deadline_precedes_raw_witness_mismatch() {
    let result = verify_raw_source_witness(Some("source-B"), "source-C", || {
        Err(ConstellationError::SourceDeadline {
            stage: "capture_pass",
            elapsed_ms: 5,
        })
    });

    assert!(matches!(
        result,
        Err(ConstellationError::SourceDeadline {
            stage: "capture_pass",
            elapsed_ms: 5
        })
    ));
}

#[cfg(test)]
#[test]
fn corpus_coverage_rejects_a_section_with_no_captured_parent() {
    let (_tmp, tokenizer, budgets) =
        crate::embed::tokenizer::testing::fixture_tokenizer(160).unwrap();
    let source = "---\nid: NOTE-001\nkind: note\ntitle: Test\n---\n\nA complete body.\n";
    let artifact = Arc::new(
        parse_captured_artifact(
            "notes/a.md",
            CapturedBytes::try_copy_from(source.as_bytes()).unwrap(),
            2000,
        )
        .unwrap(),
    );
    let sections = sections_for(&artifact, &tokenizer, &budgets).unwrap();
    let mut misplaced = sections.clone();
    let mut extra = sections[0].clone();
    extra.parent_key = "NOTE-999".to_string();
    extra.canonical_key = "NOTE-999#s1".to_string();
    misplaced.push(extra);

    let result = verify_bodies_are_fully_covered_with_check(&[artifact], &misplaced, || Ok(()));

    assert!(matches!(
        result,
        Err(ConstellationError::Io { detail }) if detail.contains("unknown parent `NOTE-999`")
    ));
}

#[cfg(test)]
#[test]
fn retained_pool_rejects_oversized_reservation_without_charging_it() {
    let mut reservation = RetainedReservation::default();
    let error = reservation.reserve(MAX_CAPTURE_READ_BYTES + 1).unwrap_err();
    assert!(error.to_string().contains("retained payload byte limit"));
    assert_eq!(reservation.bytes, 0);
}

#[cfg(test)]
#[test]
fn retained_pool_exact_limit_and_last_handle_release() {
    static POOL: RetainedPool = RetainedPool {
        used: AtomicU64::new(0),
        limit: 8,
    };
    let mut reservation = RetainedReservation {
        pool: &POOL,
        bytes: 0,
    };
    reservation.reserve(8).unwrap();
    let backing = Arc::new(PayloadBacking {
        storage: PayloadStorage::Managed(b"12345678".to_vec()),
        _reservation: reservation,
    });
    let clone = Arc::clone(&backing);
    let mut rejected = RetainedReservation {
        pool: &POOL,
        bytes: 0,
    };
    assert!(rejected.reserve(1).is_err());
    drop(backing);
    assert_eq!(POOL.used.load(Ordering::Acquire), 8);
    drop(clone);
    assert_eq!(POOL.used.load(Ordering::Acquire), 0);
    rejected.reserve(1).unwrap();
}

#[cfg(test)]
#[test]
fn retained_growth_charges_both_buffers_and_releases_failed_attempt() {
    static POOL: RetainedPool = RetainedPool {
        used: AtomicU64::new(0),
        limit: 5,
    };
    let mut reservation = RetainedReservation {
        pool: &POOL,
        bytes: 0,
    };
    let mut bytes = Vec::new();
    extend_retained(&mut bytes, &mut reservation, b"ab", 8).unwrap();
    assert_eq!(reservation.bytes, bytes.capacity() as u64);
    assert!(extend_retained(&mut bytes, &mut reservation, b"cd", 8).is_err());
    assert_eq!(bytes.as_slice(), b"ab");
    assert_eq!(POOL.used.load(Ordering::Acquire), bytes.capacity() as u64);
    drop(bytes);
    drop(reservation);
    assert_eq!(POOL.used.load(Ordering::Acquire), 0);
}

#[cfg(test)]
#[test]
fn retained_pool_concurrent_reservations_do_not_oversubscribe() {
    static POOL: RetainedPool = RetainedPool {
        used: AtomicU64::new(0),
        limit: 8,
    };
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(|| {
                    let mut reservation = RetainedReservation {
                        pool: &POOL,
                        bytes: 0,
                    };
                    barrier.wait();
                    let admitted = reservation.reserve(8).is_ok();
                    barrier.wait();
                    admitted
                })
            })
            .collect();
        let admitted = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|admitted| *admitted)
            .count();
        assert_eq!(admitted, 1);
    });
    assert_eq!(POOL.used.load(Ordering::Acquire), 0);
}

#[cfg(test)]
#[tokio::test]
async fn shared_capture_budget_accounts_confirmed_source_once() {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(tmp.path().join("notes")).unwrap();
    let bytes = b"---\nid: NOTE-001\nkind: note\ntitle: Test\n---\n\nbody\n";
    std::fs::write(tmp.path().join("notes/test.md"), bytes).unwrap();
    let mut budget = CaptureBudget::default();
    capture_source_with_budget(
        &CaptureRequest::new(tmp.path()),
        CaptureLimits::default(),
        &mut budget,
    )
    .await
    .unwrap();

    assert_eq!(budget.logical_bytes, bytes.len() as u64);
    assert_eq!(budget.read_bytes, 2 * bytes.len() as u64);
    assert_eq!(budget.candidates, 1);
}

#[cfg(test)]
#[tokio::test]
async fn rooted_admission_census_spends_the_shared_operation_quota() {
    const SOURCE_COUNT: usize = 8;
    let tmp = tempfile::TempDir::new().unwrap();
    let workspace = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(workspace.join("notes")).unwrap();
    for index in 0..SOURCE_COUNT {
        let body =
            format!("---\nid: NOTE-{index:03}\nkind: note\ntitle: Note {index}\n---\n\nBody.\n");
        std::fs::write(workspace.join(format!("notes/note-{index:03}.md")), body).unwrap();
    }

    let request = CaptureRequest::new(&workspace);
    let mut setup_budget = CaptureBudget::default();
    let root = crate::constellation::source_root::OpenedSourceRoot::open_registered(
        &workspace,
        &mut setup_budget,
    )
    .unwrap();
    let before_edit = capture_canonical_census_at_with_budget(
        &request,
        CaptureLimits::default(),
        &mut setup_budget,
        &root,
    )
    .await
    .unwrap();
    std::fs::write(
        workspace.join("notes/note-000.md"),
        "---\nid: NOTE-000\nkind: note\ntitle: Note 0\n---\n\nEdited body.\n",
    )
    .unwrap();
    let basis = capture_canonical_census_at_with_budget(
        &request,
        CaptureLimits::default(),
        &mut setup_budget,
        &root,
    )
    .await
    .unwrap();
    assert_eq!(basis.coverage().expected, SOURCE_COUNT);
    assert_ne!(before_edit.source_set_digest(), basis.source_set_digest());

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut admission_budget =
        CaptureBudget::for_source_admission_until(deadline, Some(basis.source_set_digest()));
    let admission = capture_canonical_census_at_with_budget(
        &request,
        CaptureLimits::default(),
        &mut admission_budget,
        &root,
    )
    .await
    .unwrap();
    assert_eq!(admission.source_set_digest(), basis.source_set_digest());
    assert_eq!(admission_budget.candidates, SOURCE_COUNT);

    let mut maintenance_budget = CaptureBudget::until(deadline);
    maintenance_budget.operation_candidate_limit = SOURCE_COUNT * 2;
    maintenance_budget.set_expected_raw_source_set_digest(basis.source_set_digest());
    capture_source_with_budget(&request, CaptureLimits::default(), &mut maintenance_budget)
        .await
        .unwrap();
    let recheck = capture_canonical_census_at_with_budget(
        &request,
        CaptureLimits::default(),
        &mut maintenance_budget,
        &root,
    )
    .await
    .unwrap();
    assert_eq!(recheck.source_set_digest(), basis.source_set_digest());
    assert_eq!(maintenance_budget.candidates, SOURCE_COUNT * 2);
    assert_eq!(
        maintenance_budget.operation_candidate_limit,
        SOURCE_COUNT * 2,
        "the test must preserve the configured cap, not raise it"
    );
    assert!(
        capture_canonical_census_at_with_budget(
            &request,
            CaptureLimits::default(),
            &mut maintenance_budget,
            &root,
        )
        .await
        .is_err(),
        "a third census charged to the shared budget must still hit its cap"
    );
}

#[cfg(test)]
#[tokio::test]
async fn expired_operation_does_not_read_or_publish_capture() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut budget = CaptureBudget {
        duration: Duration::ZERO,
        ..CaptureBudget::default()
    };
    let result = capture_source_with_budget(
        &CaptureRequest::new(tmp.path().join("missing")),
        CaptureLimits::default(),
        &mut budget,
    )
    .await;
    assert!(matches!(
        result,
        Err(ConstellationError::SourceDeadline { .. })
    ));
    assert_eq!(budget.read_bytes, 0);
    assert_eq!(budget.logical_bytes, 0);
}

#[test]
fn until_stores_the_passed_deadline_instead_of_the_silent_five_second_cap() {
    let far_future = Instant::now() + Duration::from_secs(600);
    let budget = CaptureBudget::until(far_future);
    // The passed deadline is the operation deadline, verbatim: the old
    // `started + duration` view capped it at DEFAULT_CAPTURE_BUDGET_MS.
    assert_eq!(budget.deadline(), far_future);
    // The ordinary per-capture duration policy itself is unchanged.
    assert!(
        budget.duration <= Duration::from_millis(DEFAULT_CAPTURE_BUDGET_MS),
        "until must not widen the per-capture duration policy"
    );
    // Aging the start does not move the stored operation deadline.
    let aged = CaptureBudget {
        started: Instant::now() - Duration::from_secs(6),
        ..CaptureBudget::until(far_future)
    };
    assert_eq!(aged.deadline(), far_future);
}

#[cfg(test)]
#[tokio::test]
async fn capture_entered_after_the_budget_duration_elapsed_still_runs_its_full_window() {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(tmp.path().join("notes")).unwrap();
    let bytes = b"---\nid: NOTE-001\nkind: note\ntitle: Late\n---\n\nbody\n";
    std::fs::write(tmp.path().join("notes/test.md"), bytes).unwrap();

    // The budget was created six seconds ago: its duration-based clock
    // (DEFAULT_CAPTURE_BUDGET_MS) has already elapsed, but the deadline it
    // was bounded by is still a minute away. Measured from operation entry
    // this capture refused with SourceBusy before reading anything; the
    // window now starts at capture entry and gets the full per-capture
    // budget.
    let far_future = Instant::now() + Duration::from_secs(60);
    let mut budget = CaptureBudget {
        started: Instant::now() - Duration::from_secs(6),
        ..CaptureBudget::until(far_future)
    };
    assert!(
        budget.started.elapsed() > Duration::from_millis(DEFAULT_CAPTURE_BUDGET_MS),
        "the duration-based clock has already elapsed"
    );
    let capture = capture_source_with_budget(
        &CaptureRequest::new(tmp.path()),
        CaptureLimits::default(),
        &mut budget,
    )
    .await
    .expect("a capture started more than 5s after budget creation must run its full window");
    assert_eq!(capture.artifacts.len(), 1);
    assert!(budget.read_bytes > 0);
    // The stored deadline is the passed one, not a silent 5s cap.
    assert_eq!(budget.deadline(), far_future);
}

#[test]
fn live_federation_budget_scales_per_source_and_stays_bounded() {
    let window = Duration::from_millis(DEFAULT_CAPTURE_BUDGET_MS);
    for (sources, expected) in [
        (0usize, window),
        (1, window),
        (3, window * 3),
        (5, Duration::from_secs(25)),
        (usize::MAX, Duration::from_secs(25)),
    ] {
        let budget = CaptureBudget::for_live_federation(sources);
        assert_eq!(
            budget.deadline() - budget.started,
            expected,
            "sources={sources}"
        );
    }
    // Opting in changes the clock only; every quota stays at its default.
    let budget = CaptureBudget::for_live_federation(2);
    assert_eq!(budget.read_byte_limit, MAX_CAPTURE_READ_BYTES);
    assert_eq!(budget.operation_byte_limit, MAX_OPERATION_BYTES);
    assert_eq!(budget.operation_candidate_limit, MAX_OPERATION_CANDIDATES);
    assert_eq!(budget.source_byte_limit, MAX_SOURCE_BYTES);
    assert_eq!(budget.source_candidate_limit, MAX_SOURCE_CANDIDATES);
}

#[tokio::test]
async fn later_source_capture_starts_a_fresh_window_after_the_first_source_elapsed() {
    let temp = tempfile::TempDir::new().unwrap();
    let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
    std::fs::create_dir_all(workspace.join("notes")).unwrap();
    let markdown = b"---\nid: NOTE-001\nkind: note\ntitle: Later\n---\n\nbody\n";
    std::fs::write(workspace.join("notes/note.md"), markdown).unwrap();
    let mut budget = CaptureBudget::for_live_federation(5);
    let root =
        super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget).unwrap();
    // The first source has already spent a full ordinary window inside the
    // shared operation; a later source must still get its own window and a
    // real markdown capture must succeed through it.
    budget.started = Instant::now() - Duration::from_secs(6);
    let capture = capture_canonical_census_at_with_budget(
        &CaptureRequest::new(&workspace),
        CaptureLimits::default(),
        &mut budget,
        &root,
    )
    .await
    .expect("a later source must start its own window");
    assert_eq!(capture.artifacts().len(), 1);
    // Accounting is shared: this source's reads charge the same operation.
    assert!(budget.read_bytes > 0);
}

#[tokio::test]
async fn exhausted_federation_operation_still_fails_the_census_closed() {
    let temp = tempfile::TempDir::new().unwrap();
    let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
    std::fs::create_dir_all(workspace.join("notes")).unwrap();
    std::fs::write(
        workspace.join("notes/note.md"),
        b"---\nid: NOTE-001\nkind: note\ntitle: T\n---\n\nbody\n",
    )
    .unwrap();
    let mut budget = CaptureBudget::for_live_federation(5);
    let root =
        super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget).unwrap();
    // The whole 25s aggregate is spent before this source starts.
    budget.started = Instant::now() - Duration::from_secs(30);
    let before = (budget.read_bytes, budget.logical_bytes, budget.candidates);
    let error = capture_canonical_census_at_with_budget(
        &CaptureRequest::new(&workspace),
        CaptureLimits::default(),
        &mut budget,
        &root,
    )
    .await
    .expect_err("an exhausted aggregate must not capture");
    assert!(matches!(error, ConstellationError::SourceDeadline { .. }));
    assert_eq!(
        (budget.read_bytes, budget.logical_bytes, budget.candidates),
        before
    );
}

/// Observe canonical identities and diagnostics without deriving token windows.
///
/// Canonical-only admission and reads need identities, bodies and diagnostics,
/// not token windows. Do not publish this view as an index generation.
#[cfg(test)]
pub(super) async fn capture_canonical_census(
    request: &CaptureRequest,
    limits: CaptureLimits,
) -> Result<CapturedSourceView, ConstellationError> {
    let mut budget = CaptureBudget {
        duration: limits.budget,
        ..CaptureBudget::default()
    };
    capture_canonical_census_with_budget(request, limits, &mut budget).await
}

#[cfg(test)]
pub(super) async fn capture_canonical_census_with_budget(
    request: &CaptureRequest,
    limits: CaptureLimits,
    budget: &mut CaptureBudget,
) -> Result<CapturedSourceView, ConstellationError> {
    capture_with_mode(request, limits, CaptureMode::CanonicalRead, budget).await
}

/// Admission needs canonical completeness, not a model-dependent read version.
/// This private observation must never enter readers or the publisher.
#[cfg(test)]
pub(super) async fn capture_mutation_census(
    request: &CaptureRequest,
    limits: CaptureLimits,
) -> Result<CapturedSourceView, ConstellationError> {
    let mut budget = CaptureBudget {
        duration: limits.budget,
        ..CaptureBudget::default()
    };
    capture_mutation_census_with_budget(request, limits, &mut budget).await
}

#[cfg(test)]
pub(super) async fn capture_mutation_census_with_budget(
    request: &CaptureRequest,
    limits: CaptureLimits,
    budget: &mut CaptureBudget,
) -> Result<CapturedSourceView, ConstellationError> {
    capture_with_mode(request, limits, CaptureMode::MutationAdmission, budget).await
}

#[derive(Clone, Copy)]
pub(crate) enum CaptureMode {
    Semantic,
    CanonicalRead,
    #[cfg(test)]
    MutationAdmission,
}

pub(crate) struct RootedCaptureOptions<'a> {
    root: &'a super::source_root::OpenedSourceRoot,
    checkout_id: &'a str,
    index_epoch: u64,
    filesystem_support: FilesystemSupport,
    mode: CaptureMode,
}

impl<'a> RootedCaptureOptions<'a> {
    pub(crate) fn new(
        root: &'a super::source_root::OpenedSourceRoot,
        checkout_id: &'a str,
        index_epoch: u64,
        filesystem_support: FilesystemSupport,
        mode: CaptureMode,
    ) -> Self {
        Self {
            root,
            checkout_id,
            index_epoch,
            filesystem_support,
            mode,
        }
    }
}

async fn capture_with_mode(
    request: &CaptureRequest,
    limits: CaptureLimits,
    mode: CaptureMode,
    operation: &mut CaptureBudget,
) -> Result<CapturedSourceView, ConstellationError> {
    capture_with_mode_at(request, limits, mode, operation, None).await
}

async fn capture_with_mode_at(
    request: &CaptureRequest,
    limits: CaptureLimits,
    mode: CaptureMode,
    operation: &mut CaptureBudget,
    rooted: Option<(
        &super::source_root::OpenedSourceRoot,
        &str,
        u64,
        FilesystemSupport,
    )>,
) -> Result<CapturedSourceView, ConstellationError> {
    // The capture window starts here, not at operation entry: the budget
    // may have been created long before this capture (registry load, root
    // binding and index inspection all run first), and the operation's true
    // deadline — not time already spent — bounds the pass. Same shape as the
    // census window in `capture_census_at_with_scan`.
    let started = Instant::now();
    let workspace = request.workspace.as_path();
    // Outside tests the only reachable mode is `Semantic`, which always
    // resolves the published layout; the admission mode exists for the census
    // tests alone.
    #[cfg(test)]
    let resolve_layout = !matches!(mode, CaptureMode::MutationAdmission);
    #[cfg(not(test))]
    let resolve_layout = true;
    let duration = limits
        .budget
        .min(operation.deadline().saturating_duration_since(started));
    let capture_deadline = started.checked_add(duration).unwrap_or(started);
    for attempt in 1..=limits.max_attempts {
        let derived_deadline = operation.derived_deadline(capture_deadline);
        let mut budget = PassBudget {
            read_bytes: &mut operation.read_bytes,
            source_bytes: 0,
            source_byte_limit: operation.source_byte_limit,
            read_byte_limit: operation.read_byte_limit,
            source_candidate_limit: operation.source_candidate_limit,
            operation_bytes_available: operation
                .operation_byte_limit
                .saturating_sub(operation.logical_bytes),
            operation_candidates_available: operation
                .operation_candidate_limit
                .saturating_sub(operation.candidates),
            candidates: 0,
            started,
            duration,
        };
        let prepared = operation.prepared_tokenizer.as_ref();
        let pass_started = Instant::now();
        let first_result = match rooted {
            Some((root, ..)) => anchored_semantic_pass(root, true, prepared, &mut budget),
            None => run_pass(workspace, true, resolve_layout, prepared, &mut budget).await,
        };
        report_reconcile_timing(
            "canonical_pass",
            pass_started,
            first_result.as_ref().map_or(0, |pass| pass.files.len()),
        );
        let first = first_result?;
        let first_observation = verify_pass_raw_source_witness(
            operation.expected_raw_source_set_digest.as_deref(),
            &first,
            &|| budget.check_deadline(),
        )?;
        if started.elapsed() >= duration {
            return Err(source_deadline("capture_pass", started));
        }
        let logical_bytes = budget.source_bytes;
        let logical_candidates = budget.candidates;
        // Control pass: re-enumerate, re-read bytes and config. Artifacts are
        // re-parsed for diagnostics but not kept. Tokenizer reuse requires
        // the independently selected snapshot and all metadata bytes to agree.
        budget.source_bytes = 0;
        budget.candidates = 0;
        let prepared = first.layout_probe.0.tokenizer();
        let pass_started = Instant::now();
        let second_result = match rooted {
            Some((root, ..)) => anchored_semantic_pass(root, false, prepared, &mut budget),
            None => run_pass(workspace, false, resolve_layout, prepared, &mut budget).await,
        };
        report_reconcile_timing(
            "canonical_pass",
            pass_started,
            second_result.as_ref().map_or(0, |pass| pass.files.len()),
        );
        let second = second_result?;
        verify_pass_observation_matches(first_observation.as_deref(), &second, &|| {
            budget.check_deadline()
        })?;
        if confirmed_passes(&first, &second, &budget)? {
            let result = build_view(
                first,
                BuildViewContext {
                    workspace,
                    request,
                    attempts: attempt,
                    include_sections: matches!(mode, CaptureMode::Semantic),
                    budget: &budget,
                    derived_deadline,
                    derived_allowance: operation.derived_allowance,
                    expected_raw_source_set_digest: operation
                        .expected_raw_source_set_digest
                        .as_deref(),
                    rooted_identity: rooted
                        .map(|(_, checkout_id, epoch, support)| (checkout_id, epoch, support)),
                },
            )
            .await?;
            if matches!(mode, CaptureMode::Semantic) && result.tokenizer.is_some() {
                check_derived_deadline(derived_deadline, started)?;
            } else {
                budget.check_deadline()?;
            }
            operation.logical_bytes += logical_bytes;
            operation.candidates += logical_candidates;
            operation.prepared_tokenizer.clone_from(&result.tokenizer);
            return Ok(result);
        }
        if started.elapsed() >= duration {
            return Err(source_deadline("capture_pass", started));
        }
    }

    Err(busy(limits.max_attempts, started))
}

fn confirmed_passes(
    first: &Pass,
    second: &Pass,
    budget: &PassBudget<'_>,
) -> Result<bool, ConstellationError> {
    budget.check_deadline()?;
    let agrees = first.agrees_with(second);
    budget.check_deadline()?;
    Ok(agrees)
}

fn busy(attempts: u32, started: Instant) -> ConstellationError {
    ConstellationError::SourceBusy {
        attempts,
        elapsed_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
    }
}

fn source_deadline(stage: &'static str, started: Instant) -> ConstellationError {
    ConstellationError::SourceDeadline {
        stage,
        elapsed_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
    }
}
fn check_derived_deadline(deadline: Instant, started: Instant) -> Result<(), ConstellationError> {
    if Instant::now() >= deadline {
        return Err(source_deadline("derived_sections", started));
    }
    Ok(())
}

fn report_reconcile_timing(stage: &str, started: Instant, count: usize) {
    if std::env::var_os("FORGEPLAN_RECONCILE_TIMING").as_deref() == Some(std::ffi::OsStr::new("1"))
    {
        eprintln!(
            "forgeplan_reconcile_timing stage={stage} elapsed_ns={} count={count}",
            started.elapsed().as_nanos()
        );
    }
}
#[cfg(test)]
#[test]
fn injected_derived_expiry_uses_source_busy_wire_code_without_claiming_movement() {
    let started = Instant::now() - Duration::from_secs(2);
    let expired = check_derived_deadline(Instant::now(), started).unwrap_err();
    assert!(matches!(
        &expired,
        ConstellationError::SourceDeadline {
            stage: "derived_sections",
            elapsed_ms: 1..,
        }
    ));
    assert_eq!(expired.code(), DiagnosticCode::SourceBusy);
    assert!(expired.to_string().contains("derived_sections"));

    let moving = busy(2, started);
    assert!(matches!(
        moving,
        ConstellationError::SourceBusy { attempts: 2, .. }
    ));
}

#[cfg(test)]
#[test]
fn injected_capture_expiry_after_agreeing_passes_differs_from_source_movement() {
    fn observation(config_disposition: ConfigDisposition) -> Pass {
        Pass {
            files: Vec::new(),
            unusable: Vec::new(),
            config_digest: "same".to_string(),
            config_disposition,
            config_bytes: None,
            body_prefix_chars: DEFAULT_BODY_PREFIX_CHARS,
            layout_probe: SectionLayoutProbe::not_requested(),
        }
    }

    let first = observation(ConfigDisposition::Present);
    let same = observation(ConfigDisposition::Present);
    let mut read_bytes = 0;
    let expired = PassBudget {
        read_bytes: &mut read_bytes,
        source_bytes: 0,
        source_byte_limit: 10,
        read_byte_limit: 10,
        source_candidate_limit: 10,
        operation_bytes_available: 10,
        operation_candidates_available: 10,
        candidates: 0,
        started: Instant::now(),
        duration: Duration::ZERO,
    };
    assert!(matches!(
        confirmed_passes(&first, &same, &expired),
        Err(ConstellationError::SourceDeadline {
            stage: "capture_pass",
            ..
        })
    ));

    let started = Instant::now();
    let mut read_bytes = 0;
    let within_budget = PassBudget {
        read_bytes: &mut read_bytes,
        source_bytes: 0,
        source_byte_limit: 10,
        read_byte_limit: 10,
        source_candidate_limit: 10,
        operation_bytes_available: 10,
        operation_candidates_available: 10,
        candidates: 0,
        started,
        duration: Duration::from_secs(5),
    };
    assert!(
        !confirmed_passes(
            &first,
            &observation(ConfigDisposition::Absent),
            &within_budget
        )
        .unwrap()
    );
    assert!(matches!(
        busy(1, started),
        ConstellationError::SourceBusy { attempts: 1, .. }
    ));
}

async fn guarded_async_stage<C, F, Fut, T>(check: C, stage: F) -> Result<T, ConstellationError>
where
    C: Fn() -> Result<(), ConstellationError>,
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    check()?;
    let result = stage().await;
    check()?;
    Ok(result)
}

fn guarded_sync_stage<C, F, T>(check: C, stage: F) -> Result<T, ConstellationError>
where
    C: Fn() -> Result<(), ConstellationError>,
    F: FnOnce() -> T,
{
    check()?;
    let result = stage();
    check()?;
    Ok(result)
}

/// One full enumerate / read-bytes / read-config pass.
///
/// `parse` is false for the control pass: it re-reads bytes and digests and
/// still parses for diagnostics, but drops the parsed artifact.
async fn run_pass(
    workspace: &Path,
    parse: bool,
    resolve_layout: bool,
    prepared: Option<&Arc<MetadataTokenizer>>,
    budget: &mut PassBudget<'_>,
) -> Result<Pass, ConstellationError> {
    budget.check_deadline()?;
    budget.check_read_budget()?;
    // Confinement starts at the root: a symlinked workspace would carry every
    // read outside it. Read paths take no `WorkspaceLock`, so this
    // `symlink_metadata` is the only boundary check on that route.
    let root_meta = guarded_async_stage(
        || budget.check_deadline(),
        || tokio::fs::symlink_metadata(workspace),
    )
    .await?
    .map_err(|e| ConstellationError::Io {
        detail: format!(
            "cannot stat the workspace root {}: {e}",
            workspace.display()
        ),
    })?;
    if root_meta.file_type().is_symlink() {
        return Err(ConstellationError::Io {
            detail: format!(
                "the workspace root {} is a symlink; capture refuses to follow an alias \
                 out of the source boundary",
                workspace.display()
            ),
        });
    }

    let (config_digest, config_disposition, config_bytes, body_prefix_chars, layout_probe) =
        read_config(workspace, resolve_layout, prepared, budget).await?;

    let mut files: Vec<PassFile> = Vec::new();
    for dir_name in ARTIFACT_DIRS {
        budget.check_deadline()?;
        let dir = workspace.join(dir_name);
        // A symlinked artifact directory is the same escape one level down:
        // `read_dir` would follow it and every `.md` outside the root would
        // be read, hashed and indexed as if it were inside. Refuse to
        // descend; the directory reports as an unreadable source, which
        // marks coverage partial and suppresses deletes — never a silent
        // skip, because skipping it would read as "those files are gone".
        match guarded_async_stage(
            || budget.check_deadline(),
            || tokio::fs::symlink_metadata(&dir),
        )
        .await?
        {
            Ok(meta) if meta.file_type().is_symlink() => {
                files.push(PassFile {
                    source_digest: None,
                    legacy_bytes: None,
                    parsed: None,
                    lexical: None,
                    diagnostic: Some(SourceDiagnostic::for_source(
                        DiagnosticCode::UnreadableSource,
                        dir_name.to_string(),
                        "artifact directory is a symlink; aliases are refused at the filesystem boundary",
                    )),
                    relative_path: dir_name.to_string(),
                });
                continue;
            }
            Ok(_) => {}
            // A missing artifact directory is normal on a partial checkout.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(ConstellationError::Io {
                    detail: format!("cannot stat {}: {e}", dir.display()),
                });
            }
        }
        let mut entries =
            match guarded_async_stage(|| budget.check_deadline(), || tokio::fs::read_dir(&dir))
                .await?
            {
                Ok(entries) => entries,
                // A missing artifact directory is normal on a partial checkout.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(ConstellationError::Io {
                        detail: format!("cannot enumerate {}: {e}", dir.display()),
                    });
                }
            };

        loop {
            let entries_ref = &mut entries;
            let entry = guarded_async_stage(
                || budget.check_deadline(),
                move || async move { entries_ref.next_entry().await },
            )
            .await?
            .map_err(|e| ConstellationError::Io {
                detail: format!("cannot enumerate {}: {e}", dir.display()),
            })?;
            let Some(entry) = entry else { break };
            budget.check_deadline()?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !name.ends_with(".md") {
                continue;
            }
            budget.candidates += 1;
            if budget.candidates > budget.source_candidate_limit
                || budget.candidates > budget.operation_candidates_available
            {
                return Err(ConstellationError::SourceUnavailable {
                    detail: format!(
                        "source or operation candidate limit exceeded in {}",
                        workspace.display()
                    ),
                });
            }
            // Boundary check at enumeration: a name that could escape the
            // directory is never opened, canonicalize or not.
            if name.contains('/') || name.contains('\\') || name == "." || name == ".." {
                let relative_path = format!("{dir_name}/{name}");
                files.push(PassFile {
                    source_digest: None,
                    legacy_bytes: None,
                    parsed: None,
                    lexical: None,
                    diagnostic: Some(SourceDiagnostic::for_source(
                        DiagnosticCode::UnreadableSource,
                        relative_path.clone(),
                        "file name escapes the artifact directory",
                    )),
                    relative_path,
                });
                continue;
            }

            let relative_path = format!("{dir_name}/{name}");
            let file_type = guarded_async_stage(|| budget.check_deadline(), || entry.file_type())
                .await?
                .map_err(|e| ConstellationError::Io {
                    detail: format!("cannot stat {}: {e}", entry.path().display()),
                })?;
            if file_type.is_symlink() {
                files.push(PassFile {
                    source_digest: None,
                    legacy_bytes: None,
                    parsed: None,
                    lexical: None,
                    diagnostic: Some(SourceDiagnostic::for_source(
                        DiagnosticCode::UnreadableSource,
                        relative_path.clone(),
                        "artifact file is a symlink; aliases are refused at the filesystem boundary",
                    )),
                    relative_path,
                });
                continue;
            }
            if !file_type.is_file() {
                continue;
            }

            let bytes = budget.read(&entry.path(), MAX_ARTIFACT_BYTES).await?;

            budget.check_deadline()?;
            let source_digest = sha256_hex(&bytes);
            // The control pass still parses — for the diagnostic, not the
            // parsed artifact. An invalid file produces its diagnostic
            // (`UnreadableSource`, `InvalidLinks`) in the first pass; if the
            // second pass skipped parsing it would
            // report `None` here, `agrees_with` would compare Some(_) to None,
            // and a perfectly stable broken file would exhaust the capture
            // budget as `source_busy`. Parse twice, keep the artifact once.
            budget.check_deadline()?;
            let (parsed, diagnostic) =
                match parse_canonical_artifact(&relative_path, bytes, source_digest.clone()) {
                    Ok(parsed) => (if parse { Some(parsed) } else { None }, None),
                    Err(diagnostic) => (None, Some(diagnostic)),
                };

            files.push(PassFile {
                relative_path,
                source_digest: Some(source_digest),
                legacy_bytes: None,
                parsed,
                lexical: None,
                diagnostic,
            });
        }
    }

    // Byte-wise sort of the relative paths — the set must be comparable, not
    // dependent on directory iteration order.
    files.sort_by(|a, b| a.relative_path.as_bytes().cmp(b.relative_path.as_bytes()));
    budget.check_deadline()?;

    let mut unusable: Vec<UnusableSource> = files
        .iter()
        .filter_map(|f| {
            f.diagnostic.as_ref().map(|d| UnusableSource {
                relative_path: f.relative_path.clone(),
                canonical_key: f.parsed.as_ref().map(|p| p.canonical_key.clone()),
                code: d.code,
                detail: d.detail.clone(),
            })
        })
        .collect();
    unusable.sort_by(|a, b| a.relative_path.as_bytes().cmp(b.relative_path.as_bytes()));

    Ok(Pass {
        files,
        unusable,
        config_digest,
        config_disposition,
        config_bytes,
        body_prefix_chars,
        layout_probe,
    })
}

/// Read the workspace config and derive the config digest, the artifact-prefix
/// budget, and the section layout.
///
/// The digest binds raw config bytes, artifact directories, section layout,
/// and the compiled metadata parser revision. A tokenizer/layout change or a
/// newly recovered nested edge must not claim the old projection is current:
/// identical bytes can have a different interpretation after an upgrade.
///
/// The layout itself is resolved from the **process-wide model cache**, not
/// from the workspace, so both passes see the same answer as long as the cache
/// did not change underneath them — and if it did, the fingerprints differ and
/// the pass is discarded, which is the correct outcome rather than two passes
/// quietly agreeing on different layouts.
async fn read_config(
    workspace: &Path,
    resolve_layout: bool,
    prepared: Option<&Arc<MetadataTokenizer>>,
    budget: &mut PassBudget<'_>,
) -> Result<
    (
        String,
        ConfigDisposition,
        Option<CapturedBytes>,
        usize,
        SectionLayoutProbe,
    ),
    ConstellationError,
> {
    let config_path = workspace.join("config.yaml");
    let bytes = match guarded_async_stage(
        || budget.check_deadline(),
        || tokio::fs::symlink_metadata(&config_path),
    )
    .await?
    {
        Ok(meta) if meta.file_type().is_file() => {
            Some(budget.read(&config_path, MAX_CONFIG_BYTES).await?)
        }
        Ok(_) => {
            return Err(ConstellationError::SourceUnavailable {
                detail: format!("config {} is not a regular file", config_path.display()),
            });
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(ConstellationError::Io {
                detail: format!("cannot inspect config {}: {e}", config_path.display()),
            });
        }
    };
    let disposition = if bytes.is_some() {
        ConfigDisposition::Present
    } else {
        ConfigDisposition::Absent
    };
    let body_prefix_chars = match bytes.as_deref() {
        None => DEFAULT_BODY_PREFIX_CHARS,
        Some(content) => {
            if content.iter().all(u8::is_ascii_whitespace) {
                return Err(ConstellationError::SourceUnavailable {
                    detail: format!("config {} is empty", config_path.display()),
                });
            }
            budget.check_deadline()?;
            let config = crate::workspace::init::decode_config(content).map_err(|e| {
                ConstellationError::SourceUnavailable {
                    detail: format!("invalid full config {}: {e}", config_path.display()),
                }
            })?;
            config
                .embedding
                .map_or(DEFAULT_BODY_PREFIX_CHARS, |embedding| embedding.chunk_size)
        }
    };
    budget.check_deadline()?;

    let layout_started = Instant::now();
    let probe = if resolve_layout {
        SectionLayoutProbe::resolve(prepared)
    } else {
        SectionLayoutProbe::not_requested()
    };
    if resolve_layout {
        report_reconcile_timing("layout_resolution", layout_started, 1);
    }
    budget.check_deadline()?;
    let layout_fingerprint = probe.layout().fingerprint();

    budget.check_deadline()?;
    let config_digest = managed_config_digest(bytes.as_deref(), &layout_fingerprint);

    Ok((config_digest, disposition, bytes, body_prefix_chars, probe))
}

fn raw_config_digest(bytes: Option<&[u8]>) -> String {
    let mut digest = DigestBuilder::new("forgeplan.constellation.raw-config.v1");
    digest
        .field(b"canonical-config-v1")
        .field(if bytes.is_some() {
            b"present"
        } else {
            b"absent"
        })
        .field(bytes.unwrap_or_default())
        .field(ARTIFACT_DIRS.join("\u{1}").as_bytes())
        .field(b"metadata_parser")
        .field(METADATA_PARSER_REVISION.as_bytes());
    digest.finish_hex()
}

fn managed_config_digest(bytes: Option<&[u8]>, layout_fingerprint: &str) -> String {
    let mut digest = DigestBuilder::new(SOURCE_SET_DOMAIN);
    digest
        .field(b"config")
        .field(bytes.unwrap_or_default())
        .field(ARTIFACT_DIRS.join("\u{1}").as_bytes())
        .field(b"section_layout")
        .field(layout_fingerprint.as_bytes())
        .field(b"metadata_parser")
        .field(METADATA_PARSER_REVISION.as_bytes());
    digest.finish_hex()
}

/// The resolved section layout for one capture, kept as one value.
///
/// `tokenizer` is `None` exactly when the layout is unavailable. Holding both
/// in one struct is what stops a capture from recording a fingerprint it did
/// not measure under, or measuring under a layout it did not record.
#[derive(Debug, Clone)]
struct SectionLayoutProbe(LayoutResolution);

impl SectionLayoutProbe {
    /// A distinct, non-semantic digest domain used only by mutation admission.
    /// It says nothing about the actual model cache's availability or validity.
    fn not_requested() -> Self {
        Self(LayoutResolution::Unavailable(SectionLayout {
            algorithm: "canonical-mutation-admission-v1".to_string(),
            tokenizer_checksum: "not_requested".to_string(),
            tokenizer_config_checksum: "not_requested".to_string(),
            config_checksum: "not_requested".to_string(),
            max_tokens: 0,
            header_context_tokens: 0,
            special_tokens: 0,
        }))
    }

    /// Resolve the layout from the local model cache. Never downloads.
    fn resolve(prepared: Option<&Arc<MetadataTokenizer>>) -> Self {
        Self(crate::embed::tokenizer::resolve_layout_reusing(
            super::jobs::DEFAULT_MODEL_REPO,
            prepared,
        ))
    }

    fn layout(&self) -> &SectionLayout {
        match &self.0 {
            LayoutResolution::Available(tokenizer) => tokenizer.layout(),
            LayoutResolution::Unavailable(layout) => layout,
        }
    }

    fn into_parts(self) -> (SectionLayout, Option<Arc<MetadataTokenizer>>) {
        match self.0 {
            LayoutResolution::Available(tokenizer) => (tokenizer.layout().clone(), Some(tokenizer)),
            LayoutResolution::Unavailable(layout) => (layout, None),
        }
    }

    /// The budgets, or why this layout has none.
    fn budgets(&self) -> Result<crate::embed::tokenizer::TokenBudgets, ConstellationError> {
        crate::embed::tokenizer::TokenBudgets::resolve(self.layout()).map_err(|e| {
            ConstellationError::Io {
                detail: format!(
                    "the section layout {} has no usable token budget: {e}",
                    self.layout().fingerprint()
                ),
            }
        })
    }
}

/// Inputs shared by the confirmed capture assembly stages.
struct BuildViewContext<'context, 'budget> {
    workspace: &'context Path,
    request: &'context CaptureRequest,
    attempts: u32,
    include_sections: bool,
    budget: &'context PassBudget<'budget>,
    derived_deadline: Instant,
    derived_allowance: Option<Duration>,
    expected_raw_source_set_digest: Option<&'context str>,
    rooted_identity: Option<(&'context str, u64, FilesystemSupport)>,
}

/// Assemble the confirmed capture from the first pass.
async fn build_view(
    pass: Pass,
    context: BuildViewContext<'_, '_>,
) -> Result<CapturedSourceView, ConstellationError> {
    let BuildViewContext {
        workspace,
        request,
        attempts,
        include_sections,
        budget,
        derived_deadline,
        derived_allowance,
        expected_raw_source_set_digest,
        rooted_identity,
    } = context;
    budget.check_deadline()?;
    let evaluated_at = rfc3339_now();

    // Identity collisions: two paths claiming one canonical key. Every
    // conflicting row is excluded and no winner is picked — choosing one
    // would publish one file's bytes under another file's identity.
    let mut by_key: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for file in &pass.files {
        budget.check_deadline()?;
        if let Some(parsed) = &file.parsed {
            by_key
                .entry(parsed.canonical_key.as_str())
                .or_default()
                .push(file.relative_path.clone());
        }
    }
    let collisions: BTreeMap<&str, Vec<String>> = by_key
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .collect();

    let previous: BTreeMap<&str, &SourceEntry> = match &request.previous {
        Some(prev) => prev
            .entries()
            .iter()
            .map(|e| (e.canonical_key.as_str(), e))
            .collect(),
        None => BTreeMap::new(),
    };

    // What a confirmed delete retired, by canonical key. Only present when a
    // published manifest is the baseline — a capture view cannot record a
    // confirmed absence, because absence is a verdict two published sets
    // produce, not one scan.
    let mut retired: BTreeMap<&str, u64> = BTreeMap::new();
    if let Some(prev) = &request.previous {
        for (key, incarnation) in prev.retired() {
            retired
                .entry(key)
                .and_modify(|floor| *floor = (*floor).max(incarnation))
                .or_insert(incarnation);
        }
    }

    let mut diagnostics: Vec<SourceDiagnostic> = Vec::new();
    let mut unusable: Vec<UnusableSource> = pass.unusable.clone();
    let mut artifacts: Vec<Arc<ParsedArtifact>> = Vec::new();
    let mut conflict_artifacts: Vec<Arc<ParsedArtifact>> = Vec::new();
    let mut entries: Vec<SourceEntry> = Vec::new();

    for file in &pass.files {
        budget.check_deadline()?;
        let Some(canonical) = file.parsed.clone() else {
            continue;
        };
        let mut parsed = canonical.into_configured(pass.body_prefix_chars);

        if let Some(paths) = collisions.get(parsed.canonical_key.as_str()) {
            unusable.push(UnusableSource {
                relative_path: file.relative_path.clone(),
                canonical_key: Some(parsed.canonical_key.clone()),
                code: DiagnosticCode::IdentityCollision,
                detail: format!(
                    "canonical key `{}` is claimed by {}",
                    parsed.canonical_key,
                    paths.join(", ")
                ),
            });
            conflict_artifacts.push(Arc::new(parsed));
            continue;
        }

        // Incarnation changes on a confirmed delete/recreate or a change of
        // path; rowRevision grows when the bytes change. Neither is invented
        // when there is no previous observation to compare against.
        //
        // A live previous entry is authoritative: it means the recreate has
        // already been published, carrying an incarnation that is above
        // whatever the tombstone retired. Honouring the tombstone then would
        // bump the identity again on *every* pass and nothing would ever
        // converge.
        //
        // The tombstone is consulted only when the key has no live entry —
        // which is exactly the state a confirmed delete leaves behind, and
        // exactly the state in which a byte-identical recreate at the same
        // path would otherwise reproduce the retired row's
        // `(incarnation, row_revision)`. `SemanticColumns::is_preserved_for`
        // compares those very fields, so reproducing them preserves the
        // deleted document's vector and satisfies its outstanding job. Skipping
        // past the retired incarnation is what makes the fence real.
        match previous.get(parsed.canonical_key.as_str()) {
            None => {
                parsed.incarnation = match retired.get(parsed.canonical_key.as_str()) {
                    Some(retired_incarnation) => {
                        checked_increment("incarnation", *retired_incarnation)?
                    }
                    None => 1,
                };
                parsed.row_revision = 1;
            }
            Some(prev) => {
                if prev.relative_path == parsed.relative_path {
                    parsed.incarnation = prev.incarnation;
                    parsed.row_revision = if prev.source_digest == parsed.source_digest {
                        prev.row_revision
                    } else {
                        checked_increment("row_revision", prev.row_revision)?
                    };
                } else {
                    parsed.incarnation = checked_increment("incarnation", prev.incarnation)?;
                    parsed.row_revision = 1;
                }
            }
        }

        diagnostics.extend(parsed.diagnostics.iter().cloned());
        let diagnostic_codes: Vec<String> = parsed
            .diagnostics
            .iter()
            .map(|d| d.code.as_str().to_string())
            .collect();

        entries.push(SourceEntry {
            canonical_key: parsed.canonical_key.clone(),
            relative_path: parsed.relative_path.clone(),
            checkout_id: String::new(),
            index_epoch: 0,
            incarnation: parsed.incarnation,
            row_revision: parsed.row_revision,
            source_digest: parsed.source_digest.clone(),
            input_digest: Some(parsed.input_digest.clone()),
            profile_id: parsed.profile_id.clone(),
            semantic_state: parsed.semantic_state,
            diagnostic_codes,
            observed_at: evaluated_at.clone(),
        });
        artifacts.push(Arc::new(parsed));
    }

    artifacts.sort_by(|a, b| a.canonical_key.cmp(&b.canonical_key));
    entries.sort_by(|a, b| a.relative_path.as_bytes().cmp(b.relative_path.as_bytes()));
    conflict_artifacts.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    unusable.sort_by(|a, b| a.relative_path.as_bytes().cmp(b.relative_path.as_bytes()));
    diagnostics.extend(
        unusable.iter().map(|u| {
            SourceDiagnostic::for_source(u.code, u.relative_path.clone(), u.detail.clone())
        }),
    );

    let enumerated_paths: Vec<String> =
        pass.files.iter().map(|f| f.relative_path.clone()).collect();
    let coverage = Coverage {
        expected: enumerated_paths.len(),
        read: entries.len(),
        invalid: unusable
            .iter()
            .filter(|u| {
                matches!(
                    u.code,
                    DiagnosticCode::UnreadableSource | DiagnosticCode::InvalidLinks
                )
            })
            .count(),
        unavailable: unusable
            .iter()
            .filter(|u| u.code == DiagnosticCode::MissingIdentity)
            .count(),
        excluded: unusable
            .iter()
            .filter(|u| u.code == DiagnosticCode::IdentityCollision)
            .count(),
    };
    let source_set_digest = compute_source_set_digest(&pass, &entries);
    if let Some(expected) = expected_raw_source_set_digest {
        let raw_config_digest = raw_config_digest(pass.config_bytes.as_deref());
        let raw_source_set_digest = compute_raw_source_set_digest(
            &pass,
            &raw_config_digest,
            |key| !collisions.contains_key(key),
            || budget.check_deadline(),
        )?;
        verify_raw_source_witness(Some(expected), &raw_source_set_digest, || {
            budget.check_deadline()
        })?;
    } else {
        budget.check_deadline()?;
    }

    // Sections derive from the confirmed immutable set, never from a second
    // read. Parent-key order is the artifacts order (already sorted); the
    // ordinal keeps each parent's rows in document order.
    //
    // With no usable metadata the set is **exactly empty**, and that emptiness
    // is the whole signal: the capture publishes zero semantic sections rather
    // than character windows carrying the previous layout's `#sN` keys. Old
    // vectors may remain as inert cache rows; nothing here makes them current.
    let mut sections = Vec::new();
    let section_tokenizer = pass.layout_probe.0.tokenizer().filter(|_| include_sections);
    let section_generation_ran = section_tokenizer.is_some();
    if let Some(tokenizer) = section_tokenizer {
        let budgets = pass.layout_probe.budgets()?;
        let section_started = Instant::now();
        let section_deadline = derived_allowance
            .and_then(|allowance| section_started.checked_add(allowance))
            .map_or(derived_deadline, |allowance_deadline| {
                allowance_deadline.min(derived_deadline)
            });
        let section_result = (|| {
            for artifact in &artifacts {
                check_derived_deadline(section_deadline, section_started)?;
                let mut rows = sections_for_with_check(artifact, tokenizer, &budgets, &|| {
                    check_derived_deadline(section_deadline, section_started)
                })?;
                sections.append(&mut rows);
                check_derived_deadline(section_deadline, section_started)?;
            }
            check_derived_deadline(section_deadline, section_started)?;
            verify_bodies_are_fully_covered_with_check(&artifacts, &sections, || {
                check_derived_deadline(section_deadline, section_started)
            })?;
            check_derived_deadline(section_deadline, section_started)
        })();
        report_reconcile_timing("section_generation", section_started, artifacts.len());
        section_result?;
    }

    if section_generation_ran {
        check_derived_deadline(derived_deadline, budget.started)?;
    } else {
        budget.check_deadline()?;
    }

    let (checkout_id, index_epoch, filesystem_support) =
        if let Some((checkout_id, index_epoch, support)) = rooted_identity {
            (checkout_id.to_owned(), index_epoch, support)
        } else {
            let index_root = workspace.join("lance");
            let (support, _write_barrier, fs_diagnostic) =
                guarded_sync_stage(|| budget.check_deadline(), || platform_barrier(&index_root))?;
            if let Some(diagnostic) = fs_diagnostic {
                diagnostics.push(diagnostic);
            }
            budget.check_deadline()?;
            let identity = IndexIdentity::derive(&IndexLocation::new(&index_root)).await;
            budget.check_deadline()?;
            (
                identity.checkout_id().to_owned(),
                identity.index_epoch(),
                support,
            )
        };
    for entry in &mut entries {
        entry.checkout_id.clone_from(&checkout_id);
        entry.index_epoch = index_epoch;
    }

    let mut snapshot = DigestBuilder::new(SNAPSHOT_DOMAIN);
    snapshot
        .field(source_set_digest.as_bytes())
        .field(evaluated_at.as_bytes())
        .field(checkout_id.as_bytes());
    let snapshot_id = snapshot.finish_hex();
    let (layout, tokenizer) = pass.layout_probe.into_parts();

    Ok(CapturedSourceView {
        workspace: workspace.to_path_buf(),
        checkout_id,
        index_epoch,
        snapshot_id,
        evaluated_at,
        source_set_digest,
        config_digest: pass.config_digest,
        config_disposition: pass.config_disposition,
        layout,
        tokenizer,
        body_prefix_chars: pass.body_prefix_chars,
        artifacts,
        conflict_artifacts,
        sections,
        entries,
        unusable,
        enumerated_paths,
        coverage,
        diagnostics,
        confirmed: true,
        filesystem_support,
        attempts,
    })
}

/// SHA-256 over the versioned domain, the config digest, every
/// length-prefixed sorted `(relativePath, sourceDigest)` pair, and every
/// enumerated-but-unusable path.
///
/// The unusable paths are inside the digest on purpose: a file that became
/// unreadable must change the source set, otherwise two passes would "agree"
/// across a disappearance only one of them observed.
fn compute_source_set_digest(pass: &Pass, entries: &[SourceEntry]) -> String {
    let mut digest = DigestBuilder::new(SOURCE_SET_DOMAIN);
    digest
        .field(b"source-set")
        .field(pass.config_digest.as_bytes());

    for file in &pass.files {
        digest.field(b"path").field(file.relative_path.as_bytes());
        // Statement, not tail expression: `DigestBuilder::field` returns
        // `&mut Self`, and a `match` used as a value would demand `()`.
        match &file.source_digest {
            Some(source_digest) => {
                digest.field(source_digest.as_bytes());
            }
            None => {
                digest.field(b"");
            }
        }
    }
    for unusable in &pass.unusable {
        digest
            .field(b"unusable")
            .field(unusable.relative_path.as_bytes())
            .field(unusable.code.as_str().as_bytes());
    }
    for entry in entries {
        digest
            .field(b"key")
            .field(entry.canonical_key.as_bytes())
            .field(entry.source_digest.as_bytes());
    }
    digest.finish_hex()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn late_filesystem_stage_blocks_next_config_dir_and_entry_stage() {
        for stage in ["config stat", "directory read", "next entry"] {
            let expired = std::cell::Cell::new(false);
            let previous_calls = std::cell::Cell::new(0);
            let next_calls = std::cell::Cell::new(0);
            let check = || {
                if expired.get() {
                    Err(ConstellationError::SourceBusy {
                        attempts: 1,
                        elapsed_ms: 1,
                    })
                } else {
                    Ok(())
                }
            };
            let previous = guarded_async_stage(&check, || async {
                previous_calls.set(previous_calls.get() + 1);
                expired.set(true);
            })
            .await;
            assert!(
                matches!(previous, Err(ConstellationError::SourceBusy { .. })),
                "{stage}"
            );
            let next = guarded_async_stage(&check, || async {
                next_calls.set(next_calls.get() + 1);
            })
            .await;
            assert!(
                matches!(next, Err(ConstellationError::SourceBusy { .. })),
                "{stage}"
            );
            assert_eq!(previous_calls.get(), 1, "{stage}");
            assert_eq!(next_calls.get(), 0, "{stage}");
        }
    }

    #[test]
    fn late_stage_blocks_platform_barrier_before_it_starts() {
        let calls = std::cell::Cell::new(0);
        let check = || {
            Err(ConstellationError::SourceBusy {
                attempts: 1,
                elapsed_ms: 1,
            })
        };
        let result = guarded_sync_stage(check, || calls.set(calls.get() + 1));
        assert!(matches!(result, Err(ConstellationError::SourceBusy { .. })));
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn equal_digest_does_not_hide_config_presence_change() {
        fn observation(config_disposition: ConfigDisposition) -> Pass {
            Pass {
                files: Vec::new(),
                unusable: Vec::new(),
                config_digest: "same".to_string(),
                config_disposition,
                config_bytes: None,
                body_prefix_chars: DEFAULT_BODY_PREFIX_CHARS,
                layout_probe: SectionLayoutProbe::not_requested(),
            }
        }
        assert!(
            !observation(ConfigDisposition::Absent)
                .agrees_with(&observation(ConfigDisposition::Present))
        );
        assert!(
            observation(ConfigDisposition::Present)
                .agrees_with(&observation(ConfigDisposition::Present))
        );
    }

    #[test]
    fn pinned_preopen_rejects_expiry_without_debit() {
        let mut operation = CaptureBudget {
            duration: Duration::ZERO,
            ..CaptureBudget::default()
        };
        let source = operation.snapshot_source();
        assert!(matches!(
            source.check_read_admission(),
            Err(ConstellationError::SourceDeadline {
                stage: "federated_snapshot",
                ..
            })
        ));
        assert_eq!(operation.read_bytes, 0);
        assert_eq!(operation.logical_bytes, 0);
        assert_eq!(operation.candidates, 0);
    }

    #[test]
    fn anchored_read_enforces_cap_and_charges_sentinel() {
        use std::ffi::OsStr;
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        let path = workspace.join("data");
        let root = super::super::source_root::OpenedSourceRoot::open_registered(
            &workspace,
            &mut CaptureBudget::default(),
        )
        .unwrap();
        for size in [3usize, 4, 5] {
            std::fs::write(&path, vec![b'x'; size]).unwrap();
            let file = root.dir().open_file(OsStr::new("data")).unwrap().unwrap();
            let mut read_bytes = 0;
            let mut budget = PassBudget {
                read_bytes: &mut read_bytes,
                source_bytes: 0,
                source_byte_limit: 4,
                read_byte_limit: 4,
                source_candidate_limit: 10,
                operation_bytes_available: 4,
                operation_candidates_available: 10,
                candidates: 0,
                started: Instant::now(),
                duration: Duration::from_secs(5),
            };
            let result = budget.read_open_with_pool(&file, 4, &RETAINED_PAYLOAD_POOL);
            assert_eq!(result.is_ok(), size <= 4);
            assert_eq!(*budget.read_bytes, size as u64);
            if size == 5 {
                assert!(budget.check_read_budget().is_err());
            }
        }
    }

    #[test]
    fn canonical_probe_rejects_non_mappings_without_defaulting_config() {
        for input in [
            b"".as_slice(),
            b"  ",
            b"null",
            b"[]",
            b"word",
            b"foo: [",
            b"---\na: 1\n---\nb: 2",
        ] {
            assert!(canonical_config_probe(input).is_err());
        }
        assert!(canonical_config_probe(b"embedding:\n  chunk_size: wrong\n").is_ok());
    }

    #[tokio::test]
    async fn canonical_config_bytes_are_retained_even_when_full_decoder_rejects() {
        let temp = TempDir::new().unwrap();
        let checkout = temp.path().canonicalize().unwrap();
        let workspace = checkout.join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        let bytes = b"embedding:\n  chunk_size: not_a_number\n";
        std::fs::write(workspace.join("config.yaml"), bytes).unwrap();
        assert!(crate::workspace::init::decode_config(bytes).is_err());
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let captured = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(&workspace),
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await
        .unwrap();
        assert_eq!(captured.config_disposition(), ConfigDisposition::Present);
        assert_eq!(captured.config_bytes(), Some(bytes.as_slice()));
        assert!(!workspace.join("lance").exists());
        std::fs::write(workspace.join("config.yaml"), b"").unwrap();
        assert!(
            capture_canonical_census_at_with_budget(
                &CaptureRequest::new(&workspace),
                CaptureLimits::default(),
                &mut budget,
                &root
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn canonical_root_census_refuses_wrong_request_and_retains_confirmed_bytes() {
        let temp = TempDir::new().unwrap();
        let checkout = temp.path().canonicalize().unwrap();
        let workspace = checkout.join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(workspace.join("notes")).unwrap();
        let markdown = b"---\nid: NOTE-001\nkind: note\ntitle: test\n---\n\nbody\n";
        std::fs::write(workspace.join("notes/note.md"), markdown).unwrap();
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let wrong = CaptureRequest::new(checkout.join("other"));
        assert!(
            capture_canonical_census_at_with_budget(
                &wrong,
                CaptureLimits::default(),
                &mut budget,
                &root
            )
            .await
            .is_err()
        );
        assert_eq!(
            (budget.read_bytes, budget.logical_bytes, budget.candidates),
            (0, 0, 0)
        );
        let capture = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(&workspace),
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await
        .unwrap();
        assert!(capture.matches_root(&root));
        assert_eq!(capture.config_disposition(), ConfigDisposition::Absent);
        assert_eq!(capture.config_bytes(), None);
        assert_eq!(capture.artifacts().len(), 1);
        assert_eq!(capture.artifacts()[0].raw_bytes.as_ref(), markdown);
        assert!(!workspace.join("lance").exists());
    }

    #[tokio::test]
    async fn invalid_links_keep_lexical_text_but_block_strict_coverage() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        let notes = workspace.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let broken = b"---\nid: NOTE-001\nkind: note\ntitle: Broken\nlinks: invalid\n---\n\nSearchable phrase\n";
        let healthy = b"---\nid: NOTE-002\nkind: note\ntitle: Healthy\n---\n\nOther topic\n";
        std::fs::write(notes.join("broken.md"), broken).unwrap();
        std::fs::write(notes.join("healthy.md"), healthy).unwrap();
        let request = CaptureRequest::new(&workspace);
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let capture = capture_canonical_census_at_with_budget(
            &request,
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await
        .unwrap();
        assert_eq!(budget.read_bytes, 2 * (broken.len() + healthy.len()) as u64);
        assert!(!capture.is_complete());
        assert_eq!(capture.coverage().invalid, 1);
        assert_eq!(capture.artifacts().len(), 1);
        let lexical = &capture.lexical_invalid_links()[0];
        assert_eq!(lexical.raw_bytes.as_ref(), broken);
        assert_eq!(lexical.link_diagnostic.code, DiagnosticCode::InvalidLinks);
        assert!(lexical.body.to_lowercase().contains("searchable phrase"));
        assert!(!lexical.body.to_lowercase().contains("other topic"));
        assert!(
            capture.artifacts()[0]
                .body
                .to_lowercase()
                .contains("other topic")
        );
        assert!(capture.unusable().iter().any(
            |u| u.relative_path == "notes/broken.md" && u.code == DiagnosticCode::InvalidLinks
        ));
        let strict = capture_mutation_census(&request, CaptureLimits::default())
            .await
            .unwrap();
        assert!(!strict.coverage.is_complete());
        assert_eq!(strict.coverage.invalid, 1);
        assert_eq!(strict.artifacts.len(), 1);
        assert!(parse_artifact_file("notes/broken.md", Arc::from(broken.as_slice()), 100).is_err());
    }

    #[test]
    fn rooted_capture_payloads_contend_until_the_last_config_and_body_owners_drop() {
        static POOL: RetainedPool = RetainedPool {
            used: AtomicU64::new(0),
            limit: 512,
        };
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("notes")).unwrap();
        let config = b"{}\n";
        let markdown = b"---\nid: NOTE-001\nkind: note\ntitle: A\n---\n\nbody\n";
        std::fs::write(workspace.join("config.yaml"), config).unwrap();
        std::fs::write(workspace.join("notes/a.md"), markdown).unwrap();
        let root = super::super::source_root::OpenedSourceRoot::open_registered(
            &workspace,
            &mut CaptureBudget::default(),
        )
        .unwrap();
        let mut consumed = 0;
        let mut budget = PassBudget {
            read_bytes: &mut consumed,
            source_bytes: 0,
            source_byte_limit: MAX_SOURCE_BYTES,
            read_byte_limit: MAX_CAPTURE_READ_BYTES,
            source_candidate_limit: MAX_SOURCE_CANDIDATES,
            operation_bytes_available: MAX_OPERATION_BYTES,
            operation_candidates_available: MAX_OPERATION_CANDIDATES,
            candidates: 0,
            started: Instant::now(),
            duration: Duration::from_secs(30),
        };
        let first =
            anchored_pass_with_pool(&root, true, SourceSetScan::Canonical, &mut budget, &POOL)
                .unwrap();
        budget.source_bytes = 0;
        budget.candidates = 0;
        let second =
            anchored_pass_with_pool(&root, false, SourceSetScan::Canonical, &mut budget, &POOL)
                .unwrap();
        assert!(confirmed_passes(&first, &second, &budget).unwrap());
        drop(second);
        let capture = assemble_canonical(
            &root,
            &CaptureRequest::new(&workspace),
            first,
            SourceSetScan::Canonical,
            1,
            &budget,
        )
        .unwrap();
        let retained = POOL.used.load(Ordering::Acquire);
        assert_eq!(retained, (config.len() + markdown.len()) as u64);
        let raw = capture.artifacts()[0].raw_bytes.clone();
        let body = capture.artifacts()[0].body.clone();
        let section = CapturedText {
            backing: body.backing.clone(),
            range: body.range.clone(),
        };
        let saved_config = capture.config_bytes.as_ref().unwrap().clone();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let mut other = RetainedReservation {
                    pool: &POOL,
                    bytes: 0,
                };
                other.reserve(POOL.limit - retained).unwrap();
                held_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            held_rx.recv().unwrap();
            budget.source_bytes = 0;
            budget.candidates = 0;
            let rejected =
                anchored_pass_with_pool(&root, true, SourceSetScan::Canonical, &mut budget, &POOL);
            release_tx.send(()).unwrap();
            assert!(matches!(
                rejected,
                Err(CaptureFailure {
                    error: ConstellationError::SourceUnavailable { .. },
                    class: None,
                })
            ));
        });
        assert_eq!(POOL.used.load(Ordering::Acquire), retained);
        drop(capture);
        drop(raw);
        drop(body);
        assert_eq!(section.as_ref(), "body\n");
        assert_eq!(saved_config.as_ref(), config);
        assert_eq!(POOL.used.load(Ordering::Acquire), retained);
        drop(section);
        assert_eq!(POOL.used.load(Ordering::Acquire), config.len() as u64);
        drop(saved_config);
        assert_eq!(POOL.used.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn large_root_directory_stops_at_quota_and_releases_native_streams() {
        use std::ffi::OsStr;
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        let notes_path = workspace.join("notes");
        std::fs::create_dir_all(&notes_path).unwrap();
        let markdown = b"---\nid: NOTE-001\nkind: note\ntitle: A\n---\n\nbody\n";
        for number in 0..128 {
            std::fs::write(notes_path.join(format!("{number:03}.md")), markdown).unwrap();
        }
        let mut budget = CaptureBudget {
            source_candidate_limit: 7,
            ..CaptureBudget::default()
        };
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let request = CaptureRequest::new(&workspace);
        let result = capture_canonical_census_at_with_budget(
            &request,
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await;
        assert!(matches!(
            result,
            Err(ConstellationError::SourceUnavailable { .. })
        ));
        assert_eq!(budget.read_bytes, 7 * markdown.len() as u64);
        assert_eq!((budget.logical_bytes, budget.candidates), (0, 0));

        let dir = root.dir().open_dir(OsStr::new("notes")).unwrap().unwrap();
        let mut entries = dir.entries().unwrap();
        let calls = std::cell::Cell::new(0);
        let gate = || {
            let next = calls.get() + 1;
            calls.set(next);
            if next >= 3 {
                Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "expired"))
            } else {
                Ok(())
            }
        };
        loop {
            match entries.next_checked(&gate) {
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
                    break;
                }
                None => panic!("directory ended before deadline"),
            }
        }
        assert_eq!(calls.get(), 3);
        assert!(
            matches!(entries.next_checked(&gate), Some(Err(error)) if error.kind() == std::io::ErrorKind::TimedOut)
        );
        drop(entries);
        drop(dir);
        drop(root);
        std::fs::rename(&workspace, workspace.with_file_name("moved")).unwrap();
    }

    #[tokio::test]
    async fn oversized_root_config_debits_overflow_byte_and_never_returns_a_census() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(
            workspace.join("config.yaml"),
            vec![b'x'; MAX_CONFIG_BYTES as usize + 1],
        )
        .unwrap();
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let result = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(&workspace),
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await;
        assert!(
            matches!(result, Err(ConstellationError::SourceUnavailable { detail }) if detail.contains("config.yaml"))
        );
        assert_eq!(budget.read_bytes, MAX_CONFIG_BYTES + 1);
        assert_eq!(budget.logical_bytes, 0);
    }

    #[tokio::test]
    async fn nonregular_root_config_is_named_unavailable_and_deadline_remains_busy() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("config.yaml")).unwrap();
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let request = CaptureRequest::new(&workspace);
        let error = capture_canonical_census_at_with_budget(
            &request,
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, ConstellationError::SourceUnavailable { detail } if detail.contains("config.yaml"))
        );
        assert_eq!(budget.read_bytes, 0);
        let mut expired = CaptureBudget {
            duration: Duration::ZERO,
            ..CaptureBudget::default()
        };
        assert!(matches!(
            capture_canonical_census_at_with_budget(
                &request,
                CaptureLimits::default(),
                &mut expired,
                &root
            )
            .await,
            Err(ConstellationError::SourceDeadline { .. })
        ));
    }

    #[test]
    fn witness_bound_capture_refuses_b_to_c_to_b_while_unbound_capture_recovers() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        let path = workspace.join("config.yaml");
        let first_bytes = b"{}\n";
        let changed_bytes = b"embedding:\n  chunk_size: 37\n";
        std::fs::write(&path, first_bytes).unwrap();
        let root = super::super::source_root::OpenedSourceRoot::open_registered(
            &workspace,
            &mut CaptureBudget::default(),
        )
        .unwrap();
        let mut consumed = 0;
        let mut budget = PassBudget {
            read_bytes: &mut consumed,
            source_bytes: 0,
            source_byte_limit: MAX_SOURCE_BYTES,
            read_byte_limit: MAX_CAPTURE_READ_BYTES,
            source_candidate_limit: MAX_SOURCE_CANDIDATES,
            operation_bytes_available: MAX_OPERATION_BYTES,
            operation_candidates_available: MAX_OPERATION_CANDIDATES,
            candidates: 0,
            started: Instant::now(),
            duration: Duration::from_secs(30),
        };
        let first = anchored_pass(&root, true, SourceSetScan::Canonical, &mut budget).unwrap();
        let expected = raw_source_set_digest_for_pass(&first, &|| budget.check_deadline()).unwrap();
        let first_observation =
            verify_pass_raw_source_witness(Some(&expected), &first, &|| budget.check_deadline())
                .unwrap()
                .unwrap();

        std::fs::write(&path, changed_bytes).unwrap();
        budget.source_bytes = 0;
        let control = anchored_pass(&root, false, SourceSetScan::Canonical, &mut budget).unwrap();
        assert!(!first.agrees_with(&control));
        assert_eq!(first.config_bytes.as_deref(), Some(first_bytes.as_slice()));
        assert!(matches!(
            verify_pass_observation_matches(
                Some(&first_observation),
                &control,
                &|| budget.check_deadline(),
            ),
            Err(ConstellationError::SourceUnavailable { detail })
                if detail == "confirmed source census differs from the selected canonical basis"
        ));

        // Unbound ordinary capture keeps its existing retry behavior: restore
        // B before the next attempt and a stable B/B pair is accepted.
        assert!(!confirmed_passes(&first, &control, &budget).unwrap());
        std::fs::write(&path, first_bytes).unwrap();
        budget.source_bytes = 0;
        let retry = anchored_pass(&root, true, SourceSetScan::Canonical, &mut budget).unwrap();
        budget.source_bytes = 0;
        let confirmed = anchored_pass(&root, false, SourceSetScan::Canonical, &mut budget).unwrap();
        assert!(retry.agrees_with(&confirmed));
        let retry_observation =
            verify_pass_raw_source_witness(Some(&expected), &retry, &|| budget.check_deadline())
                .unwrap()
                .unwrap();
        verify_pass_observation_matches(Some(&retry_observation), &confirmed, &|| {
            budget.check_deadline()
        })
        .unwrap();
        assert_eq!(
            *budget.read_bytes,
            (3 * first_bytes.len() + changed_bytes.len()) as u64
        );
        budget.duration = Duration::ZERO;
        assert!(matches!(
            confirmed_passes(&retry, &confirmed, &budget),
            Err(ConstellationError::SourceDeadline {
                stage: "capture_pass",
                ..
            })
        ));
    }

    #[tokio::test]
    async fn canonical_artifact_matches_public_parser_and_retains_shared_bytes() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("notes")).unwrap();
        let bytes = b"---\nid: NOTE-001\nkind: note\ntitle: Example\ncustom_field: retained\n---\n\nText body\n";
        std::fs::write(workspace.join("notes/a.md"), bytes).unwrap();
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let capture = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(&workspace),
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await
        .unwrap();
        let canonical = capture.artifacts()[0].clone();
        let old = parse_artifact_file("notes/a.md", Arc::from(bytes.as_slice()), 3).unwrap();
        let converted = canonical.as_ref().clone().into_configured(3);
        assert_eq!(converted.canonical_key, old.canonical_key);
        assert_eq!(converted.title, old.title);
        assert_eq!(converted.body.as_ref(), old.body.as_ref());
        assert_eq!(converted.raw_bytes.as_ref(), old.raw_bytes.as_ref());
        assert_eq!(converted.frontmatter, old.frontmatter);
        assert_eq!(converted.outgoing, old.outgoing);
        assert_eq!(converted.source_digest, old.source_digest);
        assert_eq!(converted.input_digest, old.input_digest);
        let backing = Arc::downgrade(&canonical.raw_bytes.0);
        drop(capture);
        drop(canonical);
        assert!(backing.upgrade().is_some());
        drop(converted);
        assert!(backing.upgrade().is_none());
    }

    #[tokio::test]
    async fn canonical_root_obeys_candidate_and_cumulative_byte_limits() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("notes")).unwrap();
        std::fs::write(
            workspace.join("notes/a.md"),
            b"---\nid: NOTE-001\nkind: note\n---\n",
        )
        .unwrap();
        std::fs::write(
            workspace.join("notes/b.md"),
            b"---\nid: NOTE-002\nkind: note\n---\n",
        )
        .unwrap();
        let mut budget = CaptureBudget {
            source_candidate_limit: 1,
            ..CaptureBudget::default()
        };
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let request = CaptureRequest::new(&workspace);
        assert!(
            capture_canonical_census_at_with_budget(
                &request,
                CaptureLimits::default(),
                &mut budget,
                &root
            )
            .await
            .is_err()
        );
        assert!(budget.read_bytes > 0);
        let mut exhausted = CaptureBudget {
            read_byte_limit: 1,
            ..CaptureBudget::default()
        };
        assert!(
            capture_canonical_census_at_with_budget(
                &request,
                CaptureLimits::default(),
                &mut exhausted,
                &root
            )
            .await
            .is_err()
        );
        assert_eq!(exhausted.read_bytes, 2);
        assert!(
            capture_canonical_census_at_with_budget(
                &request,
                CaptureLimits::default(),
                &mut exhausted,
                &root
            )
            .await
            .is_err()
        );
        assert_eq!(exhausted.read_bytes, 2);
        let mut aggregate = CaptureBudget {
            source_byte_limit: 40,
            ..CaptureBudget::default()
        };
        assert!(
            capture_canonical_census_at_with_budget(
                &request,
                CaptureLimits::default(),
                &mut aggregate,
                &root
            )
            .await
            .is_err()
        );
        assert_eq!(aggregate.read_bytes, 41);
        assert_eq!(aggregate.logical_bytes, 0);
    }
    #[tokio::test]
    async fn rooted_semantic_capture_matches_managed_digest_and_preserves_previous_revision() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("notes")).unwrap();
        std::fs::write(workspace.join("config.yaml"), b"{}\n").unwrap();
        let path = workspace.join("notes/a.md");
        std::fs::write(
            &path,
            b"---\nid: NOTE-001\nkind: note\ntitle: A\n---\n\nFirst\n",
        )
        .unwrap();
        let request = CaptureRequest::new(&workspace);
        let old = capture_source(&request, CaptureLimits::default())
            .await
            .unwrap();
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let first = capture_source_at_with_budget(
            &request,
            CaptureLimits::default(),
            &mut budget,
            &root,
            "verified",
            7,
            FilesystemSupport::Supported,
        )
        .await
        .unwrap();
        assert_eq!(first.source_set_digest, old.source_set_digest);
        assert_eq!(first.config_digest, old.config_digest);
        assert_eq!(first.layout.fingerprint(), old.layout.fingerprint());
        assert_eq!(
            first.artifacts[0].input_digest,
            old.artifacts[0].input_digest
        );
        assert_eq!(
            (
                first.entries[0].checkout_id.as_str(),
                first.entries[0].index_epoch
            ),
            ("verified", 7)
        );
        std::fs::write(workspace.join("lance"), b"not an index").unwrap();
        std::fs::write(
            &path,
            b"---\nid: NOTE-001\nkind: note\ntitle: A\n---\n\nChanged\n",
        )
        .unwrap();
        let previous = CaptureRequest::new(&workspace).with_previous(Arc::new(first));
        let next = capture_source_at_with_budget(
            &previous,
            CaptureLimits::default(),
            &mut budget,
            &root,
            "verified",
            7,
            FilesystemSupport::Supported,
        )
        .await
        .unwrap();
        assert_eq!(next.entries[0].incarnation, 1);
        assert_eq!(next.entries[0].row_revision, 2);
        assert_eq!(next.filesystem_support, FilesystemSupport::Supported);
        assert!(
            capture_source_at_with_budget(
                &previous,
                CaptureLimits::default(),
                &mut budget,
                &root,
                "other",
                7,
                FilesystemSupport::Supported
            )
            .await
            .is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rooted_semantic_capture_reads_held_root_not_replacement() {
        let temp = TempDir::new().unwrap();
        let checkout = temp.path().canonicalize().unwrap();
        let workspace = checkout.join(".forgeplan");
        std::fs::create_dir_all(workspace.join("notes")).unwrap();
        std::fs::write(
            workspace.join("notes/a.md"),
            b"---\nid: NOTE-001\nkind: note\n---\n\nOriginal\n",
        )
        .unwrap();
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        std::fs::rename(&workspace, checkout.join("old")).unwrap();
        std::fs::create_dir_all(workspace.join("notes")).unwrap();
        std::fs::write(
            workspace.join("notes/a.md"),
            b"---\nid: NOTE-001\nkind: note\n---\n\nReplacement\n",
        )
        .unwrap();
        let captured = capture_source_at_with_budget(
            &CaptureRequest::new(&workspace),
            CaptureLimits::default(),
            &mut budget,
            &root,
            "verified",
            7,
            FilesystemSupport::Supported,
        )
        .await
        .unwrap();
        assert_eq!(captured.artifacts[0].body.as_ref(), "Original\n");
    }

    #[tokio::test]
    async fn rooted_semantic_capture_rejects_full_invalid_config_and_wrong_root() {
        let temp = TempDir::new().unwrap();
        let checkout = temp.path().canonicalize().unwrap();
        let workspace = checkout.join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(
            workspace.join("config.yaml"),
            b"embedding:\n  chunk_size: invalid\n",
        )
        .unwrap();
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let wrong = CaptureRequest::new(checkout.join("other"));
        assert!(
            capture_source_at_with_budget(
                &wrong,
                CaptureLimits::default(),
                &mut budget,
                &root,
                "verified",
                7,
                FilesystemSupport::Supported
            )
            .await
            .is_err()
        );
        assert_eq!(budget.read_bytes, 0);
        let request = CaptureRequest::new(&workspace);
        assert!(
            capture_source_at_with_budget(
                &request,
                CaptureLimits::default(),
                &mut budget,
                &root,
                "verified",
                7,
                FilesystemSupport::Supported
            )
            .await
            .is_err()
        );
        assert!(budget.read_bytes > 0);
        assert_eq!(budget.logical_bytes, 0);
    }

    #[tokio::test]
    async fn managed_digest_uses_the_layout_of_the_existing_semantic_capture() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("notes")).unwrap();
        std::fs::write(workspace.join("config.yaml"), b"{}\n").unwrap();
        std::fs::write(
            workspace.join("notes/a.md"),
            b"---\nid: NOTE-001\nkind: note\ntitle: A\n---\n\nBody\n",
        )
        .unwrap();
        let request = CaptureRequest::new(&workspace);
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let raw = capture_canonical_census_at_with_budget(
            &request,
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await
        .unwrap();
        let old = capture_source(&request, CaptureLimits::default())
            .await
            .unwrap();
        let (config, source) = raw.managed_digests(&old.layout.fingerprint());
        assert_eq!(config, old.config_digest);
        assert_eq!(source, old.source_set_digest);
    }

    #[tokio::test]
    async fn managed_digests_match_existing_capture_for_valid_invalid_and_colliding_files() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("notes")).unwrap();
        std::fs::write(workspace.join("config.yaml"), b"{}\n").unwrap();
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let request = CaptureRequest::new(&workspace);
        let artifact = "---\nid: NOTE-001\nkind: note\ntitle: One\n---\n\nbody\n";
        for case in 0..3 {
            std::fs::write(workspace.join("notes/a.md"), artifact).unwrap();
            if case == 1 {
                std::fs::write(
                    workspace.join("notes/b.md"),
                    "---\nid: NOTE-002\nkind: note\nlinks: invalid\n---\n",
                )
                .unwrap();
            } else if case == 2 {
                std::fs::write(workspace.join("notes/b.md"), artifact).unwrap();
            }
            let raw = capture_canonical_census_at_with_budget(
                &request,
                CaptureLimits::default(),
                &mut budget,
                &root,
            )
            .await
            .unwrap();
            let old = capture_mutation_census(&request, CaptureLimits::default())
                .await
                .unwrap();
            if case == 1 {
                assert!(
                    raw.unusable()
                        .iter()
                        .any(|u| u.relative_path == "notes/b.md"
                            && u.code == DiagnosticCode::InvalidLinks)
                );
                assert!(
                    old.unusable.iter().any(|u| u.relative_path == "notes/b.md"
                        && u.code == DiagnosticCode::InvalidLinks)
                );
            }
            let (config, source) = raw.managed_digests(&old.layout.fingerprint());
            assert_eq!(config, old.config_digest, "case {case}");
            assert_eq!(source, old.source_set_digest, "case {case}");
            assert_ne!(raw.config_digest(), config);
            assert_ne!(raw.source_set_digest(), source);
        }
    }

    #[tokio::test]
    async fn collision_details_remain_bounded_and_inventory_keeps_every_claimant() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        let notes = workspace.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let text = b"---\nid: NOTE-001\nkind: note\ntitle: Same\n---\n\nbody\n";
        for number in 0..64 {
            std::fs::write(
                notes.join(format!("{number:03}-{}.md", "x".repeat(120))),
                text,
            )
            .unwrap();
        }
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let raw = capture_canonical_census_at_with_budget(
            &CaptureRequest::new(&workspace),
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await
        .unwrap();
        let inventory = raw.diagnostic_inventory().unwrap();
        assert_eq!(inventory.len(), 64);
        assert_eq!(raw.conflict_artifacts().len(), 64);
        assert!(
            raw.unusable().iter().all(
                |item| item.code == DiagnosticCode::IdentityCollision && item.detail.len() < 80
            )
        );
        let paths: BTreeSet<_> = inventory
            .iter()
            .map(|item| item.relative_path.as_str())
            .collect();
        assert_eq!(paths.len(), 64);
    }

    #[tokio::test]
    async fn canonical_capture_ignores_corrupt_derived_index_and_retains_first_config() {
        let temp = TempDir::new().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir_all(workspace.join("lance/constellation")).unwrap();
        std::fs::write(
            workspace.join("lance/constellation/CURRENT.json"),
            b"not json",
        )
        .unwrap();
        std::fs::write(workspace.join("config.yaml"), b"{}\n").unwrap();
        let mut budget = CaptureBudget::default();
        let root =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        let request = CaptureRequest::new(&workspace);
        let captured = capture_canonical_census_at_with_budget(
            &request,
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await
        .unwrap();
        let original_digest = captured.config_digest().to_owned();
        std::fs::write(
            workspace.join("config.yaml"),
            b"embedding:\n  chunk_size: 37\n",
        )
        .unwrap();
        let later = capture_canonical_census_at_with_budget(
            &request,
            CaptureLimits::default(),
            &mut budget,
            &root,
        )
        .await
        .unwrap();
        assert_eq!(captured.config_bytes(), Some(b"{}\n".as_slice()));
        assert_eq!(captured.config_digest(), original_digest);
        assert_ne!(captured.config_digest(), later.config_digest());
        assert_ne!(captured.source_set_digest(), later.source_set_digest());
        let separately_opened =
            super::super::source_root::OpenedSourceRoot::open_registered(&workspace, &mut budget)
                .unwrap();
        assert!(!captured.matches_root(&separately_opened));
        assert!(captured.matches_root(&root.clone()));
    }

    #[tokio::test]
    async fn cumulative_sentinel_is_sticky_across_pinned_and_live_sources() {
        struct CountingReader<'a> {
            calls: &'a std::cell::Cell<usize>,
            bytes: &'a [u8],
        }
        impl std::io::Read for CountingReader<'_> {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                self.calls.set(self.calls.get() + 1);
                let count = output.len().min(self.bytes.len());
                output[..count].copy_from_slice(&self.bytes[..count]);
                self.bytes = &self.bytes[count..];
                Ok(count)
            }
        }
        let mut operation = CaptureBudget {
            read_byte_limit: 4,
            read_bytes: 4,
            ..CaptureBudget::default()
        };
        let calls = std::cell::Cell::new(0);
        let mut empty = operation.snapshot_source();
        assert!(empty.check_read_admission().is_ok());
        assert!(
            empty
                .read_blob(
                    CountingReader {
                        calls: &calls,
                        bytes: b""
                    },
                    false
                )
                .unwrap()
                .is_empty()
        );
        empty.finish().unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(operation.read_bytes, 4);
        assert_eq!(operation.logical_bytes, 0);
        let mut overflow = operation.snapshot_source();
        assert!(overflow.check_read_admission().is_ok());
        assert!(
            overflow
                .read_blob(
                    CountingReader {
                        calls: &calls,
                        bytes: b"x"
                    },
                    false
                )
                .is_err()
        );
        assert_eq!(operation.read_bytes, 5);
        let after_overflow = calls.get();
        let mut next = operation.snapshot_source();
        assert!(next.check_read_admission().is_err());
        assert!(
            next.read_blob(
                CountingReader {
                    calls: &calls,
                    bytes: b"y"
                },
                false
            )
            .is_err()
        );
        assert_eq!(calls.get(), after_overflow);
        let missing = tempfile::TempDir::new()
            .unwrap()
            .path()
            .join("does-not-exist");
        let error = capture_source_with_budget(
            &CaptureRequest::new(missing),
            CaptureLimits::default(),
            &mut operation,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("cumulative read byte limit"));
        assert_eq!(operation.read_bytes, 5);
    }

    #[test]
    fn section_stage_stops_at_injected_expiry() {
        let (_tmp, tokenizer, budgets) =
            crate::embed::tokenizer::testing::fixture_tokenizer(64).unwrap();
        let source = b"---\nid: NOTE-001\nkind: note\ntitle: Test\n---\n\nBody.\n";
        let artifact = parse_artifact_file("notes/a.md", Arc::from(&source[..]), 2000).unwrap();
        let checks = std::cell::Cell::new(0);
        let result = sections_for_with_check(&artifact, &tokenizer, &budgets, &|| {
            checks.set(checks.get() + 1);
            if checks.get() == 4 {
                Err(ConstellationError::SourceDeadline {
                    stage: "derived_sections",
                    elapsed_ms: 1,
                })
            } else {
                Ok(())
            }
        });
        assert!(matches!(
            result,
            Err(ConstellationError::SourceDeadline {
                stage: "derived_sections",
                ..
            })
        ));
        assert_eq!(checks.get(), 4);
    }

    #[tokio::test]
    async fn discarded_pass_releases_payload_without_refunding_io_and_late_agreement_refuses() {
        let tmp = workspace();
        let path = write_artifact(tmp.path(), "prds", "a.md", PRD);
        let changed = format!("{PRD}\nchanged\n");
        let mut consumed = 0u64;
        let mut budget = PassBudget {
            read_bytes: &mut consumed,
            source_bytes: 0,
            source_byte_limit: MAX_SOURCE_BYTES,
            read_byte_limit: MAX_CAPTURE_READ_BYTES,
            source_candidate_limit: MAX_SOURCE_CANDIDATES,
            operation_bytes_available: MAX_OPERATION_BYTES,
            operation_candidates_available: MAX_OPERATION_CANDIDATES,
            candidates: 0,
            started: Instant::now(),
            duration: Duration::from_secs(30),
        };
        let first = run_pass(tmp.path(), true, false, None, &mut budget)
            .await
            .unwrap();
        let weak = Arc::downgrade(&first.files[0].parsed.as_ref().unwrap().raw_bytes.0);
        std::fs::write(&path, &changed).unwrap();
        budget.source_bytes = 0;
        budget.candidates = 0;
        let second = run_pass(tmp.path(), false, false, None, &mut budget)
            .await
            .unwrap();
        assert!(!first.agrees_with(&second));
        drop(first);
        drop(second);
        assert!(weak.upgrade().is_none());
        assert_eq!(*budget.read_bytes, (PRD.len() + changed.len()) as u64);
        budget.source_bytes = 0;
        budget.candidates = 0;
        let retry = run_pass(tmp.path(), true, false, None, &mut budget)
            .await
            .unwrap();
        budget.source_bytes = 0;
        budget.candidates = 0;
        let control = run_pass(tmp.path(), false, false, None, &mut budget)
            .await
            .unwrap();
        assert!(retry.agrees_with(&control));
        assert_eq!(*budget.read_bytes, (PRD.len() + 3 * changed.len()) as u64);
        budget.duration = Duration::ZERO;
        assert!(matches!(
            confirmed_passes(&retry, &control, &budget),
            Err(ConstellationError::SourceDeadline {
                stage: "capture_pass",
                ..
            })
        ));
    }

    #[tokio::test]
    async fn config_capture_refuses_invalid_present_bytes_and_accepts_absence() {
        let tmp = workspace();
        let request = CaptureRequest::new(tmp.path());
        let absent = capture_mutation_census(&request, CaptureLimits::default())
            .await
            .unwrap();
        assert_eq!(absent.config_disposition, ConfigDisposition::Absent);

        let path = tmp.path().join("config.yaml");
        for (invalid, reason) in [
            ("", "empty"),
            ("embedding: [", "full config"),
            (
                "integrity:\n  duplicate_threshold: invalid\n",
                "full config",
            ),
        ] {
            std::fs::write(&path, invalid).unwrap();
            let error = capture_mutation_census(&request, CaptureLimits::default())
                .await
                .unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
            assert_eq!(std::fs::read(&path).unwrap(), invalid.as_bytes());
        }
        std::fs::write(&path, "embedding:\n  chunk_size: 37\n").unwrap();
        let valid = capture_mutation_census(&request, CaptureLimits::default())
            .await
            .unwrap();
        assert_eq!(valid.body_prefix_chars, 37);
        assert_eq!(valid.config_disposition, ConfigDisposition::Present);
    }

    #[tokio::test]
    async fn bounded_reader_accepts_limit_and_refuses_next_byte() {
        let tmp = workspace();
        let path = tmp.path().join("bytes");
        for length in [7, 8, 9] {
            std::fs::write(&path, vec![b'x'; length]).unwrap();
            let mut consumed = 0;
            let mut budget = PassBudget {
                read_bytes: &mut consumed,
                source_bytes: 0,
                source_byte_limit: MAX_SOURCE_BYTES,
                read_byte_limit: MAX_CAPTURE_READ_BYTES,
                source_candidate_limit: MAX_SOURCE_CANDIDATES,
                operation_bytes_available: MAX_OPERATION_BYTES,
                operation_candidates_available: MAX_OPERATION_CANDIDATES,
                candidates: 0,
                started: Instant::now(),
                duration: Duration::from_secs(30),
            };
            let result = budget.read(&path, 8).await;
            if length <= 8 {
                assert_eq!(result.unwrap().len(), length);
            } else {
                assert!(result.unwrap_err().to_string().contains("file byte limit"));
            }
            assert_eq!(consumed, length as u64);
        }
    }

    #[tokio::test]
    async fn bounded_reader_accounts_source_and_cumulative_sentinel() {
        let tmp = workspace();
        let path = tmp.path().join("bytes");
        std::fs::write(&path, b"ab").unwrap();
        for (source, cumulative, expected) in [
            (MAX_SOURCE_BYTES - 1, 0, "source byte limit"),
            (0, MAX_CAPTURE_READ_BYTES - 1, "cumulative read byte limit"),
        ] {
            let mut consumed = cumulative;
            let mut budget = PassBudget {
                read_bytes: &mut consumed,
                source_bytes: source,
                source_byte_limit: MAX_SOURCE_BYTES,
                read_byte_limit: MAX_CAPTURE_READ_BYTES,
                source_candidate_limit: MAX_SOURCE_CANDIDATES,
                operation_bytes_available: MAX_OPERATION_BYTES,
                operation_candidates_available: MAX_OPERATION_CANDIDATES,
                candidates: 0,
                started: Instant::now(),
                duration: Duration::from_secs(30),
            };
            let error = budget.read(&path, 8).await.unwrap_err();
            assert!(error.to_string().contains(expected));
            assert_eq!(consumed, cumulative + 2);
        }
    }

    #[tokio::test]
    async fn oversized_config_refuses_before_capture() {
        let tmp = workspace();
        let path = tmp.path().join("config.yaml");
        std::fs::write(&path, vec![b' '; MAX_CONFIG_BYTES as usize + 1]).unwrap();
        let error =
            capture_mutation_census(&CaptureRequest::new(tmp.path()), CaptureLimits::default())
                .await
                .unwrap_err();
        assert!(error.to_string().contains("file byte limit"));
        assert!(error.to_string().contains("config.yaml"));
        assert_eq!(std::fs::metadata(path).unwrap().len(), MAX_CONFIG_BYTES + 1);
    }

    #[tokio::test]
    async fn valid_config_boundary_accepts_cap_minus_one_and_cap() {
        let tmp = workspace();
        let path = tmp.path().join("config.yaml");
        for length in [MAX_CONFIG_BYTES as usize - 1, MAX_CONFIG_BYTES as usize] {
            let mut bytes = b"{}\n#".to_vec();
            bytes.resize(length, b'x');
            std::fs::write(&path, &bytes).unwrap();
            let capture =
                capture_mutation_census(&CaptureRequest::new(tmp.path()), CaptureLimits::default())
                    .await
                    .unwrap();
            assert_eq!(capture.body_prefix_chars, DEFAULT_BODY_PREFIX_CHARS);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[tokio::test]
    async fn candidate_limit_refuses_without_modifying_canonical_files() {
        let tmp = workspace();
        let first = write_artifact(tmp.path(), "notes", "a.md", PRD);
        let mut boundary_budget = CaptureBudget::for_fixture(4096, 1, Duration::from_secs(30));
        let captured = capture_mutation_census_with_budget(
            &CaptureRequest::new(tmp.path()),
            CaptureLimits {
                max_attempts: 2,
                budget: Duration::from_secs(30),
            },
            &mut boundary_budget,
        )
        .await
        .unwrap();
        assert_eq!(captured.enumerated_paths.len(), 1);
        let second = write_artifact(tmp.path(), "notes", "b.md", PRD);
        let mut budget = CaptureBudget::for_fixture(4096, 1, Duration::from_secs(30));
        let error = capture_mutation_census_with_budget(
            &CaptureRequest::new(tmp.path()),
            CaptureLimits {
                max_attempts: 2,
                budget: Duration::from_secs(30),
            },
            &mut budget,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("candidate limit"));
        assert_eq!(std::fs::read(first).unwrap(), PRD.as_bytes());
        assert_eq!(std::fs::read(second).unwrap(), PRD.as_bytes());
    }

    #[tokio::test]
    async fn recovered_edges_do_not_reuse_a_byte_identical_pre_upgrade_projection() {
        let tmp = workspace();
        let source = "---\nid: NOTE-001\nkind: note\nstatus: draft\ntitle: Stable identity\nslug: note-stable\n---\n\n---\nlinks:\n  - target: NOTE-002\n    relation: informs\n---\n\nBody.\n";
        write_artifact(tmp.path(), "notes", "NOTE-001-stable.md", source);
        let current = capture_source(
            &CaptureRequest::new(tmp.path()),
            CaptureLimits {
                budget: Duration::from_secs(120),
                ..CaptureLimits::default()
            },
        )
        .await
        .unwrap();
        let artifact = current.artifact("note-stable").unwrap();
        assert_eq!(artifact.canonical_key, "note-stable");
        assert!(
            artifact
                .outgoing
                .contains(&OutgoingEdge::new("NOTE-002", "informs"))
        );
        assert_eq!(artifact.raw_bytes.as_ref(), source.as_bytes());

        // The old format did not bind the metadata interpreter. Its bytes,
        // paths and canonical key can all match while its edge table is old.
        let mut old_config = DigestBuilder::new(SOURCE_SET_DOMAIN);
        old_config
            .field(b"config")
            .field(b"")
            .field(ARTIFACT_DIRS.join("\u{1}").as_bytes())
            .field(b"section_layout")
            .field(current.layout.fingerprint().as_bytes());
        assert_ne!(current.config_digest, old_config.finish_hex());
    }

    #[test]
    fn old_projection_captures_the_original_identity_and_source_dates() {
        let content = "---\nid: NOTE-001\nkind: note\nstatus: draft\ntitle: Compatibility source\n---\n\n---\nassigned_number: 1\ncreated: 2026-10-24\npredicted_number: 1\nslug: note-compatibility-source\nupdated: 2026-10-24\n---\n\nKeep NOTE-002.\n";
        let raw: Arc<[u8]> = Arc::from(content.as_bytes());
        let parsed = parse_artifact_file("notes/NOTE-001-source.md", raw, 512).unwrap();

        assert_eq!(parsed.canonical_key, "note-compatibility-source");
        assert_eq!(parsed.display_id, "NOTE-001");
        assert_eq!(
            parsed.identity.slug.as_deref(),
            Some("note-compatibility-source")
        );
        assert_eq!(parsed.identity.assigned_number, Some(1));
        assert_eq!(parsed.identity.predicted_number, Some(1));
        assert_eq!(parsed.created_at.as_deref(), Some("2026-10-24"));
        assert_eq!(parsed.updated_at.as_deref(), Some("2026-10-24"));
        assert_eq!(parsed.raw_bytes.as_ref(), content.as_bytes());
        assert!(parsed.body.ends_with("Keep NOTE-002.\n"));
    }

    #[test]
    fn source_timestamp_aliases_keep_precision_and_do_not_invent_missing_values() {
        let content = "---\nid: mem-original\nkind: memory\nstatus: active\ntitle: Convention\n---\n\n---\nid: mem-original\nkind: memory\ncreated: 2026-10-24T08:07:25.802334+00:00\n---\n\nRemember this convention.\n";
        let parsed =
            parse_artifact_file("memory/mem-original.md", Arc::from(content.as_bytes()), 512)
                .unwrap();

        assert_eq!(
            parsed.created_at.as_deref(),
            Some("2026-10-24T08:07:25.802334+00:00")
        );
        assert_eq!(parsed.updated_at, None);
    }

    #[test]
    fn missing_kind_uses_only_the_canonical_artifact_directory() {
        let source = "---\nid: PRD-092\nstatus: active\ntitle: Self maintaining index\n---\n\nLegacy source.\n";
        let parsed =
            parse_artifact_file("prds/PRD-092.md", Arc::from(source.as_bytes()), 512).unwrap();
        assert_eq!(parsed.kind, "prd");

        let explicit =
            "---\nid: PRD-093\nkind: prd\nstatus: active\ntitle: Explicit\n---\n\nBody.\n";
        let parsed =
            parse_artifact_file("prds/PRD-093.md", Arc::from(explicit.as_bytes()), 512).unwrap();
        assert_eq!(parsed.kind, "prd");

        for (path, kind_line) in [
            ("unknown/NOTE.md", ""),
            ("prds/PRD-094.md", "kind: \"\"\n"),
            ("prds/PRD-094.md", "kind: null\n"),
            ("prds/PRD-094.md", "kind: [prd]\n"),
            ("prds/PRD-094.md", "kind: mystery\n"),
            ("prds/PRD-094.md", "kind: note\n"),
        ] {
            let source = format!("---\nid: PRD-094\n{kind_line}title: Legacy\n---\n\nBody.\n");
            let error = parse_artifact_file(path, Arc::from(source.as_bytes()), 512)
                .expect_err("invalid or contradictory kind must be refused");
            assert_eq!(error.source.as_deref(), Some(path));
        }
    }

    #[test]
    fn explicit_source_timestamps_and_nulls_take_precedence_over_legacy_aliases() {
        for (fields, expected_created, expected_updated) in [
            (
                "created_at: 2026-10-01T12:34:56Z\nupdated_at: 2026-10-02T01:02:03Z\n",
                Some("2026-10-01T12:34:56Z"),
                Some("2026-10-02T01:02:03Z"),
            ),
            ("created_at: null\nupdated_at: null\n", None, None),
        ] {
            let content = format!(
                "---\nid: NOTE-001\nkind: note\n{fields}created: 2026-10-24\nupdated: 2026-10-24\n---\n\nBody.\n"
            );
            let parsed = parse_artifact_file(
                "notes/NOTE-001-original.md",
                Arc::from(content.as_bytes()),
                512,
            )
            .unwrap();

            assert_eq!(parsed.created_at.as_deref(), expected_created);
            assert_eq!(parsed.updated_at.as_deref(), expected_updated);
        }
    }

    const PRD: &str = "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\ndepth: standard\n---\n\nBody A.\n";

    fn workspace() -> TempDir {
        let tmp = TempDir::new().unwrap();
        for dir in ARTIFACT_DIRS {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        tmp
    }

    fn write_artifact(root: &Path, dir: &str, name: &str, content: &str) -> PathBuf {
        let dir = root.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    async fn capture(root: &Path) -> CapturedSourceView {
        capture_source(&CaptureRequest::new(root), CaptureLimits::default())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn canonical_capture_match_ignores_observation_time_only() {
        let tmp = workspace();
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        let semantic = capture(tmp.path()).await;

        let mut canonical = semantic.clone();
        let recheck_time = "2030-01-02T03:04:05.000Z".to_string();
        assert_ne!(semantic.evaluated_at, recheck_time);
        canonical.evaluated_at = recheck_time.clone();
        canonical.entries[0].observed_at = recheck_time;
        assert_eq!(
            semantic.entries[0].row_revision, canonical.entries[0].row_revision,
            "identical source input retains its row identity"
        );
        assert!(
            canonical_capture_matches(&semantic, &canonical),
            "an independent capture timestamp is not source identity"
        );

        canonical.entries[0].source_digest.push_str("-changed");
        assert!(
            !canonical_capture_matches(&semantic, &canonical),
            "a changed source digest must fail even when the source-set digest field is unchanged"
        );

        let mut changed_revision = semantic.clone();
        changed_revision.entries[0].row_revision += 1;
        assert_eq!(
            semantic.entries[0].input_digest, changed_revision.entries[0].input_digest,
            "the revision-only check must keep identical tokenizer input"
        );
        assert!(
            !canonical_capture_matches(&semantic, &changed_revision),
            "row revision is part of identity even when tokenizer input is unchanged"
        );
    }

    // -----------------------------------------------------------------------
    // Deterministic section layout.
    //
    // A capture resolves its layout from the process-wide model cache. That is
    // right in production and wrong in a unit test: without a downloaded
    // BGE-M3 the capture publishes **no** sections, so every section assertion
    // here would either panic or — worse — quietly pass vacuously on a machine
    // that happens to have one, and fail on one that does not. The same test
    // would then mean two different things depending on ambient state.
    //
    // So every test that asserts anything about sections installs its own
    // snapshot, built by [`crate::embed::tokenizer::testing`] and owned by the
    // test. The lock serialises the handful of tests that install one, because
    // the override is process-global: without it, one test's layout could be
    // swapped out from under another's capture mid-run.
    // -----------------------------------------------------------------------

    static LAYOUT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Installs a real tokenizer snapshot for the lifetime of the guard.
    struct FixtureLayout {
        _lock: std::sync::MutexGuard<'static, ()>,
        _cache: TempDir,
    }

    impl Drop for FixtureLayout {
        fn drop(&mut self) {
            // Before `_cache` is dropped: the snapshot has to outlive the
            // override that points at it, not the other way round.
            crate::embed::tokenizer::clear_test_layout_cache();
        }
    }

    /// A cache directory this test owns, holding one metadata-only snapshot.
    fn fixture_layout(limit: usize) -> FixtureLayout {
        // Poison-tolerant: a panicking test must not turn every later
        // layout-dependent test into a cascading failure.
        let lock = LAYOUT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cache = TempDir::new().unwrap();
        let snapshot = cache
            .path()
            .join(format!(
                "models--{}",
                super::super::jobs::DEFAULT_MODEL_REPO.replace('/', "--")
            ))
            .join("snapshots/rev-fixture");
        std::fs::create_dir_all(&snapshot).unwrap();
        crate::embed::tokenizer::testing::write_snapshot(&snapshot, limit).unwrap();
        crate::embed::tokenizer::set_test_layout_cache(Some(cache.path().to_path_buf()));
        FixtureLayout {
            _lock: lock,
            _cache: cache,
        }
    }

    #[tokio::test]
    async fn admission_ignores_model_metadata_but_preserves_public_read_fingerprints() {
        let layout = fixture_layout(crate::embed::tokenizer::MAX_TOKENS_CEILING);
        let tmp = workspace();
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        let request = CaptureRequest::new(tmp.path());
        let full = capture_source(&request, CaptureLimits::default())
            .await
            .unwrap();
        let canonical = capture_canonical_census(&request, CaptureLimits::default())
            .await
            .unwrap();
        let admission = capture_mutation_census(&request, CaptureLimits::default())
            .await
            .unwrap();
        assert!(
            !full.sections.is_empty(),
            "the fixture must back real token windows"
        );
        assert_eq!(canonical.source_set_digest, full.source_set_digest);
        assert_ne!(admission.source_set_digest, full.source_set_digest);
        assert!(admission.is_complete());
        assert!(admission.tokenizer.is_none());
        assert_eq!(
            admission.artifact("PRD-001").unwrap().body.as_ref(),
            "Body A.\n"
        );

        let metadata = layout
            ._cache
            .path()
            .join(format!(
                "models--{}",
                super::super::jobs::DEFAULT_MODEL_REPO.replace('/', "--")
            ))
            .join("snapshots/rev-fixture/tokenizer.json");
        std::fs::write(metadata, b"{broken tokenizer").unwrap();
        let unreadable = capture_source(&request, CaptureLimits::default())
            .await
            .unwrap();
        let canonical_after = capture_canonical_census(&request, CaptureLimits::default())
            .await
            .unwrap();
        let admitted_after = capture_mutation_census(&request, CaptureLimits::default())
            .await
            .unwrap();
        assert!(!unreadable.layout.is_available());
        assert!(unreadable.sections.is_empty());
        assert_ne!(unreadable.source_set_digest, full.source_set_digest);
        assert_eq!(
            canonical_after.source_set_digest,
            unreadable.source_set_digest
        );
        assert_eq!(
            admitted_after.source_set_digest,
            admission.source_set_digest
        );
        assert!(admitted_after.is_complete());
    }

    #[tokio::test]
    async fn ordinary_mutation_is_independent_of_semantic_token_budget() {
        let _layout = fixture_layout(1);
        let tmp = workspace();
        let root = tmp.path().canonicalize().unwrap();
        write_artifact(&root, "prds", "PRD-001-auth.md", PRD);
        let _guard = crate::workspace::acquire_workspace_lock(&root)
            .await
            .unwrap();

        let admitted = super::super::facade::ensure_ordinary_mutation_allowed(&root);
        assert!(
            admitted.is_ok(),
            "ordinary authoring does not need an embedding token budget: {admitted:?}"
        );

        let sources = [super::super::federation::SourceSpec::new(&root)];
        let found = super::super::federation::federated_search(
            &sources,
            "Body A.",
            10,
            super::super::federation::QueryMode::Strict,
        )
        .await
        .unwrap();
        assert_eq!(
            found
                .hits
                .iter()
                .map(|hit| hit.canonical_key.as_str())
                .collect::<Vec<_>>(),
            vec!["PRD-001"]
        );
        assert!(!found.partial);

        write_artifact(&root, "prds", "PRD-002-broken.md", "not frontmatter");
        assert!(matches!(
            super::super::facade::ensure_ordinary_mutation_allowed(&root),
            Err(ConstellationError::SourceUnavailable { .. })
        ));
        assert!(matches!(
            super::super::federation::federated_search(
                &sources,
                "Body A.",
                10,
                super::super::federation::QueryMode::Strict,
            )
            .await,
            Err(ConstellationError::SourceUnavailable { .. })
        ));
    }

    /// The generation manifest a capture of this workspace would publish.
    ///
    /// This is the shape production capture continues from, so tests that
    /// exercise the identity baseline build one rather than holding a view —
    /// holding a view would test the `PreviousObservation::Capture` arm and
    /// leave the arm every production call site uses unexercised.
    fn published(captured: &CapturedSourceView) -> GenerationManifest {
        GenerationManifest::from_capture(captured, "gen-test", TableVersions::new(1, 1, 1))
    }

    #[tokio::test]
    async fn capture_reports_full_bytes_and_exact_digests() {
        let tmp = workspace();
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        let view = capture(tmp.path()).await;

        assert!(view.confirmed);
        assert_eq!(view.coverage.expected, 1);
        assert_eq!(view.coverage.read, 1);
        assert_eq!(view.entries.len(), 1);
        assert_eq!(view.entries[0].source_digest, sha256_hex(PRD.as_bytes()));
        let artifact = view.artifact("PRD-001").expect("parsed artifact");
        assert_eq!(artifact.status, "draft");
        assert_eq!(&*artifact.body, "Body A.\n");
    }

    #[tokio::test]
    async fn same_mtime_and_size_different_bytes_is_detected_by_content_digest() {
        let tmp = workspace();
        let path = write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        let first = capture(tmp.path()).await;

        let original_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let altered = PRD.replace("Body A.", "Body B.");
        assert_eq!(altered.len(), PRD.len(), "fixture must keep its length");
        std::fs::write(&path, &altered).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(original_mtime)
            .unwrap();

        let second = capture(tmp.path()).await;
        assert_ne!(
            first.source_set_digest, second.source_set_digest,
            "content digest, not mtime, is the identity"
        );
    }

    #[tokio::test]
    async fn unreadable_source_is_diagnosed_and_never_a_current_row() {
        let tmp = workspace();
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        write_artifact(
            tmp.path(),
            "prds",
            "PRD-002-broken.md",
            "---\nid: [unclosed\n",
        );
        let view = capture(tmp.path()).await;

        assert_eq!(view.coverage.expected, 2);
        assert_eq!(view.coverage.read, 1);
        assert_eq!(view.coverage.invalid, 1);
        assert!(!view.is_complete());
        assert!(view.is_unusable("prds/PRD-002-broken.md"));
        // The good row is untouched: an unreadable sibling is not a delete.
        assert!(view.artifact("PRD-001").is_some());
        assert!(
            view.diagnostics
                .iter()
                .any(|d| d.code == DiagnosticCode::UnreadableSource
                    && d.source.as_deref() == Some("prds/PRD-002-broken.md"))
        );
    }

    #[tokio::test]
    async fn duplicate_identity_excludes_every_conflicting_row() {
        let tmp = workspace();
        write_artifact(
            tmp.path(),
            "prds",
            "PRD-001-a.md",
            &PRD.replace("Body A.", "From A."),
        );
        write_artifact(
            tmp.path(),
            "prds",
            "PRD-001-b.md",
            &PRD.replace("Body A.", "From B."),
        );
        let view = capture(tmp.path()).await;

        assert_eq!(view.coverage.expected, 2);
        assert_eq!(view.coverage.read, 0);
        assert_eq!(view.coverage.excluded, 2);
        assert!(
            view.artifacts.is_empty(),
            "no automatic winner may be chosen"
        );
    }

    #[tokio::test]
    async fn outgoing_set_is_exact_sorted_and_case_sensitive() {
        let tmp = workspace();
        let content = "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\nlinks:\n  - target: RFC-002\n    relation: informs\n  - target: prd-001\n    relation: refines\n  - target: RFC-002\n    relation: informs\n---\n\nBody.\n";
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", content);
        let view = capture(tmp.path()).await;
        assert!(
            view.is_complete(),
            "valid duplicate edges do not make the census incomplete"
        );
        let artifact = view.artifact("PRD-001").unwrap();

        let edges: Vec<(&str, &str)> = artifact
            .outgoing
            .iter()
            .map(|e| (e.target.as_str(), e.relation.as_str()))
            .collect();
        assert_eq!(
            edges,
            vec![("RFC-002", "informs"), ("prd-001", "refines")],
            "the duplicate collapses and case is preserved verbatim"
        );
        assert!(
            artifact
                .diagnostics
                .iter()
                .any(|d| d.code == DiagnosticCode::InvalidLinks),
            "a duplicate valid edge retains its diagnostic"
        );
    }

    #[tokio::test]
    async fn malformed_link_entries_make_the_source_incomplete() {
        for entry in [
            "  - scalar\n",
            "  - relation: informs\n",
            "  - target: RFC-002\n",
            "  - target: ''\n    relation: informs\n",
            "  - target: RFC-002\n    relation: 42\n",
        ] {
            let tmp = workspace();
            let content = format!(
                "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\nlinks:\n  - target: RFC-002\n    relation: informs\n{entry}---\n\nBody.\n"
            );
            write_artifact(tmp.path(), "prds", "PRD-001-auth.md", &content);
            let view = capture(tmp.path()).await;
            assert!(!view.is_complete(), "accepted malformed entry: {entry}");
            assert_eq!(view.coverage.invalid, 1);
            assert!(view.artifact("PRD-001").is_none());
            assert!(view.diagnostics.iter().any(|d| {
                d.code == DiagnosticCode::InvalidLinks
                    && d.source.as_deref() == Some("prds/PRD-001-auth.md")
            }));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn malformed_link_blocks_mutation_and_preserves_current() {
        use crate::constellation::facade::{
            MaintainCapability, ensure_ordinary_mutation_allowed, maintain_index, resume_admission,
        };
        use crate::constellation::storage::CURRENT_FILE_NAME;

        resume_admission();
        let tmp = workspace();
        let root = tmp.path().canonicalize().unwrap();
        let source = "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\nlinks:\n  - target: RFC-002\n    relation: informs\n---\n\nBody.\n";
        write_artifact(&root, "prds", "PRD-001-auth.md", source);
        let mut capture_budget = CaptureBudget::default();
        let opened = super::super::source_root::OpenedSourceRoot::open_registered(
            &root,
            &mut capture_budget,
        )
        .unwrap();
        let capability = MaintainCapability::from_opened_root(root.clone(), opened).unwrap();
        let deadline = || Instant::now() + Duration::from_secs(120);
        maintain_index(&capability, CaptureLimits::default(), deadline())
            .await
            .unwrap();
        let current_path = capability.index_root().join(CURRENT_FILE_NAME);
        let current = std::fs::read(&current_path).unwrap();
        let broken = source.replace("    relation: informs\n", "");
        write_artifact(&root, "prds", "PRD-001-auth.md", &broken);

        let guard = crate::workspace::acquire_workspace_lock(&root)
            .await
            .unwrap();
        assert!(matches!(
            ensure_ordinary_mutation_allowed(&root),
            Err(ConstellationError::SourceUnavailable { .. })
        ));
        drop(guard);
        assert!(matches!(
            maintain_index(&capability, CaptureLimits::default(), deadline()).await,
            Err(ConstellationError::SourceUnavailable { .. })
        ));
        assert_eq!(std::fs::read(&current_path).unwrap(), current);
        assert_eq!(
            std::fs::read_to_string(root.join("prds/PRD-001-auth.md")).unwrap(),
            broken
        );
    }

    #[tokio::test]
    async fn row_revision_grows_on_byte_change_and_incarnation_on_path_change() {
        let tmp = workspace();
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        let baseline = capture(tmp.path()).await;
        assert_eq!(baseline.entries[0].row_revision, 1);
        assert_eq!(baseline.entries[0].incarnation, 1);

        write_artifact(
            tmp.path(),
            "prds",
            "PRD-001-auth.md",
            &PRD.replace("Body A.", "Changed."),
        );
        let changed = capture_source(
            &CaptureRequest::new(tmp.path()).with_previous(Arc::new(baseline)),
            CaptureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(changed.entries[0].row_revision, 2);
        assert_eq!(changed.entries[0].incarnation, 1);
    }

    #[tokio::test]
    async fn a_renamed_path_starts_a_new_incarnation() {
        let tmp = workspace();
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        let baseline = capture(tmp.path()).await;

        std::fs::remove_file(tmp.path().join("prds").join("PRD-001-auth.md")).unwrap();
        write_artifact(tmp.path(), "prds", "PRD-001-renamed.md", PRD);

        let after = capture_source(
            &CaptureRequest::new(tmp.path()).with_previous(Arc::new(baseline)),
            CaptureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(after.entries[0].incarnation, 2);
        assert_eq!(after.entries[0].row_revision, 1);
    }

    /// The published manifest is what production capture continues from, and
    /// it must carry identity forward exactly as a held capture view does.
    ///
    /// Without it every production pass re-derived `incarnation`/`row_revision`
    /// as `1`, so no edit ever moved `row_revision` and no rename ever moved
    /// `incarnation` — the two fences the semantic splice and the guarded
    /// completion both depend on.
    #[tokio::test]
    async fn a_published_manifest_baseline_carries_identity_forward() {
        let tmp = workspace();
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        let first = capture(tmp.path()).await;
        let manifest = published(&first);

        // An unchanged source reproduces the published identity exactly.
        let again = capture_source(
            &CaptureRequest::new(tmp.path()).with_published_manifest(Arc::new(manifest)),
            CaptureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(again.entries[0].incarnation, 1);
        assert_eq!(again.entries[0].row_revision, 1);

        // A byte change moves `row_revision` and holds `incarnation` — the
        // metadata-only shape whose vector must survive.
        write_artifact(
            tmp.path(),
            "prds",
            "PRD-001-auth.md",
            &PRD.replace("status: draft", "status: active"),
        );
        let edited = capture_source(
            &CaptureRequest::new(tmp.path()).with_published_manifest(Arc::new(published(&again))),
            CaptureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            edited.entries[0].row_revision, 2,
            "the bytes moved, so the row revision must too"
        );
        assert_eq!(
            edited.entries[0].incarnation, 1,
            "a metadata edit is the same document, not a new incarnation"
        );
        assert_eq!(
            edited.entries[0].input_digest, first.entries[0].input_digest,
            "this is what makes the edit preservable: the tokenizer's input \
             did not move"
        );

        // A rename moves `incarnation`, because the row is now at a path the
        // published generation never described.
        std::fs::rename(
            tmp.path().join("prds").join("PRD-001-auth.md"),
            tmp.path().join("prds").join("PRD-001-moved.md"),
        )
        .unwrap();
        let renamed = capture_source(
            &CaptureRequest::new(tmp.path()).with_published_manifest(Arc::new(published(&edited))),
            CaptureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(renamed.entries[0].incarnation, 2);
        assert_eq!(renamed.entries[0].row_revision, 1);
    }

    /// The confirmed-delete/recreate fence: byte-identical content recreated
    /// at the same path must NOT reproduce the deleted row's identity.
    ///
    /// This is the case the missing manifest baseline left open. Without a
    /// baseline the capture minted `1` for everything, so the recreated
    /// document came back as `(incarnation 1, row_revision 1)` — the exact
    /// tuple `SemanticColumns::is_preserved_for` compares, and the exact tuple
    /// an outstanding `EmbeddingJob` binding carries. The deleted document's
    /// vector was therefore preserved onto its replacement and its stale
    /// completion was admitted.
    #[tokio::test]
    async fn a_byte_identical_recreate_after_a_confirmed_delete_gets_a_new_incarnation() {
        let tmp = workspace();
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        let first = capture(tmp.path()).await;

        // The delete is confirmed: the complete capture no longer enumerates
        // the path, so the reconciler records a tombstone naming the retired
        // incarnation. That verdict is what the manifest carries forward.
        std::fs::remove_file(tmp.path().join("prds").join("PRD-001-auth.md")).unwrap();
        let absent = capture(tmp.path()).await;
        assert!(
            absent.entries.is_empty(),
            "the delete must actually be observed as an absence"
        );
        let deleted_generation = {
            let mut manifest = published(&first);
            manifest.source_entries = Vec::new();
            manifest.tombstones = vec![Tombstone {
                canonical_key: "PRD-001".to_string(),
                relative_path: "prds/PRD-001-auth.md".to_string(),
                source_digest: first.entries[0].source_digest.clone(),
                incarnation: first.entries[0].incarnation,
                observed_at: absent.evaluated_at.clone(),
            }];
            manifest
        };

        // Byte-identical content, same path, same key. Nothing observable
        // distinguishes it from the deleted document — only the tombstone.
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        let recreated = capture_source(
            &CaptureRequest::new(tmp.path()).with_published_manifest(Arc::new(deleted_generation)),
            CaptureLimits::default(),
        )
        .await
        .unwrap();

        assert_eq!(recreated.entries.len(), 1);
        let entry = &recreated.entries[0];
        assert_eq!(
            entry.source_digest, first.entries[0].source_digest,
            "this test only means something if the bytes are identical"
        );
        assert_eq!(
            entry.incarnation, 2,
            "the recreate must skip past the incarnation the delete retired"
        );
        assert_eq!(
            entry.row_revision, 1,
            "a new incarnation starts at its first revision"
        );
    }

    /// A key that is still present must not be treated as retired, or every
    /// edit would be read as a delete/recreate.
    #[tokio::test]
    async fn a_live_key_ignores_a_tombstone_that_a_previous_generation_carried() {
        let tmp = workspace();
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        let first = capture(tmp.path()).await;

        // A manifest that still publishes the row AND carries a tombstone for
        // it — the state a generation is briefly in after the recreate is
        // published but before the tombstone is pruned. The live entry is the
        // truth; the tombstone must not resurrect a second bump.
        let carried = Tombstone {
            canonical_key: "PRD-001".to_string(),
            relative_path: "prds/PRD-001-auth.md".to_string(),
            source_digest: "an-older-digest".to_string(),
            incarnation: 1,
            observed_at: first.evaluated_at.clone(),
        };
        let mut manifest = published(&first);
        manifest.tombstones = vec![carried.clone()];

        let next = capture_source(
            &CaptureRequest::new(tmp.path()).with_published_manifest(Arc::new(manifest)),
            CaptureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            next.entries[0].incarnation, 1,
            "an unchanged, still-published row keeps the identity it has"
        );

        // And the reason that matters: once the recreate itself is published,
        // a *further* pass must not bump it again. A tombstone that keeps
        // winning over the live entry would make identity climb forever and
        // the index would never converge.
        let mut republished = published(&next);
        republished.tombstones = vec![carried];
        let stable = capture_source(
            &CaptureRequest::new(tmp.path()).with_published_manifest(Arc::new(republished)),
            CaptureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            stable.entries[0].incarnation, 1,
            "the published entry is authoritative once the recreate is \
             published; a surviving tombstone must not keep bumping it"
        );
        assert_eq!(stable.entries[0].row_revision, 1);
    }

    #[tokio::test]
    async fn config_digest_changes_when_config_changes() {
        // Pinned because `config_digest` now folds in the layout fingerprint:
        // with an ambient layout this comparison would depend on whether the
        // machine's cache changed between the two captures.
        let _layout = fixture_layout(crate::embed::tokenizer::MAX_TOKENS_CEILING);
        let tmp = workspace();
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        let before = capture(tmp.path()).await;

        std::fs::write(
            tmp.path().join("config.yaml"),
            "embedding:\n  chunk_size: 10\n",
        )
        .unwrap();
        let after = capture(tmp.path()).await;
        assert_ne!(before.config_digest, after.config_digest);
        assert_ne!(before.source_set_digest, after.source_set_digest);
    }

    #[tokio::test]
    async fn a_body_without_headings_gets_exactly_one_whole_body_section() {
        let _layout = fixture_layout(crate::embed::tokenizer::MAX_TOKENS_CEILING);
        let tmp = workspace();
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        let view = capture(tmp.path()).await;

        let sections: Vec<_> = view.sections_of("PRD-001").collect();
        assert_eq!(sections.len(), 1, "every artifact owns at least one row");
        let section = sections[0];
        assert_eq!(section.canonical_key, "PRD-001#s0");
        assert_eq!(section.parent_key, "PRD-001");
        assert_eq!(section.ordinal, 0);
        assert_eq!(section.heading, None);
        assert_eq!(section.level, None);
        assert_eq!(&*section.content, "Body A.\n");
        // The digest covers exactly the string the tokenizer receives, measured
        // under **this capture's own** layout. For the fallback section that
        // string is byte-identical to the artifact's own input — `title + body
        // prefix` — so the digests legitimately agree; what keeps the rows
        // distinct is the key (`PRD-001` vs `PRD-001#s0`), which the binding
        // predicate carries.
        let (tokenizer, budgets) = view.section_layout().unwrap();
        assert_eq!(
            section.input_digest,
            section_input_digest(tokenizer, &budgets, "Auth", None, &section.content,).unwrap()
        );
        assert_eq!(
            section.input_digest, section.parent_input_digest,
            "a heading-less body embeds the same string twice — same digest, \
             different row keys"
        );
    }

    #[tokio::test]
    async fn a_preamble_and_headings_map_to_positional_sections() {
        let _layout = fixture_layout(crate::embed::tokenizer::MAX_TOKENS_CEILING);
        let tmp = workspace();
        let content = "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\ndepth: standard\n---\n\nIntro prose before any heading.\n\n## Problem\nLogin is slow.\n\n### Detail\nSubheading content stays inside Problem.\n\n## Goals\nMake it fast.\n";
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", content);
        let view = capture(tmp.path()).await;

        let sections: Vec<_> = view.sections_of("PRD-001").collect();
        let keys: Vec<&str> = sections.iter().map(|s| s.canonical_key.as_str()).collect();
        assert_eq!(
            keys,
            ["PRD-001#s0", "PRD-001#s1", "PRD-001#s2", "PRD-001#s3"]
        );

        let preamble = sections[0];
        assert_eq!(preamble.heading, None);
        assert_eq!(preamble.level, None);
        assert!(preamble.content.starts_with("Intro prose"));

        let problem = sections[1];
        assert_eq!(problem.heading.as_deref(), Some("Problem"));
        assert_eq!(problem.level, Some(2));
        // A nested heading is its own row, not part of the parent's content.
        assert!(!problem.content.contains("### Detail"));
        assert!(problem.content.contains("Login is slow."));

        let detail = sections[2];
        assert_eq!(detail.heading.as_deref(), Some("Detail"));
        assert_eq!(detail.level, Some(3));
        assert!(detail.content.contains("Subheading content"));

        let goals = sections[3];
        assert_eq!(goals.heading.as_deref(), Some("Goals"));
        assert!(goals.content.contains("Make it fast."));

        // Every section hash covers its own distinct input — `title +
        // heading + content` — measured under this capture's layout, and
        // headed sections hash a string the artifact input never produced.
        let (tokenizer, budgets) = view.section_layout().unwrap();
        let mut digests = std::collections::BTreeSet::new();
        for section in &sections {
            assert_eq!(
                section.input_digest,
                section_input_digest(
                    tokenizer,
                    &budgets,
                    "Auth",
                    section.heading.as_deref(),
                    &section.content,
                )
                .unwrap()
            );
            assert!(
                digests.insert(section.input_digest.clone()),
                "sections of one artifact must not share an input digest"
            );
        }
        assert!(
            sections
                .iter()
                .skip(1)
                .all(|s| s.input_digest != s.parent_input_digest),
            "a headed section's input is a different string than the artifact input"
        );
    }

    #[tokio::test]
    async fn a_heading_only_body_gets_no_preamble_row() {
        let _layout = fixture_layout(crate::embed::tokenizer::MAX_TOKENS_CEILING);
        let tmp = workspace();
        let content = "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\ndepth: standard\n---\n\n## Problem\nLogin is slow.\n";
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", content);
        let view = capture(tmp.path()).await;

        let sections: Vec<_> = view.sections_of("PRD-001").collect();
        assert_eq!(
            sections.len(),
            1,
            "whitespace before the first heading is not a section"
        );
        assert_eq!(sections[0].canonical_key, "PRD-001#s0");
        assert_eq!(sections[0].heading.as_deref(), Some("Problem"));
    }

    #[tokio::test]
    async fn section_sets_are_identical_across_two_captures() {
        let _layout = fixture_layout(crate::embed::tokenizer::MAX_TOKENS_CEILING);
        let tmp = workspace();
        let content = "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\ndepth: standard\n---\n\nIntro.\n\n## Problem\nSlow.\n\n## Goals\nFast.\n";
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", content);

        let first = capture(tmp.path()).await;
        let second = capture(tmp.path()).await;
        // Not vacuous: with no tokenizer both captures would produce empty
        // sets and this would "pass" while proving nothing about derivation.
        assert!(
            !first.sections.is_empty(),
            "the fixture must resolve a real layout, or this comparison is empty == empty"
        );
        assert_eq!(
            first.sections, second.sections,
            "derivation is a pure function of the bytes"
        );
    }

    #[tokio::test]
    async fn content_past_the_body_prefix_is_reachable_through_a_section() {
        let _layout = fixture_layout(crate::embed::tokenizer::MAX_TOKENS_CEILING);
        let tmp = workspace();
        // The tail marker sits past the artifact row's prefix: an artifact
        // vector alone could never match it. A section vector can, because
        // its input is the section's own prefix, not the body's.
        let tail = "THE_UNIQUE_TAIL_TOKEN xyzzy";
        let body = format!(
            "Intro.\n\n## Overview\n{}\n\n## Appendix\n{}\n",
            "a".repeat(DEFAULT_BODY_PREFIX_CHARS + 500),
            tail
        );
        let content = format!(
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\ndepth: standard\n---\n\n{body}"
        );
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", &content);
        let view = capture(tmp.path()).await;

        let artifact = view.artifact("PRD-001").unwrap();
        assert!(
            !artifact
                .embedding_input(DEFAULT_BODY_PREFIX_CHARS)
                .contains(tail),
            "the artifact input must actually clip the tail for this test to prove anything"
        );
        // A long section is windowed, so ordinals shift; find the Appendix
        // row by what it says, not by where it landed.
        let appendix = view
            .sections_of("PRD-001")
            .find(|row| row.heading.as_deref() == Some("Appendix"))
            .expect("the Appendix section exists");
        assert!(
            view.sections_of("PRD-001")
                .filter(|row| row.heading.as_deref() == Some("Overview"))
                .count()
                > 1,
            "the long Overview section must span several rows"
        );
        assert!(
            view.section_input(appendix).unwrap().contains(tail),
            "the section input carries what the artifact input clipped"
        );
    }

    #[tokio::test]
    async fn an_invalid_artifact_contributes_no_section_rows() {
        let _layout = fixture_layout(crate::embed::tokenizer::MAX_TOKENS_CEILING);
        let tmp = workspace();
        write_artifact(tmp.path(), "prds", "PRD-001-auth.md", PRD);
        write_artifact(
            tmp.path(),
            "prds",
            "PRD-002-broken.md",
            "---\nid: [unclosed\n\n## Hidden\nNever parsed.\n",
        );
        let view = capture(tmp.path()).await;

        assert!(!view.is_complete());
        assert!(
            !view.sections.is_empty(),
            "the valid artifact must still own rows, or `all` below is vacuously true"
        );
        assert!(
            view.sections.iter().all(|s| s.parent_key == "PRD-001"),
            "an artifact that was never parsed cannot mint section rows"
        );
    }

    #[tokio::test]
    async fn a_section_longer_than_one_token_window_is_windowed_across_rows() {
        // A small declared limit, so the body budget is a few dozen tokens and
        // a ~2500-character section is guaranteed to window into many rows
        // rather than depending on where the 512-token default happens to
        // divide it.
        let _layout = fixture_layout(64);
        let tmp = workspace();
        let long = "x".repeat(DEFAULT_BODY_PREFIX_CHARS + 500);
        let content = format!(
            "---\nid: PRD-900\nkind: prd\nstatus: draft\ntitle: Long\n---\n\n## Body\n\n{long}\n"
        );
        write_artifact(tmp.path(), "prds", "PRD-900-long.md", &content);
        let view = capture(tmp.path()).await;

        let rows: Vec<_> = view.sections_of("PRD-900").collect();
        assert!(
            rows.len() >= 2,
            "a section longer than the prefix must become several rows, got {rows:?}"
        );
        let joined: String = rows.iter().map(|row| row.content.as_ref()).collect();
        // The whole artifact body, heading included: a window set that covered
        // only the section's prose would leave `## Body` uncovered, and
        // trimming here would hide exactly that loss.
        let expected = view
            .artifact("PRD-900")
            .expect("the captured artifact")
            .body
            .as_ref()
            .to_string();
        assert_eq!(
            joined, expected,
            "the windows must cover every byte of the artifact body exactly once, heading included"
        );
        // The window budget is in **tokens**, and it is the same budget the
        // encoder will apply. The old oracle here was
        // `content.chars().count() <= DEFAULT_BODY_PREFIX_CHARS`, which was
        // precisely the claim that no longer holds: `body_prefix_chars` is now
        // an artifact-row-only budget, and a character count said nothing about
        // what the tokenizer would see. Keeping it would have kept asserting a
        // property this layout does not promise, while missing the one it does.
        let (tokenizer, budgets) = view.section_layout().unwrap();
        for row in &rows {
            let input = view.section_input(row).unwrap();
            let counted = tokenizer
                .count_with_special_tokens(&input)
                .expect("tokenizing a section input must not fail");
            assert!(
                counted <= budgets.max_tokens,
                "section `{}` produced an input of {counted} tokens against the layout's actual \
                 limit of {}",
                row.canonical_key,
                budgets.max_tokens
            );
        }
        // Windows are distinguished by their **ranges**, not by their input
        // digests. A run of `x` cut into several windows produces windows whose
        // embedding inputs are byte-identical, so their digests are equal and
        // a pairwise-digest assertion would be asserting the opposite of the
        // point: it would pass only for a body with no repeated content, and
        // fail for every legitimately uniform one. What must hold instead is
        // that consecutive rows carry different ranges, different keys, and
        // abut exactly.
        assert!(
            rows.windows(2).all(|pair| {
                pair[0].byte_start != pair[1].byte_start
                    && pair[0].byte_end != pair[1].byte_end
                    && pair[0].canonical_key != pair[1].canonical_key
                    && pair[0].byte_end == pair[1].byte_start
            }),
            "each window must own its own contiguous byte range and key; got {:?}",
            rows.iter()
                .map(|row| (
                    row.canonical_key.as_str(),
                    row.byte_start,
                    row.byte_end,
                    row.input_digest.as_str()
                ))
                .collect::<Vec<_>>()
        );
    }

    // -----------------------------------------------------------------------
    // The preamble boundary.
    //
    // A preamble is the run before the first heading. Its boundary comes from
    // `list_section_spans` — the same parse that produces the sections — so a
    // disagreement between the two would compute ranges from two readings of
    // one body.
    // -----------------------------------------------------------------------

    /// The first heading's byte offset, read from the section parse that
    /// production also uses.
    ///
    /// Production takes this boundary from `list_section_spans` rather than
    /// from a second parse, so a test that computed it any other way would
    /// check a different code path than the one that ships.
    fn first_heading_start(body: &str) -> Option<usize> {
        crate::artifact::sections::list_section_spans(body)
            .first()
            .map(|section| section.raw_range.start)
    }

    /// The preamble is the run before the first heading, reported at the
    /// offset of its first **real** byte.
    ///
    /// The trimming matters for the *description*: a reader asking where the
    /// prose begins should not be answered with the offset of a blank line.
    /// The rows themselves publish the untrimmed prefix.
    #[test]
    fn a_preamble_is_reported_at_the_offset_of_its_first_real_byte() {
        // Leading blank lines, then prose, then a heading.
        let body = "\n\n  Intro prose before any heading.\n\n## Problem\nLogin is slow.\n";
        let (offset, text) =
            preamble_span(body, first_heading_start(body)).expect("there is a preamble");

        assert_eq!(text, "Intro prose before any heading.");
        assert_eq!(
            &body[offset..offset + text.len()],
            text,
            "the reported offset must index the bytes actually returned; a body that starts with \
             blank lines is exactly where an untrimmed offset goes wrong"
        );
        assert!(
            body[..offset].chars().all(char::is_whitespace),
            "everything before the offset is whitespace by construction"
        );
    }

    #[test]
    fn a_blank_or_absent_preamble_is_none_rather_than_an_empty_row() {
        // No heading at all: the whole-body fallback owns the body, so there is
        // no preamble to mint.
        assert_eq!(
            preamble_span("Just prose, no heading anywhere.\n", None),
            None,
            "without a heading there is no preamble; an empty row here would duplicate the \
             whole-body fallback under a second key"
        );
        // A heading with nothing but whitespace before it.
        let blank = "\n\n   \n## Problem\nbody\n";
        assert_eq!(
            preamble_span(blank, first_heading_start(blank)),
            None,
            "a whitespace-only run is not prose and must not become a row"
        );
        assert_eq!(preamble_span("", None), None);
    }

    /// A fenced code block is not a heading, so `#` inside it does not end the
    /// preamble. Both helpers read the same parse, so if they disagreed the two
    /// would compute ranges from different readings of one body.
    #[test]
    fn a_fenced_block_does_not_end_the_preamble() {
        let body = "Intro.\n\n```\n# not a heading\n```\n\n## Real\nbody\n";
        let (offset, text) =
            preamble_span(body, first_heading_start(body)).expect("the fenced block is prose");
        assert_eq!(
            text, "Intro.\n\n```\n# not a heading\n```",
            "the preamble runs to the first real ATX heading, fence or not"
        );
        assert_eq!(&body[offset..offset + text.len()], text);
    }

    /// A whitespace-only prefix belongs to the **first section**, not to a row
    /// of its own, and the first section's published range therefore starts at
    /// byte `0`.
    ///
    /// This is the ownership rule that makes the tiling verifier satisfiable:
    /// a prefix cannot belong to both a preamble row and the first section, or
    /// to neither.
    #[test]
    fn a_whitespace_only_prefix_joins_the_first_section() {
        let body = "\n \t\n## A\nx\n";
        assert_eq!(
            first_heading_start(body),
            Some(4),
            "the leading run is whitespace, so the preamble helper declines it"
        );
        assert_eq!(
            preamble_span(body, first_heading_start(body)),
            None,
            "no prose, no preamble row"
        );
    }
}
