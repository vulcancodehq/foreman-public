# 0001 — Foreman: the tracker contract and the orchestrator architecture

Status: **draft for discussion** · 2026-09-27

Sources:

- the pilot coordinator handoff;
- an interview with the live pilot coordinator session;
- a survey of the pilot repository's labels, milestones, Projects v2, issue types, sub-issues, dependencies, bodies and rulesets;
- `agent-plugins` (pair 0.15.0), the pilot lane launcher and lessons from the pilot;
- a study of `kunchenguid/firstmate`.

---

## 1. What foreman is, and is not

Foreman turns a GitHub repository whose work is already broken down into a continuous flow of merged PRs. Today a human-directed coordinator session does that job. Foreman's loop:

1. Read the tracker.
2. Compute what can run now, and what can run _together_ without colliding.
3. Launch one implementer lane per issue (`pair:implement`).
4. Supervise the lanes.
5. Verify the merges.
6. Recompute.
7. Escalate only the things that are genuinely a human's call.

Foreman does **not** turn an idea into issues. The **breakdown tool** (a future piece) does. The two meet at a **contract**: a versioned specification of how the tracker must be shaped, plus a validator (`foreman lint`) that checks a repo against it. The validator is the real interface. The breakdown tool is done when its output lints clean, and foreman may assume anything the linter guarantees.

```
discovery → assess-business-idea → [breakdown] ──contract──▶ [foreman] → pair:implement lanes → merged main
                                                 (foreman lint)
```

## 2. What the evidence says

### 2.1 What in the pilot repository is already machine-readable (keep)

- **Open/closed state and `stateReason`:** consistent.
- **Native issue type** (Task / Bug / Feature / Epic): set on 18/18 open issues.
- **Native sub-issues:** used heavily, three levels deep (roadmap → epic → feature → sub-issue).
- **Native blocked-by:** more reliable than the `blocked` label.
- **`area:` labels:** set on 18/18 open issues.
- **Milestones:** ordered by version prefix. They are stages, not timeboxes, which suits agents.
- **Rulesets:** squash only, required `Pair review` + `check`, signed commits. These make pre-authorised auto-merge safe.

### 2.2 What foreman needs but exists only in prose (fix)

| Signal foreman needs                           | Where it lives today                                                         | Failure seen                                                                                       |
| ---------------------------------------------- | ---------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| Ready to launch                                | A `### Scope for implementation, <date>` heading appended by the coordinator | #298 has no scope; readiness can't be seen without reading the body                                |
| Needs a human decision                         | `decision needed` label, applied inconsistently                              | #258, #261 and #262 never had the label; #36 still lists #13 as parked after the label was removed |
| Human-only or live-data work                   | Title pattern ("Run N live checks") and checkbox owner text                  | Nothing machine-readable                                                                           |
| Not before a date, or deferred                 | Issue body and #36's coordinator log                                         | #191 ("after 2026-10-03"); #20 and #44 deferred                                                    |
| Priority for anything but bugs                 | #36's "Critical path" and epics' "Order" prose                               | p0–p3 applies to Bugs only                                                                         |
| In progress / in review                        | Nowhere: no assignees, and the board never moves past Todo                   | The board is decorative (29 closed items still show `Todo`)                                        |
| PR ↔ issue link                                | `Closes #N` in older PRs, `Refs #N` in recent ones                           | `Refs` does not link, so closure can't be traced                                                   |
| Files, symbols and migrations a change touches | "Files edited", "Migration" and "Do not touch X, #221 is changing it" prose  | #259 and #252 each passed CI alone and broke `main` together (a shared helper's signature)         |
| Dependencies                                   | Native relations **and** a `## Depends on` section, and they disagree        | #13, #97, #182, #47                                                                                |

### 2.3 Lessons that hold in general (encode as policy)

- **Readiness means a closed question.** Lanes oscillate under review when the issue lacks the choice itself ("decide which wording counts"), an **Out of scope** list, or a **Done-when that is a test failing on today's code**. PR #100 ran 37 rounds and was closed; PR #237 ran 14 rounds and was hand-merged.
- **Serialize on shared symbols, not just files.** A signature change is an edit that every caller depends on, including new callers in other lanes. Sharing a file is fine when lanes edit different sections.
- **Serialized resources need a mutex and an allocator.** Migrations: one migration PR open at a time, and the coordinator assigns the number.
- **Scope specifics go stale.** Migration numbers, line references and "#221 in flight" rot within hours. Scope just before launch, against current `main`.
- **Out-of-scope findings become follow-up issues, never commits.** For oscillating heuristics, the fix is ruled _subtractive_ from `main`'s behaviour.
- **Never disarm to rebase.** Rebase only on a real conflict, a new migration on `main`, or a named dependency.
- **Verify, don't trust self-reports.** Check `main` CI on every merge commit. Check that post-merge duties happened.
- **Every session shares one GitHub account,** so `mergedBy` and "disabled by user" identify no one. Actors must be traceable some other way.
- **The founder's calls:** outward actions (egress, accounts, spend, deploy, publish), boundary changes, product trade-offs, anything done in the founder's browser profile, and live-run windows.
- **Scoping with read-only agents works:** a read-only agent drafts the scope and the coordinator reviews and posts it.

### 2.4 What to take from firstmate, and what to leave

Take:

- **"Scripts own the mechanics, agents own the judgment."** Deterministic gates refuse rather than proceed.
- **Supervision that spends no model tokens.** A plain poll loop wakes the LLM only on classified events.
- **"A status line is a wake event, not state."** Current state is always _recomputed_ from live sources.
- **Merge bound to a verified head,** with preconditions re-read immediately before acting.
- **Relaunch in the same worktree with a progress note,** never a fresh spawn over unaccounted work.
- **A decision is just a held item.** A small verb vocabulary: `paused` means the worker is waiting; `blocked` means the supervisor must act.

Leave:

- **Chat-driven work intake.** Foreman is _issue-driven_. See §12 for the exception for single founder-requested issues.
- **A private markdown backlog.** GitHub is the backlog and source of truth for work, rather than files on disk. This is the one deliberate difference from firstmate's work intake.
- **No limits on concurrency, time or cost.**
- **Tmux-bound interactive workers.**
- **About 330k lines of Bash.**

## 3. Design principles

1. **GitHub is the only source of truth for _what_ work exists and how it relates.** Foreman's local ledger records only _what foreman is doing_: running lanes, thread ids, and attempts.
2. **Use native GitHub primitives before conventions.** Relations use native sub-issues and blocked-by, never prose or labels that duplicate them. A convention that duplicates a native field will drift; §2.2 shows it did.
3. **Humans and the breakdown tool declare only intent. Foreman derives state.** `blocked`, `ready`, `in progress` and `in review` are computed, never hand-maintained. Where foreman writes state back (board Status), it is a _projection_ for humans, and foreman never reads it back as input.
4. **Everything foreman needs to decide is in a validated, machine-readable place.** Prose is for the implementer and the humans.
5. **Things that go stale are computed just in time.** Touched files and symbols, reads, and migration numbers are computed against current `main` right before launch. They are not written at breakdown time; for a greenfield app, the files don't exist yet.
6. **Deterministic core, LLM at the edges.** The ready set, conflict checks, resource allocation, launching, watching and re-arming are code. Refining a scope, spotting semantic conflicts, rulings, stuck-lane diagnosis and escalation writing are LLM work.
7. **Every human gate is a GitHub-visible, machine-readable object** that the founder can act on from a phone: a label, a dated decision section, or a pause switch.

## 4. The contract (draft v1)

> **Superseded by [`contract/CONTRACT.md`](../../contract/CONTRACT.md).** Differences from this draft:
>
> - Label names use `family: value` (`priority: p1`, `spec: ready`, `foreman: hold`).
> - The control issue's pause switch is the `foreman: paused` label.
> - The lane spec is part of a single `## Foreman` YAML block that also carries the declared `not_before` and `deadline`.

### 4.1 Repo configuration: `.github/foreman.yml`

```yaml
contract: 1
implementer:
  harness: codex # codex | claude
  skill: pair:implement
lanes:
  max_parallel: 3 # the kanban WIP limit
  review_round_alert: 5
  disarmed_alert_minutes: 30
merge:
  method: squash
  auto: true # pre-authorised; only safe with the required checks below
  required_checks: [Pair review, check]
serial_resources: # at most one open PR may hold each resource at a time
  - name: migrations
    paths: ["migrations/*.sql"]
    allocate: sequential # foreman assigns 00NN = max(main, open PRs) + 1
  - name: lockfile
    paths: ["pnpm-lock.yaml"]
hotspots: # paths where any two lanes run serially (e.g. app.json, navigation root, native projects)
  - "ios/**"
  - "android/**"
budget:
  ci_minutes_stop: 5500
control_issue: 36 # pinned issue: pause switch; decision queue is derived from issues
```

### 4.2 The hierarchy

| Level         | GitHub primitive                                                | Dispatchable?  | Notes                                                                                                      |
| ------------- | --------------------------------------------------------------- | -------------- | ---------------------------------------------------------------------------------------------------------- |
| Release stage | **Milestone**, ordered by a prefix such as `M1`, `M2` or `v1.0` | –              | Optional; unmilestoned work sorts after milestoned work of the same priority. A stage gate, not a timebox. |
| Theme         | Issue of type **Epic** with native sub-issues                   | never          | Closes when all its sub-issues close, plus any acceptance items it names.                                  |
| Work item     | Issue of type **Feature / Task / Bug**, a leaf                  | yes            | Sized to one implementer session: one PR, and one review loop at most.                                     |
| Human item    | Any type + `needs: human`                                       | never launched | Foreman surfaces it in the human queue and treats it as a blocker for anything that depends on it.         |

Rules:

- An issue with open sub-issues is a container and is never dispatched, whatever its type.
- Dependencies are **native blocked-by only**. A prose "Depends on" section is optional commentary and is never read.
- `parent` is set only for a genuine part-of relation.

### 4.3 Labels (a closed vocabulary; `foreman lint` rejects unknown labels in these families)

| Family      | Values                          | Who sets it              | Meaning                                                                                                                                                                                  |
| ----------- | ------------------------------- | ------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `area:`     | per repo, declared in config    | breakdown tool           | Module. Advisory for conflict detection.                                                                                                                                                 |
| `priority:` | `p0` … `p3`                     | breakdown tool / triage  | For **all** types (the pilot repository uses it for bugs only). Bugs rank by consequence today.                                                                                          |
| `needs:`    | `decision`, `human`, `approval` | anyone                   | **Gates.** `decision`: a question must be answered first. `human`: the work itself is done by a person. `approval`: the lane may run, but merge or outward effects wait for the founder. |
| `spec:`     | `draft`, `ready`                | breakdown tool → foreman | `draft`: shaped but not lane-ready. `ready`: validated lane spec present (§4.5).                                                                                                         |
| `foreman:`  | `hold`                          | humans                   | Foreman ignores this issue until the label is removed.                                                                                                                                   |

`blocked`, `in progress` and `in review` are **not** labels. They are derived.

### 4.4 Issue body: required sections

```markdown
## Goal

One paragraph: the outcome, in user-visible terms.

## Done when

- [ ] Each item names an observable behaviour and any critical path the repository's instructions define, verifiable by a test that fails on today's code or a named check command, not a test prescription ([contract §6.1](../../contract/CONTRACT.md#61-required-sections)). For a fix, reproduce the reported failure on the old code.

## Out of scope

- Named boundaries. Findings outside scope become follow-up issues, never commits.

## Choices made

- Design, interfaces and behaviour the implementer would otherwise decide, not test-case lists ([contract §6.1](../../contract/CONTRACT.md#61-required-sections)). Empty only if there are none.

## Context (optional)
```

Decisions follow the pilot repository's format. Record decisions and corrections only in the issue **body**. Add `### Decision needed, YYYY-MM-DD`, then `### Decision, YYYY-MM-DD (founder|foreman)`, after which the `needs: decision` label comes off. Corrections use `### Resolved by #N`.

### 4.5 The lane spec block (added or refreshed at dispatch time)

A fenced block under `## Lane spec`, visible to humans and parsed by foreman:

````markdown
## Lane spec

```yaml
refreshed: 2026-09-27T10:12Z @ ac39c32 # main SHA it was computed against; stale after N commits touching `touches`
touches: # files edited, plus exported symbols whose signature/behaviour changes
  - src/estimator/build.ts
  - src/run/dates.ts#releaseDay
reads: [src/db/schema.ts, src/run/limiter.ts]
resources: [migrations] # foreman allocates the migration number at launch
not_before: 2026-10-03 # optional date gate
run_surface: "estimate_build step emits tiers on the digest" # or: none. Becomes the post-merge live-check text
```
````

The breakdown tool may leave this block out. It is the output of **just-in-time refinement** (§5.3).

### 4.6 PR conventions (the implementer's side of the contract)

- The branch is `<type>/<issue>-<slug>`, and the PR body contains `Closes #N`. This makes the PR ↔ issue link native.
- The lane writes a machine-readable result file, `$FOREMAN_RESULT` (JSON):
  `{outcome: merged|hand_back|ask_user|not_actionable|failed, pr, rounds, followups:[#], notes}`.
  Pair's `loop.next` and `land` exit codes already carry this information; today it ends as prose. This is a small change in agent-plugins.

### 4.7 Derived states (what foreman computes)

```
done         = closed
container    = has open sub-issues, or type = Epic
gated        = has needs:decision | needs:human | foreman:hold, or not_before > today
blocked      = any native blockedBy is open
in_review    = an open PR has closingIssuesReferences ∋ N
in_progress  = the ledger has a live lane for N, and no PR yet
ready        = open ∧ ¬container ∧ ¬gated ∧ ¬blocked ∧ ¬in_progress ∧ ¬in_review ∧ spec:ready ∧ lane spec fresh
refinable    = same as ready, but spec:draft or the lane spec is stale
```

**Ordering within `ready`:**

1. priority;
2. then the active milestone first and work without a milestone last;
3. then the **computed critical path**: the number of open issues transitively unblocked. This replaces the pilot repository's prose critical path;
4. then the deadline;
5. then the issue number.

**Batching (what runs together):** take items from the ordered `ready` list greedily, up to `max_parallel`. Admit an item only if:

- its `touches` share no symbol or hotspot with any running lane's `touches` or `reads`;
- its `reads` share none with any running lane's `touches`;
- its `resources` are free.

Otherwise it waits for the next slot.

## 5. The architecture

```
┌──────────── interactive coordinator session (skill: foreman-coordinator) ─────────────────────┐
│  founder starts and talks to it; judgment: refine, rule, diagnose, escalate, hand over        │
└──────▲──────────────────────────────┬─────────────────────────────────────────────────────────┘
       │ host monitor wakes on events  │ calls
┌──────┴──────────────────────────────▼─────────────────────────────────────────────────────────┐
│  foreman CLI (deterministic, TypeScript)                                                      │
│  lint · doctor · init · state · plan · launch · lanes · resume · watch                        │
│  verify · disarm · rearm · project-sync                                                       │
└──────┬───────────────────────┬───────────────────────────┬────────────────────────────────────┘
       │ gh / GraphQL          │ codex exec / claude -p     │ ledger (~/.local/state/foreman/<repo>/)
   GitHub (truth)       implementer lanes (pair)      lanes, threads, attempts, allocations
```

### 5.1 The CLI (deterministic core)

- **`foreman lint`:** checks the contract. It is the breakdown tool's acceptance test, and foreman runs it before every plan. The pilot repository will fail this check, and the output serves as its migration checklist.
- **`foreman state --json`:** every open issue with its derived state and the reason. It answers "why isn't #N running?" mechanically.
- **`foreman plan`:** the ordered ready set, the admissible batch, and the refinable queue.
- **`foreman launch <N>`:** generalises `lane.sh`:
  - worktree;
  - allocates resources, such as the migration number;
  - builds the prompt: skill + issue + lane spec + the repo's policy note;
  - runs `codex exec … < /dev/null`;
  - records the thread in the ledger.
- **`foreman watch`:** a poll loop that spends no tokens. It watches lane PIDs, PRs, checks, auto-merge state, review-round counts, `main` CI per merge commit, the control issue's pause switch, and gate labels being removed. It emits classified wake events that the interactive session's host background monitor consumes. The coordinator re-derives current state before acting.
- **`foreman rearm`:** re-arms auto-merge **only** when the lane is still live and did not report `hand_back` / `ask_user`. Pair deliberately disarms those PRs. The pilot repository's blanket watcher tries to re-arm them.
- **`foreman project-sync`:** projects the derived state onto the board (Backlog / Ready / In progress / In review / Done). The board becomes accurate, but it is never read back.

### 5.2 The coordinator (LLM, an interactive skill)

The founder starts `foreman-coordinator` in an interactive Claude Code or Codex session and can talk to it while it supervises lanes. The session calls the deterministic CLI for state, ordering, launching, watching, verification and re-arming; its prompt holds domain judgment:

- JIT refinement;
- semantic-conflict review of a proposed batch;
- rulings on looping PRs (subtractive scope, splitting off follow-ups);
- stuck-lane diagnosis (kill + `resume` with a correction, per firstmate's recovery ladder);
- writing escalations and durable decisions in the tracker.

It asks the founder directly when a ruling is needed and records the answer as a dated decision in the issue body. If the founder defers, it records a dated `Decision needed` section and applies `needs: decision`. GitHub remains the durable record; the conversation provides immediate feedback. When the founder asks for a handover, foreman generates the mechanical state and the session adds judgment, preferences and domain context.

### 5.3 Just-in-time refinement

For an item in the `refinable` state:

1. A read-only agent drafts `Choices made` gaps and the lane spec against current `main`.
2. The coordinator reviews it.
3. The coordinator posts it and flips `spec:draft` → `spec:ready`.

If refinement finds an open question it cannot decide within its delegation, the item gets `needs: decision` instead. This is the step the pilot coordinator already runs by hand, and it solves stale specifics by design.

### 5.4 Human surface

Everything is visible and actionable from GitHub, including from a phone:

- **The control issue (pinned).** Add a `foreman: paused` label to pause it (it also covers live-run windows). The coordinator derives the founder queues from issues carrying `needs: decision`, `needs: human` or `needs: approval`; it does not write a status log to the control issue.
- **Answering a decision:** the founder can answer in the interactive session; the coordinator records `### Decision, date (founder)` in the issue. For a deferred decision, the founder can write it in the issue and remove the label. `watch` emits a gate-cleared event; the host wakes the session, which re-plans from current state.
- **Optional:** a push notification for escalations only. Following firstmate: retries and progress are never news.

## 6. Structures considered for carrying state

| Option                             | How                                                                                                                                                                                                                   | Pros                                                              | Cons                                                                                                                                                                                                                                      |
| ---------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **A. Labels only**                 | `status: ready/in-progress/…` labels                                                                                                                                                                                  | Simple; `gh` filters; visible                                     | Hand-maintained state drifts (the pilot repository's `blocked` and `decision needed` labels). Labels cannot carry structured specs.                                                                                                       |
| **B. Projects v2 fields as truth** | Status plus custom fields (Priority, Gate, Migration, Touches…)                                                                                                                                                       | Typed, one place, good views                                      | Needs the `project` scope and GraphQL for every read; fields are invisible to the implementer reading the issue; the board is already decorative, and making it authoritative couples truth to a UI; text fields for `touches` are clumsy |
| **C. Body front-matter only**      | A YAML block holds everything, relations included                                                                                                                                                                     | Rich, versioned with the issue, readable by agents                | Duplicates native relations (drift); malformed YAML; nothing to filter on                                                                                                                                                                 |
| **D. Hybrid (recommended)**        | Native primitives for relations and type; a small closed label vocabulary for _declared_ gates and priority; a YAML lane spec for launch-time data; everything else **derived**; the board as a write-only projection | Each fact has exactly one home; only intent is hand-set; lintable | Needs the linter and a body parser (small)                                                                                                                                                                                                |

**On methodology:** kanban's explicit policies fit agents best. That means pull-based flow, a WIP limit (`max_parallel`), and explicit policies (this contract). Sprints and timeboxes mean nothing to agents. For the breakdown tool, **story mapping** (backbone → walking skeleton → release slices) maps cleanly onto _ordered milestones of vertical slices_. **Shape Up**'s "shaped pitch with appetite and no-gos" maps onto an Epic with `Out of scope` and `Choices made`. Both produce exactly what §4 asks for. That choice belongs to the breakdown tool; foreman only needs ordered milestones and leaves sized to one lane.

## 7. Specific to mobile apps (for the breakdown tool to honour)

- **A large share of the work is `needs: human`:** developer accounts, signing certificates, App Store Connect or Play Console setup, store listings, TestFlight submission, and review responses. These must be first-class items so foreman can block on them and surface them early. Don't discover them late.
- **Hotspots:** `app.json` / `app.config.*`, the navigation root, `ios/` and `android/`, the lockfile and design tokens. Declare them in `hotspots` so lanes touching them run serially.
- **Done-when needs a runnable check:** unit or component tests, plus a simulator E2E step (AXe / Maestro) where the UI is the deliverable.
- **Walking skeleton first:** M0 is a buildable, signed shell with CI. Everything in parallel after that depends on it.

## 8. Build plan (incremental, validated against the real coordinator)

1. **Contract v1 + `foreman lint`.** Run it against the pilot repository and take the gap report to the founder and the pilot coordinator.
2. **Read-only `state` + `plan` in shadow mode.** Run them alongside the pilot coordinator and compare foreman's choices with the coordinator's. The disagreements are the spec bugs.
3. **Supervision:** `launch` + `watch` + `rearm` + `verify`, the ledger, and the result JSON in pair (agent-plugins change). Then the coordinator skill.
4. **JIT refinement and the board projection;** the control issue and pause switch.
5. **Point the breakdown tool at the contract.** `foreman lint` passing is its acceptance test.

## 9. Decisions, 2026-09-27 (founder)

1. **JIT refinement belongs to foreman.** The breakdown tool delivers shaped issues (Goal, Done when, Out of scope, Choices made, native relations, gates, priority, milestone when scheduled). Foreman adds and refreshes the lane spec against current `main` right before launch.
2. **Packaging: a standalone `foreman` repo** (CLI, contract spec, lint fixtures, coordinator skill). It may later be published through the agent-plugins marketplace.
3. **Pilot rollout starts in shadow mode.** Lint the pilot repository for a gap report, then run a read-only `plan` alongside the pilot coordinator. The tracker migrates once the pilot runs settle.
4. **Identity: a dedicated bot account or GitHub App** for foreman and its lanes, so every action is attributable.
5. **Merge authority: squash auto-merge behind required checks is the default for every repo.** `foreman lint` checks that the repo's rulesets actually require the checks listed in `merge.required_checks`. If they don't, foreman refuses to arm auto-merge. Items with `needs: approval` never auto-merge.
6. **The contract lives in this repo for now,** as a self-contained `contract/` directory:
   - `CONTRACT.md`, the versioned prose spec;
   - `schema/`, JSON Schemas for `foreman.yml` and the lane spec block;
   - `fixtures/`, trackers that should pass or fail lint.

   Dependencies run one way only: foreman code imports from `contract/`, and never the reverse. The breakdown tool consumes it when that tool is built. It moves out to its own package once a second consumer needs it.

## 10. Decisions, 2026-09-29 (founder)

1. **The interactive session is the only coordinator entry point.** The founder invokes `foreman-coordinator` in Claude Code or Codex, names the repository and checkout, and can ask questions or give rulings while the session works. The deterministic core (`lint`, `doctor`, `init`, `plan`, `launch`, `lanes`, `resume`, `watch`, `verify`, `disarm`, `rearm`, `project-sync`) remains code; domain judgment remains in the session's prompt.
2. **Delete the headless coordinator path outright.** Remove `foreman run`, its per-episode brief, the Codex command broker and the run-specific drafting child. They existed to make unattended episodes safe, but those episodes give the founder less feedback and prevent answers in the moment. No frozen implementation or compatibility path is needed before anyone uses foreman. Interactive refinement can still delegate a read-only draft to a subagent.
3. **`foreman watch` is a wake signal.** The interactive session starts it in the background, and the host's background monitor consumes its events. The session re-derives state through foreman before deciding what to do; watch events are not a second source of truth.
4. **Foreman generates the mechanical part of a coordinator handover.** It reports repository, PR, lane and queue state; the session adds founder preferences, lessons and domain steps. The next session does not need a manually assembled state inventory.

## 11. Decisions, 2026-09-30 (founder)

1. **Onboarding uses a CLI and skill split.** `foreman doctor`, `init` and `lint` remain complete deterministic commands. The interactive `foreman-setup` skill supplies judgment about label mapping, issue classification, missing sections and native relations, with founder review before writes.
2. **Init owns the configuration PR.** `foreman init --apply --pr` commits generated files, opens the PR, verifies its contents and arms auto-merge. The setup skill runs no git or `gh` write command in the target checkout.
3. **Install packaged skills with `foreman skills install`.** It links the skill directories for Claude Code and Codex before any target repository is configured.
4. **Pair review completes the merge gate.** When `Pair review` is required, the setup skill runs a bot-posted Pair review on the verified configuration PR. GitHub merges it after required checks pass; the skill does not merge it directly.

## 12. Decisions, 2026-10-02 (founder)

1. **Single issue filing belongs in a packaged skill (option a).** Add `foreman-issue` inside Foreman, rather than putting this flow in the breakdown tooling (option b). It drafts from the conversation and fetched code, checks for duplicates and files a single contract-conforming issue through `issue-write`, with a complete preview, dry run and founder confirmation before every write. It then lints and repairs only that new issue through the same gates.
2. **Narrow the §2 non-goal for chat-driven work intake.** Foreman still never breaks ideas down into a backlog or keeps a private backlog; that belongs to the breakdown tool. A single issue, or one Epic with leaves from work groomed in the session, is allowed only when the founder asks. Foreman dispatches only work that already exists on GitHub.
3. **Filing does not refine or launch.** The issue starts as `spec: draft`, without a lane specification. Refinement stays with the coordinator, whose existing follow-up flow is unchanged.

### Filing boundary update, 2026-12-09

[Issue #1482](https://github.com/vulcancodehq/foreman/issues/1482), filed on 2026-12-09 at the founder's request, and its coordinator decision D1 extend §12 decision 2 to one Epic with leaves from work groomed in the session. Foreman still never breaks raw ideas into a backlog or keeps a private backlog. The routed `foreman-file` workflow files groomed work; `foreman-issue` continues to file one issue.
