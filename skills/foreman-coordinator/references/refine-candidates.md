## Refinement candidates

Preserve an existing Why byte for byte without rewriting or moving it during apply or refresh. Do not insert Why into an existing issue that lacks it.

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

Decide from receipts and subagent replies: each dispute carries evidence and a proposed ruling. Fill quoted prompts with receipt paths.

1. For a re-draft, take `draft_path` from your own refine output, never from the drafter's reply. `rm -f -- <draft_path>` first in plain shell. Start parallel drafters, one per named re-draft, with `Follow "<drafter_assignment_path>".` Do not send a follow-up to the drafter or start a second drafter for the candidate in the same wake.
2. On return start the verifier with `Follow "<verifier_assignment_path>".`
3. Preview on pass or small disputes with `--apply <draft_path> --dry-run`. Use `--validate-visual` iff JSON `validate_visual`. Check compact sections/line counts.
4. Correct once if needed, parallel across drafts. Send `Follow "<correction_assignment_path>". Disputes, findings and rulings follow.` Include those points. Then start a fresh verifier and preview again.
5. After clean preview apply serially, same scope/validation, with `--verified-sha256 <digest>` from the last `pass`. File [redesigns](refine-exits.md#redesign).

After a pass with live apply/refresh success, [launch](launch-and-refine.md#launch-once) again. End the wake after that launch pass; do not run a second refinement pass.

As needed [adopt](refine-adopt.md#adopt), [blockers](refine-prerequisites.md#prerequisites), [refresh](refine-refresh.md#refresh), [design](refine-design-gaps.md#design), [rows](refine-post-merge-row.md#post-merge), [questions](refine-questions.md#questions), [investigation](refine-investigation.md#investigation), [exits](refine-exits.md#exits).
