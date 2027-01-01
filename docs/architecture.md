# Architecture

The packaged skills start at `/foreman`, which routes a request to one workflow and adds no authority. `/foreman-investigate` by default produces a private RFC verified by other models, and opens a documentation-only PR under `docs/rfcs/` after separate founder approval. An approved full bundle for a verified RFC also runs Pair review, arms auto-merge for the reviewed head, cleans up after the verified merge and files the work; `--rfc` is a compatible alias. Opt-in `--auto` approves that full bundle in advance: entry gates over the final verifier reports must pass before any write outside the private run directory, and a hygiene check in the worktree must pass before the push and before auto-merge is armed. With `--qa`, or when the coordinator calls it for an issue question, it answers technical questions read-only from pinned evidence within the caller’s scope and authority. `/foreman-file` turns groomed work into an Epic with leaves that cites the RFC, and `/foreman-issue` files a single issue. `/foreman-coordinator` then refines and supervises the filed issues. See [skills and coordinator sessions](skills.md).

Launch walks `governor.route_failover_order` across native harnesses, the host's provider routes in `/etc/foreman/roles.json` and the repository's declared fallbacks. It skips routes under machine-wide exhaustion marks, which are scoped to a route, a provider or every provider route. A provider route can be the first or only implementer route. `launch --route primary` selects native harnesses only, and another explicit `launch --route <name>` starts from that route. The ledger retains the selection for resume and notify. Provider endpoints come from the root-owned `/etc/foreman/providers.json`. The lane boundary alone reads its key. Pair receives the provider through the launcher file and restores reviewer/verifier environments to their own login and model settings.

The **CLI** (`crates/foreman-cli`) and **`foremand`** control plane (`crates/foremand`) form the deterministic core. Pure rules and planners in `crates/foreman-contract` compute state and batches over a `Snapshot`; only `crates/foreman-github` talks to GitHub. `foremand` keeps SQLite synchronized via Tailscale Funnel webhooks and conditional `ETag` catch-up, launches lanes, supervises their processes via `kqueue`/`pidfd`, and streams watch events to the coordinator.

The **coordinator skill** `foreman-coordinator` is an interactive Claude Code, Codex, or Antigravity session started by the founder. It calls the CLI for current state, uses watch events to wake, and handles refinement, rulings, diagnosis and escalation. It delegates one read-only drafter per candidate, up to the plan's `refinement.count`. [`lanes.refine_ahead`](../contract/CONTRACT.md#21-keys) defaults to `1`, keeping a small buffer of ready issues; `0` restores refining only for free slots. The coordinator notifies running lanes about regressions, rulings, merged dependencies and late conflicts, and stops or continues lanes on founder request.

The packaged `foreman` entry routes explicit requests to installed Foreman, workflow and Pair capabilities through the read-only `routes` catalogue. The packaged `foreman-setup` skill handles onboarding, `foreman-file` files one Epic with constrained leaves from groomed work, and `foreman-issue` files one issue at the founder's request with confirmation before writes.

The optional repository `design` policy declares a design skill and source hints.
Foremand requires the designer entry in `/etc/foreman/roles.json` for native design lanes.
A top-level issue block `design: {for: N}` identifies a design issue;
the product issue's native blocked-by relation supplies its gate. This vocabulary
does not file or launch design work.

**Lanes** are detached implementer sessions, one per admitted issue. Every brief, including non-Pair lanes, carries the shared coding principles: caused regressions in any file, agreed acceptance and established in-scope root causes are repaired in the same PR; unrelated blockers are handed back with base/head evidence, without weakening checks or filing a blocker against the lane’s own issue. The coordinator owns authorized amendments and separate prerequisites, stopping and holding the blocked lane so it yields its slot and footprint. Pair owns the canonical `skills/coding-principles.md`; Foreman holds a test-checked copy. Foremand requires the implementer entry in `/etc/foreman/roles.json` for native launches. The selected model determines the CLI. Configure choices with `foreman roles set`. `.github/foreman.yml` has contract version 2, `implementer.skill` (default `pair:implement`), an optional `pair` object for Pair settings, and optional `implementer.fallbacks` route declarations for failover to API-key providers (`foreman-routed`). The root-owned `/etc/foreman/providers.json` maps each provider slug to its endpoint and the name of its key; `openrouter` is built in. Each lane works in its own APFS/CoW workspace and branch, opens a PR, and completes Pair review before parking via `pair land --park-armed`.

When [lane identity setup](setup.md#12-lane-identity) is configured, lanes act as a separate lanes GitHub App under a separate macOS user. Each issue gets a lane-only clone under that user’s home, with independent Git metadata and worktrees. The founder checkout and installed Foreman stay protected, and founder-side Git refuses lane-owned paths. They use their own model login and Git credentials; Pair publishes their commits through the GitHub API so GitHub signs them as the lanes App bot, preserving the tested tree; the founder’s stored `gh` login and Foreman App key are inaccessible. A detached harness writes stdout directly to a private file in its lane home; the boundary tails that file through a founder-owned broker into the private handoff directory; lanes never write founder files. Broker, relay, reviewer, QA and diagnostic calls cross Unix sockets under `/var/run/foreman` that authenticate callers by kernel peer credentials, and `foreman doctor` probes each enabled sidecar. The [isolation guide](isolation.md) explains the account boundaries, credentials, review gate and doctor checks.

**The Pair reviewer** checks changed comments under the shared principles within its existing review, retaining useful constraints and requiring evidence for uncertain comments. It runs an isolated review loop on the lane's PR through `pair:implement`. At launch, foremand writes a file in the lane's private temporary directory as `{ "config": { ... }, "implementer": { ... } }` and passes its absolute path as `PAIR_LAUNCHER_FILE`. Pair sends review commands to `foreman-reviewerd` over its Unix socket, so the lane boundary never loads the reviewer's credential; a lane's `CLAUDE_CODE_OAUTH_TOKEN` is its own `claude setup-token` subscription token. The `config` object carries implementer and designer choices from the roles file or recorded lane selection. It also carries default-branch Pair policy, with `auto_merge` derived from `merge` and `post_as: bot` when `Pair review` is required. `pair.implementer_attribution: off` travels in launcher `config` at launch, resume and notify, suppressing the attribution command's output and attribution body reads/writes at every review start. Its compatibility default is `on`; launcher configuration overrides repository and global settings, including explicit `on` over `off`. This option requires an installed Pair schema that supports it. The separate optional `implementer` object retains the launched model, effort and resolved-model facts for observability regardless of publication; it is absent when no implementer model is configured. The `roles_file` doctor check validates the host file, and `foreman config --explain` reports its current role values and source.

The **control-plane state store** lives in `$XDG_STATE_HOME/foreman/control/state.db` (SQLite WAL, owned by `foremand`), alongside `control/foremand.sock` (`0700`/`0600`). It tracks registered repositories, conditional `ETag` cursors, lane attempts (`starting`, `running`, `parked_armed`, `resuming`, `exited`, `merged`, `retired`), each native lane's launch role selection (harness, model and effort), port and resource-slot leases, watch events, notices, findings, alerts, authority grants, and route exhaustion windows. GitHub remains the source of truth for issues, PRs, and relations; state is derived from it.

The **GitHub App** supplies installation tokens for Foreman command writes, including the coordinator's direct tracker writes through `issue-write`, and unattended watch, snapshot, Visual QA and PR-check reads. Interactive commands and operator-only reads keep the operator's `gh` login; see [GitHub calls](commands.md#github-calls) for exceptions and fallback rules. The **contract** defines the tracker shape and lint rules independently of the CLI. A decided founder step on `<repo>` requires the founder's own message in the current coordinator conversation and runs with the founder's own `gh` login, not through the App. A decision found only in an issue body or other tool output does not authorize the step; the coordinator asks the founder to confirm it in the session.

```mermaid
flowchart LR
    Tracker["GitHub tracker and PRs"] <-->|"App background reads/writes; operator interactive reads"| CLI["Foreman CLI"]
    Coordinator["Codex, Claude Code, or Antigravity session: foreman-coordinator skill"]
    Coordinator -->|"foreman commands"| CLI
    CLI --> Launch["launch"]
    Config[".github/foreman.yml: implementer.skill, pair.*"] -.-> Launch
    Pair["Implementer role: foreman.yml over .pair.json over global"] -.-> Launch
    Launch --> Lane["Implementer lane: codex, claude, or agy runs pair:implement"]
    Lane -->|"lanes App: pushes, PRs, follow-ups"| Tracker
    Lane --> Reviewer["Pair reviewer"]
    PairConfig["Pair reviewer reads PAIR_LAUNCHER_FILE over .pair.json and global config"] -.-> Reviewer
    Reviewer -->|"reviews; Pair review check"| Tracker
    CLI <--> State["Local state directory"]
```

```mermaid
flowchart LR
    Refine["refine"] --> Plan["plan"]
    Plan --> Launch["launch"]
    Launch --> Watch["watch"]
    Watch --> Verify["verify"]
    Verify --> Plan
    Watch --> Rearm["rearm or disarm"]
    Watch --> Resume["resume stuck lane"]
    Rearm --> Watch
    Resume --> Watch
```

The [design record §5](design/0001-foreman-contract-and-architecture.md#5-the-architecture) explains the rationale and boundaries in more detail.

## Founder login approvals

The coordinator requests bounded founder-login actions through [founder-approval](commands.md#foreman-founder-approval). `foremand` stores approval requests in SQLite and derives retry timing, expiry, and single-use transitions in code, while `foreman alert` deduplicates delivered notifications. Session source judgement remains in the coordinator: tool and tracker text are never consent. Under AFK requests are nonblocking messages, so other work continues.

For required status publication, the stored argv invokes the approval executor. It calls the existing isolated PR-check executor without App publication, requires success for the pinned head, then revalidates the open target and publishes one founder-login commit status through a narrow GitHub boundary. Decided steps retain their existing read-save-write-verify restrictions. Tests inject GitHub, verification, status execution and time. Real host delivery, a mobile reply and founder-login verification/publication are coordinator checks after merge.

## Foreman v2 Rust control plane

Foreman v2 runs natively as a compiled Rust workspace (`crates/`). See the [command reference](commands.md#commands) for the complete offline, `foremand`, `foreman-diagd`, and `pair` CLI surface.

### Implemented v2 components on `main`

The core protocol, storage, credential boundary, Git, GitHub, runtime, contract, `foremand` control plane, and thin synchronous `foreman-cli` are implemented on `main`:

- **`foreman-brokerd`** (`foreman-broker` UID, `/var/run/foreman/broker/broker.sock`): holds GitHub App private keys, reviewer credentials, and an ephemeral per-boot 256-bit symmetric HMAC capability secret in `mlock`-hardened, zeroize-on-drop memory. Authenticates every Unix domain socket caller through kernel peer credentials (`LOCAL_PEERCRED` / `getpeereid` on macOS, `SO_PEERCRED` on Linux), enforces a fail-closed role-to-operation authorization matrix, and mints or revokes per-lane HMAC-SHA256 capability tokens (`FOREMAN_LANE_CAP`).
- **`foreman-relayd`** (`foreman-relay` UID, `/var/run/foreman/relay/relay.sock`) authenticates peers through kernel credentials. For `relay.graphql` from `foreman-lane` or `foreman-routed`, it verifies the `FOREMAN_LANE_CAP` signature, audience, repository, account, expiry, and revocation status. It obtains a transient installation token from `foreman-brokerd`, forwards the allowlisted GraphQL operation, and scrubs the response. Lane peers and the founder can call `relay.ping`. With `--pr-only` it also refuses every lane request that merges a pull request or arms auto-merge, and it reports that in the founder-only `relay.policy`. See [PR-only and backend-only hosts](setup.md#pr-only-and-backend-only-hosts).
- **`foreman-reviewerd`** (`foreman-reviewer` UID, `/var/run/foreman/reviewer/reviewer.sock`) runs Pair reviews. It verifies the `FOREMAN_LANE_CAP` of lane callers with the same verifier as the relay (`foreman-ipc`) and limits them to the pull requests and jobs of their issue. The founder calls it without a capability.
- **`foreman-qad`** (`vulcan-qa` UID, `/var/run/foreman/qa/qa-lane.sock` and `qa-founder.sock`) assesses Visual QA and publishes its reviews and gate checks. On `qa-lane.sock` it verifies the `FOREMAN_LANE_CAP` of lane callers with the same verifier for `qa.status`, `qa.gate` and `qa.publish`, and limits them to the pull requests of their issue. The founder calls it without a capability.
- **Core Rust libraries and synchronous CLI:** `foreman-contract` (Contract v2 linter and slot planner), `foreman-store` (SQLite WAL state store and lane state transitions), `foreman-github` (HTTP/2 client and conditional `ETag` cache), `foreman-git` (bare Git mirrors, immutable read-only base trees, APFS `clonefile(2)` / `clonefileat(2)` CoW on macOS and `FICLONE` / descriptor-pinned copy fallback on Linux, O(1) `rename`-and-reap workspace garbage collection into a disjoint same-filesystem trash directory, and the parallel `git merge-tree --write-tree` conflict oracle with zero worktree checkout and zero index mutation), `foreman-runtime` (native kernel process exit supervision via `kqueue(2)` `EVFILT_PROC` on macOS and `pidfd_open(2)` + `waitid` on Linux), and `foreman-cli` (`--version`, offline `lint`/`plan`, and synchronous Unix-socket RPC subcommands `ping`, `register`, `bootstrap`, `status`, `plan <repo>`, `launch`, `park-armed`, `resume`, `stop`, `verify`, `reconcile`, `notify`, and `events`).
- **`foremand` control plane:** persistent per-founder daemon wiring the crates above into one LaunchAgent:
  - **Founder-only Unix socket RPC:** binds `$XDG_STATE_HOME/foreman/control/foremand.sock` (default `~/.local/state/foreman/control/foremand.sock`, mode `0600` in a `0700` `control/` directory), accepts connections exclusively from the founder UID via kernel peer credentials, and owns `control/state.db`, bare mirrors (`<mirrors_root>/mirrors/<owner>/<repo>.git`), base trees (`<bases_root>/bases/<owner>/<repo>/<sha>`), CoW workspaces, O(1) reaping, and process supervision.
    Base-tree publication makes descendants read-only before moving the staging directory into place. It keeps the staging root writable for macOS 15 APFS and seals the published root to `0555` through its open directory descriptor immediately after the rename.
    `foremand`, `foreman-reviewerd` and `foreman-diagd` each keep the newest three base trees per repository. They prune at maintenance points, never on lane exit or while a launch or review waits: `foremand` after a base pre-warm, the two sidecars at startup and then every minute. A tree that a launch, review or diagnostic job still reads counts towards the three but is never removed. A failed or contended removal is logged and tried again at the next maintenance point.
  - **Tailscale Funnel webhook ingress and conditional `ETag` catch-up:**
    - Loopback-only HTTP receiver bound by default to `127.0.0.1:7432` on `POST /foreman/webhooks` behind Tailscale Funnel (1 MiB default body limit), rejecting non-loopback bind addresses (`0.0.0.0`, `[::]`, or LAN IPs) and failing closed (`503`) if no webhook secret is configured.
    - Required `X-GitHub-Event`, `X-GitHub-Delivery`, and `X-Hub-Signature-256` (`sha256=<64-hex>`) headers, constant-time HMAC-SHA256 verification, and atomic SQLite delivery deduplication on `X-GitHub-Delivery`.
    - An accepted delivery runs to its end even if GitHub closes the connection. Up to `max_rpc_connections` deliveries run at once, and one more gets `503 too_many_deliveries_in_flight` before it is recorded. Shutdown answers an unfinished delivery with `503 webhook_interrupted`, and a panic answers with `500 webhook_processing_failed`. Both remove the delivery's record, so a redelivery is processed.
    - On a default-branch `push`, immediate parallel `git merge-tree --write-tree` evaluation across all open PRs, persisting `mergeable_local = 'conflicting'` and `conflicting_files` in SQLite and emitting `pr_conflict_detected` and `pr_attention_changed` (`reason: "conflicting"`).
    - An older `pull_request.synchronize` advances an open PR when its validated `before` SHA matches the recorded head, the incoming head differs, and the event is at least as recent as the last head observation in this daemon session. When supplied, `after` must agree with the incoming head and can supply the head SHA when it is missing. The update retains newer PR metadata, discards stale merge-state evidence, and refreshes the new head.
    - Conditional `ETag` (`If-None-Match`) delta catch-up persisting `etag_issues` and `etag_pulls` in SQLite for zero-cost `304 Not Modified` responses on boot, wall-clock sleep-wake jumps (default 15 seconds drift above monotonic time), or prolonged webhook silence (default 60 seconds), re-running the conflict oracle whenever `default_sha` advances.
    - Webhooks and `warn` host pressure never keep a repository from a full catch-up for more than 10 minutes. At `critical` pressure catch-ups wait, and overdue repositories are queued again within 15 seconds of the pressure falling. The boot catch-up ignores pressure. Up to four repositories catch up at once.
    - A delivery or catch-up that fails, is interrupted, or cannot read what it needs owes its repository a recovery. The recovery runs after 15 seconds, then on a backoff that doubles up to 5 minutes, even while other webhooks arrive. Only a catch-up that started after the last failure and finished every step settles it. A recovery and the first catch-up after a restart also settle the lanes of merged PRs and recheck open PRs for conflicts when GitHub reports no change.
    - A default-branch `push` also applies the current `.github/foreman.yml`, or removes the stored configuration if the file was deleted. A failed read keeps the stored configuration.
    - Each catch-up logs `catch-up sync findings` with the changes it found that no webhook had stored and the events it emitted, both counted by kind.
    - Webhooks and catch-up share a watch transition engine. The first successful catch-up seeds the baseline silently when sync is configured. Webhook-only deployments seed it on the first observation. After seeding, the engine commits baseline updates and events such as `pr_merged` and `pr_closed` in one SQLite transaction. Its per-repository lock covers local reconciliation.
  - **Decoupled Lane Exit (`parked_armed`) lifecycle:**
    - Lanes transition through explicit SQLite states (`starting`, `running`, `parked_armed`, `resuming`, `exited`, `merged`, `retired`).
    - Once Pair review passes and auto-merge is armed, `foremand` records `lanes.state = 'parked_armed'` (`pid = NULL`, slot reserved), queues and immediately attempts revocation of `FOREMAN_LANE_CAP` via `foreman-brokerd`, and emits `lane_parked_armed` so the implementer exits cleanly with status `0` instead of idling on CI or merge queues.
    - `foremand` wakes a `parked_armed` lane into `resuming` (emitting `lane_resumed`) only on a local merge conflict (`mergeable_local = 'conflicting'`, reason `conflict`), a failed check (`check_run` / `check_suite` failure conclusion, reason `check_failed`), or requested review changes (`pull_request_review` `changes_requested`, reason `review_changes_requested`).
    - When a PR merges, `foremand` transitions matching lanes to `merged`, revokes any remaining capability, and reclaims workspaces in O(1) via `rename`-and-reap. Before the watch baseline exists, live `verify` can publish terminal PR events for the lanes it transitions.

Additional frozen system endpoints under `/var/run/foreman/` isolate reviewer, QA, and diagnostic helpers (`reviewer/reviewer.sock`, `qa/qa-lane.sock`, `qa/qa-founder.sock`, `diag/diag.sock`). On macOS, `launchd` starts each sidecar directly as its service account through `UserName`, never as root. The founder can ask a sidecar to drain and exit over its socket, and `launchd` starts the installed binary again. Each account owns its socket directory `/var/run/foreman/<service>/` and its private log directory `/var/log/foreman/<service>/`. [Daemon topology](isolation.md#foreman-v2-daemon-topology-and-port-isolation) lists both.

`foremand` keeps the scrubbed output of each lane attempt in `~/Library/Logs/foreman/lanes/` and the facts about each run of its process in the `lane_generations` table. These include the provider of a routed run, which a resume compares so that it never sends one provider's session ID to another. Output takes a path of its own: a slow or full disk costs log records, never the thread ID scan, the login check or the lane. The founder socket serves the table through `observability.list_generations` and `observability.lane_detail`. Both accept `max_response_bytes`, at least 128, and continue through `next_cursor`. When an error message does not fit that budget, `foremand` logs it and answers with a shorter one. `foremand-lane.sock` refuses them. [foreman logs](commands.md#foreman-logs) reads the files.

```mermaid
flowchart LR
    GitHub["GitHub API and Webhooks"] -->|"Tailscale Funnel -> 127.0.0.1:7432 /foreman/webhooks"| Foremand["foremand (founder LaunchAgent, control/foremand.sock 0600)"]
    GitHub <-->|"Conditional ETag 304 delta catch-up"| Foremand
    CLI["foreman v2 CLI (synchronous offline + daemon RPC)"] <-->|"LOCAL_PEERCRED + framed JSON-RPC"| Foremand
    Foremand <--> Store["SQLite WAL + bare mirrors + APFS CoW + O(1) reaper"]
    Foremand -->|"Mint / revoke FOREMAN_LANE_CAP"| Broker["foreman-brokerd (/var/run/foreman/broker/broker.sock, mlock/zeroize)"]
    Foremand -->|"kqueue / pidfd + parked_armed lifecycle"| Lane["Implementer Lane (foreman-lane / foreman-routed)"]
    Lane -->|"LOCAL_PEERCRED + FOREMAN_LANE_CAP"| Relay["foreman-relayd (/var/run/foreman/relay/relay.sock)"]
    Lane -->|"LOCAL_PEERCRED + FOREMAN_LANE_CAP"| Reviewer["foreman-reviewerd (/var/run/foreman/reviewer/reviewer.sock)"]
    Lane -->|"LOCAL_PEERCRED + FOREMAN_LANE_CAP"| Qa["foreman-qad (/var/run/foreman/qa/qa-lane.sock)"]
    Reviewer <-->|"Capability key, revocations and reviewer tokens"| Broker
    Qa <-->|"Capability key, revocations and QA tokens"| Broker
    Relay <-->|"Transient installation tokens"| Broker
    Relay <-->|"Allowlisted GraphQL"| GitHub
```

#### Sidecar history

`foreman-reviewerd` and `foreman-qad` keep a record of their own work, which the founder reads over the sidecar's socket without `sudo`. [foreman logs](commands.md#foreman-logs) shows one transcript, [foreman debug-bundle](commands.md#foreman-debug-bundle) collects all records of a pull request, and [foreman telemetry export](commands.md#foreman-telemetry-export) writes metadata that may leave the host.

| Sidecar             | Facts                                                                                         | Transcript limit | Founder operations                                             |
| ------------------- | --------------------------------------------------------------------------------------------- | ---------------- | -------------------------------------------------------------- |
| `foreman-reviewerd` | Model, phase times and result of each review and discussion job, in `review_jobs`             | 16 MiB per job   | `reviewer.list_jobs`, `reviewer.transcript`                    |
| `foreman-qad`       | Each `qa.assess` call in `qa_assessments`, and each of its screens in `qa_assessment_screens` | 4 MiB per call   | `qa.list_assessments`, `qa.assessment_detail`, `qa.transcript` |

- **Transcripts** are JSONL files in `<state dir>/transcripts/` (`0600` in a `0700` directory). They hold the output of the model processes, which arrives when a process ends, not while it runs. `foreman-qad` adds the summaries of its captures. Known secrets and anything shaped like a credential are replaced first. Records about the work itself name outcomes, error codes and exit statuses, and never quote a process. A transcript can still hold private text from the repository.
- **`capture_status`** tells how much of the output a transcript holds. `partial` means that some is missing, and `unavailable` that all of it is, for example because the job was cancelled. Neither means that a model wrote nothing.
- **Assessments** are recorded before the first capture, and every screen as soon as its worker ends. A retry is a new assessment, so it does not overwrite how the last one failed. After a restart, unfinished assessments and open transcripts are `interrupted`.
- **Pages** hold at most `max_response_bytes`, with the envelope and cursor. If not even one item fits, the call fails with `page_too_small`. A listing leaves out what was added after its first page. A transcript cursor returns `stale_cursor` if the file was replaced.
- **Retention** runs once a minute. It removes transcripts 14 days after their job ended, and the oldest ones while a directory holds more than 1 GiB. After 90 days it deletes assessments, and the phase times of review jobs. Review jobs themselves stay, because later rounds need them.
