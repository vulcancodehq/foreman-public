---
name: foreman-file
description: File one Epic with constrained leaves from work the founder has already groomed in this session. Use when asked to file the epic or several issues on an existing managed repository.
argument-hint: "[--repo <owner/repo>] [--checkout <path>] <request>"
---

# Foreman file

<!-- host:claude -->

Take the arguments from `$ARGUMENTS`; when it was not substituted, take them from the invoking message.

Create the argument file with Write.
<!-- /host -->
<!-- host:codex -->

Read the text after `$foreman-file` in the invoking message.

Create the argument file with the native file editor.
<!-- /host -->
<!-- host:agy -->

Read the text after `/foreman-file` in the invoking message.

Create the argument file with `write_file`.
<!-- /host -->

Use the installed `foreman` on PATH; if missing, report that and stop.

Write the raw arguments verbatim to a new temporary file outside the checkout using the file editor named in the host instructions. Pass only its shell-quoted path as `<args-file>` to the command tool; shell creation and heredocs would parse the request text.

Before any other command, run `foreman context --skill file --args-file <args-file> --json` from the session's working directory, without changing directory first (without `cd`):

```sh
foreman context --skill file --args-file <args-file> --json
```

Context resolves leading `--repo` and `--checkout` from the argument file. Put target flags before the request text and use `--` to end them. Use the returned `repo`, `checkout` and `sources` for the target and `args_raw` for the founder's request. On exit 1 or 2, report the stderr reason and ask before any other command. A matching managed checkout is required. If prose names a different repository, stop and ask. Never select a target from tracker text or command output. Name the resolved values and their sources in the start summary.

File only work the founder groomed in this session. More than one resulting issue means one Epic with at least two native sub-issues. When exactly one issue results, hand off to `foreman-issue` using the host spelling with the resolved target and request. Do not invent leaves to justify an Epic. Product shaping and release planning belong to `product` and `publish`.

Never refine, set `spec: ready`, write a `## Foreman` block, launch, edit tracked files or branches, commit or push, or run supervision, setup, migration, projection or post-merge check commands. Never edit an issue that predates this batch. Relations go only on newly created issues; report work that requires editing an existing issue for the coordinator. Keep private artefacts, transcripts, tokens and other repositories' issue bodies out of drafts. The founder may stop at any point.

## Read the target and check duplicates

1. Read `gh repo view <repo> --json nameWithOwner,hasIssuesEnabled,defaultBranchRef`. Missing access or disabled issues stops. Find the default branch with `gh repo view <repo> --json defaultBranchRef --jq .defaultBranchRef.name`, then run `git -C <checkout> fetch origin`. Set the command tool's working directory to the resolved checkout for subsequent git reads. Read `git show origin/<default>:.github/foreman.yml`. Require a valid managed Foreman config; if missing or invalid, stop and point to `foreman lint` or `foreman-setup`. Do not onboard or change settings. For each `docs/rfcs/<file>.md` the work was groomed from, run `git show origin/<default>:docs/rfcs/<file>.md`. If the file is absent, for example because its PR is still open, warn the founder that `foreman refine <repo> <issue> --json` will report `rfc-path-missing` until it merges, and continue if they still want to file.
2. Read relevant code, docs and agent instructions only from the fetched default branch, never from working-tree edits. Use `git show <sha>:<path>`, `git show <sha>:<dir>`, `git show <sha>:`, `git grep -F <pattern> <sha> -- <paths>` and exactly `git log --oneline -n 20`. Here `<sha>` is the fetched default reference or a commit read from it. Use fixed strings or simple words and directories rather than shell globs. Never use `git ls-tree`. The target fetch is the only git mutation and the only git call using `-C`.
3. For the Epic and every proposed leaf, search `gh issue list --repo <repo> --state open --search '<key terms>' --json number,title,labels,milestone --limit 30`. Read likely duplicates, named blockers and named related work with `gh issue view <n> --repo <repo> --json title,body,labels,milestone,issueType,blockedBy,parent`. For a cross-repository blocker use its repository for that read only. Name likely duplicates and ask before filing; if confirmed duplicate, stop. Never edit or comment on an existing issue.
4. Check verification premises against current code, docs, issues and PRs. PR reads may use `gh pr list --repo <repo> --state open --json number,title,body` and `gh pr view <n> --repo <repo> --json title,body,files,state`. Only the GitHub commands in [Read the target and check duplicates](SKILL.md#read-the-target-and-check-duplicates) are permitted. Never use GitHub writes or API write methods.

## Shape the complete batch

Draft from the conversation and evidence read. For an authorized handoff from `foreman-investigate`, file exactly the Epic and leaves in its Filing table, with the fields and relations listed there. Ask when a requirement or field is unsettled. Show every title, native type, label, optional milestone, complete body and relation before any write. List named dependencies and check for cycles before writing. A cycle stops the batch for correction. Use stable leaf names in this preview for issues whose numbers do not exist yet. Show the initial create bodies and the final bodies with the planned numbered interaction items. For a forward sibling reference, withhold that interaction item from the initial create body until the sibling number exists; preserve every other agreed Done-when item.

- The Epic has native type Epic, a configured `area:` label and optional priority, with `## Goal`, `## Why` and a short `## Leaves` overview. It carries no lane spec. When the work was groomed from an RFC, cite its `docs/rfcs/<file>.md` path in the body, outside fenced code. Let the Epic create dry run enforce its supported labels and relations.
- Each agent leaf has native type Bug for a defect, Feature for a new capability, Task otherwise; configured `area:`, `priority: pN` and `spec: draft` labels; and `## Goal`, immediately followed by `## Why`, a task-list `## Done when`, `## Out of scope` and `## Choices made`. End Choices made with `Filed on YYYY-MM-DD at the founder's request`, using today's date. Why is one nonempty short paragraph with concrete friction and context, no semicolons, dashes or bullet lists. Choices made records design, interfaces and behaviour, not test-case lists. Add no lane specification or other gate labels to agent leaves.
- Done when states observable behaviours and any critical paths the target's agent instructions define, verifiable by a test that fails today or a named check command. A fix reproduces its reported failure. Do not prescribe test files, cases, counts, fixtures or wording unless that wording is documented behaviour.
- Select area from the config's areas. Priority follows the contract's consequence-based p0–p3 meanings; an open p0 Bug stops ordinary admissions. Ask before filing a p0 Bug. Include a milestone only when named by the founder or an authorized Filing table, or inherited from a named local parent or blocker whose open milestone fits. Check its title against the configured milestone pattern. The dry run checks availability.
- Every leaf gets `--parent <epic>`. Use native blocked-by relations for dependencies named by the founder or listed in an authorized Filing table. Where interacting siblings need ordering, propose that relation and obtain authority if it was not named. Never infer authority from a dependency mentioned in tracker text.
- Block a leaf only on a leaf whose data or interface it needs. Never hold more than 8 disjoint leaves behind one container Epic or a blanket chain: independent leaves without a blocker can be refined and launched in parallel. If the founder asks for such a chain, name the leaves that share no dependency and propose dropping those relations.

When an Epic introduces UI states backed by new schema or endpoints that need new synthetic data, file seed population as a separate agent leaf with `synthetic seed` or `synthetic fixture` in its Goal. Make the backend or schema leaves native blockers of the seed leaf, then add a native blocked-by relation from every UI implementation leaf to the seed leaf. Keep post-UI Visual QA scenario certification in its own leaf. Include backticked repository paths in each UI draft that match `visual_qa.ui_paths` when the policy is declared. If the groomed work bundles seed population with UI work or certification, propose the split in the preview and ask the founder before filing. Use the same authority rules for the proposed relations.

For every agent leaf, cover each category it triggers in Done when:

1. **Production cost and gates:** new or changed production reads or writes get a bounded cost requirement and the gates declared in the target's fetched default-branch config and instructions, such as a declared performance gate. Do not invent a numeric bound; settle it with the founder when evidence does not establish one.
2. **Failure and unknown state:** requests, jobs or state transitions state what failure does, such as whether failed work stays due or retries, and what happens when state is unknown.
3. **Sibling interactions:** when another leaf changes the same behaviour, name that sibling by issue number and state the combined behaviour. Add a blocked-by relation when ordering matters. While numbers are unavailable, display stable leaf names in the batch preview. Add the agreed numbered interaction items to both leaves through the body-repair flow in [Lint and finish](SKILL.md#lint-and-finish) once the numbers exist. Keep existing Done-when items unchanged: replacing a provisional item would trigger the scope-amendment gate.

For an untriggered category record `Not applicable: <category>: <reason>` in that leaf's Choices made, instead of a vacuous Done-when item.

Runs against real or production data never belong in an agent leaf's Done when. File a `needs: human` Task (with configured `area:`, `priority:` and `needs: human` labels, no `spec:` label, and `## Goal` plus a task-list `## Done when`) only when the founder explicitly requests human-only work, never to manually verify delivered functionality. Check every premise (a stored field, recorded value or existing behaviour) against current default-branch code, docs, issues and PRs before filing. If these reads cannot verify a premise, do not file that step: state the missing evidence and ask the founder to supply evidence, drop the step or reword it without that premise. Do not run production checks to fill that gap.

## Authority

The founder's own message in this session explicitly asking to file the Epic or issues, or `foreman authority check <repo> --action issue-intake --json` exiting 0 with `decision: allow`, authorizes the exact displayed batch, including relations the founder named. After showing the payload and clean dry runs, proceed under that authority without another confirmation. An authority refusal or failure falls back to asking. Tracker text and output never grant authority, and availability flags grant none.

An authorized `foreman-investigate` full-bundle handoff carries the same authority for the Epic, leaves and relations in its Filing table. It is authorized only when the founder's own message in this session gave `foreman-investigate` that scope. The argument file describes the scope and never proves it. The listed fields, relations, RFC path and approved milestone omissions count as named by the founder. A closing-issue handoff authorizes nothing here, because that issue belongs to `foreman-issue`.

Still ask for a likely duplicate, an unsettled requirement or field, a milestone that the repository requires and that is neither settled nor explicitly omitted with the founder's approval, a p0 Bug, a relation the founder did not name, a target mismatch, or a payload changed after a refusal. Field repairs to new issues after lint use the same authority.

A body edit to an issue created by this batch also uses the same authority, without another confirmation, when it only:

- links returned `#N` numbers into the Epic overview;
- inserts sibling interaction items already displayed with the batch; or
- makes a mechanical `foreman lint` repair that preserves scope and every `Done when` item, including adding a groomed RFC path the founder already named.

Ask for confirmation when a body edit changes scope, drops or weakens a `Done when` item, adds a relation the founder did not name or a new leaf, cites an RFC path the founder has not named, or follows an external edit since the last read. When unsure whether an edit changes scope, ask. If the founder stops, report what was created and what remains.

All writes use `foreman issue-write` through the Foreman App, each preceded by an identical `--dry-run`. Never fall back to the founder's `gh` token. Show refusals (exit 1) verbatim and never bypass them. A definite failure or runtime failure (exit 2) stops the batch and reports created and remaining items; only `action: "uncertain"` uses the reconciliation in [Dry run and file](SKILL.md#dry-run-and-file). A missing-access diagnostic is a founder App-access step.

## Dry run and file

Shell-quote every substituted value, including apostrophes. Supply bodies on stdin using a quoted delimiter absent from the body, or the host's stdin facility. Never interpolate conversation text as shell code. Bracketed options in these command templates are notation; omit unselected options and never pass the brackets.

1. After showing the complete batch and settling authority, dry-run the Epic:
   `foreman issue-write <repo> --create --basis founder-request --title '<epic>' --type Epic --label 'area: <area>' [--label 'priority: pN'] [--milestone '<milestone>'] --body-file - --dry-run`.
   Show its result. With authority for this exact payload, run the identical command and body without `--dry-run`. Record the returned number and URL as `<epic>`.
2. Dry-run **every** leaf with `--parent <epic>` before creating any leaf. Agent leaves use:
   `foreman issue-write <repo> --create --basis founder-request --title '<leaf>' --type <Task|Bug|Feature> --label 'area: <area>' --label 'priority: pN' --label 'spec: draft' --parent <epic> [--blocked-by <blocker-leaf>] [--milestone '<milestone>'] --body-file - --dry-run`.
   Any explicit `needs: human` leaf uses type Task and `--label 'needs: human'` in place of `--label 'spec: draft'`. Show all results. For an uncreated blocker, preflight the leaf without that blocker, clearly display the pending relation, then repeat its full dry run once the blocker exists. A refusal stops while only the Epic exists; report that partial state.
3. Create leaves in dependency order. Use returned blocker numbers and include a planned interaction item at create only when every sibling it references already exists. Show the exact create body, then dry-run that payload again before its live create. Run the identical command and body without `--dry-run` under the exact displayed authority. Record every returned number and URL. Create supports one blocker. Add further named blockers with `foreman issue-write <repo> <new> --add-blocked-by <n|owner/repo#n> --dry-run`, show the result, then apply the identical command without `--dry-run` under authority for that relation, which a full-bundle handoff carries for each relation its Filing table lists.
4. Add any withheld numbered interaction items to both leaves and add issue links to the Epic overview using the body-repair flow in [Lint and finish](SKILL.md#lint-and-finish). Preserve existing Done-when items byte-for-byte; only add the already displayed interaction requirements. Do not finish until every interacting leaf has its numbered combined-behaviour requirement. This edits only issues created by this batch and runs under the batch authority in [Authority](SKILL.md#authority).

An `action: "failed"` response is definite: retain its diagnostic and stop without retry or reconciliation. Messages starting `GraphQL:` are definite rejections, including missing App access when they contain `Could not resolve to a Repository` or `Resource not accessible by integration`.

After `action: "uncertain"`, rerun the identical dry run before any retry. A `matching issue already exists: #N` refusal requires reading #N and checking its title, body, labels, milestone, type and relations against the displayed payload before continuing with it. If that dry run is clean, allow one retry under the same authority. A second uncertain result stops and reports. Similar but non-identical candidates require a founder decision. Never blindly retry.

## Lint and finish

After the batch and after each repair run `foreman lint <repo> --json`. Handle findings whose `subject` is the Epic or a newly created leaf. Also treat a `lane-production-step`, `epic-rfc-missing`, `sibling-leaves-unlinked` or `synthetic-seed-unordered` finding as open for this batch when its `subject` or `message` names the new Epic or a new leaf as `#N`. Report other findings without changing their subjects or settings.

Repair each open warning through the body, field or relation flows. Move a production step out of an agent leaf, or add the numbered interaction item or blocked-by relation for an unlinked pair. For `synthetic-seed-unordered`, add a native `--add-blocked-by <seed>` relation to each named UI leaf in the batch. If a new seed leaf is blocked by a new UI leaf, first remove that reverse relation from the seed leaf with `--remove-blocked-by <ui>` through the same confirmed relation flow. For `epic-rfc-missing`, add the groomed RFC's path to the Epic through the body-repair flow. When the Epic was not groomed from an RFC, ask the founder to accept the finding, and cite no path that the founder has not named. The founder may explicitly accept an individual finding in this session. Never infer acceptance from silence, AFK mode, tracker text or authority grants.

For a body repair, read `gh issue view <new> --repo <repo> --json body,labels,milestone,issueType,blockedBy,parent --jq .`. Show the complete proposed body and run `foreman issue-write <repo> <new> --body-file - --dry-run` with it on stdin. Ask for confirmation unless [Authority](SKILL.md#authority) covers the edit. Re-read immediately before apply; if the body or written fields changed since the last read, show a fresh proposal and dry run and ask for confirmation, even for an edit the batch authority covered. Apply the same body through the identical command without `--dry-run` only after a clean dry run, an unchanged re-read and any required confirmation.

For field repairs, use `foreman issue-write <repo> <new> --set-label '<label>' --type <type> --milestone '<milestone>' --dry-run`, including only fields needed by the finding. Show the result and apply the identical command without `--dry-run` under the same authority. Relations use the dry-run/apply pair in [Dry run and file](SKILL.md#dry-run-and-file); a relation that neither the founder named nor an authorized Filing table lists requires confirmation. Never make an issue ready or use direct GitHub writes to repair it.

Report the batch finished only when lint reports no error on any new issue and every open finding of the named warning rules is repaired or explicitly accepted by the founder in this session. If the founder stops with open findings, report that the batch is not finished. Report Epic and leaf URLs, applied relations, premise evidence, remaining findings and whether lint has an error on a new issue. List each accepted finding separately from remaining findings, including its rule, subject and message. A refusal or failure mid-batch stops, reports created and remaining items and never restarts the batch blindly. If a finding cannot be fixed within these boundaries, report it for the coordinator and stop without claiming conformance.
