# fix(lanes): report login shells that bypass the lane gh wrapper

## What changed

Doctor checks that the lane user's /bin/zsh -lc resolves gh to the wrapper in ~/.local/bin, after the existing boundary probe passes. Setup guidance explains login profile PATH ordering and how the founder confirms it.

## Why

Login profiles can put Homebrew ahead of the lane wrapper, leaving lane GitHub CLI calls unauthenticated even when the existing boundary probe succeeds.
