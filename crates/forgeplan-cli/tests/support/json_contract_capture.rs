//! Optional raw output evidence for the external branch-schema validator.
use std::path::PathBuf;
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(DIGITS[(byte >> 4) as usize] as char);
        result.push(DIGITS[(byte & 15) as usize] as char);
    }
    result
}

/// Call only after the named state assertion and exact exit/stderr checks pass.
pub fn record(
    command: &str,
    branch: usize,
    version: u8,
    output: &Output,
    exit: i32,
    stderr: &[u8],
    state_assertion: &str,
) {
    record_inner(
        command,
        (branch, None),
        version,
        output,
        exit,
        stderr,
        state_assertion,
    );
}

#[allow(dead_code)]
pub fn record_stage(
    command: &str,
    branch_and_stage: (usize, &str),
    version: u8,
    output: &Output,
    exit: i32,
    stderr: &[u8],
    state_assertion: &str,
) {
    let (branch, stage) = branch_and_stage;
    record_inner(
        command,
        (branch, Some(stage)),
        version,
        output,
        exit,
        stderr,
        state_assertion,
    );
}

fn record_inner(
    command: &str,
    branch_and_stage: (usize, Option<&str>),
    version: u8,
    output: &Output,
    exit: i32,
    stderr: &[u8],
    state_assertion: &str,
) {
    let (branch, stage) = branch_and_stage;
    let Some(directory) = std::env::var_os("FORGEPLAN_JSON_CONTRACT_CAPTURE") else {
        return;
    };
    assert_eq!(output.status.code(), Some(exit));
    assert_eq!(output.stderr.as_slice(), stderr);
    assert!(!state_assertion.is_empty());
    let name = format!(
        "{}-{}.json",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let directory = PathBuf::from(directory);
    let path = directory.join(name);
    if !directory.as_os_str().is_empty() {
        create_capture_directory(path.parent().expect("capture path has a parent"));
    }
    let mut capture = serde_json::json!({
        "command": command, "branch": branch, "version": version,
        "exit": output.status.code().unwrap(), "expected_exit": exit,
        "stdout_hex": hex(&output.stdout), "stderr_hex": hex(&output.stderr),
        "expected_stderr_hex": hex(stderr), "state_assertion": state_assertion,
    });
    if let Some(stage) = stage {
        capture["stage"] = serde_json::json!(stage);
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path).unwrap();
    serde_json::to_writer(file, &capture).unwrap();
}

fn create_capture_directory(path: &std::path::Path) {
    if path.is_dir() {
        return;
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            create_capture_directory(parent);
        }
    }

    #[cfg(unix)]
    let result = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700).create(path)
    };
    #[cfg(not(unix))]
    let result = std::fs::create_dir(path);

    match result {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(error) => panic!(
            "failed to create capture directory {}: {error}",
            path.display()
        ),
    }
}
