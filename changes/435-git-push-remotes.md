# feat(pair): publish Git-mode pushes through SSH aliases and configured push remotes

## What changed

Git publication accepts transports supported by Git, including SSH host aliases. It selects the branch pushRemote, then remote.pushDefault, then origin, and synchronizes the selected tracking ref after publication. API publication keeps its GitHub-origin interface.

## Why

Pair sessions can publish to configured forks and use existing SSH aliases without changing API publication for Foreman identity lanes.
