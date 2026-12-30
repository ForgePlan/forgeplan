# Dependabot triage — 2026-12-30

## v0.39.7 release review

All 11 alerts in the supplied open-alert inventory remain scheduled for separate dependency updates. This release claims no remediation for any alert. Website and Rust dependency work is out of scope here; each update must be validated before its alert is closed.

| Alert | Severity | Package / scope | Disposition |
|---|---|---|---|
| [#151](https://github.com/ForgePlan/forgeplan/security/dependabot/151) | high | `domutils` (website, npm runtime; transitive) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#150](https://github.com/ForgePlan/forgeplan/security/dependabot/150) | medium | `domutils` (website, npm runtime; transitive) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#149](https://github.com/ForgePlan/forgeplan/security/dependabot/149) | medium | `domutils` (website, npm runtime; transitive) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#148](https://github.com/ForgePlan/forgeplan/security/dependabot/148) | medium | `domutils` (website, npm runtime; transitive) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#147](https://github.com/ForgePlan/forgeplan/security/dependabot/147) | high | `domutils` (website, npm runtime; transitive) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#146](https://github.com/ForgePlan/forgeplan/security/dependabot/146) | medium | `domutils` (website, npm runtime; transitive) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#145](https://github.com/ForgePlan/forgeplan/security/dependabot/145) | medium | `semver` (website, npm runtime; transitive) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#144](https://github.com/ForgePlan/forgeplan/security/dependabot/144) | medium | `css-what` (website, npm runtime; transitive) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#143](https://github.com/ForgePlan/forgeplan/security/dependabot/143) | medium | `css-what` (website, npm runtime; transitive) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#142](https://github.com/ForgePlan/forgeplan/security/dependabot/142) | medium | `css-what` (website, npm runtime; transitive) | Scheduled for a separate website dependency update; validate the resulting dependency chain before closing. |
| [#3](https://github.com/ForgePlan/forgeplan/security/dependabot/3) | low | `lru` (Rust, `Cargo.lock`; runtime) | Scheduled for a separate Rust dependency update; validate the affected dependency chain before closing. |

The alert inventory is a release-time snapshot. No alert is described as addressed or accepted with justification by v0.39.7.
