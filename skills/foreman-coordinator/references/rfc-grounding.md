## RFC grounding

Apply the Callers checks to every draft except a routine one. Apply the Cited RFCs steps when the brief has entries in `rfc_paths` or `rfc_warnings`.

### Callers

Check every `Callers:` citation at `main` with `git show` and `git grep -F`, and confirm the reason in `Callers: none (<reason>)`. Look for the other side of each sibling reader/writer or cross-language parity pair (for example Go/TS or Rust/TS). Flag a draft that cites one side without checking the other.

### Cited RFCs

The brief lists the RFCs that the issue and its parent Epic cite. `rfc_paths` holds those present at the brief's `main`; `rfc_warnings` holds the rest.

1. Read each path in `rfc_paths` with `git show <main>:<path>`.
2. Compare the draft with the RFC's blast radius: every caller, surface and format it names is in `touches`, covered by a sibling, or excluded with a reason.
3. Compare it with the siblings in the RFC and the brief, so that each shared interface has one owner.
4. Compare it with the RFC's invariants, and dispute a Choice that breaks one. A later dated Decision on the issue takes precedence over the RFC.
5. Resolve each warning before a pass. For `rfc-path-missing`, search `docs/rfcs/` at `main` for a renamed file, then report the stale citation. For `rfc-lookup-unavailable`, read the cited path at `main` yourself.

### Report

Report each finding under `Disputed:` with the caller path, or the RFC path and section. Keep RFC paths out of `reads` unless the lane depends on the file.
