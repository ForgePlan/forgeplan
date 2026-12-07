//! Shared `--json` error-path envelope (RFC-021 Phase 3, SPEC-013
//! "JSON envelope on error path", GitHub #568).
//!
//! Every machine-facing command that takes `--json` must leave parseable JSON
//! on stdout even when the command fails — the flag is a contract with the
//! caller's parser, and a plain `Error:` line breaks it. The error text is
//! still mirrored to stderr for humans; stdout carries the envelope:
//!
//! ```json
//! { "ok": false, "error": "artifact NOPE-999 not found" }
//! ```
//!
//! Success output keeps its existing shape; commands that adopt the envelope
//! on the success path do it additively (`{ ok: true, result: <old shape> }`)
//! so current consumers keep parsing.

use serde_json::json;

/// Machine-output wire version. Version 1 preserves existing success payloads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JsonVersion {
    V1,
    V2,
}

static SELECTED_VERSION: std::sync::OnceLock<Option<JsonVersion>> = std::sync::OnceLock::new();

/// Publish the invocation's validated machine-output selection.
pub fn set_selected_version(version: Option<JsonVersion>) -> Result<(), Option<JsonVersion>> {
    SELECTED_VERSION.set(version)
}

/// Return the validated selection for command producers.
pub fn selected_version() -> Option<JsonVersion> {
    SELECTED_VERSION.get().copied().flatten()
}

#[derive(serde::Serialize)]
struct Meta {
    v: u8,
}

#[derive(serde::Serialize)]
struct ResultEnvelope<'a, T: ?Sized> {
    ok: bool,
    result: &'a T,
    meta: Meta,
}

#[derive(serde::Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
    details: &'a serde_json::Map<String, serde_json::Value>,
}

#[derive(serde::Serialize)]
struct ErrorEnvelope<'a> {
    ok: bool,
    error: ErrorBody<'a>,
    meta: Meta,
}

/// Whether an emission failed before publication or while writing stdout.
#[derive(Debug)]
pub enum EmissionError {
    Prepare(anyhow::Error),
    Publish(std::io::Error),
}

impl std::fmt::Display for EmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Prepare(error) => write!(f, "preparing JSON response: {error:#}"),
            Self::Publish(error) => write!(f, "publishing JSON response: {error}"),
        }
    }
}

impl std::error::Error for EmissionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Prepare(error) => Some(error.as_ref()),
            Self::Publish(error) => Some(error),
        }
    }
}

fn publish<W: std::io::Write>(
    writer: &mut W,
    spool: std::io::Result<std::fs::File>,
    encode: impl FnOnce(&mut std::fs::File) -> serde_json::Result<()>,
) -> Result<(), EmissionError> {
    use std::io::Seek;
    let mut spool = spool.map_err(|error| EmissionError::Prepare(error.into()))?;
    encode(&mut spool).map_err(|error| EmissionError::Prepare(error.into()))?;
    spool
        .rewind()
        .map_err(|error| EmissionError::Prepare(error.into()))?;
    std::io::copy(&mut spool, writer).map_err(EmissionError::Publish)?;
    writer.flush().map_err(EmissionError::Publish)
}

/// Write one classified success or report, including its terminating newline.
pub fn write_result<W: std::io::Write, T: serde::Serialize + ?Sized>(
    writer: &mut W,
    version: JsonVersion,
    result: &T,
) -> serde_json::Result<()> {
    match version {
        JsonVersion::V1 => serde_json::to_writer(&mut *writer, result)?,
        JsonVersion::V2 => serde_json::to_writer(
            &mut *writer,
            &ResultEnvelope {
                ok: true,
                result,
                meta: Meta { v: 2 },
            },
        )?,
    }
    writer.write_all(b"\n").map_err(serde_json::Error::io)
}

/// Emit a classified success or completed report using the selected version.
pub fn emit_result<T: serde::Serialize + ?Sized>(result: &T) -> Result<(), EmissionError> {
    let stdout = std::io::stdout();
    let version = selected_version().unwrap_or(JsonVersion::V1);
    publish(&mut stdout.lock(), tempfile::tempfile(), |file| {
        write_result(file, version, result)
    })
}

/// Write a typed failure, preserving the exact supplied legacy payload in v1.
pub fn write_failure<W: std::io::Write, T: serde::Serialize + ?Sized>(
    writer: &mut W,
    version: JsonVersion,
    legacy: &T,
    code: &str,
    message: &str,
    details: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Result<()> {
    match version {
        JsonVersion::V1 => serde_json::to_writer(&mut *writer, legacy)?,
        JsonVersion::V2 => serde_json::to_writer(
            &mut *writer,
            &ErrorEnvelope {
                ok: false,
                error: ErrorBody {
                    code,
                    message,
                    details,
                },
                meta: Meta { v: 2 },
            },
        )?,
    }
    writer.write_all(b"\n").map_err(serde_json::Error::io)
}

/// Emit a typed failure using the selected version and caller's legacy shape.
pub fn emit_failure<T: serde::Serialize + ?Sized>(
    legacy: &T,
    code: &str,
    message: &str,
    details: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), EmissionError> {
    emit_failure_version(
        selected_version().unwrap_or(JsonVersion::V1),
        legacy,
        code,
        message,
        details,
    )
}

/// Emit a failure before the invocation's version has been initialized.
pub fn emit_failure_version<T: serde::Serialize + ?Sized>(
    version: JsonVersion,
    legacy: &T,
    code: &str,
    message: &str,
    details: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), EmissionError> {
    use std::io::Write;

    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    match publish(&mut writer, tempfile::tempfile(), |file| {
        write_failure(file, version, legacy, code, message, details)
    }) {
        Err(EmissionError::Prepare(_)) => {
            // No bytes have been published yet. If preparing the full failure
            // response failed, emit one bounded fallback document directly.
            let fallback = match version {
                JsonVersion::V1 => &b"{\"ok\":false,\"error\":\"internal\"}\n"[..],
                JsonVersion::V2 => &b"{\"ok\":false,\"error\":{\"code\":\"internal\",\"message\":\"machine response unavailable\",\"details\":{}},\"meta\":{\"v\":2}}\n"[..],
            };
            writer.write_all(fallback).map_err(EmissionError::Publish)?;
            writer.flush().map_err(EmissionError::Publish)
        }
        result => result,
    }
}

#[cfg(test)]
mod writer_tests {
    use super::*;

    struct FailsAfterPrefix;

    impl serde::Serialize for FailsAfterPrefix {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::{Error, SerializeSeq};
            let mut sequence = serializer.serialize_seq(Some(2))?;
            sequence.serialize_element("already serialized")?;
            Err(S::Error::custom("deliberate serialization failure"))
        }
    }

    #[test]
    fn failed_serialization_never_publishes_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let mut output = Vec::new();
        let error = publish(&mut output, tempfile::tempfile_in(dir.path()), |file| {
            write_result(file, JsonVersion::V2, &FailsAfterPrefix)
        })
        .unwrap_err();
        assert!(matches!(error, EmissionError::Prepare(_)));
        assert!(output.is_empty());
        let error = publish(&mut output, tempfile::tempfile_in(dir.path()), |file| {
            write_failure(
                file,
                JsonVersion::V1,
                &FailsAfterPrefix,
                "internal",
                "failed",
                &serde_json::Map::new(),
            )
        })
        .unwrap_err();
        assert!(matches!(error, EmissionError::Prepare(_)));
        assert!(output.is_empty());
        let legacy = json!({"ok": false, "error": "serialization failed"});
        write_failure(
            &mut output,
            JsonVersion::V1,
            &legacy,
            "internal",
            "serialization failed",
            &serde_json::Map::new(),
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output).unwrap(),
            legacy
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_path_serialization_does_not_publish_a_prefix() {
        use std::os::unix::ffi::OsStringExt;
        let dir = tempfile::tempdir().unwrap();
        let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(vec![0xff]));
        let mut output = Vec::new();
        let error = publish(&mut output, tempfile::tempfile_in(dir.path()), |file| {
            write_result(file, JsonVersion::V2, &("first", &path))
        })
        .unwrap_err();
        assert!(matches!(error, EmissionError::Prepare(_)));
        assert!(output.is_empty());
    }

    #[test]
    fn output_failure_is_distinguished_from_preparation_failure() {
        struct Broken;
        impl std::io::Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "closed",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let error = publish(&mut Broken, tempfile::tempfile_in(dir.path()), |file| {
            write_result(file, JsonVersion::V1, &json!({"ok": true}))
        })
        .unwrap_err();
        assert!(matches!(error, EmissionError::Publish(_)));
    }

    #[test]
    fn borrowed_writers_preserve_legacy_and_classify_v2_without_inspection() {
        let report = json!({"ok": false, "error": "a finding"});
        let mut bytes = Vec::new();
        write_result(&mut bytes, JsonVersion::V1, &report).unwrap();
        assert_eq!(bytes.last(), Some(&b'\n'));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            report
        );
        bytes.clear();
        write_result(&mut bytes, JsonVersion::V2, &report).unwrap();
        assert_eq!(bytes.last(), Some(&b'\n'));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            json!({"ok": true, "result": report, "meta": {"v": 2}})
        );
        let legacy = json!({"error": "absent", "_next_action": "retry"});
        let details = serde_json::Map::from_iter([("_next_action".into(), json!("retry"))]);
        bytes.clear();
        write_failure(
            &mut bytes,
            JsonVersion::V1,
            &legacy,
            "not_found",
            "absent",
            &details,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            legacy
        );
        bytes.clear();
        write_failure(
            &mut bytes,
            JsonVersion::V2,
            &legacy,
            "not_found",
            "absent",
            &details,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            json!({"ok": false, "error": {"code": "not_found", "message": "absent", "details": details}, "meta": {"v": 2}})
        );
        assert_eq!(bytes.last(), Some(&b'\n'));
    }
}

/// Explicitly classified machine response; report exit codes are independent.
#[derive(Debug)]
pub enum JsonOutcome {
    Result(serde_json::Value),
    Error {
        code: String,
        message: String,
        details: serde_json::Map<String, serde_json::Value>,
    },
}

impl JsonOutcome {
    /// Render a classified response without inspecting its payload or exit code.
    pub fn into_value(self, version: JsonVersion) -> serde_json::Value {
        match (version, self) {
            (JsonVersion::V1, Self::Result(value)) => value,
            (JsonVersion::V1, Self::Error { code, message, .. }) => {
                json!({ "ok": false, "error": format!("{code}: {message}") })
            }
            (JsonVersion::V2, Self::Result(value)) => {
                json!({ "ok": true, "result": value, "meta": { "v": 2 } })
            }
            (
                JsonVersion::V2,
                Self::Error {
                    code,
                    message,
                    details,
                },
            ) => {
                json!({ "ok": false, "error": { "code": code, "message": message, "details": details }, "meta": { "v": 2 } })
            }
        }
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::*;

    #[test]
    fn outcome_classification_does_not_inspect_inner_fields() {
        let payload = json!({"ok": false, "error": "finding"});
        assert_eq!(
            JsonOutcome::Result(payload.clone()).into_value(JsonVersion::V1),
            payload
        );
        assert_eq!(
            JsonOutcome::Result(payload).into_value(JsonVersion::V2),
            json!({"ok": true, "result": {"ok": false, "error": "finding"}, "meta": {"v": 2}})
        );
        let error = JsonOutcome::Error {
            code: "invalid_arguments".into(),
            message: "missing id".into(),
            details: serde_json::Map::new(),
        };
        assert_eq!(
            error.into_value(JsonVersion::V2),
            json!({"ok": false, "error": {"code": "invalid_arguments", "message": "missing id", "details": {}}, "meta": {"v": 2}})
        );
    }
}

/// Resolve already-parsed selectors. Invalid explicit versions never fall back
/// to the environment; a valid explicit selector overrides an invalid one.
pub fn select_version(
    explicit_version: Option<&std::ffi::OsStr>,
    explicit_json: bool,
    environment: Option<&std::ffi::OsStr>,
) -> Result<Option<JsonVersion>, &'static str> {
    fn parse(value: &std::ffi::OsStr) -> Result<JsonVersion, &'static str> {
        if value == "1" {
            Ok(JsonVersion::V1)
        } else if value == "2" {
            Ok(JsonVersion::V2)
        } else {
            Err("expected JSON version 1 or 2")
        }
    }

    if let Some(value) = explicit_version {
        return parse(value).map(Some);
    }
    if explicit_json {
        return Ok(Some(JsonVersion::V1));
    }
    environment.map(parse).transpose()
}

#[cfg(test)]
mod selection_tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn selection_obeys_explicit_precedence_and_rejects_invalid_values() {
        let os = |s: &'static str| Some(OsStr::new(s));
        assert_eq!(select_version(None, false, None), Ok(None));
        assert_eq!(
            select_version(None, false, os("2")),
            Ok(Some(JsonVersion::V2))
        );
        assert_eq!(
            select_version(None, true, os("bad")),
            Ok(Some(JsonVersion::V1))
        );
        assert_eq!(
            select_version(os("2"), true, os("bad")),
            Ok(Some(JsonVersion::V2))
        );
        assert!(select_version(os("bad"), true, os("1")).is_err());
        assert!(select_version(None, false, os("bad")).is_err());
        assert!(select_version(os(""), false, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_environment_is_invalid_unless_overridden() {
        use std::os::unix::ffi::OsStringExt;
        let invalid = std::ffi::OsString::from_vec(vec![0xff]);
        assert!(select_version(None, false, Some(&invalid)).is_err());
        assert_eq!(
            select_version(None, true, Some(&invalid)),
            Ok(Some(JsonVersion::V1))
        );
    }
}

/// Whether this invocation selected machine output. The binary publishes the
/// parsed selection; direct library callers retain the legacy argv fallback.
pub fn cli_requested_json() -> bool {
    if let Some(version) = SELECTED_VERSION.get() {
        return version.is_some();
    }
    std::env::args_os()
        .skip(1)
        .take_while(|arg| arg != "--")
        .any(|arg| arg == "--json")
}

/// Print the error envelope to stdout. Callers keep their stderr line and
/// exit code — this only repairs the stdout side of the `--json` contract.
pub fn emit_error(error: &anyhow::Error) {
    let envelope = json!({ "ok": false, "error": format!("{error:#}") });
    println!("{envelope}");
}

/// Emit an error respecting the `--json` contract: envelope on stdout when
/// the caller asked for JSON, stderr message always. Returns nothing; the
/// caller decides the exit code.
pub fn report_error(error: &anyhow::Error) {
    if cli_requested_json() {
        emit_error(error);
    }
    eprintln!("Error: {error:#}");
}
