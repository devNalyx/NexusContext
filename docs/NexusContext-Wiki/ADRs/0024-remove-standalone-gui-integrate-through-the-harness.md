# 0024. Remove the standalone GUI; integrate only through the agent harness

Status: Accepted
Date: 2026-12-17

## Context

The GTK4/libadwaita "NexusContext Manager" (`crates/nexus-gui`) and the GNOME
Shell top-bar extension were the original interactive surfaces. Issue #107
moved every view into the OpenCode plugin (typed RPC, `/nexus` TUI panel,
experimental Desktop panel) in v0.1.26 and kept the GTK crate
"maintenance-only for one release", with removal as a separate change. Five
releases later it was still built and shipped:

- Every Linux build, CI job and release needed GTK4/libadwaita dev headers;
  `.deb`/`.rpm` packages depended on GTK runtime libraries for a binary most
  users never ran.
- It was Linux/GNOME-only, so macOS and Windows never had it; the panels run
  wherever OpenCode runs.
- The GNOME extension ran inside `gnome-shell` and was the part most likely to
  break across GNOME releases (issue #55 was a Shell crash it caused).
- Its views duplicated what the harness can show where the agent's work
  actually happens.

## Decision

Remove `crates/nexus-gui`, the GNOME Shell extension, the desktop entry and
the Flatpak manifest (issue #148). Linux packages and tarballs ship `nexusd`
and `nexus` only; the GTK runtime dependencies and CI GTK headers go away.

Keep `nexusd serve`, its control API and the systemd user unit: the OpenCode
panels are clients of that API, and the watcher lives there.

NexusContext's interactive and contextual features are delivered only
through the harness: MCP tools for the agent, and the harness plugin for
context injection, the session ledger and in-harness panels. New features
that want to "show" something should contribute to the harness's own
surfaces (panels, session details, context reporting), not a separate app.

## Consequences

- Breaking for anyone launching `nexuscontext-gui` or using the extension;
  the migration table is in [[Harness-Integration]].
- The Graphviz PNG "Visualize" view has no panel equivalent; the panels show
  the call graph's DOT text. `graphviz` stays a package recommendation only
  for Myelin's `render_skill_graph` export.
- Simpler builds: about 520 lines of GTK dependencies left `Cargo.lock`, and
  every CI job runs the whole workspace with no exclusions.
- Supersedes the GUI parts of ADR 0009's tiering: platforms now differ only in
  `serve` (not available on Windows yet, issue #16).
