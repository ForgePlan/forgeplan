//! Private, process-owned model acquisition and inference protocol.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

const FLAG: &str = "--forgeplan-internal-model-worker";
const VERSION: u32 = 1;
const MAX_FRAME: usize = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Request {
    version: u32,
    id: u64,
    operation: Operation,
}

#[derive(Serialize, Deserialize)]
enum Operation {
    Obtain {
        model: String,
    },
    Open {
        model: String,
        snapshot: PathBuf,
    },
    Embed {
        texts: Vec<String>,
    },
    #[cfg(feature = "semantic-search")]
    ResolveProfile {
        cache: PathBuf,
        repo: String,
        engine: String,
        body_prefix_chars: usize,
    },
    #[cfg(feature = "semantic-search")]
    SnapshotDigest {
        snapshot: PathBuf,
    },
}

#[derive(Serialize, Deserialize)]
struct Response {
    version: u32,
    id: u64,
    result: std::result::Result<Reply, String>,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Obtained {
        model: String,
        snapshot: PathBuf,
    },
    Opened {
        model: String,
        snapshot: PathBuf,
        dim: usize,
    },
    Vectors {
        vectors: Vec<Vec<f32>>,
    },
    #[cfg(feature = "semantic-search")]
    Profile {
        profile: Box<crate::constellation::jobs::EmbeddingProfile>,
        snapshot_root: PathBuf,
        snapshot_id: String,
    },
    #[cfg(feature = "semantic-search")]
    SnapshotDigest {
        digest: String,
    },
}

fn write_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= MAX_FRAME, "model worker frame too large");
    writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> Result<T> {
    let mut size = [0; 4];
    reader.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    ensure!(size <= MAX_FRAME, "model worker frame too large");
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn validate_snapshot(snapshot: &Path, model: &str) -> Result<()> {
    let repo = super::resolve_repo(model)
        .ok_or_else(|| anyhow::anyhow!("unsupported embedding model: {model}"))?;
    let snapshots = snapshot.parent().context("snapshot has no parent")?;
    let repository = snapshots.parent().context("snapshot has no repository")?;
    ensure!(
        snapshot.file_name().is_some() && snapshots.file_name().is_some_and(|n| n == "snapshots"),
        "invalid snapshot path"
    );
    ensure!(
        repository.file_name().is_some_and(
            |n| n == std::ffi::OsStr::new(&format!("models--{}", repo.replace('/', "--")))
        ),
        "snapshot does not belong to model {model}"
    );
    for file in super::tract_engine::REQUIRED_FILES {
        ensure!(
            snapshot.join(file).is_file(),
            "cached snapshot missing {file}"
        );
    }
    let mut config = Vec::new();
    std::fs::File::open(snapshot.join("config.json"))?
        .take(1024 * 1024 + 1)
        .read_to_end(&mut config)?;
    ensure!(config.len() <= 1024 * 1024, "model config too large");
    let config: serde_json::Value = serde_json::from_slice(&config)?;
    ensure!(
        config
            .get("hidden_size")
            .and_then(serde_json::Value::as_u64)
            == Some(super::embedding_dim(model) as u64),
        "model configuration dimension mismatch"
    );
    Ok(())
}

/// A cloneable control for stopping and reaping an isolated worker. It admits
/// one child at a time and can supervise successive stages of a legacy batch.
#[derive(Clone)]
pub struct ModelWorkerControl {
    child: Arc<Mutex<Option<Child>>>,
    stopped: Arc<AtomicBool>,
    #[cfg(test)]
    test_mode: Option<&'static str>,
}

impl ModelWorkerControl {
    /// Create the control before starting the worker-opening thread.
    pub fn new() -> Self {
        Self {
            child: Arc::new(Mutex::new(None)),
            stopped: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            test_mode: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_mode(mut self, mode: &'static str) -> Self {
        self.test_mode = Some(mode);
        self
    }
    #[cfg(test)]
    pub(crate) fn was_reaped(&self) -> bool {
        self.child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .is_some_and(|child| child.try_wait().is_ok_and(|status| status.is_some()))
    }

    /// Whether cancellation has closed admission to the worker operation.
    pub fn is_cancelled(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Close admission, terminate the worker and wait for its process to exit.
    pub fn cancel_and_reap(&self) -> Result<()> {
        let mut slot = self.child.lock().unwrap_or_else(|e| e.into_inner());
        // Serialize cancellation with both child admission and slot release.
        self.stopped.store(true, Ordering::Release);
        if let Some(child) = slot.as_mut() {
            reap_child(child)?;
        }
        Ok(())
    }
}

fn reap_child(child: &mut Child) -> Result<()> {
    if child.try_wait()?.is_none() {
        if let Err(error) = child.kill()
            && child.try_wait()?.is_none()
        {
            return Err(error.into());
        }
        child.wait()?;
    }
    Ok(())
}

impl Default for ModelWorkerControl {
    fn default() -> Self {
        Self::new()
    }
}

struct Process {
    control: ModelWorkerControl,
    pipes: Option<(ChildStdin, ChildStdout)>,
    next_id: u64,
    deadline: Instant,
    release_on_drop: bool,
}

impl Process {
    fn spawn(deadline: Instant) -> Result<Self> {
        Self::spawn_controlled(deadline, &ModelWorkerControl::new())
    }

    fn spawn_controlled(deadline: Instant, control: &ModelWorkerControl) -> Result<Self> {
        ensure!(Instant::now() < deadline, "model worker deadline expired");
        let mut slot = control.child.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(
            !control.stopped.load(Ordering::Acquire),
            "model worker cancelled"
        );
        ensure!(slot.is_none(), "model worker control already in use");
        let mut command = Command::new(std::env::current_exe()?);
        #[cfg(test)]
        if let Some(mode) = control.test_mode {
            command
                .args([
                    "--exact",
                    "embed::worker::tests::worker_child",
                    "--nocapture",
                    "--quiet",
                ])
                .env("FORGEPLAN_TEST_WORKER_MODE", mode);
        } else {
            command.arg(FLAG);
        }
        #[cfg(not(test))]
        command.arg(FLAG);
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("could not start model worker")?;
        Self::attach(child, deadline, control, &mut slot)
    }

    #[cfg(test)]
    fn from_child(child: Child, deadline: Instant) -> Result<Self> {
        let control = ModelWorkerControl::new();
        let mut slot = control.child.lock().unwrap_or_else(|e| e.into_inner());
        Self::attach(child, deadline, &control, &mut slot)
    }

    fn attach(
        mut child: Child,
        deadline: Instant,
        control: &ModelWorkerControl,
        slot: &mut Option<Child>,
    ) -> Result<Self> {
        match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => {
                *slot = Some(child);
                Ok(Self {
                    control: control.clone(),
                    pipes: Some((stdin, stdout)),
                    next_id: 1,
                    deadline,
                    release_on_drop: false,
                })
            }
            _ => {
                control.stopped.store(true, Ordering::Release);
                if reap_child(&mut child).is_err() {
                    *slot = Some(child);
                }
                bail!("model worker pipes unavailable")
            }
        }
    }

    fn stop(&mut self) {
        let _ = self.control.cancel_and_reap();
        self.pipes.take();
    }

    fn request(&mut self, operation: Operation) -> Result<Reply> {
        self.request_controlled(operation, None)
    }

    fn request_controlled(
        &mut self,
        operation: Operation,
        give_up: Option<&dyn Fn() -> bool>,
    ) -> Result<Reply> {
        let result = self.request_inner(operation, give_up);
        if result.is_err() {
            self.stop();
        }
        result
    }

    fn request_inner(
        &mut self,
        operation: Operation,
        give_up: Option<&dyn Fn() -> bool>,
    ) -> Result<Reply> {
        ensure!(
            !self.control.stopped.load(Ordering::Acquire),
            "model worker cancelled"
        );
        ensure!(!give_up.is_some_and(|f| f()), "model worker cancelled");
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .context("model worker deadline expired")?;
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .context("model worker request id exhausted")?;
        let (mut input, mut output) = self.pipes.take().context("model worker is closed")?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        #[cfg(test)]
        let test_worker_banner = id == 1 && self.control.test_mode.is_some();
        let io = std::thread::spawn(move || {
            let result = (|| -> Result<Response> {
                #[cfg(test)]
                if test_worker_banner {
                    read_test_worker_banner(&mut output)?;
                }
                write_frame(
                    &mut input,
                    &Request {
                        version: VERSION,
                        id,
                        operation,
                    },
                )?;
                read_frame(&mut output)
            })();
            let _ = tx.send((result, input, output));
        });
        let received = loop {
            if self.control.stopped.load(Ordering::Acquire) {
                break Err(anyhow::anyhow!("model worker cancelled"));
            }
            if give_up.is_some_and(|f| f()) {
                break Err(anyhow::anyhow!("model worker cancelled"));
            }
            let Some(remaining) = self
                .deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                break Err(anyhow::anyhow!("model worker deadline expired"));
            };
            let wait = if give_up.is_some() {
                remaining.min(std::time::Duration::from_millis(20))
            } else {
                remaining
            };
            match rx.recv_timeout(wait) {
                Ok(response) => break Ok(response),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(anyhow::anyhow!("model worker pipe failed"));
                }
            }
        };
        if received.is_err() {
            self.stop();
        }
        let joined = io.join();
        let (response, input, output) = received?;
        joined.map_err(|_| anyhow::anyhow!("model worker I/O thread panicked"))?;
        self.pipes = Some((input, output));
        ensure!(
            !self.control.stopped.load(Ordering::Acquire),
            "model worker cancelled"
        );
        ensure!(!give_up.is_some_and(|f| f()), "model worker cancelled");
        ensure!(
            Instant::now() < self.deadline,
            "model worker result arrived after deadline"
        );
        let response = response.context("model worker protocol failed")?;
        ensure!(
            response.version == VERSION && response.id == id,
            "model worker response identity mismatch"
        );
        response
            .result
            .map_err(|e| anyhow::anyhow!("model worker failed: {e}"))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.release_on_drop {
            self.stop();
            return;
        }
        let mut slot = self.control.child.lock().unwrap_or_else(|e| e.into_inner());
        // Only a normally reaped child releases the slot. Keep the handle for
        // cancellation accounting or a later reap attempt after an OS error.
        if let Some(child) = slot.as_mut()
            && reap_child(child).is_ok()
            && !self.control.is_cancelled()
        {
            *slot = None;
        }
    }
}

/// Obtain the requested model in an owned process, bounded by the caller's deadline.
/// The caller is responsible for authorizing any download before calling this.
pub fn obtain_model_until(model_name: &str, deadline: Instant) -> Result<PathBuf> {
    obtain_model_until_controlled(model_name, deadline, &ModelWorkerControl::new())
}

/// Obtain a model through a worker that an async owner can cancel and reap.
pub fn obtain_model_until_controlled(
    model_name: &str,
    deadline: Instant,
    control: &ModelWorkerControl,
) -> Result<PathBuf> {
    super::resolve_repo(model_name).context("unsupported embedding model")?;
    let mut process = Process::spawn_controlled(deadline, control)?;
    let reply = process.request(Operation::Obtain {
        model: model_name.to_owned(),
    })?;
    match reply {
        Reply::Obtained { model, snapshot } if model == model_name => {
            validate_snapshot(&snapshot, model_name)?;
            ensure!(
                Instant::now() < deadline,
                "model worker result arrived after deadline"
            );
            Ok(snapshot)
        }
        _ => bail!("model worker returned wrong model or operation"),
    }
}

/// Resolve cached snapshot integrity in an owned child under the original deadline.
/// `control` is single-use and can cancel a blocked open or read from another thread.
#[cfg(feature = "semantic-search")]
pub fn resolve_profile_controlled(
    cache: &Path,
    repo: &str,
    engine: &str,
    body_prefix_chars: usize,
    deadline: Instant,
    control: &ModelWorkerControl,
) -> Result<crate::constellation::jobs::ResolvedProfile> {
    ensure!(
        super::resolve_repo("bge-m3") == Some(repo),
        "unsupported embedding repository"
    );
    let process = Process::spawn_controlled(deadline, control)?;
    resolve_profile_with_process(cache, repo, engine, body_prefix_chars, process)
}

#[cfg(feature = "semantic-search")]
fn resolve_profile_with_process(
    cache: &Path,
    repo: &str,
    engine: &str,
    body_prefix_chars: usize,
    mut process: Process,
) -> Result<crate::constellation::jobs::ResolvedProfile> {
    let deadline = process.deadline;
    let reply = process.request(Operation::ResolveProfile {
        cache: cache.to_path_buf(),
        repo: repo.to_owned(),
        engine: engine.to_owned(),
        body_prefix_chars,
    })?;
    let Reply::Profile {
        profile,
        snapshot_root,
        snapshot_id,
    } = reply
    else {
        bail!("model worker returned wrong operation");
    };
    ensure!(
        !snapshot_id.is_empty()
            && Path::new(&snapshot_id).components().count() == 1
            && Path::new(&snapshot_id)
                .file_name()
                .is_some_and(|name| name == snapshot_id.as_str()),
        "model worker profile revision mismatch"
    );
    let expected_root = cache
        .join(format!("models--{}", repo.replace('/', "--")))
        .join("snapshots")
        .join(&snapshot_id);
    ensure!(
        snapshot_root == expected_root
            && profile.model_repo == repo
            && profile.weights_revision == snapshot_id
            && profile.dimensions as usize == super::embedding_dim("bge-m3")
            && profile.engine_version == engine
            && profile.body_prefix_chars == body_prefix_chars,
        "model worker profile metadata mismatch"
    );
    ensure!(
        Instant::now() < deadline,
        "model worker result arrived after deadline"
    );
    Ok(crate::constellation::jobs::ResolvedProfile {
        profile: *profile,
        snapshot_root,
        snapshot_id,
    })
}

/// Hash the exact identity-v5 model snapshot inside a killable worker process.
#[cfg(feature = "semantic-search")]
pub(crate) fn identity_snapshot_digest_controlled(
    snapshot: &Path,
    deadline: Instant,
    control: &ModelWorkerControl,
    cancelled: &dyn Fn() -> bool,
) -> Result<String> {
    identity_snapshot_digest_with_process(
        snapshot,
        Process::spawn_controlled(deadline, control)?,
        cancelled,
    )
}

#[cfg(feature = "semantic-search")]
fn identity_snapshot_digest_with_process(
    snapshot: &Path,
    mut process: Process,
    cancelled: &dyn Fn() -> bool,
) -> Result<String> {
    let deadline = process.deadline;
    let reply = process.request_controlled(
        Operation::SnapshotDigest {
            snapshot: snapshot.to_path_buf(),
        },
        Some(cancelled),
    )?;
    let Reply::SnapshotDigest { digest } = reply else {
        bail!("model worker returned wrong snapshot digest operation");
    };
    ensure!(
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "model worker returned invalid identity-v5 snapshot digest"
    );
    ensure!(
        Instant::now() < deadline,
        "model worker result arrived after deadline"
    );
    process.release_on_drop = true;
    Ok(digest)
}

#[cfg(feature = "semantic-search")]
fn identity_snapshot_digest(snapshot: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    for relative in super::tract_engine::REQUIRED_FILES {
        hash.update((relative.len() as u64).to_le_bytes());
        hash.update(relative.as_bytes());
        let mut file = std::fs::File::open(snapshot.join(relative))?;
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
    }
    let digest = hash.finalize();
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut output, "{byte:02x}")?;
    }
    Ok(output)
}

pub(super) struct ModelWorker {
    process: Process,
    dim: usize,
    snapshot: PathBuf,
}

impl ModelWorker {
    pub(super) fn open(snapshot: &Path, model: &str, deadline: Instant) -> Result<Self> {
        validate_snapshot(snapshot, model)?;
        let process = Process::spawn(deadline)?;
        Self::open_with_process(snapshot, model, process)
    }

    pub(super) fn open_controlled(
        snapshot: &Path,
        model: &str,
        deadline: Instant,
        control: &ModelWorkerControl,
    ) -> Result<Self> {
        validate_snapshot(snapshot, model)?;
        let process = Process::spawn_controlled(deadline, control)?;
        Self::open_with_process(snapshot, model, process)
    }

    fn open_with_process(snapshot: &Path, model: &str, mut process: Process) -> Result<Self> {
        let deadline = process.deadline;
        let reply = process.request(Operation::Open {
            model: model.to_owned(),
            snapshot: snapshot.to_path_buf(),
        })?;
        let dim = super::embedding_dim(model);
        let snapshot = match reply {
            Reply::Opened {
                model: actual,
                snapshot: path,
                dim: actual_dim,
            } if actual == model && path == snapshot && actual_dim == dim => path,
            _ => bail!("model worker metadata mismatch"),
        };
        ensure!(
            Instant::now() < deadline,
            "model worker result arrived after deadline"
        );
        process.release_on_drop = true;
        Ok(Self {
            process,
            dim,
            snapshot,
        })
    }

    pub(super) fn dim(&self) -> usize {
        self.dim
    }

    pub(super) fn binding(&self) -> (&Path, Instant) {
        (&self.snapshot, self.process.deadline)
    }

    pub(super) fn embed_batch(&mut self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        self.embed_batch_controlled(texts, None)
    }

    pub(super) fn embed_batch_controlled(
        &mut self,
        texts: &[&str],
        give_up: Option<&dyn Fn() -> bool>,
    ) -> Result<Vec<Vec<f32>>> {
        let reply = self.process.request_controlled(
            Operation::Embed {
                texts: texts.iter().map(|s| (*s).to_owned()).collect(),
            },
            give_up,
        )?;
        match reply {
            Reply::Vectors { vectors } => {
                if vectors.len() != texts.len()
                    || vectors
                        .iter()
                        .any(|v| v.len() != self.dim || v.iter().any(|x| !x.is_finite()))
                {
                    self.process.stop();
                    bail!("model worker returned invalid vectors");
                }
                if give_up.is_some_and(|f| f()) {
                    self.process.stop();
                    bail!("model worker cancelled");
                }
                if Instant::now() >= self.process.deadline {
                    self.process.stop();
                    bail!("model worker result arrived after deadline");
                }
                Ok(vectors)
            }
            _ => {
                self.process.stop();
                bail!("model worker returned wrong operation")
            }
        }
    }
}

/// Serve the private model worker invocation before parsing host arguments.
pub fn run_internal_model_worker_if_requested() -> Result<bool> {
    let mut args = std::env::args_os();
    args.next();
    if args.next().as_deref() != Some(std::ffi::OsStr::new(FLAG)) || args.next().is_some() {
        return Ok(false);
    }
    let requests = watch_parent_stdin();
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    serve_requests(
        || requests.recv().context("model worker parent disconnected"),
        &mut output,
    )?;
    Ok(true)
}

// The reader remains active while native model loading or inference is blocked.
// EOF means the owner died or closed its pipe, so the whole worker must exit.
fn watch_parent_stdin() -> std::sync::mpsc::Receiver<Request> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        loop {
            match read_frame::<_, Request>(&mut input) {
                Ok(request) => {
                    if tx.send(request).is_err() {
                        return;
                    }
                }
                Err(_) => std::process::exit(1),
            }
        }
    });
    rx
}

#[cfg(test)]
fn read_test_worker_banner(output: &mut ChildStdout) -> std::io::Result<()> {
    let mut line = Vec::new();
    loop {
        let mut byte = [0];
        output.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            if line.starts_with(b"running 1 test") {
                return Ok(());
            }
            line.clear();
        } else {
            line.push(byte[0]);
        }
    }
}

#[cfg(test)]
fn serve(input: &mut impl Read, output: &mut impl Write) -> Result<()> {
    serve_requests(|| read_frame(&mut *input), output)
}

fn serve_requests(
    mut next: impl FnMut() -> Result<Request>,
    output: &mut impl Write,
) -> Result<()> {
    let mut engine: Option<super::tract_engine::TractEmbedder> = None;
    loop {
        let request = next()?;
        ensure!(
            request.version == VERSION,
            "unsupported model worker protocol"
        );
        let result = (|| -> Result<Reply> {
            match request.operation {
                Operation::Obtain { model } => {
                    ensure!(engine.is_none(), "worker already opened");
                    let repo =
                        super::resolve_repo(&model).context("unsupported embedding model")?;
                    let snapshot = super::tract_engine::ensure_model(
                        &super::resolve_cache_dir(),
                        repo,
                        false,
                    )?;
                    validate_snapshot(&snapshot, &model)?;
                    Ok(Reply::Obtained { model, snapshot })
                }
                Operation::Open { model, snapshot } => {
                    ensure!(engine.is_none(), "worker already opened");
                    validate_snapshot(&snapshot, &model)?;
                    let dim = super::embedding_dim(&model);
                    let loaded =
                        super::tract_engine::TractEmbedder::from_snapshot(&snapshot, &model, dim)?;
                    engine = Some(loaded);
                    Ok(Reply::Opened {
                        model,
                        snapshot,
                        dim,
                    })
                }
                Operation::Embed { texts } => {
                    let loaded = engine.as_ref().context("worker has no open model")?;
                    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
                    Ok(Reply::Vectors {
                        vectors: loaded.embed_batch(&refs)?,
                    })
                }
                #[cfg(feature = "semantic-search")]
                Operation::ResolveProfile {
                    cache,
                    repo,
                    engine: engine_version,
                    body_prefix_chars,
                } => {
                    ensure!(engine.is_none(), "worker already opened");
                    ensure!(
                        super::resolve_repo("bge-m3") == Some(repo.as_str()),
                        "unsupported embedding repository"
                    );
                    let resolved = crate::constellation::jobs::ResolvedProfile::open(
                        &cache,
                        &repo,
                        &engine_version,
                        body_prefix_chars,
                    )?;
                    Ok(Reply::Profile {
                        profile: Box::new(resolved.profile),
                        snapshot_root: resolved.snapshot_root,
                        snapshot_id: resolved.snapshot_id,
                    })
                }
                #[cfg(feature = "semantic-search")]
                Operation::SnapshotDigest { snapshot } => {
                    ensure!(engine.is_none(), "worker already opened");
                    Ok(Reply::SnapshotDigest {
                        digest: identity_snapshot_digest(&snapshot)?,
                    })
                }
            }
        })()
        .map_err(|e| format!("{e:#}"));
        write_frame(
            &mut *output,
            &Response {
                version: VERSION,
                id: request.id,
                result,
            },
        )?;
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::time::Duration;

    const MODEL: &str = "bge-m3";

    // This test is re-executed in a separate test process. Its behavior is
    // selected only in that process; production worker entry has no test mode.
    #[test]
    fn worker_child() {
        let Ok(mode) = std::env::var("FORGEPLAN_TEST_WORKER_MODE") else {
            return;
        };
        if mode == "parent_eof" {
            let requests = watch_parent_stdin();
            let mut output = std::io::stdout().lock();
            write_frame(
                &mut output,
                &Response {
                    version: VERSION,
                    id: 1,
                    result: Ok(Reply::Vectors { vectors: vec![] }),
                },
            )
            .unwrap();
            let _ = requests.recv();
            return;
        }
        let mut input = std::io::stdin().lock();
        let mut output = std::io::stdout().lock();
        if mode == "real" {
            serve(&mut input, &mut output).unwrap();
            return;
        }
        let mut batches = 0;
        let mut root = PathBuf::new();
        loop {
            let Ok(request) = read_frame::<_, Request>(&mut input) else {
                break;
            };
            let mut id = request.id;
            let mut version = VERSION;
            let reply = match request.operation {
                Operation::Open { model, snapshot } => {
                    root = snapshot.clone();
                    if mode == "blocked_open" {
                        std::fs::write(snapshot.join("opening"), b"ready").unwrap();
                        let mut byte = [0];
                        let _ = input.read_exact(&mut byte);
                        break;
                    }
                    if mode == "missing" {
                        std::fs::remove_file(snapshot.join("onnx/model.onnx")).unwrap();
                    }
                    if let Err(error) = validate_snapshot(&snapshot, &model) {
                        write_frame(
                            &mut output,
                            &Response {
                                version,
                                id,
                                result: Err(error.to_string()),
                            },
                        )
                        .unwrap();
                        continue;
                    }
                    Reply::Opened {
                        model: if mode == "model" {
                            "wrong".into()
                        } else {
                            model
                        },
                        snapshot: if mode == "revision" {
                            snapshot.with_file_name("other")
                        } else {
                            snapshot
                        },
                        dim: if mode == "dim" { 17 } else { 1024 },
                    }
                }
                Operation::Embed { texts } => {
                    batches += 1;
                    if mode == "oversized" {
                        output
                            .write_all(&((MAX_FRAME as u32) + 1).to_be_bytes())
                            .unwrap();
                        output.flush().unwrap();
                        break;
                    }
                    if mode == "blocked" {
                        std::fs::write(root.join("admitted"), b"ready").unwrap();
                        let mut byte = [0];
                        let _ = input.read_exact(&mut byte);
                        break;
                    }
                    if mode == "identity" {
                        id += 1;
                    }
                    if mode == "version" {
                        version += 1;
                    }
                    let count = if mode == "count" {
                        texts.len() + 1
                    } else {
                        texts.len()
                    };
                    let dim = if mode == "vector_dim" { 3 } else { 1024 };
                    let mut vectors: Vec<Vec<f32>> = (0..count)
                        .map(|i| {
                            vec![(batches * 10 + texts.get(i).map_or(0, |s| s.len())) as f32; dim]
                        })
                        .collect();
                    if mode == "nonfinite" && !vectors.is_empty() {
                        vectors[0][0] = f32::NAN;
                    }
                    Reply::Vectors { vectors }
                }
                #[cfg(feature = "semantic-search")]
                Operation::ResolveProfile {
                    cache,
                    repo,
                    engine,
                    body_prefix_chars,
                } => {
                    if mode == "blocked_profile" {
                        std::fs::write(cache.join("profile-admitted"), b"ready").unwrap();
                        let mut byte = [0];
                        let _ = input.read_exact(&mut byte);
                        break;
                    }
                    let mut resolved = crate::constellation::jobs::ResolvedProfile::open(
                        &cache,
                        &repo,
                        &engine,
                        body_prefix_chars,
                    )
                    .unwrap();
                    if mode == "bad_profile" {
                        resolved.profile.dimensions += 1;
                    }
                    Reply::Profile {
                        profile: Box::new(resolved.profile),
                        snapshot_root: resolved.snapshot_root,
                        snapshot_id: resolved.snapshot_id,
                    }
                }
                #[cfg(feature = "semantic-search")]
                Operation::SnapshotDigest { snapshot } => {
                    if mode == "blocked_snapshot_digest" {
                        std::fs::write(snapshot.join("digest-admitted"), b"ready").unwrap();
                        let mut byte = [0];
                        let _ = input.read_exact(&mut byte);
                        break;
                    }
                    Reply::SnapshotDigest {
                        digest: identity_snapshot_digest(&snapshot).unwrap(),
                    }
                }
                Operation::Obtain { .. } => panic!("cached-only open must not obtain"),
            };
            write_frame(
                &mut output,
                &Response {
                    version,
                    id,
                    result: Ok(reply),
                },
            )
            .unwrap();
        }
    }

    pub(crate) fn snapshot() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("models--BAAI--bge-m3/snapshots/rev1");
        for file in super::super::tract_engine::REQUIRED_FILES {
            let path = path.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"fixture").unwrap();
        }
        std::fs::write(path.join("config.json"), br#"{"hidden_size":1024}"#).unwrap();
        (temp, path)
    }

    fn process(mode: &str, duration: Duration) -> Process {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "embed::worker::tests::worker_child",
                "--nocapture",
                "--quiet",
            ])
            .env("FORGEPLAN_TEST_WORKER_MODE", mode)
            .env("HF_ENDPOINT", "http://127.0.0.1:9")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // The test harness prints its banner before entering worker_child.
        read_test_worker_banner(child.stdout.as_mut().unwrap()).unwrap();
        Process::from_child(child, Instant::now() + duration).unwrap()
    }

    pub(crate) fn open(mode: &str, snapshot: &Path) -> Result<ModelWorker> {
        ModelWorker::open_with_process(snapshot, MODEL, process(mode, Duration::from_secs(10)))
    }

    pub(crate) fn open_with_deadline(snapshot: &Path) -> (ModelWorker, Instant) {
        let process = process("normal", Duration::from_secs(10));
        let deadline = process.deadline;
        (
            ModelWorker::open_with_process(snapshot, MODEL, process).unwrap(),
            deadline,
        )
    }
    fn pid(worker: &ModelWorker) -> u32 {
        worker
            .process
            .control
            .child
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .id()
    }

    fn reaped(control: &ModelWorkerControl) -> bool {
        control
            .child
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_some()
    }

    fn await_barrier(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.is_file() {
            assert!(Instant::now() < deadline, "child did not reach barrier");
            std::thread::yield_now();
        }
    }
    #[cfg(feature = "semantic-search")]
    fn profile_fixture() -> tempfile::TempDir {
        let cache = tempfile::tempdir().unwrap();
        let repo = cache.path().join("models--BAAI--bge-m3");
        std::fs::create_dir_all(repo.join("refs")).unwrap();
        std::fs::write(repo.join("refs/main"), "rev1\n").unwrap();
        let snapshot = repo.join("snapshots/rev1");
        crate::embed::tokenizer::testing::write_whitespace_snapshot(&snapshot, 8192).unwrap();
        std::fs::create_dir_all(snapshot.join("onnx")).unwrap();
        std::fs::write(snapshot.join("onnx/model.onnx"), b"first graph").unwrap();
        std::fs::write(snapshot.join("onnx/model.onnx_data"), b"first weights").unwrap();
        cache
    }

    #[cfg(feature = "semantic-search")]
    #[test]
    fn controlled_identity_digest_embed_rehash_and_cancel() {
        let (_temp, snapshot) = snapshot();
        let expected = {
            use sha2::{Digest, Sha256};
            let mut hash = Sha256::new();
            let mut buffer = [0; 64 * 1024];
            for relative in super::super::tract_engine::REQUIRED_FILES {
                hash.update((relative.len() as u64).to_le_bytes());
                hash.update(relative.as_bytes());
                let mut file = std::fs::File::open(snapshot.join(relative)).unwrap();
                loop {
                    let count = file.read(&mut buffer).unwrap();
                    if count == 0 {
                        break;
                    }
                    hash.update(&buffer[..count]);
                }
            }
            hash.finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let control = ModelWorkerControl::new().with_test_mode("real");
        let deadline = Instant::now() + Duration::from_secs(10);
        let digest =
            identity_snapshot_digest_controlled(&snapshot, deadline, &control, &|| false).unwrap();
        assert_eq!(digest, expected);

        let inference_control = control.clone().with_test_mode("normal");
        let mut embedder = crate::embed::Embedder::isolated_from_snapshot_controlled(
            &snapshot,
            MODEL,
            deadline,
            &inference_control,
        )
        .unwrap();
        assert_eq!(
            embedder
                .embed_controlled("legacy artifact", &|| false)
                .unwrap(),
            vec![25.0; 1024]
        );
        drop(embedder);

        let digest =
            identity_snapshot_digest_controlled(&snapshot, deadline, &control, &|| false).unwrap();
        assert_eq!(digest, expected);
        assert!(!control.is_cancelled());
        control.cancel_and_reap().unwrap();
        assert!(control.is_cancelled());
        let error = identity_snapshot_digest_controlled(&snapshot, deadline, &control, &|| false)
            .unwrap_err();
        assert!(error.to_string().contains("model worker cancelled"));
    }

    #[cfg(feature = "semantic-search")]
    #[test]
    fn actual_snapshot_digest_request_is_killed_and_reaped_on_cancellation() {
        let (_temp, snapshot) = snapshot();
        let process = process("blocked_snapshot_digest", Duration::from_secs(10));
        let control = process.control.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::clone(&cancel);
        let path = snapshot.clone();
        let thread = std::thread::spawn(move || {
            identity_snapshot_digest_with_process(&path, process, &|| {
                cancelled.load(Ordering::Acquire)
            })
        });
        await_barrier(&snapshot.join("digest-admitted"));
        cancel.store(true, Ordering::Release);
        assert!(thread.join().unwrap().is_err());
        assert!(
            reaped(&control),
            "the blocked verifier child must be reaped"
        );
    }

    #[cfg(feature = "semantic-search")]
    #[test]
    fn actual_snapshot_digest_request_is_killed_and_reaped_at_deadline() {
        let (_temp, snapshot) = snapshot();
        let process = process("blocked_snapshot_digest", Duration::from_millis(500));
        let control = process.control.clone();
        let digest = identity_snapshot_digest_with_process(&snapshot, process, &|| false);
        assert!(snapshot.join("digest-admitted").is_file());
        assert!(digest.unwrap_err().to_string().contains("deadline"));
        assert!(
            reaped(&control),
            "the timed-out verifier child must be reaped"
        );
    }

    #[cfg(feature = "semantic-search")]
    #[test]
    fn supervised_profile_matches_actual_verifier_and_detects_changed_weights() {
        let cache = profile_fixture();
        let repo = "BAAI/bge-m3";
        let expected =
            crate::constellation::jobs::ResolvedProfile::open(cache.path(), repo, "engine", 512)
                .unwrap();
        let first = resolve_profile_with_process(
            cache.path(),
            repo,
            "engine",
            512,
            process("real", Duration::from_secs(10)),
        )
        .unwrap();
        assert_eq!(first.profile, expected.profile);
        assert_eq!(first.snapshot_root, expected.snapshot_root);
        assert_eq!(first.snapshot_id, expected.snapshot_id);
        std::fs::write(
            first.snapshot_root.join("onnx/model.onnx_data"),
            b"changed weights",
        )
        .unwrap();
        let second = resolve_profile_with_process(
            cache.path(),
            repo,
            "engine",
            512,
            process("real", Duration::from_secs(10)),
        )
        .unwrap();
        assert_ne!(first.profile.profile_id(), second.profile.profile_id());
        assert_eq!(first.snapshot_root, second.snapshot_root);
        assert!(
            resolve_profile_with_process(
                cache.path(),
                repo,
                "engine",
                512,
                process("bad_profile", Duration::from_secs(10))
            )
            .is_err()
        );
    }

    #[cfg(feature = "semantic-search")]
    #[test]
    fn external_control_cancels_and_reaps_blocked_profile_verification() {
        let cache = profile_fixture();
        let process = process("blocked_profile", Duration::from_secs(10));
        let control = process.control.clone();
        let root = cache.path().to_path_buf();
        let thread = std::thread::spawn(move || {
            resolve_profile_with_process(&root, "BAAI/bge-m3", "engine", 512, process)
        });
        await_barrier(&cache.path().join("profile-admitted"));
        control.cancel_and_reap().unwrap();
        assert!(reaped(&control));
        assert!(thread.join().unwrap().is_err());
    }

    #[test]
    fn parent_pipe_closure_terminates_worker_even_when_main_thread_is_busy() {
        let mut process = process("parent_eof", Duration::from_secs(10));
        let (input, mut output) = process.pipes.take().unwrap();
        let response: Response = read_frame(&mut output).unwrap();
        assert_eq!(response.id, 1);
        drop(input);
        let status = process
            .control
            .child
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .wait()
            .unwrap();
        assert!(!status.success());
    }

    #[test]
    fn external_control_interrupts_blocked_open_and_blocked_inference() {
        for mode in ["blocked_open", "blocked"] {
            let (_temp, snapshot) = snapshot();
            let process = process(mode, Duration::from_secs(10));
            let control = process.control.clone();
            let path = snapshot.clone();
            let thread = std::thread::spawn(move || {
                let mut worker = ModelWorker::open_with_process(&path, MODEL, process)?;
                worker.embed_batch(&["blocked"]).map(|_| ())
            });
            await_barrier(&snapshot.join(if mode == "blocked_open" {
                "opening"
            } else {
                "admitted"
            }));
            control.cancel_and_reap().unwrap();
            assert!(reaped(&control));
            assert!(thread.join().unwrap().is_err());
        }
    }

    #[test]
    fn control_cancelled_before_spawn_cannot_admit_a_child() {
        let control = ModelWorkerControl::new();
        assert!(!control.is_cancelled());
        control.cancel_and_reap().unwrap();
        assert!(control.is_cancelled());
        let error = Process::spawn_controlled(Instant::now() + Duration::from_secs(10), &control)
            .err()
            .unwrap();
        assert!(error.to_string().contains("cancelled"));
        assert!(control.child.lock().unwrap().is_none());
    }

    #[test]
    fn reusable_worker_preserves_order_and_retains_one_process() {
        let (_temp, snapshot) = snapshot();
        let mut worker = open("normal", &snapshot).unwrap();
        let pid = pid(&worker);
        let first = worker.embed_batch(&["first", "second"]).unwrap();
        let second = worker.embed_batch(&["third"]).unwrap();
        assert_eq!(first, vec![vec![15.0; 1024], vec![16.0; 1024]]);
        assert_eq!(second, vec![vec![25.0; 1024]]);
        assert_eq!(self::pid(&worker), pid);
    }

    #[test]
    fn wrong_open_metadata_and_disappearing_cache_are_rejected() {
        for mode in ["model", "revision", "dim", "missing"] {
            let (_temp, snapshot) = snapshot();
            validate_snapshot(&snapshot, MODEL).unwrap();
            let error = open(mode, &snapshot).err().expect(mode);
            assert!(
                error.to_string().contains(if mode == "missing" {
                    "missing"
                } else {
                    "metadata mismatch"
                }),
                "{mode}: {error:#}"
            );
        }
    }

    #[test]
    fn actual_cached_only_dispatch_rejects_disappeared_graph_without_fetching() {
        let (_temp, snapshot) = snapshot();
        validate_snapshot(&snapshot, MODEL).unwrap();
        let process = process("real", Duration::from_secs(10));
        std::fs::remove_file(snapshot.join("onnx/model.onnx")).unwrap();
        let error = ModelWorker::open_with_process(&snapshot, MODEL, process)
            .err()
            .expect("missing graph must fail");
        assert!(format!("{error:#}").contains("cached snapshot missing onnx/model.onnx"));
        assert!(!snapshot.join("onnx/model.onnx").exists());
    }

    #[test]
    fn wrong_config_dimension_is_rejected_before_loading() {
        let (_temp, snapshot) = snapshot();
        std::fs::write(snapshot.join("config.json"), br#"{"hidden_size":384}"#).unwrap();
        let error = validate_snapshot(&snapshot, MODEL).unwrap_err();
        assert!(error.to_string().contains("dimension mismatch"));
    }

    #[test]
    fn malformed_responses_close_the_worker() {
        for mode in [
            "identity",
            "version",
            "count",
            "vector_dim",
            "nonfinite",
            "oversized",
        ] {
            let (_temp, snapshot) = snapshot();
            let mut worker = open(mode, &snapshot).unwrap();
            assert!(worker.embed_batch(&["one"]).is_err(), "{mode}");
            assert!(
                worker.embed_batch(&["again"]).is_err(),
                "{mode} must close admission"
            );
            assert!(reaped(&worker.process.control), "{mode} must be reaped");
        }
    }

    #[test]
    fn deadline_kills_reaps_and_closes_admission_after_blocked_inference() {
        let (_temp, snapshot) = snapshot();
        let mut worker = open("blocked", &snapshot).unwrap();
        worker.process.deadline = Instant::now() + Duration::from_secs(2);
        let error = worker.embed_batch(&["blocked"]).unwrap_err();
        assert!(
            snapshot.join("admitted").is_file(),
            "worker never reached the barrier"
        );
        assert!(error.to_string().contains("deadline"));
        assert!(reaped(&worker.process.control));
        assert!(worker.embed_batch(&["late"]).is_err());
    }

    #[test]
    fn controlled_obtain_rejects_unsupported_model_without_starting_a_child() {
        let control = ModelWorkerControl::new();
        let error = obtain_model_until_controlled(
            "unsupported-model",
            Instant::now() + Duration::from_secs(5),
            &control,
        )
        .unwrap_err();

        assert!(error.to_string().contains("unsupported"));
        assert!(control.child.lock().unwrap().is_none());
    }

    #[test]
    fn controlled_cancellation_reaps_blocked_child_before_returning() {
        let (_temp, snapshot) = snapshot();
        let mut worker = open("blocked", &snapshot).unwrap();
        let error = worker
            .embed_batch_controlled(&["blocked"], Some(&|| snapshot.join("admitted").is_file()))
            .unwrap_err();
        assert!(snapshot.join("admitted").is_file());
        assert!(error.to_string().contains("cancelled"));
        assert!(reaped(&worker.process.control));
        assert!(worker.embed_batch(&["late"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn dropping_worker_kills_and_reaps_child() {
        let (_temp, snapshot) = snapshot();
        let worker = open("normal", &snapshot).unwrap();
        let pid = pid(&worker) as libc::pid_t;
        drop(worker);
        let result = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(result, -1, "child was not reaped");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}
