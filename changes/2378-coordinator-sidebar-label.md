# feat(pane-bridge): emit OSC 2 terminal titles for hc coordinator panes

## What changed

- `foreman-pane-bridge` now emits an OSC 2 terminal title (`ESC ] 2 ; <title> ESC \`) alongside OSC 7501 status updates for `hc` coordinator panes only, neutralized and capped to `MAX_TITLE_BYTES` (80 bytes), leaving non-coordinator lane, review, and QA panes unchanged.
- Coordinator pane views now format their title as `<repo> (<owner>)` (or a bounded prefix with a deterministic 8-hex repository hash when longer than 80 bytes), keeping distinct repositories with identical repo names or shared long prefixes distinguishable in the sidebar.
- Updated `docs/unattended.md` to document OSC 2 terminal titles for `hc` coordinator panes sharing a Herdr Desktop space.

## Why

When multiple autonomous coordinators share one Herdr Desktop `hc` space, unnamed top-level tabs with empty terminal titles fall back to tab indices (`1`, `2`) in the **Agents** sidebar. Setting a repository-qualified OSC 2 terminal title on coordinator panes lets Herdr Desktop display each coordinator distinctly by repository at a glance.

## Decisions

- Gate OSC 2 emission on `id.is_coordinator()` inside `follower::Screen` so explicit `--hc-space` top-level lane, review, and QA tabs keep their existing naming untouched.
- Include both repository name and owner (`<name> (<owner>)`) with a full-repository hash fallback past 80 bytes so distinct repositories never collapse onto the same sidebar label.
