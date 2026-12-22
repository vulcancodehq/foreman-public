# feat(entry): parse skill arguments and expose route handoffs

## What changed

Context reads raw skill arguments from host-written files or stdin, resolves per-skill flags and selectors, preserves remaining request text and supports repo-only issue intake. Routes expose argument templates and accepted flags, keeping prose at the entry for confirmation except for issue and investigation intake. Literal prose quotes survive parsing, and path flags expand leading home-directory notation. Review targets accept GitHub PR URLs and punctuation while refusing ambiguous references or a URL for another repository. All five skills use this shared parser and the entry uses the CLI route catalogue.

## Why

Argument grammar and handoff mappings had drifted across five skills. Deterministic parsing and templates give every host the same interfaces.
