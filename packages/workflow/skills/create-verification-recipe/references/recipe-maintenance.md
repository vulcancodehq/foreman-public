# Maintain a verification recipe

Use this procedure to audit and repair an existing recipe after its implementation changes. Read [recipe standards](recipe-standards.md) for isolation, execution and cleanup ownership, and [check entries](check-entries.md) for the existing `checks.json` version 1 format and runner outcomes. Maintenance adds no verification format or scheduler.

## Audit and consolidate before launch

1. Locate the existing recipe by finding `checks.json` beside a recipe `SKILL.md`. Read its `features/` map, named checks, helpers and the consumer's agent instructions. Establish the issue authorizing repairs and its boundaries before editing.
2. If the host supports subagents, assign one bounded, read-only reader to each feature file. Give it only that file and the source paths it names; it must not edit, start processes or use the network. Ask for proposed feature text, source citations and entry points it could not match. Assign one additional bounded, read-only reader to list user entry points in the relevant source that no feature covers. Without subagents, perform the same bounded reads sequentially.
3. Consolidate the readers' proposed feature text and uncovered entries. Settle conflicting findings by reading the source yourself. Update `features/` before launching: each feature names its user entry points and implementing source paths. Keep the feature index consistent and record unsupported or unmatched entries rather than silently dropping them.
4. Preserve check IDs: `run_surface` references use `<recipe-dir>#<check-id>`. Never rename IDs. Remove a check only when source establishes that its feature is gone, and report the removal. Keep changes inside the recipe directory and the issue's authorized scope; hand back repairs that need wider scope.

## Run a health-checked live pass

Use a fresh, unique absolute `VERIFY_RUN_DIR` outside version control, with the recipe's own launch, doctor, drive and cleanup argv and working directory. Follow the run layout in recipe standards. Never drive an existing instance or a production target. Record run-owned process identities and retain evidence under `evidence/`.

Launch with the recipe's timeout and require doctor to pass before any drive. A missing credential, unavailable drive capability or launch timeout blocks the affected proof; record the actual observed unmet prerequisite. Do not substitute a simulated result.

Every feature file in the consolidated map is required. Drive each through its check entry when one exists; otherwise follow its “Driving it with” section. Cover every listed entry point, including those not exercised by another feature's check. Capture the action, result and independent read-only view of stored state, following the recipe's evidence requirements. Record each feature's check ID or manual drive and evidence paths. A failed drive is a failure signal to classify, not an unmet prerequisite by itself.

Always run the recipe's cleanup, including after launch, doctor or drive failures. Confirm no process started by this run remains alive and all produced evidence survives teardown. Report any cleanup failure and retained evidence location; never claim a complete pass while run-owned processes remain. Keep partial evidence even when a drive cannot produce all expected files.

## Classify the evidence

Keep three separate lists:

- **Doc drift:** feature text or entry points disagree with source, or source contains an entry point missing from the map. Repair `features/`, citing the source that establishes the intended behavior.
- **Harness gap:** a helper, `checks.json` or recipe step fails or proves the wrong thing, while an independent probe through the real user path on the same run-owned instance shows the product behaving as source describes. Repair only the authorized `helpers/`, `checks.json` and recipe `SKILL.md`.
- **Product regression:** a harness already proven good observes behavior contradicting the documented expectation, and source, tests and history show no intended change. Evidence of an intended change makes this doc drift instead. If intent remains uncertain, report a suspected regression and leave the expectation unchanged. Never edit product code or change a recipe expectation to match regressed behavior.

Hand regressions and retained evidence to the repository's established issue or recovery path. This skill does not file issues itself. A regression never counts as a recipe repair.

## Re-drive and report

After every harness repair, rerun the full launch, doctor, drive and cleanup path on the real app in a new run directory before completion. A probe against the earlier instance alone does not validate the repaired lifecycle. Re-drive the consolidated map after documentation repairs as well.

Return one maintenance state, separate from the runner's check outcomes:

- `clean`: no recipe change was needed.
- `changed`: the recipe or harness was edited and re-driven.
- `blocked`: at least one required feature could not be covered; name its actual unmet prerequisite. This takes precedence over edits already made.

Report coverage per feature and entry point, check IDs or manual drives, check outcomes, retained evidence paths, the three classification lists, removed checks and remaining limitations. Report regressions separately even when the maintenance state is `clean` or `blocked`; a regression alone never justifies `changed`. If cleanup or re-drive remains incomplete, report that limitation and do not claim completion. Create recurring or scheduled runs only when explicitly requested.
