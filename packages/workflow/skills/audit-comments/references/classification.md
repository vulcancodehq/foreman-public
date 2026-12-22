# Classification

Judge the comment against its surrounding behavior, callers and constraints at the pinned SHA. Express intent through names, structure, types, assertions and diagnostic messages when proposing changes. Give path, line, symbol, exact comment text, reason, evidence and confidence for every finding.

- **delete**: process or review history, finding IDs, “was X, now Y” narratives, narration that merely repeats adjacent code, or demonstrably dead commented-out code. Establish redundancy before proposing deletion.
- **refactor-then-delete**: unclear names or structure need the comment, or a workaround depends on a removable condition. Specify the smallest rename, extraction, type or assertion and a validation method using repository tests or a named check. Preserve behavior and explain how the refactor makes the intent visible.
- **retain**: licence/SPDX/copyright headers and copied-material notices; exported or public API documentation (including docstrings); directives and suppressions; external, platform or protocol constraints and explanatory issue links; meaningful non-obvious rationale.

Protected directives include eslint-disable, oxlint-disable, @ts-expect-error, @ts-ignore, prettier-ignore, biome-ignore, noqa, type: ignore, istanbul ignore, c8 ignore, nolint, rubocop:disable, shellcheck disable, //go:build, shebangs, encoding pragmas and @ts-check. A suppression explaining a real concurrency restriction remains useful.

Ambiguity means **retain** plus **investigate**, stating what evidence would settle it. A protocol constraint such as polling GitHub statistics after HTTP 202 must survive. Do not infer that an upstream constraint is removable without proof. Never remove a comment merely because its claim is hard to verify.

Deduplicate a shared narration habit or workaround across files into one proposed change, preserving every cited location. Propose independent behavior-preserving work; the audit performs none of it. Validation for deletion-only work includes the repository's tests and comment check when available. A passing mechanical comment check does not prove a comment is redundant.
