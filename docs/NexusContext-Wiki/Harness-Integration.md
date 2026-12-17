# Harness integration: MCP, the OpenCode plugin and its panels

NexusContext has no standalone UI. It reaches people through the agent
harness they already work in:

1. **MCP tools** (`nexusd mcp`) — what the agent itself calls. See
   [[MCP-Tools]].
2. **The harness plugin** (`integrations/opencode-nexuscontext/`) — injects
   bounded, verified memory into the model's real context, keeps a
   per-session context ledger (also behind `get_session_usage`), and shows a
   live footer estimate.
3. **Panels inside the harness** — for the things a CLI is bad at (browsing
   search results, seeing index status at a glance), rendered by the plugin,
   not by a separate app.

Everything works headless; the plugin and panels are clients, never
requirements.

## OpenCode panels

All views call one typed RPC contract provided by the plugin's server part,
which talks to `nexusd serve`'s control API. No view opens the daemon socket
itself.

- **TUI:** `/nexus` opens a `session.panel` with tabs for status, sources,
  projects, search, review, architecture, graph (call-graph DOT), stats and
  logs. The footer shows the live context-ledger estimate. Available in
  terminal OpenCode.
- **Desktop (experimental):** the `./gui-experimental` entry contributes a
  NexusContext tab beside Context in OpenCode Desktop, using the same RPC
  methods and formatters as the TUI. The harness's GUI SDK is experimental
  and may change between releases.
- **Actions:** project reindex, import and export; project removal requires a
  literal `confirm: "delete"`. Registration of knowledge sources stays
  CLI-only (`nexus source add`); no panel can promote a fact, approve a skill
  or register a source.
- **Install:** `nexus install opencode --global --yes` writes one plugin for
  all projects; without `--global` the install is project-local. The daemon
  (`nexusd serve`) must be running for live data; on Windows, where `serve`
  is not available yet (issue #16), the MCP tools still work fully.

See the [plug README](../../integrations/opencode-nexuscontext/README.md).

## Removed: GTK app and GNOME extension (v0.1.33)

The GTK4/libadwaita "NexusContext Manager" (`nexuscontext-gui`) and the GNOME
Shell top-bar extension were deprecated in v0.1.26 once the panels reached
parity (issue #107) and **removed in v0.1.33** (issue #148, ADR 0024). They
were Linux/GNOME-only, needed GTK build dependencies on every Linux build,
and duplicated what the harness can show where the work actually happens.

| Former GTK view | Where it lives now |
|---|---|
| Dashboard (status, watch budget) | Panel `status` tab; `nexus status` |
| Projects (index/reindex/import/export/delete) | Panel `projects` tab and actions; `nexus reindex`/`import`/`export`/`delete` |
| Search | Panel `search` tab; MCP `search_graph`/`search_code` |
| Architecture | Panel `architecture` tab; MCP `get_architecture` (now with `coverage`) |
| Visualize (Graphviz PNG) | Panel `graph` tab shows the DOT text; `nexus export --format obsidian` for browsing. No PNG rendering in the panels. |
| Review (read-only) | Panel `review` tab; `nexus memory list`, `audit`, `skill-queue` |
| Usage | Panel `stats` tab; MCP `get_session_usage` |
| Logs | Panel `logs` tab (bounded `logs.tail`, max 500 lines) |

If you installed the extension by hand:

```bash
gnome-extensions disable nexuscontext@nexuscontext.local
rm -rf ~/.local/share/gnome-shell/extensions/nexuscontext@nexuscontext.local
```

## Related

[[Architecture]] · [[MCP-Tools]] · [[Watcher-and-Freshness]] ·
[[Storage-and-Data-Model]] · [[Security-Model]]
