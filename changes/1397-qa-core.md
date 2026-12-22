# refactor(pair): share one core across the Visual QA executables

## What changed

Pair's Visual QA executables now take their schema checker, canonical JSON, review ids, GitHub call, verdict folding, section fitting and attestation reading from one module, `packages/pair/bin/qa-core.mjs`. The QA schemas name each repeated shape once under `$defs`. The assessment, publication and gate decisions are pure functions with table tests.

Published reviews and checks, gate output, stored rounds, verdicts and the error strings Foreman matches are unchanged.

## Why

Five executables each carried their own checker, each supporting a different part of JSON Schema, alongside copies of the same hashing, GitHub and fitting code. A schema keyword could be enforced by one executable and ignored by the next.

## Decisions

- The shared checker gives Ajv's answer for every keyword the QA schemas use; a table compares the two over every QA schema. `qa-assess` alone keeps rejecting whitespace-only strings where a minimum length applies.
- Inputs a retired checker judged differently are recorded with its answer and Ajv's. None is a document the live pipeline produces: numbers beyond the safe integer range, attestation strings and decision selections over their declared bounds, and repeated `degraded_waits` entries.
- Gate and publication now read the attestation the way status does, so they also accept CRLF line endings, and the gate validates paginated list responses as strictly as publication.
