# feat(reviewerd): enforce anti-spiral lane caps, file-level oscillation, and bloat hand-back

## What changed

- A lane can no longer start another review loop with `new_loop`. The founder still can.
- Blocking findings anywhere in one file now count as recurring. `oscillation_warning.granularity` says whether they matched by `lineage`, `hotspot` or `file`.
- A review loop that grows the PR by 600 changed lines is handed back with `stop_cause: "bloat"`. Set `bloat_hand_back_lines` to change the limit, or to `0` to turn it off.
- A hand-back for spent rounds also carries the `stop_cause` that applies.
- `review_changes_requested` events include `changed_lines`, `diff_growth` and `oscillation_warning` from reviews that the Pair reviewer App wrote.

## Why

Review loops could keep growing a PR and fixing the same file without stopping, and the coordinator could not see it happening.

## Decisions

- GitHub reviews carry no App ID, so `foremand` links the author's login to the reviewer App through the `Pair review` check on the same head. If it cannot, the event leaves the fields out.
- Recurrence still only warns unless `oscillation_hand_back_heads` is set.
