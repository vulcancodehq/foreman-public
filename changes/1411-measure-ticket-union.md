# refactor(measure): model the ticket as a union and validate stored rows with AJV

## What changed

A measure ticket is now a union with one variant per state (`issued`, `expired`, `claimed`, `imported`), and the code that reads it narrows on `state` instead of testing optional fields. Claims and imports build a new ticket and replace the stored row instead of mutating it. The measure store validates `tickets.json`, `parameter-sets.json`, `results.json` and `verifications.json` with a JSON Schema compiled by AJV (`src/measure/store-schema.ts`), plus one function for the cross-field rules a schema cannot express. The hand-written structural validators are gone.

## Why

The validators restated the valid field combinations of a record of optional fields. One schema and one union make the measure state easier to change safely. Every stored file that loaded before still loads, every row refused before is still refused, and command output, file formats, versions and exit codes are unchanged.

## Decisions

- Dates stay as lenient as before: the schema checks them with a `timestamp` format that accepts any string `Date.parse` accepts, which `store.ts` registers on its own AJV instance. This keeps the check for result and verification dates in the schema as well.
- "Production needs authority" is an `anyOf` instead of `if`/`then`, because the linter refuses a `then` key on an object.
