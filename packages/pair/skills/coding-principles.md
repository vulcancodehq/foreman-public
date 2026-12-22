# Coding principles

- Name tests for observable behaviour, not implementation steps or issue/finding numbers.
- Express intent through names, structure, types, assertions and assertion/log messages before adding explanatory comments.
- Keep review history, finding IDs, rounds, “fixed per review” and “was X, now Y” narratives in issue/PR responses, never in source comments or test names.
- Retain licence/SPDX headers, public API contracts, tooling directives and suppressions, external/platform/protocol constraints (including explanatory issue links), and non-obvious rationale the code cannot express.
- Before review and before every push, inspect comments added or changed by the task diff. Never clean comments outside that diff.
- Keep uncertain comments unless evidence from the code they restate, or proof they are false, establishes redundancy. Investigate ambiguity rather than deleting on suspicion.

The narrow deterministic check runs with `pair comment-check --base origin/<PR base branch>`. It inspects added comment lines in the merge-base diff to HEAD. It flags numbered finding IDs and explicit reviewer attribution: per/after/addressing (the) Pair/PR/code review(er), as requested/suggested by (the) review(er), review feedback, and addressed review. Bare round numbers and issue numbers are allowed. Semantic comment value remains a judgment call.

Exceptions: prose files (.md, .mdx, .markdown, .rst, .txt, .adoc); lines whose first non-blank token is not //, # (excluding #! shebangs), /*, *, <!--, -- or ; ; tooling directives (eslint-disable, oxlint-disable, @ts-expect-error, @ts-ignore, prettier-ignore, biome-ignore, noqa, type: ignore, istanbul ignore, c8 ignore, nolint, rubocop:disable); and licence headers containing SPDX-License-Identifier or Copyright. String literals are outside this check. A protocol rationale such as “GitHub returns 202 while statistics are computed; poll until 200” and a justified concurrency suppression must survive.

## Scope of fixes

- A failure is in scope when this change causes it, in any file; when the agreed acceptance requires the work; or when the issue's established root cause produces it. Fix it in the same change and run the checks again.
- Decide scope from evidence, including reproducing the failure at the base. Editing the same file does not bring a pre-existing defect into scope. A caused regression in a different file is still in scope.
- Record the causal rationale and verification (the check, commands, base and head results) in the PR body or review responses, never in source comments.
- A blocking failure outside scope that also fails at the base, or passes on a rerun at the same head, is not caused by this change. The lane runs the unchanged failing test or check at most three runs at each of the base and head: the head's original failing run plus at most two reruns, and at most three base runs. It records base and head runs in the PR body and files or links one Bug for the failing test under the repository's follow-up rule. It continues when the required check passes, and hands back with the evidence and the Bug only when it still fails after those reruns. Do not fix it in this change or widen scope. Never file or link an issue that blocks your own issue or PR. Non-blocking findings follow the repository's follow-up rule.
- Never weaken, skip, delete or disable a required check or test to unblock a change. Never add retries, reruns or flake tolerance to a required check or test; rerunning the unchanged check as evidence is not that.
