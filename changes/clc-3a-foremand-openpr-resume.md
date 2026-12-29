# feat(foremand): support PR-bound open-PR refinement and bounded resume_note

## What changed

- `refine.brief` and `refine.apply` accept an optional `open_pr` with a PR number and head SHA. It waives the `open PR closes issue` refusal only for the issue's single open closing PR, when that PR is unarmed and at the named head. A running lane still refuses.
- A live `refine.apply` with `open_pr` reads the PR from GitHub again, and reloads the stored lanes and PRs, right before it writes the issue.
- `resume` accepts an optional `resume_note` of at most 512 bytes. `foremand` turns it into one plain line and adds it to the prompt of both reused and fresh conversations.

## Why

The closed-loop performance cycle must refine an issue whose PR is already open, then resume its lane with the reason for the new cycle.

## Decisions

- Requests without the new fields keep their previous wire form, so an older `foremand` still accepts them.
- `refine.refresh` and `refine.next` stay closed to issues with an open PR.
- A second closing PR that GitHub has but `foremand` has not yet synced is not seen by the recheck.
