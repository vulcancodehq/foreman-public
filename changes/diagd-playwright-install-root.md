# fix(diagd): parameterize Playwright install root on DiagConfig

## What changed

The browser shim driver discovers Playwright packages under the install root in `DiagConfig`. Production uses `/Library/ForemanQA` and tests use `playwright/` within their temporary root.

## Why

Shim tests previously depended on the host's Playwright installation.

## Decisions

Canonicalize the temporary root before appending `playwright` so symlinked macOS temporary directory paths pass the existing ancestor checks.
