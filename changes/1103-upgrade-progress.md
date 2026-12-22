# fix(upgrade): show phase-two progress as each step runs

## What changed

Phase two prints each step's title before starting it and its detail and remedy when it finishes, including skipped steps. Root blocks appear after their step's title. Both the newly installed CLI and in-process path emit results once on stderr, preserving JSON stdout and the final summary. An unexpected phase-two failure prints a phase-wide error and remedy without replaying step progress.

## Why

Slow phase-two steps previously left the terminal silent until the entire phase finished, making a working upgrade look hung and hiding which step was running.
