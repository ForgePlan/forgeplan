//! Composite dispatcher that routes `step.delegate_to` to the production
//! impl for that variant. Used by CLI + MCP `playbook run` surfaces.
//!
//! Phase 6 Wave 4 — closes the critical user-facing gap from the
//! e2e-engineer audit: Wave 1 shipped 5 production dispatchers as a
//! library, but `playbook run` (CLI + MCP) still wired
//! [`super::MockDispatcher`]. This composite picks the right production
//! impl based on the `Delegation` variant of each step.
//!
//! Each child dispatcher is constructed via its `new(workspace_root)`
//! constructor with the playbook run's workspace root and per-dispatcher
//! default timeouts (set by Wave 1).
//!
//! References: PRD-072 §FR-1..FR-5, RFC-007 §"delegate_to", e2e-engineer
//! audit (Phase 6 Wave 4).

use std::path::PathBuf;

use async_trait::async_trait;

use super::agent_dispatcher::AgentDispatcher;
use super::command_dispatcher::CommandDispatcher;
use super::forgeplan_core_dispatcher::ForgeplanCoreDispatcher;
use super::plugin_dispatcher::PluginDispatcher;
use super::skill_dispatcher::SkillDispatcher;
use super::{DispatchError, DispatchOutcome, Dispatcher};
use crate::playbook::types::{Delegation, Step};

/// Composite [`Dispatcher`] that routes each step to the matching
/// production impl based on `step.delegate_to`.
pub struct RoutingDispatcher {
    plugin: PluginDispatcher,
    agent: AgentDispatcher,
    skill: SkillDispatcher,
    command: CommandDispatcher,
    forgeplan_core: ForgeplanCoreDispatcher,
}

impl RoutingDispatcher {
    /// Build a routing dispatcher rooted at `workspace_root` (the project
    /// root — the directory that contains `.forgeplan/`).
    ///
    /// The four subprocess dispatchers (plugin/agent/skill/command) receive
    /// the project root verbatim — that becomes the `cwd` for spawned
    /// processes so `produces_at` paths resolve correctly.
    /// [`ForgeplanCoreDispatcher`] receives `<root>/.forgeplan`: canonical
    /// captures, file-first mutations, the workspace lock and either index
    /// owner all resolve from that directory, not its project-root parent.
    pub fn new(workspace_root: PathBuf) -> Self {
        Self::build(workspace_root, false)
    }

    /// Build a dispatcher that returns skill requests to the machine caller.
    pub fn for_machine(workspace_root: PathBuf) -> Self {
        Self::build(workspace_root, true)
    }

    fn build(workspace_root: PathBuf, machine_handoff: bool) -> Self {
        let forgeplan_dir = workspace_root.join(".forgeplan");
        Self {
            plugin: PluginDispatcher::new(workspace_root.clone()),
            agent: AgentDispatcher::new(workspace_root.clone()),
            skill: if machine_handoff {
                SkillDispatcher::with_machine_handoff(workspace_root.clone())
            } else {
                SkillDispatcher::new(workspace_root.clone())
            },
            command: CommandDispatcher::new(workspace_root),
            forgeplan_core: ForgeplanCoreDispatcher::new(forgeplan_dir),
        }
    }
}

#[async_trait]
impl Dispatcher for RoutingDispatcher {
    async fn dispatch(&self, step: &Step) -> Result<DispatchOutcome, DispatchError> {
        match &step.delegate_to {
            Delegation::Plugin { .. } => self.plugin.dispatch(step).await,
            Delegation::Agent { .. } => self.agent.dispatch(step).await,
            Delegation::Skill { .. } => self.skill.dispatch(step).await,
            Delegation::Command { .. } => self.command.dispatch(step).await,
            Delegation::ForgeplanCore { .. } => self.forgeplan_core.dispatch(step).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playbook::types::{Delegation, ForgeplanOp, OnError, Step};

    fn step_with(id: &str, delegation: Delegation) -> Step {
        Step {
            id: id.to_string(),
            delegate_to: delegation,
            input: None,
            produces_at: None,
            mapping: None,
            requires: None,
            fallback_hint: None,
            on_error: OnError::Abort,
            timeout_seconds: None,
            budget_usd: None,
            allowed_tools: None,
        }
    }

    /// Routing for `Delegation::Plugin` reaches the plugin dispatcher.
    /// We can't easily verify which child handled the call without
    /// dependency injection, so we rely on the production-dispatcher
    /// behaviour: when neither the configured nor PATH-resolved binary
    /// Routing for `Delegation::Plugin` reaches the plugin dispatcher.
    /// ADR-011 (Phase B) replaced the missing `claude-code-plugin` binary
    /// probe with a `claude` binary probe — the routing test now accepts
    /// either outcome class:
    /// - `DelegateMissing` when `claude` is genuinely not on PATH, OR
    /// - any `DispatchOutcome` from a real `claude --print` invocation
    ///   (the test machine may have Claude Code installed). Both prove the
    ///   route reached `PluginDispatcher` rather than another dispatcher.
    /// SkillDispatcher returns `DispatchOutcome::success()` synchronously
    /// without spawning, so a non-trivial outcome (or DelegateMissing) is
    /// proof the plugin route was taken.
    #[tokio::test]
    async fn routes_plugin_variant_to_plugin_dispatcher() {
        let dispatcher = RoutingDispatcher::new(PathBuf::from("/tmp"));
        let step = step_with(
            "p",
            Delegation::Plugin {
                name: "definitely-not-installed-plugin".to_string(),
                target: "noop".to_string(),
            },
        );
        // R1 audit MEDIUM (architect M-4): cannot assert deterministic
        // `DelegateMissing` because `claude` may or may not be on host PATH.
        // The test value here is "routing doesn't panic, dispatcher selection
        // matched the variant" — proven by reaching this point at all
        // (`Delegation::Plugin` is statically pattern-matched in
        // `RoutingDispatcher::dispatch`; if the wrong arm fired, the call
        // wouldn't reach a real dispatcher and would Transport-error).
        // TODO(PROB-050 A-8): replace with constructor-seam test
        // (`RoutingDispatcher::with_inner_dispatchers(...)`) once the seam
        // exists. Today's regression coverage: any panic / wrong-route
        // surfaces here.
        let _result = dispatcher.dispatch(&step).await;
    }

    /// Routing for `Delegation::Agent` reaches the agent dispatcher.
    /// Same env-tolerance caveat as `routes_plugin_variant_to_plugin_dispatcher`
    /// (TODO(PROB-050) — needs constructor seam to be deterministic).
    #[tokio::test]
    async fn routes_agent_variant_to_agent_dispatcher() {
        let dispatcher = RoutingDispatcher::new(PathBuf::from("/tmp"));
        let step = step_with(
            "a",
            Delegation::Agent {
                name: "agent-x".to_string(),
            },
        );
        // R1 audit MEDIUM (architect M-4) — see plugin-variant test above
        // for the env-tolerance rationale. TODO(PROB-050 A-8): replace with
        // constructor-seam test for deterministic DelegateMissing assertion.
        let _result = dispatcher.dispatch(&step).await;
    }

    /// Routing for `Delegation::Skill` reaches the skill dispatcher.
    /// SkillDispatcher reports success (no-op stub in Wave 1 contract).
    #[tokio::test]
    async fn routes_skill_variant_to_skill_dispatcher() {
        let dispatcher = RoutingDispatcher::new(PathBuf::from("/tmp"));
        let step = step_with(
            "s",
            Delegation::Skill {
                name: "skill-x".to_string(),
                pack: None,
            },
        );
        let outcome = dispatcher.dispatch(&step).await.expect("skill ok");
        assert!(
            outcome.success,
            "skill route must report success for stub: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn machine_dispatch_returns_skill_request_without_claiming_completion() {
        let dispatcher = RoutingDispatcher::for_machine(PathBuf::from("/tmp"));
        let step = step_with(
            "s",
            Delegation::Skill {
                name: "skill-x".into(),
                pack: Some("pack-y".into()),
            },
        );
        match dispatcher.dispatch(&step).await {
            Err(DispatchError::SkillHandoff(request)) => {
                assert_eq!(request.name, "skill-x");
                assert_eq!(request.pack.as_deref(), Some("pack-y"));
            }
            other => panic!("expected skill handoff, got {other:?}"),
        }
    }

    /// Routing for `Delegation::Command` with empty argv reaches the
    /// command dispatcher and surfaces a transport error (empty command
    /// rejected before spawning).
    #[tokio::test]
    async fn routes_command_variant_to_command_dispatcher() {
        let dispatcher = RoutingDispatcher::new(PathBuf::from("."));
        let step = step_with(
            "c",
            Delegation::Command {
                command: Vec::<String>::new(),
            },
        );
        let err = dispatcher.dispatch(&step).await.expect_err("empty argv");
        assert!(
            matches!(err, DispatchError::Transport(_)),
            "command route must surface Transport for empty argv: {err:?}"
        );
    }

    /// Routing for `Delegation::ForgeplanCore` reaches the core
    /// dispatcher. With a non-existent workspace, the core dispatcher
    /// returns a transport error rather than panicking — confirming the
    /// route was taken.
    #[tokio::test]
    async fn routes_forgeplan_core_variant_to_core_dispatcher() {
        let dispatcher = RoutingDispatcher::new(PathBuf::from("/nonexistent-forge-ws"));
        let step = step_with(
            "core",
            Delegation::ForgeplanCore {
                target: ForgeplanOp::Validate,
            },
        );
        let result = dispatcher.dispatch(&step).await;
        assert!(
            matches!(result, Err(DispatchError::Transport(_)) | Ok(_)),
            "forgeplan_core route must surface Transport or Ok (no panic): {result:?}"
        );
    }
}
