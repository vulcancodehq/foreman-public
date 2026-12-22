# feat(coordinator): keep refinement guidance under 2,500 bytes

## What changed

The coordinator reads a compact refinement guide and opens separate references for exceptional paths. The brief-file JSON receipt reports whether to pass `--validate-visual`.

## Why

Common refinement wakes need less context and can select Visual QA validation from a structured receipt.

## Decisions

The output format 1 schema accepts older brief receipts. The byte limit applies to the rendered guide on each supported host.
