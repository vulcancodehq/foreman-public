# fix(foremand): round scaled Visual QA references and validate gate markers

## What changed

`foremand` rounds `viewport.width * scale` and `viewport.height * scale` before it compares them with the reference PNG, for viewport and full-page references. It rejects a PNG or an expected size with a zero side.

It reads the Visual QA gate and classification payloads only from the line after a whole-line marker, with LF or CRLF line endings. It revokes an automatic pass only when the gate's `external_id` names a positive pull request number and the current head.

## Why

A fractional scale such as 2.75, or a product such as 800 × 1.1, never equalled the integer size of a valid PNG, so every such screen was dropped. Marker parsing missed CRLF text and accepted quoted markers, and revocation accepted any `external_id`, unlike `foreman-qa`.

## Decisions

`foremand` keeps its own small parsers rather than depending on `foreman-qa`, which would add `png` and `rayon` to its dependencies.
