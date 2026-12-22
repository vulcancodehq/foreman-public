# 0002 — Coordinator session handoff at a context-window threshold

Status: **draft for discussion** · 2026-10-06

Sources:

- Foreman at `430bf6c`: [coordinator skill](../../skills/foreman-coordinator/SKILL.md), [events](../commands.md#foreman-events), [handover](../commands.md#foreman-handover), [design record §10](0001-foreman-contract-and-architecture.md#10-decisions-2026-09-29-founder), handover implementation (`src/handover/handover.ts`), handover command (`src/commands/handover.ts`), watch loop (`src/watch/loop.ts`), watch command (`src/commands/watch.ts`), adjacent handover tests (`test/handover.test.ts`) and watch tests (`test/watch.test.ts`).
- [Claude Code hooks reference][C-hooks], accessed 2026-10-06.
- [Claude Code hooks guide][C-guide], accessed 2026-10-06.
- [Claude Code status line][C-status], accessed 2026-10-06.
- [Claude Code settings][C-settings] and [environment variables][C-env], accessed 2026-10-06.
- [Claude Code costs][C-costs], [Anthropic pricing][C-price] and [prompt caching][C-cache], accessed 2026-10-06.
- [Claude Code CLI reference][C-cli] and [programmatic sessions][C-headless], accessed 2026-10-06.
- [Official Claude Code changelog][C-log], pinned at `8e60c4c`, accessed 2026-10-06.
- [OpenAI Codex hooks][O-hooks], [configuration reference][O-config], [noninteractive mode][O-exec] and [app-server][O-server], accessed 2026-10-06. The developers.openai.com Codex URLs now redirect to learn.chatgpt.com; these links use the destination pages.
- [OpenAI Codex configuration source][O-source], [usage schema][O-usage], [token breakdown][O-tokens] and [changelog][O-log], pinned at `e32365a2`, accessed 2026-10-06; [official releases][O-releases], accessed 2026-10-06.
- [OpenAI product changelog][O-product-log], [API pricing][O-price] and [prompt caching][O-cache], accessed 2026-10-06.

## 1. Question and limits

Could a coordinator automatically reduce its active context at a configurable threshold, or hand off to a fresh interactive session, without losing a tracker operation or creating two watches?

The motivation is the Scout coordinator of 2026-10-06 reaching about half its context window during a morning of supervision. No transcript or spend from that private session is included. This is a documentation investigation: no hook installation, settings change, supervisor, extra coordinator session or live experiment. Recommendations below are proposals for founder discussion, not changes to Foreman's behavior or its existing decisions.

“Compaction” means shortening history inside the existing conversation. “Fresh session” means a new conversation initialized with a bounded handover; resuming or forking old history is not that reset. The documented continue/resume commands restore conversations ([Claude CLI][C-cli], [Codex noninteractive mode][O-exec]).

## 2. Foreman's starting point

### Documented

`foreman handover` is read-only. It prints mechanical GitHub, checkout, worktree, lane, queue and CI state, omitting issue bodies, transcripts, reports and tokens. It neither fetches nor writes. The caller must add judgment, founder preferences, lessons and domain steps separately ([command reference](../commands.md#foreman-handover); design record §10, decision 4). It does not describe an in-flight drafter, a pending apply, the session's unprocessed events, or background check results awaiting interpretation. It is therefore a restart inventory, not proof of a safe boundary.

Watch has **no pid file or ownership lock**. `watch.json` and pending `watch-exits.json` are shared per repository, including across checkouts. SIGTERM or SIGINT exits watch with status 0. Restarting without `--fresh` keeps the baseline and replays pending lane exits; a kill after a write can repeat one `lane-exited` event ([events reference](../commands.md#foreman-events); historical v1 watch command and loop). Startup reconciliation and fresh state reads remain necessary even with a handover.

The skill's Start and watch step 2 prescribes one watch and Claude Code Monitor expiry/re-arm every 30 minutes, without `--fresh`. Step 5 distinguishes Monitor expiry from watch exit and requires a founder question before restarting after watch exits. Active host describes Codex's persistent `exec_command` session, `write_stdin` reader and read-only `spawn_agent` drafters; these are this installed host's tools, not evidence of a general Codex hook interface. See also [the Monitor change](../../changes/154-skill-monitor-limit.md).

The Handover playbook currently runs only on founder request, prints mechanical Markdown unchanged, adds session judgment below it, and prohibits a handover file or GitHub post. The stuck-lane ladder prohibits directly killing or starting processes. Automated handoff requires an explicit skill decision; hook availability does not grant that authorization.

### Unverified assumption

Monitor expiry may be a convenient rotation checkpoint, but expiry of the observer is not proof that its underlying watch process has stopped. A synthetic host experiment must establish that lifecycle before any replacement watch starts. No source checked guarantees that Foreman's installed Monitor or Codex command-session handles survive compaction or transfer to a new conversation.

## 3. Host mechanisms

### Documented — Claude Code

| Mechanism            | What it establishes                                                                                                                                                                                                                                                                                                                                                                |
| -------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Status-line input    | `context_window.used_percentage`, window size and current usage are available. The percentage counts input plus cache creation/read tokens, not output. Values can be null before a request or after compaction. Updates are event driven, with optional refresh; execution is local and consumes no API tokens. Stdout renders the footer, not a prompt. [Status line][C-status]. |
| Hook input           | Common fields identify session, cwd and transcript. Transcript writes can lag. There is no general context percentage in the documented common payload. `PreCompact` distinguishes manual/auto; `Stop` includes final assistant text, a continuation guard and background tasks. [Hooks][C-hooks].                                                                                 |
| Hook action          | `SessionStart` includes a compact source; stdout can restore context. `UserPromptSubmit` can add context on user input. `Stop` can request continuation; it is a response boundary, not process termination. `PreCompact` can block compaction, but cannot complete a coordinator drain merely by blocking. [Hooks][C-hooks], [reinjection guide][C-guide].                        |
| Compaction threshold | `CLAUDE_CODE_AUTO_COMPACT_WINDOW` sets a token window between 100K and 1M, capped by the model; it overrides `/autocompact`, its flag and `autoCompactWindow`. The status percentage still uses the full model window. [Environment variables][C-env].                                                                                                                             |
| Configuration        | Settings have user, project, local and managed scopes and precedence. A project hook may be overridden or disabled; deployment must verify effective settings. [Settings][C-settings].                                                                                                                                                                                             |
| Starting sessions    | CLI supports an interactive initial prompt and continue/resume. Print mode is noninteractive. In print mode, background shells are terminated after result/stdin closure; SIGTERM terminates active Bash process trees. [CLI][C-cli], [programmatic sessions][C-headless].                                                                                                         |

`PreCompact` discards `systemMessage` and `continue`; proactive compaction blocking continues uncompacted, whereas blocking recovery from a context-limit error fails that request ([hooks][C-hooks]). It is not a reliable way to buy arbitrary drain time. The pinned [changelog][C-log] records addition of compaction blocking and later fixes to compaction and subagent output; installed-version support must be checked, rather than extrapolating current docs to every release.

### Unverified assumption — Claude Code

Transcript **bytes** could estimate growth, but include old and compacted history and tool output; bytes are not current model tokens. Status samples can also be stale while idle. A threshold adapter should reject missing/stale samples, latch one request per compaction cycle and reserve room for finishing the current wake. Whether a hook can wake this installed coordinator during a Monitor wait, and whether injecting the skill's name actually loads the skill, need synthetic tests. Added text is documented; execution of a skill invocation embedded in that text is not established.

Older advice about `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` is not a supported basis here: it is absent from the checked current environment reference. Test any required older-version behavior separately; do not silently substitute it for the documented token-window control.

### Documented — Codex

Codex **does have equivalents**. The [hooks guide][O-hooks] documents `SessionStart` with startup/resume/clear/compact sources, compact-time reinjection before the next request, `UserPromptSubmit` context, and `Stop` continuation with `stop_hook_active`. `PreCompact`/`PostCompact` expose manual/auto triggers; plain stdout there is ignored and JSON `continue: false` stops the turn. Common input includes a transcript path, but no context percentage. The [product changelog][O-product-log] records hooks general availability on 2026-05-14.

The [config reference][O-config] documents `features.hooks`, hooks.json/inline configuration, `model_auto_compact_token_limit`, its total/body-after-prefix counting scope, and compaction-prompt overrides. `tui.status_line` selects footer items; it does not document a Claude-style stdin status script. [Source configuration][O-source] also documents managed-hooks-only policy. Availability and effective configuration on Foreman's installed host remain separate questions.

An [app-server client][O-server] receives `thread/tokenUsage/updated`, can steer a turn, request compaction or interruption, and start a fresh thread rather than resume/fork history. The pinned [usage schema][O-usage] supplies `total`, `last` and nullable `modelContextWindow`, with [token breakdown fields][O-tokens]. A percentage adapter must define which usage field represents the current context; cumulative totals must not be mistaken for window occupancy. [Noninteractive exec][O-exec] supports scripted prompts and JSON events, but is a different interaction surface. The source [changelog][O-log] points to [releases][O-releases]; these are version evidence, not a promise that all clients expose every API.

### Unverified assumption — Codex

No checked page establishes that Foreman's current installed host exposes app-server usage notifications to a skill, or lets a hook attach a new interactive conversation to the founder's existing UI. No general hook token-percentage payload or status-script equivalent was found in the hooks/config pages. App-server is a candidate integration surface, not an already available skill tool. A synthetic experiment must validate current-context accounting, hook trust/enablement, child lifetime and UI continuity on the intended host.

## 4. Safe handoff point

This proposed boundary reuses existing playbooks; it introduces no new tracker states. The outgoing session first stops admitting new coordinator work, then finishes the current wake:

1. Process every event in the current batch in order, re-deriving plan/status/lanes before writes and delivering collected notices. Resolve or explicitly escalate each action; no unprocessed event batch remains. Paused actions retain their existing fresh-plan gates.
2. Await every read-only drafter. Review and complete its apply, or discard the draft unapplied for fresh refinement in the next session. Never transfer a child handle or apply a stale draft. A discarded candidate is still represented by its GitHub issue, not a private backlog.
3. Complete any dry-run/live pair already underway, or discard the dry run and require a new one later. This covers refine apply/refresh and notify/stop/disarm. If a write's outcome is uncertain, re-read tracker/ledger evidence and escalate rather than retrying it blindly. No pending tracker write and no dry run awaiting apply remain.
4. Await background `run-check` processes and interpret their results, including any required confirming rerun/publication step, before planned rotation. Running checks can publish, so killing the coordinator is not a safe shortcut. For an unexpected interruption, use the skill's existing startup recovery for status `checks` rows in `running` or `interrupted`; it is not permission to start two live checks.
5. Stop the outgoing watch through an authorized, host-owned lifecycle operation and await confirmed termination. Drain already delivered output before capture; treat later changes through fresh startup reads and the persisted baseline. Do not use `--fresh`. If termination cannot be confirmed, start no incoming watch.
6. Capture `foreman handover` unchanged plus bounded session judgment: repo/checkout and selectors, preferences, lessons, domain steps and unresolved founder questions. The next coordinator runs its normal context resolution **first**, then status/plan/lanes reconciliation, and treats the handover as potentially stale information, not write authority.

At completion there is **no pending tracker write, no drafter in flight, no dry run awaiting apply and no unprocessed event batch**. Independent implementer lanes need not finish: their existing harnesses, worktrees, threads and results remain Foreman's responsibility. Do not signal their process groups.

The watch stop/restart in steps 5–6 is presently unauthorized: the skill forbids direct process control, requires a founder question on watch exit and keeps supervising until the founder ends the session. A follow-up must narrowly authorize intentional coordinator watch shutdown and automatic recovery, without loosening the stuck-lane ban or allowing lane kills. The existing 30-minute expiry is a candidate time to **request** this drain, not an exact usage threshold or a guarantee that the boundary is safe. Codex would check on ordinary output reads/turns unless a separately verified host trigger is added.

## 5. Three approaches

The following are design inferences from §2–4. Their feasibility is conditional; none is implemented here.

### A. Treat compaction as the handoff

**Documented foundation.** Both hosts support pre-compaction observation and compact-time `SessionStart` context injection (§3). Compaction stays in the same conversation; it is not a new OS process or fresh conversation ([Claude reinjection guide][C-guide], [Codex hooks][O-hooks]).

**Proposed flow.** Request the §4 drain before the configured compaction window, capture handover into a memory-only bridge, then compact. `SessionStart(compact)` retrieves it and adds the coordinator skill invocation and bounded judgment. Without such a bridge, generating a new mechanical summary at SessionStart avoids storage, but does not satisfy the exact pre-capture design or restore lost judgment. PreCompact stdout alone is not a cross-hook transport: Codex ignores it, and the Claude docs establish reinjection at SessionStart instead.

**Threshold.** Automatic token-window controls are available, subject to host/model limits (§3). They cannot promise a safe stop at exactly a chosen percentage. A cooperative early request needs a verified usage adapter and enough headroom; if automatic compaction arrives before the drain, treat it as ordinary compaction and reconcile before new writes, not as an acknowledged safe handoff.

**Exactly one watch.** For a verified handoff, stop the outgoing watch, confirm exit, then restart without `--fresh`. If the host retains the original watch during ordinary compaction, keep it and reattach only after proving ownership; do not blindly run Start and watch step 2 again. Monitor lifetime across compaction is unverified, so automatic restart remains gated on that experiment and the skill rule change.

**In-flight work and judgment.** Finish/discard drafters and drafts and await checks under §4; there is no guaranteed transfer of subagent handles. Native compaction may carry judgment in its summary, but preservation of every preference is unverified. The bounded judgment block is the explicit safeguard. Independent lanes continue unchanged.

**Rule fit and cost.** A memory bridge and hook stdout avoid handover files and GitHub posts. A temporary Markdown/JSON handover file, even outside git, violates the existing prohibition and needs an explicit exception. Automatic capture/invocation still needs founder authorization in the skill. Costs include summarization and reinjected context, offset by smaller subsequent prompts (§6).

### B. Threshold hook requests a drain, then a new interactive session

**Documented foundation.** Claude's status script observes usage; response/tool hooks can supply feedback, and Stop can request more work. Codex has Stop/context hooks and a possible app-server usage adapter (§3). None of those facts makes a hook a fresh-session launcher.

**Proposed flow and threshold.** A deterministic adapter latches a threshold crossing; the next coordinator wake requests §4. Stop is permitted only after a complete handover response. A host launcher then starts the new interactive conversation with the skill invocation, mechanical summary and judgment. UserPromptSubmit alone is insufficient for unattended supervision: there may be no next founder prompt. Checking at Monitor expiry introduces up to a cycle's delay plus drain time and may overshoot; a timely hook-to-wake route is unverified.

**Exactly one watch.** The outgoing session stops its watch and acknowledges termination before the launcher enables the incoming Start and watch. Hook retries are idempotent and cannot launch a second successor. `watch.json` provides replay, not exclusion; a launcher needs repository-scoped ownership enforcement and must refuse if another coordinator owns the repository. An unacknowledged shutdown leaves rotation blocked.

**In-flight work and judgment.** §4 drains drafters, drafts, writes, events and checks. No pending apply or agent handle moves across sessions. Lanes stay independent; abrupt host termination might affect host-owned children and must be tested. The outgoing response supplies judgment explicitly; a fresh mechanical handover alone loses it.

**Rule fit and cost.** Passing the handover through a memory channel/initial prompt avoids a handover file and GitHub post. Hooks starting/killing processes directly violate the process-control boundary; the Handover trigger and watch-exit question also need narrow changes. Spawning an interactive prompt from a hook is not proof that the founder remains attached. Fresh startup rereads/loads instructions and may lose cache benefit (§6); launcher/UI reliability is the main unresolved assumption.

### C. External supervisor starts a fresh session with a handover prompt

**Documented foundation.** Claude has interactive initial prompts and programmatic execution; Codex app-server exposes fresh-thread and turn control (§3). Print/exec mode availability does not authorize replacing Foreman's interactive model (design record §10, decisions 1–2).

**Proposed flow and threshold.** A supervisor owns the usage adapter, one coordinator identity and one watch lifecycle per repository. On crossing, it requests cooperative §4 drainage and receives handover/judgment in memory, waits for outgoing termination, then starts the successor. A chosen threshold is a request threshold, not an instantaneous safe exit. Codex app-server telemetry is a plausible signal; Claude needs a version-tested status bridge. Transcript-size polling alone is insufficient.

**Exactly one watch.** Only the confirmed successor may start watch after the outgoing watch is reaped. Serialize rotation with repository-scoped supervisor ownership; losing the supervisor or lacking exit proof fails closed. Other checkouts cannot bypass this ownership. Durable ownership metadata may contain an identity/phase, not a private handover. A supervisor restart regenerates mechanical state and asks for lost session judgment; it must not silently invent it or start beside an uncertain surviving coordinator.

**In-flight work and judgment.** Finish drafters and checks, discard pending drafts only through §4, and preserve independently launched lanes rather than terminating a whole process group. Check recovery remains the startup path for unexpected interruptions. The supervisor transports explicit judgment, which it cannot derive deterministically from GitHub. A memory-only transport loses that judgment on supervisor crash; durable storage would require a founder-approved exception.

**Rule fit and cost.** Memory transport fits the no-file/no-GitHub prohibition. Process ownership and automatic skill invocation require a new authorization boundary. A headless supervisor also contradicts the interactive-only design unless it preserves founder interaction or the founder explicitly supersedes §10. This is the greatest implementation surface, with fresh startup/cache costs like B plus transport/reconciliation overhead (§6). Hook/child/UI behavior remains unverified.

## 6. Cost comparison

### Documented

Claude Code uses caching and auto-compaction to reduce repeated-context cost ([costs][C-costs]). Anthropic bills input/output separately; cache reads cost 0.1× base input, while default five-minute writes cost 1.25× ([pricing][C-price], [caching][C-cache]). OpenAI likewise distinguishes input, cached input and output; cache reuse depends on matching prompt prefixes ([pricing][O-price], [caching][O-cache]). Neither makes a smaller context synonymous with proportionately lower charges. These API billing facts do not determine subscription allowance accounting.

### Unverified assumption and design inference

Compare against **remaining in one session with its normal compaction**, not against indefinitely sending an overflowing prompt. A retains that model and adds handover/judgment injection. B/C discard more old history, but pay for a handover turn, repeated startup reads, instruction loading and potentially cold cache prefixes. Resume/fork retains history and does not achieve that reduction. All three still pay for useful supervision and independent lane work.

A conceptual comparison is: future prompt savings after shrinking context must exceed summary/handover output, startup input, reconciliation and lost cache discounts. Long cached prefixes may make staying cheaper over a short horizon; frequent rotations can spend more than they save. A smaller context may reduce distracting history even without a billing win. No measured savings, optimal percentage or private-session numbers are claimed. A future synthetic workload must compare total input, cached input, output, compaction and startup cost at fixed useful work and host/model versions; test subscription behavior separately.

## 7. Recommendation and follow-up candidates

Recommend **A as the first controlled investigation**, using native compaction plus a bounded recovery prompt. It preserves the interactive entry point and avoids a second-session launcher. It can reduce context automatically with documented threshold controls, but the exact safe pre-capture flow is not yet established. **No approach currently meets the full fresh-session, chosen-threshold, safe-handoff goal without rule changes and host experiments.** B is the next candidate if fresh conversation identity is essential; C should wait for a founder decision about interaction and process ownership, rather than reviving the deleted headless loop implicitly.

These are proposed follow-up implementation issues, listed here only; none is filed or implemented:

1. **Versioned synthetic host probes.** Verify threshold accounting, compact hook ordering/output, skill loading from injected text, Monitor/watch lifetime, Codex persistent sessions/subagents, background check completion, launcher/UI continuity and duplicate-trigger behavior. Test a delayed write/apply and a full event batch; no live tracker writes. Establish supported versions from the primary changelogs.
2. **Coordinator recovery/handover prompt template.** Preserve repo/checkout/selectors, unchanged mechanical output and bounded judgment. Define §4 drainage, intentional watch shutdown/confirmed exit and startup reconciliation. Narrowly amend founder-request-only Handover, watch-exit restart and process-control rules. Keep lane controls and dry-run gates intact.
3. **Opt-in hook configuration and deterministic usage adapter.** Consider A first; reject null/stale metrics, reserve drain headroom, latch per session/cycle and avoid a private backlog. Use the 30-minute Monitor cycle as a checkpoint candidate only. Supply explicit host/version configuration rather than editing the founder's global settings automatically.
4. **Private transport and watch ownership.** Investigate memory-only cross-hook delivery for pre-captured handover. If files are necessary, seek a precise no-file-rule exception covering location, retention and cleanup before implementation. For B/C, add repository-scoped ownership and confirmed shutdown; shared `watch.json` alone is insufficient.
5. **Fresh interactive launcher, only if selected.** Decide how the founder stays connected, how interruption/crash fails closed and how judgment is recovered. A headless-only design needs an explicit replacement of design record §10. No new `foreman handover` option is necessary unless the chosen transport cannot consume its existing Markdown/JSON.
6. **Cost evidence.** Run the synthetic comparison in §6 before selecting a default threshold or claiming reduced spend. Keep transcripts, prompts and measurements containing private data out of git.

[C-hooks]: https://code.claude.com/docs/en/hooks
[C-guide]: https://code.claude.com/docs/en/hooks-guide#re-inject-context-after-compaction
[C-status]: https://code.claude.com/docs/en/statusline
[C-settings]: https://code.claude.com/docs/en/settings
[C-env]: https://code.claude.com/docs/en/env-vars
[C-costs]: https://code.claude.com/docs/en/costs
[C-price]: https://platform.claude.com/docs/en/about-claude/pricing
[C-cache]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching
[C-cli]: https://code.claude.com/docs/en/cli-reference
[C-headless]: https://code.claude.com/docs/en/headless
[C-log]: https://github.com/anthropics/claude-code/blob/8e60c4cac989c0e0cc6d2c49407a5c67f5a4a8e6/CHANGELOG.md
[O-hooks]: https://learn.chatgpt.com/docs/hooks
[O-config]: https://learn.chatgpt.com/docs/config-file/config-reference
[O-exec]: https://learn.chatgpt.com/docs/non-interactive-mode
[O-server]: https://learn.chatgpt.com/docs/app-server
[O-source]: https://github.com/openai/codex/blob/e32365a2c61a78c8b4f00b15e3559e0391f4eb60/docs/config.md
[O-usage]: https://github.com/openai/codex/blob/e32365a2c61a78c8b4f00b15e3559e0391f4eb60/codex-rs/app-server-protocol/schema/typescript/v2/ThreadTokenUsage.ts
[O-tokens]: https://github.com/openai/codex/blob/e32365a2c61a78c8b4f00b15e3559e0391f4eb60/codex-rs/app-server-protocol/schema/typescript/v2/TokenUsageBreakdown.ts
[O-log]: https://github.com/openai/codex/blob/e32365a2c61a78c8b4f00b15e3559e0391f4eb60/CHANGELOG.md
[O-releases]: https://github.com/openai/codex/releases
[O-product-log]: https://learn.chatgpt.com/docs/changelog#may-2026
[O-price]: https://developers.openai.com/api/docs/pricing
[O-cache]: https://developers.openai.com/api/docs/guides/prompt-caching
