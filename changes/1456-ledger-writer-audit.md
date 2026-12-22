# test(ledger): audit writes inside anonymous handlers

## What changed

The ledger writer audit scans call sites throughout `src`, attributing writes to their enclosing named function, `define` command or module. Synthetic source cases cover anonymous handlers, nested arrows, fallback calls and non-writing references.

## Why

Scanning only named function declarations let anonymous handlers escape the writer coverage gate.
