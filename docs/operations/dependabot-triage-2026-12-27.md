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

## v0.39.5 release review

The fresh supplied open-alert snapshot for this release lists all 11 alerts below. This patch does not change dependencies or resolve any alerts.

| Alert | Severity | Package / scope | Disposition |
|---|---|---|---|
| [#151](https://github.com/ForgePlan/forgeplan/security/dependabot/151) | high | `domutils` (website) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#150](https://github.com/ForgePlan/forgeplan/security/dependabot/150) | medium | `domutils` (website) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#149](https://github.com/ForgePlan/forgeplan/security/dependabot/149) | medium | `domutils` (website) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#148](https://github.com/ForgePlan/forgeplan/security/dependabot/148) | medium | `domutils` (website) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#147](https://github.com/ForgePlan/forgeplan/security/dependabot/147) | high | `domutils` (website) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#146](https://github.com/ForgePlan/forgeplan/security/dependabot/146) | medium | `domutils` (website) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#145](https://github.com/ForgePlan/forgeplan/security/dependabot/145) | medium | `semver` (website) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#144](https://github.com/ForgePlan/forgeplan/security/dependabot/144) | medium | `css-what` (website) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#143](https://github.com/ForgePlan/forgeplan/security/dependabot/143) | medium | `css-what` (website) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#142](https://github.com/ForgePlan/forgeplan/security/dependabot/142) | medium | `css-what` (website) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#3](https://github.com/ForgePlan/forgeplan/security/dependabot/3) | low | `lru` (Rust, `Cargo.lock`) | Scheduled for a separate Rust dependency update; validate the affected dependency chain before closing. |

These are scheduled updates, not addressed or accepted alerts. The snapshot is the supplied refresh, not an inventory run on the release head. Main Astra must repeat the alert inventory on the release head before publication and reconcile any drift.
