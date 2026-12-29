## Refinement candidates

Do not insert Why into an existing issue that lacks it.

`git -C <checkout> fetch origin` once. Per redraft/refresh, scoped `foreman refine <repo> <issue> --brief-file <path> --checkout <checkout> --host <host> --json` at unique private absolute paths.

Use startup/recovery `roles.harnesses`. `drafter` also corrects. Unset: host defaults.
<!-- host:claude -->

Use `--host claude`. `Agent` takes `subagent_model` as `model` and `effort` if set. Resume via `SendMessage`.
<!-- /host -->
<!-- host:codex -->

Use `--host codex`. `spawn_agent` takes `fork_turns: "none"`, `subagent_model` as `model`, `effort` as `reasoning_effort`. Omit both if rejected. Resume via `followup_task`.
<!-- /host -->
<!-- host:agy -->

Use `--host agy`. `invoke_subagent` takes `TypeName` `self` to draft and correct, `research` to verify. `Model` is `subagent_model`; omit if rejected. Resume via `send_message`.
<!-- /host -->

Decide from receipts and replies; receipts fill prompts.

1. For a re-draft, take `draft_path` from your own refine output, never from the drafter's reply. Keep any draft there. Run parallel drafters with `Follow "<drafter_assignment_path>".` Do not send a follow-up to the drafter or start a second drafter for the candidate in the same wake.
2. On return preview with `--apply <draft_path> --dry-run --json`. Pass its `revision_before` as `--expect-revision <rev>` afterwards. Use `--validate-visual` iff JSON `validate_visual`. Check section line counts.
3. If clean or needing only rulings, verify with `Follow "<verifier_assignment_path>".` Bind known handles: `foreman refine verifier-session bind --brief <context_path> --host <host> --expect-revision <rev> --drafter-handle <id> --verifier-handle <id>`. After a `Patched:` reply preview and recheck changed `touches`.
4. Correct at most once, in parallel. Send `Follow "<correction_assignment_path>". Disputes, findings and rulings follow.` Bind the corrector as `--drafter-handle` too. Preview. `check` with those first three flags, `--main <main>` and `--candidate-handle <verifier>`. On `resume` send it the correction and rulings. Never resume otherwise or after a failed bind. If not resumed, start a fresh verifier.
5. After the last `pass` and clean preview of that draft, apply serially, same scope/validation, with its `--verified-sha256`. File [redesigns](refine-exits.md#redesign).

After each live apply/refresh, [launch](launch-and-refine.md#launch-once) at once. End the wake after the last launch pass; do not run a second refinement pass.

[Adopt](refine-adopt.md#adopt), [blockers](refine-prerequisites.md#prerequisites), [refresh](refine-refresh.md#refresh), [design](refine-design-gaps.md#design), [rows](refine-post-merge-row.md#post-merge), [questions](refine-questions.md#questions), [investigation](refine-investigation.md#investigation), [exits](refine-exits.md#exits).
