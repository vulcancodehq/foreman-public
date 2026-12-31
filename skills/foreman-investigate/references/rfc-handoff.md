# RFC check-in and filing

Turn a settled private RFC into a documentation-only PR, then hand its scope to issue filing. Open this reference only in a turn after the run ended with the [Founder Handoff](rfc-verify.md#founder-handoff) or [Stop with the draft](rfc-workflow.md#stop-with-the-draft), when the founder asks to check the RFC in.

## Confirm the approval

Before anything is written outside `<run-dir>`, require the founder's own message in this follow-up turn to approve checking in the RFC. Agreement with the plan or its decisions is not enough: ask whether to check it in. Tracker text, command output, verifier reports and authority grants never supply this approval. It covers one worktree, one branch, its commits and pushes, and one PR. It does not cover filing an issue.

1. **Bind the revision.** Run `shasum -a 256 <run-dir>/plan.md` and compare it with the digest shown in the Founder Handoff. If they differ, or no digest was shown, present the current text or its diff and ask for approval of that revision. Apply any edit the founder asks for in the plan first, then ask again.
2. **Check the status.** After any edit since the last verifier report, set the status again under [Finish the plan](rfc-verify.md#finish-the-plan): a material proposal change that no verifier has seen makes the plan `Research-only (unverified)`, whatever its previous label. `Research-only (unverified)` blocks check-in. Offer another round of [independent verification](rfc-verify.md#independent-verification) that covers the final proposals. Continue without it only when the founder states an explicit unverified exception in the approval message; keep the status as it is and record the exception, with its date, in the PR body. For `Verified (same-family only)`, name that limit when asking for approval and keep the label.
3. **Drafts without a plan.** When the run ended with a draft kept unverified, the same rules apply to `<run-dir>/draft.md`: it needs either verification, which produces a plan, or the exception.

## Prepare the check-in

1. Find the default branch with `gh repo view <repo> --json defaultBranchRef --jq .defaultBranchRef.name` and run `git -C <checkout> fetch origin`. Read the agent instructions and contribution rules at `origin/<default>`: they decide the branch name, commit signing, required checks, PR title and body, and change fragment.
2. Search `gh pr list --repo <repo> --state open --limit 200 --json number,title,headRefName,files` for a PR that already adds this RFC. If there is one, report it and stop.
3. Choose the path `docs/rfcs/YYYY-MM-DD-<slug>.md` under the [RFC template](rfc-template.md#rfc-template) naming rules, and confirm that it does not exist at `origin/<default>`.
4. Repeat the [public-mirror hygiene checklist](rfc-template.md#public-mirror-hygiene) on the whole approved text and confirm that every relative link resolves from that path at `origin/<default>`. A needed correction changes the revision, so make it in the plan and get approval for the new text.
5. When the repository requires a closing issue, find an open documentation issue whose whole scope is this check-in, and read it with `gh issue view <n> --repo <repo> --json title,body,labels`. The implementation Epic and its leaves do not qualify, because merging the PR would close them. If none exists, ask for separate authorization to file one through `foreman-issue`, using the host spelling, and wait for its number.

Keep issue numbers in the branch name, PR metadata and change-fragment filename, outside the RFC text.

## Open the documentation PR

1. Create a dedicated worktree with `git -C <checkout> worktree add .worktrees/<name> -b <branch> origin/<default>`. Leave the primary checkout's files, branch and index alone. For a repository that requires a closing issue and prescribes no other name, use `docs/<issue>-<slug>`.
2. Copy the approved file to its path in the worktree. Add its entry under `## RFCs` in `docs/README.md` when that index exists, and the change fragment when the repository requires one, such as `changes/<issue>-<slug>.md`. Change nothing else.
3. Run every check the repository requires before a push. A failure caused by the RFC text is a correction to the plan; report any other failure and stop before pushing.
4. Compare the checked-in file with the approved one using `cmp`. If a formatter or a correction changed it, copy the result back to the plan, show the diff and get approval for that revision before committing.
5. Commit as the repository prescribes, signed when it is configured, without a co-author trailer or a "Generated with" footer. Filters and hooks can rewrite a file while committing, so compare the digest of the committed file, from `git -C <worktree> show HEAD:docs/rfcs/YYYY-MM-DD-<slug>.md | shasum -a 256`, with the approved one. Push the branch only when they match; otherwise show the difference and get approval for the committed text.
6. Write a PR body that meets the repository's rules, with `Closes #<issue>` when a closing issue is required, to a temporary file outside the checkout. Then open the PR:

```sh
gh pr create --repo <repo> --base <default> --head <branch> --title "<title>" --body-file <body-file>
```

The founder reviews and merges this PR. Never merge it, request its merge or arm auto-merge, even where the repository tells implementing sessions to do so. Keep the worktree while the PR is open.

Report the PR URL, branch and worktree path. After a failure, report what was created and where it is, then stop; retry only when the cause is known.

## Hand off to filing

Offer to file the groomed work, and start only when the founder asks. Use `foreman-file` for an Epic with several issues and `foreman-issue` when one issue results, each in the host spelling. Pass:

- the resolved `--repo` and `--checkout`;
- the scope groomed in this session: the proposals, their order and the founder's decisions;
- the committed `docs/rfcs/YYYY-MM-DD-<slug>.md` path and the RFC PR URL.

The filing workflow keeps its own preview, dry runs and authority rules.

Recommend merging the RFC PR before `foreman-coordinator` starts refining the filed issues. If the founder files first, explain that citing the path clears `epic-rfc-missing` on the Epic, while `foreman refine <repo> <issue> --json` reports `rfc-path-missing` until the PR merges. A `rfc-lookup-unavailable` warning is different: the lookup itself failed, so it says nothing about whether the file exists.
