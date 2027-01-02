# Skills and coordinator sessions

Start an interactive session from the target checkout and invoke the skill:

```text
/foreman-coordinator   # Claude Code or Antigravity
$foreman-coordinator   # Codex
/foreman-coordinator --afk   # explicitly require routine readiness
/foreman-coordinator --interactive   # ask about uncovered calls
/foreman-coordinator --under 17   # one epic
/foreman-coordinator --checkout /path/to/target   # explicit checkout
```

The session infers the repository from the checkout's GitHub origin and uses the main worktree when started inside a linked worktree. Use `--repo owner/repo` or `--checkout /path/to/target` to override either value. The legacy `owner/repo /path/to/target` form still works. The session reads its startup digest via `foreman bootstrap <repo> --startup --json`, subscribes to `foreman events`, and supervises lanes until you end it. Goal selectors (`--type`, `--priority`, `--label`, `--milestone`, `--issue`, `--under`, `--target`, or `--goal`; see [Goal selectors](commands.md#goal-selectors)) narrow bootstrap, plan, refine, reconcile, handover, launch, and resume; watch events, status alerts, approval disarms, advisory main CI failures, verification, rearming, and rulings remain repository-wide. Give rulings in the session; the coordinator records them in the relevant issue. Install workflow skills via `node <release>/install.mjs link-skills` and run `foreman skills install` for host-specific Foreman skills. Antigravity reads `~/.gemini/config/skills/`, Codex reads `~/.agents/skills/`, and Claude Code reads `~/.claude/skills/`; see [setup step 3](setup.md#3-link-the-coordinator-skill). All Foreman skills require deliberate invocation by name or entry handoff: Claude frontmatter disables model invocation, and Codex metadata disables implicit invocation.

The coordinator loads a short core at startup and reads the named event and playbook references on demand from its installed skill directory.

Availability defaults to AFK. Explicit `--interactive` or `--afk` wins over the optional `availability` key (`afk` or `interactive`) in founder-local `coordinator.json`, which wins over the default. Context reports the mode and its source. Compaction recovery reloads availability from context; set `"availability": "interactive"` to persist interactive mode across compaction.

In an attached Antigravity session, invoke `/foreman` directly. Both interactive and AFK supervision use [events --wait-batch](commands.md#foreman-events). The turn ends with a single background reader pending. A burst wakes the session, and so does an idle heartbeat after the wait that the coordinator takes from the scoped plan (30 seconds to 10 minutes). An immediate replay is handled in the same turn. The coordinator advances the cursor only for processed events, reconciles, follows the wake playbooks and re-arms while the goal remains active.

On a supported Codex host, AFK however selected keeps the coordinator's turn active until its scoped goal completes, you stop it, or it reports a real blocker. It reads the startup digest, streams live push events via `foreman events`, and reconciles fresh state on event batches and reconnects. A Codex host that cannot keep this loop active refuses unattended AFK supervision before authority readiness, event streaming, launch or launch-capable recovery.

Delegation uses the same founder-issued [authority grants](commands.md#foreman-authority) in interactive and AFK sessions. A covered call proceeds without asking; `--afk` sets availability only and never turns silence into authorization. During an active session, uncovered calls ask interactively or are parked with `needs: decision` under AFK.

Initial AFK startup checks routine readiness in `foreman bootstrap <repo> --startup --json` with the intended goal selectors. When AFK comes from the default, a readiness gap is reported once in the start summary and supervision continues, parking uncovered calls. Explicit `--afk` or configured `afk` ends startup at a readiness gap before watch, launch or launch-capable recovery. The profile contains `implementation-choice`, `scope-amendment` and `recovery-followup`. Existing covering grants need no new approval. Missing or unusable coverage includes specific setup guidance. A foreground conversation can resume after the founder reviews and confirms setup in their terminal, while an explicitly AFK headless invocation presents the same commands and ends. The coordinator never issues grants or confirms them on the founder's behalf. See [initial AFK setup](setup.md#13-delegated-authority).

`status` and `handover` show the founder queues: decision questions include their owner and missing evidence or authority; answer in session or use `decide --founder`, while coordinator/investigation questions can use a covering grant. Human actions list unchecked Done-when items; do the work and close the issue, or reclassify executable repository work through a session ruling or an `issue-reclassification` grant. Approvals remain founder-only.

For migration from AFK-only policy, see [delegated authority](setup.md#13-delegated-authority).

To file an Epic with leaves from work already groomed in the session, invoke:

```text
/foreman-file   # Claude Code or Antigravity
$foreman-file   # Codex
/foreman file the epic
$foreman file the issues
```

The `file` route requires a matching checkout and valid managed Foreman config. It previews one Epic and at least two native sub-issues, uses `issue-write` dry runs before every App write, creates leaves in dependency order and adds named blocked-by relations. Agent leaves state production-cost bounds and declared gates, failure and unknown-state semantics, and combined behaviour with interacting siblings; untriggered categories are explained in Choices made. Runs against real or production data stay out of agent leaves, and `needs: human` leaves are filed only when the founder explicitly requests human-only work after checking premises against current code, docs and tracker evidence.

When the work was groomed from an RFC, the Epic cites its `docs/rfcs/<file>.md` path. If that file is not on the default branch yet, the workflow warns that refinement will report `rfc-path-missing` until it merges.

When new UI states need synthetic data from new schema or endpoints, a separate seed leaf follows the backend or schema leaves and natively blocks the UI implementation leaves. Any post-UI Visual QA scenario certification stays in its own leaf. Backticked repository paths on UI drafts let lint match the declared Visual QA policy.

The workflow lints the batch. It reports completion after repairing each `lane-production-step`, `epic-rfc-missing`, `sibling-leaves-unlinked` or `synthetic-seed-unordered` warning that names the new Epic or its leaves, or obtaining the founder's explicit acceptance of each remaining finding in the session. Accepted findings are listed separately from remaining ones; stopping with open findings leaves the batch unfinished. A partial failure stops with created and remaining items. The same authority and confirmation rules as single-issue filing apply to creation. Later body edits to issues the batch created proceed under its existing authority, after a dry run and an unchanged re-read, when they only link returned issue numbers, insert interaction items already shown or make mechanical lint repairs that preserve scope and every `Done when` item. Repairs that change scope, and any external edit since the last read, still require confirmation. A single resulting issue selects `issue`, including “file an issue about X”; explicit `/foreman-issue` and `$foreman-issue` always keep the single-issue path. Product shaping stays with `product` and `publish`.

To file a single issue from the conversation, invoke:

```text
/foreman-issue   # Claude Code or Antigravity
$foreman-issue   # Codex
```

The issue skill drafts from the conversation, checks for duplicates, shows the complete issue and dry-runs `issue-write --create`. A direct filing request or valid scoped `issue-intake` grant authorizes that payload without redundant confirmation; unresolved choices and likely duplicates still ask. Managed issues are linted. An accessible repository without Foreman config receives an ordinary unmanaged issue using only existing fields, with no setup side effects. It accepts `--repo` and `--checkout` overrides; a named `--repo` can be used without a local checkout. An explicit checkout mismatch stops. The skill never refines or launches.

For a technical how/why, behaviour or critical-risk question, invoke `/foreman-investigate --qa <question>` (Claude Code or Antigravity) or `$foreman-investigate --qa <question>` (Codex), with optional `--repo` and `--checkout` before `--qa`. `--issue`, `--question` and `--commit` also select this read-only Q&A mode, with or without `--qa`. It grounds answers in pinned source and history, tests at most two critical assumptions through bounded diagnostics or cites existing verification evidence, and separates facts from product choices and unavailable capabilities. It returns evidence without GitHub writes or file edits; new findings go through existing issue intake. Diagnostics never count as post-merge acceptance.

To research a plan or design, give only the topic, after any `--repo` and `--checkout`: `/foreman-investigate <topic>`. This is RFC mode, the default; a leading `--rfc` is a compatible alias. RFC mode pins the default branch and completes six grounding checks: full context, blast radius and siblings, cross-language and multi-host parity, binding docs with config and open work, numbers and absolutes, and proposal grounding. It then writes a `Research-only (unverified)` draft to a private run directory under `$XDG_STATE_HOME`, or `~/.local/state` when that is unset, and continues with cross-model verification. This research phase changes nothing in the repository or on GitHub. `--rfc` and `--auto` cannot be combined with `--qa`, `--issue`, `--question` or `--commit`. An invalid combination, a repeated or unknown leading option, or RFC mode requested by the coordinator is refused before anything is drafted.

Verification runs models from other families in interactive `hc` terminals, which you can watch and steer. Start the session inside `hc` to use it. Defaults come from the other harnesses' verifier roles in `foreman roles show --json`; name other models or efforts in the request to override them, including versioned Claude IDs. Each verifier gets its own directory in the run directory and checks the draft against the pinned commit. The author checks and reconciles the findings, with a second round for material changes, and removes the terminals. Every round reports public-mirror hygiene as `pass` or `fail` and says which options of each open decision it covered. The run ends with a private plan, its SHA-256 digest and four parts: the recommended first change, what verification changed, the complexity trade-offs held and the decisions you need to make. The last part includes the Filing table, which lists the type, area, priority, milestone or approved omission, and native blockers of every issue the plan would file, and shows how each option would change it.

Codex verifiers run in a sandbox that confines their writes to their own directory and the system temporary directories. Claude and Antigravity verifiers skip permission prompts, so only their instructions keep them read-only; the session compares the checkout's status, `HEAD`, branch and stash count before and after each round and reports any difference. The setup summary states which applies.

Outside `hc`, the session launches no verifier until you choose to restart inside `hc`, keep the draft `Research-only (unverified)`, or use a subagent from the author's own model family. The last option is labelled `Verified (same-family only)`.

Reply in the same session with one of three scopes:

| Scope        | What the session does                                                                                                                                                                                                               |
| ------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Choices only | Settles your decisions in the private run directory and writes nothing else. Approving the plan without naming a scope means this.                                                                                                  |
| RFC PR only  | Opens the documentation PR and stops, with the worktree intact. The handoff says whether this includes filing a closing documentation issue, which some repositories, such as Foreman, require.                                     |
| Full bundle  | Files the closing documentation issue when one is required, opens the PR, lands it through Pair review and auto-merge, cleans up, then files the Epic with its leaves, or the single issue, exactly as the Filing table lists them. |

For the last two scopes, the session:

- confirms that the plan is the revision you approved, and refuses a `Research-only (unverified)` text until another model has verified the final proposals or you state an explicit exception;
- applies the options you selected to every section, so that no conditional wording reaches the RFC. An option the verifiers did not cover makes the text `Research-only (unverified)`;
- repeats the public-mirror hygiene and link checks;
- follows the target repository's PR rules. When a closing issue is required and none fits, it stops before creating anything if your scope excludes that issue or `foremand` is unavailable. The implementation Epic is never used;
- adds `docs/rfcs/YYYY-MM-DD-<slug>.md` in a worktree under `.worktrees/` and runs the repository's own formatter and checks. A formatting-only difference needs no new approval; any other content change does;
- compares the committed file with the approved, formatted text before every push, then opens a documentation-only PR.

Under RFC PR only, you review and merge the PR, and the worktree stays while it is open. Under a full bundle, a `Verified (findings and proposals)` RFC lands automatically:

1. The session confirms that landing is available: the default branch sets `merge.auto: true` and requires `Pair review`, `pair config get auto_merge` matches `merge.method`, GitHub enforces the required checks, the host is not PR-only, and `foreman-reviewerd` and `foremand` respond.
2. It runs Pair review. It can repair the `docs/README.md` index entry, the change fragment or the PR body once. A finding that needs an RFC edit or a discussion stops the run.
3. It repeats the availability checks and, with a fresh approval from `pair merge-plan`, arms auto-merge for exactly the reviewed commit and watches for up to 30 minutes. It disarms only when a required check fails on that commit.
4. After the merge, it checks the merged commit and file, then removes the clean worktree and its local branch.

Pair's `auto_merge` defaults to `off`, so set it in your Pair settings to use automatic landing. When landing is unavailable, or the RFC has another status, the PR stays open with its worktree and the session says why: merge the PR yourself and tell the session. A negative review or a refused merge plan stops the run instead.

Before filing, the session checks that the merged file is the approved one. It then finds the filing skill with `foreman routes` and passes it the RFC path and the Filing table, so you type no second command on any host. Your approval carries over to the listed issues and relations. The filing skills still show every complete payload, run each dry run and stop for likely duplicates, p0 Bugs, dependency cycles, unresolved milestones and refusals. Filing an Epic also needs a managed checkout.

Under the other scopes, ask for filing when you want it. Merge the RFC before the coordinator refines the new issues. Until then, `foreman refine <repo> <issue> --json` reports `rfc-path-missing` for the cited path.

To skip the handoff, put `--auto` before the topic, with or without `--rfc`: `/foreman-investigate --auto <topic>`. It approves the full bundle in advance, and the setup summary lists what that covers. The session adopts its own reconciled recommendations, records any verifier's dissent in the RFC, and has the final round review the exact text to be published. Before it writes anything outside the run directory, all five entry gates must pass:

1. at least two distinct verifiers from outside the author's model family reported in the final round;
2. each of their reports covers the exact settled proposals and options;
3. each says `sound` or `sound with corrections`, and no verifier from any round has a blocking finding that is still open;
4. each reports public-mirror hygiene as `pass`, with no hygiene failure left from any verifier;
5. the checkout's status, `HEAD`, branch and stash count did not change during any round.

If one fails, the run stops at the usual handoff and names it. After the gates pass, only the status line, one log line for the final round and the repository formatter may change the RFC; any other edit stops the run. The repository's deterministic RFC hygiene check, `test/docs.test.ts` in Foreman, must then pass in the worktree before the push and again before auto-merge is armed. A failure stops the run and reports any closing issue it already filed. A repository without such a check still gets the PR, but you merge it. Research-only and same-family runs never qualify, and the filing skills keep their own stops.

To schedule an observation that a merged change still owes, invoke the schedule skill with your follow-up notes:

```text
/foreman-schedule confirm on 10 January that the nightly step stays under 50 ms   # Claude Code or Antigravity
$foreman-schedule remind me on 1 March to compare the backtest   # Codex
/foreman schedule check next Monday that the new job skipped   # unified entry
```

It splits the notes into one check per observation and due date, and uses only the `reminder`, `github` and `telemetry` probes. It records why each check exists in `summary` and links the motivating pull request, issue, commit or document in `refs`, when your notes give them. It validates each draft offline, reads the observations issue, signs a dry run, and shows one summary with these fields and the source of every baseline. It publishes only after you approve that summary. An invalid draft, an unusable observations issue or a missing signing key stops it with the repair to make, and it never posts an unsigned comment instead. It needs a matching checkout and the [scheduled observation checks setup](setup.md#scheduled-observation-checks). A published check stays pending until a coordinator host that runs checks observes it. The `verify` route still audits verification recipes.

Use the unified entry for a request in any host:

```text
/foreman coordinate --issue 345
/foreman show current status
/foreman file an issue for this defect
$foreman plan a product release
$foreman review PR 123
/foreman audit comments in src at HEAD
$foreman why does watch re-arm without --fresh?
/foreman investigate retry policy for failed lanes
/foreman write an RFC for the lane retry policy
/foreman check the verify-notes recipe for drift
$foreman review this finished pilot for lessons
/foreman redesign the interface for issue #345
```

The entry resolves context and confirms a leading explicit route ID such as `coordinate` with `foreman routes --host <host> --route <id> --json`. Requests without an explicit route ID list routes with `foreman routes --host <host> --json` before selecting and confirming one. The entry reads the guidance that applies to the selected outcome and loads one workflow.

Issue filing can hand off a founder-named repository without a checkout using `/foreman --repo owner/repo file an issue for this defect`. Unmanaged intake needs `/foreman-setup` and normal contract checks before Foreman can plan or launch it. An empty `/foreman` or `$foreman` asks for an outcome. Direct specialist commands remain available. Ambiguous requests ask before routing. Unavailable workflows report their installation fix. Publication requires an explicit request and its workflow's separate authorization.

For coordinate, a plain language request whose scope and availability translate completely into flags hands off directly without a founder question, and the entry reports the exact forwarded arguments. Each plain issue reference, such as `issue 2128`, `epic 2128`, `#2128` or `2128`, becomes one `--target N`, which the CLI resolves to `--under N` for an Epic or parent and to `--issue N` otherwise. Explicit `--issue N` and `--under N` flags are forwarded verbatim. The coordinator names the resolved scope in its start report. Unconsumed text after translation, or explicit selectors with remaining text, requires one confirmation showing the exact arguments and stating that the text will not be forwarded. A request with no recognisable scope asks for scope before any handoff and invents no selector. AFK remains availability only.

Quality routing progressively loads [entry guidance](../skills/foreman/references/quality-routes.md). Audit returns a read-only plan. A plan, design or RFC topic goes straight to `investigate` in its default RFC mode, without a question about the mode. A factual how/why question goes to `investigate` with `--qa` and returns read-only evidence. A leading `--rfc`, `--auto` or `--qa` that you write always decides the mode. The entry adds `--auto` itself only when your message clearly delegates all three steps together: adopting the recommendations, merging the RFC PR and filing the issues. Narrower requests, such as “go with your recommendations”, “plan only”, “PR only” or “auto-decide and file”, keep the handoff. A request to investigate something and then file the result goes to `investigate` in both cases, not to issue filing. Verification audits can run isolated local apps and keep evidence outside the checkout. Lessons returns a tested improvement report and files only when your own request asks to file and its filing gates pass. The entry never adds repository filing authority to lessons. Creating or repairing a recipe needs an authorizing issue and the normal coordinator path, including explicit `create-verification-recipe` spellings. The entry checks that outcome before confirmation: verify uses only existing-recipe audit/report steps and returns proposed repairs without tracked edits.

“Audit comments and fix them” first returns an audit plan. In a later message, select the atomic items to file, for example `/foreman file item 2 from that plan, preserving my goal --under 5`. The entry hands one selected item at a time to issue intake with the pinned SHA, caller goal and every retained or uncertain comment's `Retain: path:line text`. Name an existing issue to use `coordinate --target N` instead. Implementation follows refinement, an isolated lane and Pair review.
