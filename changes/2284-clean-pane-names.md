# feat(pane-bridge): name hc panes after their issue

## What changed

- `hc` panes of `foreman-pane-bridge` are named `<repo4>-lane-<issue>`, `<repo4>-design-<issue>`, `<repo4>-review-<issue>-<round>`, `<repo4>-discuss-<issue>-<round>`, `<repo4>-qa-<issue>` and `<repo4>-coord`, without `fm-` and without a hash. Sidecar panes fall back to `pr<pr>` if no issue is known.
- A name that `hc` already has gets `-2` up to `-16`. After 16 taken names the terminal has no name.
- A lane that starts or resumes unseen gets its pane and log reader once its row is known, the lanes query fails or 2 seconds pass.

## Why

The prefix and the hash hid the issue in the Herdr Desktop sidebar, and review panes named the pull request instead of the issue.

## Decisions

- `hc` cannot rename a terminal, so the bridge waits up to 2 seconds to learn whether a new lane is a designer.
- A base name has at most 29 bytes, so that every suffix fits the 32 bytes of `hc`. Only the number is cut, never the round.
