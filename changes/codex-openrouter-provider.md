# fix(harness): route Codex OpenRouter fallbacks via model_provider config

## What changed

Codex lanes on an OpenRouter fallback now select a custom `openrouter` model provider through `-c` flags, on both launch and resume. The flags take their base URL and credential variable from the host descriptor. `OPENAI_BASE_URL` is still set. Primary Codex routes and all Claude and Antigravity routes keep the same arguments and environment.

## Why

`codex-cli` 0.180.0 ignores `OPENAI_BASE_URL` for its built-in `openai` provider. It sent the OpenRouter key to `api.openai.com`, which rejected it with a 401.
