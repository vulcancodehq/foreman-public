# docs(pane-bridge): document dynamic hc coordinator reparenting

## What changed

Updated the Pane bridge section of `docs/unattended.md` to document dynamic `hc` coordinator reparenting for live non-coordinator panes (implemented in #2199), including `--parent` pinning, `--hc-space` top-level fallback semantics, and empty-history replacement on move.

## Why

`docs/unattended.md` still stated that existing panes never move when a coordinator starts or ends; bringing it into sync completes the remaining documentation item for #2185.
