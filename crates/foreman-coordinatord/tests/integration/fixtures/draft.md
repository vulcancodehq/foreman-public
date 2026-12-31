## Foreman

```yaml
lane:
  base: "1111111"
  refreshed_at: "2026-12-26T00:00:00Z"
  touches: ["web/server/listing.ts#readPage"]
  reads: []
  resources: []
  run_surface: none
```

## Choices made

- Refinement path: bug, because the defect is local to one read.
- Callers: none (the read has one local caller)
- Done-when coverage:
  - Item 1: `web/server/listing.ts#readPage` reads the page once.
- Evidence plan (bug): `pnpm test:changed` fails at main because the page is read twice.
- Source: synthetic monitoring fixture.
