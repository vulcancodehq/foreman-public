---
name: foreman-setup
description: Interactive onboarding of an existing GitHub tracker and checkout with the founder.
argument-hint: <owner/repo> <checkout>
---

# Foreman setup

<!-- host:claude -->

Take the arguments from `$ARGUMENTS`; when it was not substituted, take them from the invoking message.

Create the argument file with Write.
<!-- /host -->
<!-- host:codex -->

Read the text after `$foreman-setup` in the invoking message.

Create the argument file with the native file editor.
<!-- /host -->
<!-- host:agy -->

Read the text after `/foreman-setup` in the invoking message.

Create the argument file with `write_file`.
<!-- /host -->

Use the installed `foreman` on PATH; if missing, report that and stop.

Write the raw arguments verbatim to a new temporary file outside the checkout using the file editor named in the host instructions. Pass only its shell-quoted path as `<args-file>` to the command tool; shell creation and heredocs would parse the request text.

Before any other command, run `foreman context --skill setup --args-file <args-file> --json` from the session's working directory, without changing directory first (without `cd`):

```sh
foreman context --skill setup --args-file <args-file> --json
```

Context accepts `<owner/repo> [<checkout>]` or leading `--repo` and `--checkout` flags in the argument file. Use one form per invocation and quote checkout paths containing spaces. Use the returned `repo`, `checkout` and `sources`. On exit 1 or 2, report the stderr reason and stop. Setup requires a matching checkout. Name the repository and checkout in the start summary.

This skill supplies judgment and conversation. Let the CLI decide checks, initialization steps, and writes. Do not create issues from prose, edit generated configuration files, or change the coordinator skill. Use `gh` for reads only. Do not run `git` commands in the target checkout or direct `gh` writes. Keep private tracker contents and temporary files out of git. Every write gets a dry run, founder confirmation, and then apply. On a refusal, show the CLI's reason and remediation; never bypass it. The founder may stop at any point.

## Start with doctor

1. Run `foreman doctor --json` after resolving context. Exit 1 contains failing checks to resolve; read its JSON `checks` (`status`, `detail`, `remediation`). An exit 2 stops this pass and is reported to the founder.
2. Address failing host, daemon, sidecar, or sandbox checks one at a time in doctor's order. Quote each check's `remediation` text verbatim. Wait for the founder to confirm the step is done, then re-run `foreman doctor --json` before taking the next check. Do not perform a human step on the founder's behalf.
3. Inspect the target repository's CI workflows and config with `foreman ci-profile --cwd <checkout> --json` and `foreman config --cwd <checkout> --explain --json`, then proceed to [Initialize labels and register the repository](SKILL.md#initialize-labels-and-register-the-repository).

## Initialize labels and register the repository

Read `gh label list --repo <repo> --json name,description --limit 1000` and `foreman lint <repo> --json`. Propose area names from existing work when none are configured, obtain founder approval, and pass each approved name as `--area <name>`. Do not infer an unreported lint rule.

Show the complete init dry run before asking for approval: `foreman init <repo> --cwd <checkout> --area <name> --dry-run --json` (omitting `--area` if areas already exist). After the founder confirms, run the matching live command: `foreman init <repo> --cwd <checkout> --area <name> --json`. This creates required contract labels idempotently and registers the repository with `foremand`. If init exits 1 or 2, show its result and reasons verbatim, then stop this pass; do not retry in a loop.

## Bring existing issues into conformance

After initialization and `.github/foreman.yml` configuration on the default branch, run `foreman lint <repo> --json`. Group findings by issue. Include each issue with an error and each `prose-dependency-drift` warning; add no independent checks. For each, read `gh issue view <n> --repo <repo> --json body,labels,milestone,issueType,blockedBy,parent,subIssues --jq .`. Build one reviewable table with issue, class (agent, human, or held), proposed `spec:`, priority, missing sections and their proposed text, and native blocked-by and parent/sub-issue relations replacing dependency prose. Draft missing sections only from the existing body; do not invent new behavior. Ask the founder to approve, edit, or reject each row. A held row's `foreman: hold` is a founder step because people set that label.

For every approved row, apply the approved `spec: draft`, `priority:`, and `area:` labels, issue type, and any correction of a closed milestone through `foreman issue-write`. An issue without a milestone conforms; do not propose one. Pass `--set-label <label>` for each approved label, `--type <type>`, and `--milestone <title>` only to fix a `milestone-closed` finding, on the same call as that row's approved body, gate, and relation flags. Human rows may receive `needs: human` through issue-write. Keep `foreman: hold` as a founder step; never set `needs: approval`. Apply only approved rows:

1. Immediately before writing, re-read `gh issue view <n> --repo <repo> --json body,labels,issueType,milestone --jq .`. If the body or any field being written changed since the table, show the row again for approval instead of writing.
2. For a body edit, run `foreman issue-write <repo> <n> --body-file - --dry-run <<'FOREMAN_BODY'` with the approved complete body and closing delimiter, then run `foreman issue-write <repo> <n> --body-file - <<'FOREMAN_BODY'` with the same body only after the founder confirms the dry run. Add approved label, type, milestone, relation, and gate flags to both commands. For example, `foreman issue-write <repo> <n> --set-label 'spec: draft' --set-label 'priority: p1' --set-label 'area: app' --type Epic --milestone M1 --dry-run` shows the requested field edits when those exact values were approved; repeat the same flags on apply. For a row without a body edit, use the same dry-run/apply sequence without `--body-file -`.
3. Use only `--add-blocked-by <n|owner/repo#n>`, `--parent <n>`, or `--add-sub-issue <n>` for approved relations, and `--add-label 'needs: human'` for an approved human row. Each relation option accepts one value per invocation; if a row needs several relations, use separate dry-run, confirmation, and apply calls. Existing dependency prose may stay unless the approved body rewrite removes it; contract §3 treats it as commentary. A policy refusal (exit 1) is reported and this row is skipped. Continue with the next approved row.

## Finish

Run `foreman doctor --json` and `foreman lint <repo> --json` after the reviewed rows. Finish only when doctor exits 0 and lint reports no errors, or when the founder stops. Otherwise show the remaining CLI findings and take the next step through the same gates. Never claim completion from a clean checkout alone.
