//! Opt-in provider admission shared by the live `reason` contract fixtures.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_yaml::Value;

const CODEX_DISCLOSURE: &str = concat!(
    "ForgePlan local CLI provider: reusing a stock CLI login under your vendor subscription. ",
    "Personal/local development only — not for production, shared, or CI environments. ",
    "Usage draws from the vendor plan and is subject to its terms; ",
    "ForgePlan does not extract tokens or spoof client identity.\n",
);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Profile {
    MiniMax,
    Luna,
}

fn admitted_profile(llm: &Value) -> Result<Profile, &'static str> {
    match (llm["provider"].as_str(), llm["model"].as_str()) {
        (Some("openai"), Some("MiniMax-M3.1-Flash-Preview"))
            if llm["base_url"].as_str() == Some("http://127.0.0.1:8791/v1")
                && llm["api_key_env"].as_str() == Some("MINIMAX_CODING_API_KEY") =>
        {
            Ok(Profile::MiniMax)
        }
        (Some("codex-cli"), Some("gpt-6-luna"))
            if llm.as_mapping().is_some_and(|fields| {
                fields.keys().all(|key| {
                    matches!(
                        key.as_str(),
                        Some("provider" | "model" | "timeout_seconds" | "reason_timeout_seconds")
                    )
                })
            }) =>
        {
            Ok(Profile::Luna)
        }
        _ => Err("unapproved live reason provider, model, or routing fields"),
    }
}

pub(crate) struct LiveReasonProvider {
    pub(crate) config: Value,
    profile: Profile,
}

impl LiveReasonProvider {
    pub(crate) fn load() -> Self {
        let path = std::env::var_os("FORGEPLAN_REAL_LLM_CONFIG")
            .expect("approved provider config is required");
        let approved: Value = serde_yaml::from_slice(&std::fs::read(path).unwrap())
            .expect("approved provider config must be valid YAML");
        let config = approved["llm"].clone();
        let profile =
            admitted_profile(&config).expect("approve the live provider before invoking it");
        match profile {
            Profile::MiniMax => assert!(
                std::env::var_os("MINIMAX_CODING_API_KEY").is_some(),
                "approved MiniMax provider key is required"
            ),
            Profile::Luna => assert!(
                std::env::var_os("CODEX_HOME").is_some_and(|home| Path::new(&home).is_absolute()),
                "Luna requires an absolute CODEX_HOME for the existing stock Codex login"
            ),
        }
        Self { config, profile }
    }

    pub(crate) fn stderr(&self, before: &str, after: &str) -> String {
        let disclosure = match self.profile {
            Profile::MiniMax => "",
            Profile::Luna => CODEX_DISCLOSURE,
        };
        format!("{before}{disclosure}{after}")
    }
}

pub(crate) fn remove_llm_overrides(command: &mut Command) {
    for key in [
        "FORGEPLAN_LLM_PROVIDER",
        "FORGEPLAN_LLM_MODEL",
        "FORGEPLAN_LLM_BASE_URL",
        "FORGEPLAN_LLM_MAX_TOKENS",
        "FORGEPLAN_LLM_API_KEY_ENV",
    ] {
        command.env_remove(key);
    }
}

pub(crate) fn published_notes(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        // Workspace initialization creates a Git placeholder, not a note.
        .filter(|entry| entry.file_name() != ".gitkeep")
        .map(|entry| entry.path())
        .collect()
}

#[test]
fn live_provider_admission_keeps_provider_and_credential_routing_pinned() {
    let luna = "provider: codex-cli\nmodel: gpt-6-luna\nreason_timeout_seconds: 180\n";
    let minimax = "provider: openai\nmodel: MiniMax-M3.1-Flash-Preview\nbase_url: http://127.0.0.1:8791/v1\napi_key_env: MINIMAX_CODING_API_KEY\n";
    let parse = |text: &str| serde_yaml::from_str::<Value>(text).unwrap();
    assert_eq!(admitted_profile(&parse(luna)), Ok(Profile::Luna));
    assert_eq!(admitted_profile(&parse(minimax)), Ok(Profile::MiniMax));
    assert!(admitted_profile(&parse(&luna.replace("gpt-6-luna", "other-model"))).is_err());
    assert!(admitted_profile(&parse(&format!("{luna}api_key_env: OTHER_KEY\n"))).is_err());
    assert!(
        admitted_profile(&parse(&format!(
            "{luna}base_url: https://example.invalid\n"
        )))
        .is_err()
    );
    assert!(admitted_profile(&parse(&minimax.replace("8791", "8792"))).is_err());
    assert!(
        admitted_profile(&parse(
            &minimax.replace("MINIMAX_CODING_API_KEY", "OTHER_KEY")
        ))
        .is_err()
    );
}
