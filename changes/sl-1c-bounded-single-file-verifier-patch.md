# feat(refine): add bounded single-file interactive verifier patching with read-only fallback

## What changed

- `foreman refine patch-draft` applies small edits from stdin to one draft. The launcher binds the draft, its context and the checkout through environment variables; no argument can name a path. The draft changes only when its digest matches and the edited text passes the offline checks.
- A live `foreman refine --apply` now requires `--expect-revision` as well as `--verified-sha256`. Previews need neither.
- The claude and codex verifier assignments describe the helper for a bound draft. The agy and host-neutral assignments stay read-only, and so does the unattended judge.

## Why

A small omission that nobody disputed cost a correction and a second full verification. A live apply without a revision could also overwrite an issue edit made after the preview.

## Decisions

- Edits replace text that occurs exactly once, so a patch cannot silently change another part of the draft.
- An edited draft with findings is not written, and the result reports the digest of the unchanged file.
- The environment binding confines the verifier only on a host that allows no other write and no environment assignments. Every other host uses the read-only path.
