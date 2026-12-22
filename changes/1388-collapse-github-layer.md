# refactor(github): collapse the GitHub layer into typed generic calls

## What changed

`src/github.ts` now has one implementation each for aliased batch queries, GraphQL and REST pagination, same-repository filtering, missing-alias errors and Foreman App requests. Every `gh api` write is built by one REST or one GraphQL argument builder with the same argv as before, and GraphQL mutations are confirmed by one helper.

Read reuse is an argument: `fetchSnapshot`, `fetchBaseComparison`, `fetchFileText`, `fileBytes` and `fetchWorkflowFiles` take `{ reuse: "coordinator" }`, and `status`, `state`, `lint`, `plan`, `lanes`, `reconcile`, `handover` and `refine` pass it. Every other read is fresh, so the fresh-read wrappers, the CLI's command list and the ambient `readReuse` context field are gone. The read identity is `{ kind: "operator" } | { kind: "app", repo }`.

Resume, verify and watch decide which PRs belong to a lane through one rule. A dead lane's branch-named PR in `watch` now has to pass the named-PR check, as it already did in `resume` and `verify`: a PR on the issue's branch that closes a different issue no longer counts.

`fetchSnapshot` shares the base comparison with `fetchBaseComparison`. `implementerRole` and `designerRole` share one resolver, and the designer accepts exactly the models Pair's configuration schema lists for `designer_model`.

## Why

The layer repeated the same paging, batching, filtering and confirmation code in each function, and commands had to wrap themselves to opt out of a read policy that readers consulted through ambient context.

## Decisions

- The lane-PR rule is one function over the PRs each reader already fetched, plus one shared read of the recent branch window. A per-lane fetch would add requests to every watch poll, which keeps its lanes in the poll query.
- All three readers now fall back to the branch window when the issue has no closing PR in the repository, and list the result-named PR last.
- The removed wrappers also made a budget deferral fail the wrapped function even when its code had recovered from the deferred read, so a deferred command prints one error and no partial result. The ten wrappers around a whole command are removed, because the CLI applies the same rule when the command returns. The eighteen around a library function or a write remain as `deferralBoundary`.
- `.github/foreman.yml` raw-text reads share the file reader. The snapshot, the automated-policy bootstrap and resume keep their transports, which carry the immutable store, ETag revalidation and a combined query.
- `specLabelArgs` stays a `gh issue edit` command: it adds and removes a label in one call, which the REST builder cannot express with the same argv.
- A `gpt-` designer model outside Pair's list reports `designer_model <value> is not a supported Codex model ID (…)`.
