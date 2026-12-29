## Exits

If the draft file is missing, run apply with the expected path to report the unusable draft.

If the verdict calls for structural re-drafting, end the candidate for this pass: leave its draft file for the next attempt, run `pass-state complete`, which keeps it in `--tried` and removes it from `--in-progress`, and return to live `--next` without `--count`.

If a corrected draft gets a `revise` verdict, end the candidate the same way.

If a question stays open, including a parked founder call or a falsified Investigation, end the candidate as for structural re-drafting.

If the correcting subagent errors, returns no change list, or leaves `draft_path` missing, end the candidate as for structural re-drafting.

If the final dry run reports findings or refuses, end the candidate the same way.

If live apply refuses without writing, end the candidate the same way.

### Redesign

After successful apply, file any `Redesign proposal:` from the verifier's reply through [Follow-ups](playbook-follow-ups-not-scope-creep.md#follow-ups-not-scope-creep) as a `spec: draft` Task in the source issue's area and milestone, with no blocking relation.
