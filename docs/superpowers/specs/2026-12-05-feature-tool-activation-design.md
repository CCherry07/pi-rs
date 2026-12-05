# Separate base tool selection from feature activation

## Intent and approach

`defaultTools` selects the ordinary built-in tool family. `features` controls first-party capabilities and appends their default tools independently. Users should not have to restate either list to change the other.

This supersedes the proposed legacy-Pi-style `+name`/`-name` modifiers. Modifiers would preserve the old behavior but keep both settings responsible for the same tools. Documenting the current behavior alone would leave the same conflict. Appending feature tools to the base selection is a deliberate pi-rs product policy, not an attempt to port legacy Pi's modifier syntax.

## Proposed behavior

- With no `defaultTools`, start with the ordinary built-in defaults (`read`, `bash`, `edit`, `write`). An explicit `defaultTools` list replaces that base selection. `[]` means no base tools. Global and trusted project settings keep their current list inheritance and replacement rules.
- Append the default tools of effectively enabled features in the existing default order, without duplicates. Feature tool names listed in `defaultTools` are ignored during base-selection resolution, so `defaultTools` neither activates, excludes, nor reorders feature tools; their availability and default activation are governed solely by the feature. Do not introduce modifier syntax.
- `--tools` continues to select the tools for a run from the registered tools, and `--no-tools` still disables all tools. Neither can register tools for a disabled feature. Leave independent plugin and MCP activation rules unchanged.
- Resolve the base selection and feature additions at the existing Coding generation tool-selection seam. On live-session `/reload`, preserve existing and in-session tool adjustments while activating base tools newly added to `defaultTools` since the previous committed generation alongside newly enabled feature tools, and pruning tools from disabled features. Do not change settings schema, tool registration contracts, session wire format, or trust rules.
- Compatibility: configurations that previously omitted enabled feature tools from an explicit list, including `[]`, now get those tools by default. Document the change; do not rewrite user settings.

## Acceptance

- With subagents and hashline on and `defaultTools: ["grep"]`, the base selection is `grep`, and the feature additions include the subagent tools and `hashline_edit`. No ordinary defaults such as `bash` are added back. `defaultTools: []` retains enabled feature tools but no ordinary base tools.
- With subagents off, listing `spawn_agent` in `defaultTools` does not make it available. `--tools grep` still selects only `grep` even when features are on; `--no-tools` selects none.
- Verify reload recomputes the base selection and feature additions using the existing settings and trust flow. Update user-facing tool-selection docs and architecture notes to describe both settings and CLI precedence.
