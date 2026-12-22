# fix(coordinator): enable and verify the restricted Codex tool route

## What changed

Enable Codex's code-mode host for coordinators and read-only drafting children. Exclude native namespaces from nested calls and keep never/read-only permissions, disabled shell/delegation and broker validation. Before paid work, exercise a broker brief read through the actual model-facing dispatcher using a local scripted Responses provider. Fail actionably when the host or route is unavailable, including missing bundled helpers. Retain failed-episode reporting and zero-exit detection.

## Why

Codex 0.158.0's bundled GPT-6 and GPT-5.6 catalogs select `code_mode_only` even when the general code-mode feature is disabled. Foreman 0.5.2 disabled the host this route requires. Direct MCP discovery/calls passed without exercising that dispatcher.

## Decisions

The local diagnostic uses bundled `gpt-6-sol` metadata and scripted Responses events, with isolated config/auth and no LLM, paid request or GitHub operation. Live model/provider/harness selection is preserved. Codex resolves its own bundled/sibling helper, including npm installations; Foreman does not require that helper on PATH or install anything. The registry check allows only Foreman's nested tools. The real runtime regression exposed native default-namespace helpers; exclude `functions` and `clock` from code mode rather than relying on prompts.

Validation: `pnpm check` and the opt-in `FOREMAN_CODEX_INTEGRATION=1 node --test test/codex-discovery.test.ts` with installed Codex 0.158.0. Synthetic streams reproduce the old disabled-host failure despite exit zero and cover GPT-6/GPT-5.6 routing, source/compiled coordinator/child reads and commands, unavailable native tools/imports, private reads, goal membership, child writes, missing broker capabilities, missing host and probe cleanup. CI runs the same integration regression. No live model smoke test or pilot tracker operation was performed.
