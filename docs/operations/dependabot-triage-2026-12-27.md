# Dependabot triage — 2026-12-27

This release review records the open alerts supplied for v0.39.4. The patch does not update dependencies and does not resolve these alerts.

| Alert | Severity | Package / scope | Disposition |
|---|---|---|---|
| [#147](https://github.com/ForgePlan/forgeplan/security/dependabot/147) | high | `domutils` (website) | Schedule a separate website dependency update; validate the resulting dependency chain before closing the alert. |
| [#146](https://github.com/ForgePlan/forgeplan/security/dependabot/146) | medium | `domutils` (website) | Schedule a separate website dependency update; validate the resulting dependency chain before closing the alert. |
| [#145](https://github.com/ForgePlan/forgeplan/security/dependabot/145) | medium | `semver` (website) | Schedule a separate website dependency update; validate the resulting dependency chain before closing the alert. |
| [#142](https://github.com/ForgePlan/forgeplan/security/dependabot/142), [#143](https://github.com/ForgePlan/forgeplan/security/dependabot/143), [#144](https://github.com/ForgePlan/forgeplan/security/dependabot/144) | medium | `css-what` (website) | Schedule a separate website dependency update; validate the resulting dependency chain before closing the alerts. |
| [#3](https://github.com/ForgePlan/forgeplan/security/dependabot/3) | low | `lru` (Rust, `Cargo.lock`) | Schedule a separate Rust dependency update; validate the affected dependency chain before closing the alert. |

These alerts remain open after the v0.39.4 patch. Website alerts are outside the Rust CLI and MCP package manifests touched by this release bump. Do not treat the release as remediation; resolve them only after the separate updates and their validation are complete.
