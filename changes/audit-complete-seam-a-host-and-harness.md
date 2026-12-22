# refactor(host-config): centralize host discovery and harness behavior

## What changed

Harness drivers own implementer arguments, session ID extraction, login failure detection, headless environment scrubbing, and result file support. The CLI and daemon use host descriptors for skill and plugin discovery, Seatbelt state paths, and OpenRouter routing.

## Why

Host paths and capabilities can be defined in one descriptor, and harness protocols can be implemented in one driver.

## Decisions

Removed the `OPENROUTER_ANTHROPIC_BASE_URL` and `OPENROUTER_OPENAI_BASE_URL` re-exports from `foremand` now that the host descriptors supply both URLs.
