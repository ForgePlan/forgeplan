/// Complete the authorized workspace's configured semantic backlog.
#[cfg(feature = "semantic-search")]
pub async fn run() -> anyhow::Result<()> {
    use forgeplan_core::constellation::runtime;
    let cwd = std::env::current_dir()?;
    let workspace = forgeplan_core::workspace::find_workspace(&cwd)
        .ok_or_else(|| anyhow::anyhow!("No .forgeplan/ found. Run `forgeplan init` first."))?
        .canonicalize()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
    let home = runtime::semantic_user_home()?;
    run_for_workspace(&workspace, &home, deadline).await
}

#[cfg(feature = "semantic-search")]
async fn run_for_workspace(
    workspace: &std::path::Path,
    home: &std::path::Path,
    deadline: std::time::Instant,
) -> anyhow::Result<()> {
    use forgeplan_core::constellation::{authority::Operation, runtime};
    let authorization =
        runtime::load_semantic_authority(workspace, home, Operation::CachedMaintenance, deadline)
            .await?;
    runtime::settle_semantics(&authorization, deadline).await?;
    println!("Semantic index verified ready.");
    Ok(())
}

/// Refusal path for builds without the `semantic-search` feature.
///
/// The remediation MUST be runnable by the audience that actually sees this:
/// someone who installed a prebuilt binary (brew / install.sh / GitHub
/// Releases) and has no checkout on disk. `cargo build` was the previous
/// advice and it is inert for them — it needs a source tree they do not have.
/// `cargo install --git` fetches the source itself, so it works from an empty
/// directory. PRD-071 requires `Fix:` to be runnable as-is; PROB-088 M2
/// recorded the violation.
#[cfg(not(feature = "semantic-search"))]
pub async fn run() -> anyhow::Result<()> {
    anyhow::bail!(
        "Embedding not available — this build was compiled without the \
         semantic-search feature.\n\
         Install a build that includes it (downloads the model on first use):\n\
         Fix: cargo install --git https://github.com/ForgePlan/forgeplan --features semantic-search"
    );
}

#[cfg(all(test, feature = "semantic-search"))]
mod tests {
    #[tokio::test]
    async fn embed_without_grant_does_not_create_index_or_user_state() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let workspace = root.join("checkout/.forgeplan");
        let home = root.join("home");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir(&home).unwrap();
        let error = super::run_for_workspace(
            &workspace,
            &home,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("setup --semantic"));
        assert!(!workspace.join("lance").exists());
        assert!(!home.join(".forgeplan-semantic").exists());
    }
}
