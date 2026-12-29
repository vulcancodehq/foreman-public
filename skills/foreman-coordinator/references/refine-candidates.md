## Refinement candidates

Preserve an existing Why byte for byte during apply or refresh. Do not insert Why into an existing issue that lacks it.

`git -C <checkout> fetch origin` once for `main`/`base`. Per redraft/refresh, scoped `foreman refine <repo> <issue> --brief-file <path> --checkout <checkout> --host <host> --json` with unique private absolute temp paths.

Use host `roles.harnesses` from latest startup/recovery. `drafter` drafts/corrects, `verifier` verifies. Unset keeps host defaults.
<!-- host:claude -->

Use `--host claude`. `Agent` takes `subagent_model` as `model` and `effort` if set.
<!-- /host -->
<!-- host:codex -->

Use `--host codex`. `spawn_agent` takes `fork_turns: "none"`, `subagent_model` as `model`, `effort` as `reasoning_effort`. Retry without model and effort if rejected.
<!-- /host -->
<!-- host:agy -->

Use `--host agy`. `invoke_subagent` takes `TypeName` `self` for drafts and corrections, `research` for verification. `Model` from `subagent_model`, omit it on retry if rejected.
<!-- /host -->

Decide from receipts and replies: disputes carry evidence and a proposed ruling. Fill quoted prompts with receipt paths.

1. For a re-draft, take `draft_path` from your own refine output, never from the drafter's reply. Leave any draft there to revise: `--apply` refuses it unchanged as `draft-leftover`. Start parallel drafters, one each, with `Follow "<drafter_assignment_path>".` Do not send a follow-up to the drafter or start a second drafter for the candidate in the same wake.
2. On return preview with `--apply <draft_path> --dry-run --json`. Keep its `revision_before` as `<rev>`. Use `--validate-visual` iff JSON `validate_visual`. Check section line counts.
3. When the preview is clean or needs only your rulings, start the verifier with `Follow "<verifier_assignment_path>".` After a `Patched:` reply preview with `--expect-revision <rev>` and recheck changed `touches`.
4. Correct once if needed, parallel across drafts. Send `Follow "<correction_assignment_path>". Disputes, findings and rulings follow.` Preview again and start a fresh verifier.
5. After a `pass` and a clean preview of the same draft apply serially, same scope/validation, with `--expect-revision <rev>` and `--verified-sha256 <digest>` from the last `pass`. File [redesigns](refine-exits.md#redesign).

After each live apply/refresh, [launch](launch-and-refine.md#launch-once) at once while other drafts finish. End the wake after the last launch pass; do not run a second refinement pass.

[Adopt](refine-adopt.md#adopt), [blockers](refine-prerequisites.md#prerequisites), [refresh](refine-refresh.md#refresh), [design](refine-design-gaps.md#design), [rows](refine-post-merge-row.md#post-merge), [questions](refine-questions.md#questions), [investigation](refine-investigation.md#investigation), [exits](refine-exits.md#exits).
