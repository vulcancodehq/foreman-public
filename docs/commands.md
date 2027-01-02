# Command reference

## Commands

The native Rust `foreman` CLI (`crates/foreman-cli`) is a thin, synchronous binary (no async runtime) with `<5ms` cold-start latency. Local commands (`context`, `routes`, `skills`, `ci-profile`, `upgrade`, offline `lint`/`state`/`plan`/`config`, and `check` without `--publish` except `list` and `show`) run with no daemon. Control-plane commands communicate with `foremand` over a founder-only Unix domain socket. `run-diagnostic` connects to `foreman-diagd` and `relay-gh` connects to `foreman-relayd`. `logs review`, `logs qa`, `debug-bundle` and `telemetry export` also connect to `foreman-reviewerd` or `foreman-qad`.

Top-level `-v`, `-V`, or `--version` prints the CLI, contract, and supported snapshot format versions (add `--json` for `version`, `contract`, and `snapshotFormats`). Pass `-h` or `--help` on the root binary or any subcommand for usage.

### Global options and socket resolution

```sh
foreman [--json] [--socket <PATH>] [--timeout-ms <MS>] <COMMAND> [ARGS...]
```

- `--json` — emit structured JSON on stdout (valid globally on every subcommand and with `--version`).
- `--socket <PATH>` — override the `foremand` Unix domain socket path.
- `--timeout-ms <MS>` — unary RPC read/write timeout in milliseconds (`1..=3600000`, default `30000`; `stop --grace-ms` extends the read timeout automatically when `--timeout-ms` is omitted; streaming `events` uses no read timeout).

Control-plane connections verify via kernel peer credentials (`LOCAL_PEERCRED` / `getpeereid` on macOS, `SO_PEERCRED` on Linux) that `foremand`'s UID matches the caller's effective UID. Socket resolution fails closed if no override or absolute state root is available:

1. `--socket <PATH>`
2. `FOREMAN_SOCKET` environment variable
3. `$XDG_STATE_HOME/foreman/control/foremand.sock` (when `XDG_STATE_HOME` is absolute)
4. `$HOME/.local/state/foreman/control/foremand.sock` (when `HOME` is absolute)

Exit status follows the Foreman CLI contract:

| Exit | Meaning                                                                                                                                      |
| ---- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `0`  | Success (including `--help`, `--version`, clean read-only queries, and accepted previews/writes)                                             |
| `1`  | Findings or refusal (lint errors, `invalid` derived state, owed `reconcile` actions, `doctor` failures, authority denials, tracker refusals) |
| `2`  | Usage error or runtime/transport failure (usage errors write stderr only; runtime errors under `--json` also emit `{"error":…,"exit":2}`)    |

### Command table

| Group       | Command                                       | Mode          | Writes / side effects                                                                      | Dry run     |
| ----------- | --------------------------------------------- | ------------- | ------------------------------------------------------------------------------------------ | ----------- |
| Setup       | [init](#foreman-init)                         | Daemon RPC    | Creates missing contract labels via `foremand` (`FOREMAN_GITHUB_TOKEN`) and registers repo | `--dry-run` |
| Setup       | [register](#foreman-register)                 | Daemon RPC    | Registers or updates repository metadata and config in `foremand` SQLite                   | None        |
| Setup       | [doctor](#foreman-doctor)                     | Local + RPC   | Read-only probes                                                                           | Read-only   |
| Setup       | [skills](#foreman-skills)                     | Offline       | Installs host-specific Foreman skills or checks their status                               | `--dry-run` |
| Setup       | [roles](#foreman-roles)                       | Offline       | `show` reads `/etc/foreman/roles.json`; `set` writes it through the root roles helper      | `--dry-run` |
| Setup       | [upgrade](#foreman-upgrade)                   | Local + RPC   | Installs releases, refreshes root helpers and unedited sidecar LaunchDaemon plists         | `--dry-run` |
| Setup       | [ping](#foreman-ping)                         | Daemon RPC    | None; checks `foremand` liveness                                                           | Read-only   |
| Setup       | [config](#foreman-config)                     | Offline / RPC | None; validates and explains `.github/foreman.yml`                                         | Read-only   |
| Setup       | [ci-profile](#foreman-ci-profile)             | Offline       | None; parses `.github/workflows/*.yml` locally                                             | Read-only   |
| Setup       | [lint](#foreman-lint)                         | Offline / RPC | None; checks tracker or fixture/snapshot against Contract v2                               | Read-only   |
| Setup       | [context](#foreman-context)                   | Offline       | None; detects local git checkout/origin and reads bounded `--args-file`                    | Read-only   |
| Setup       | [routes](#foreman-routes)                     | Offline       | None; resolves host routes, skill locations and plugin enablement                          | Read-only   |
| Main loop   | [bootstrap](#foreman-bootstrap)               | Daemon RPC    | Labels its `hc` terminal with `--startup` (best effort); otherwise none                    | None        |
| Main loop   | [state](#foreman-state)                       | Offline / RPC | None; derives per-issue workflow state                                                     | Read-only   |
| Main loop   | [refine](#foreman-refine)                     | Offline / RPC | `--apply`, `--refresh`: GitHub; `--brief-file`, some offline subcommands: local            | `--dry-run` |
| Main loop   | [plan](#foreman-plan)                         | Offline / RPC | None; computes ready queues, parallel batches, and refinement candidates                   | Read-only   |
| Main loop   | [launch](#foreman-launch)                     | Daemon RPC    | Provisions CoW workspaces, mints lane capabilities, and spawns implementer lanes           | `--dry-run` |
| Main loop   | [park-armed](#foreman-park-armed)             | Daemon RPC    | Transitions lane to `parked_armed` and revokes `FOREMAN_LANE_CAP`                          | None        |
| Main loop   | [events](#foreman-events)                     | Daemon RPC    | None; replays persisted events and streams live push events                                | Read-only   |
| Main loop   | [verify](#foreman-verify)                     | Daemon RPC    | Marks lanes merged or retired, revokes tokens, and reclaims workspaces in O(1)             | `--dry-run` |
| Main loop   | [reconcile](#foreman-reconcile)               | Daemon RPC    | None; lists owed reconciliation actions from SQLite state                                  | Read-only   |
| Main loop   | [exec](#foreman-exec)                         | Daemon RPC    | Acquires a resource slot lease, runs command with heartbeats, and releases on exit         | None        |
| Supervision | [status](#foreman-status)                     | Daemon RPC    | None; global or single-repo daemon status, lanes, notices, and webhook stats               | Read-only   |
| Supervision | [lanes](#foreman-lanes)                       | Daemon RPC    | None; lists active or all implementer lanes for a repository                               | Read-only   |
| Supervision | [logs](#foreman-logs)                         | Local + RPC   | None; shows scrubbed lane, review or QA output, or a daemon's log                          | Read-only   |
| Supervision | [debug-bundle](#foreman-debug-bundle)         | Local + RPC   | Creates a new private directory with local records; changes no daemon state                | None        |
| Supervision | [telemetry export](#foreman-telemetry-export) | Daemon RPC    | None, or creates the new file `--out`; prints metadata records                             | Read-only   |
| Supervision | [stop](#foreman-stop)                         | Daemon RPC    | Signals lane process group and revokes capability token                                    | `--dry-run` |
| Supervision | [resume](#foreman-resume)                     | Daemon RPC    | Wakes a `parked_armed` or `exited` lane and spawns a resumed run                           | `--dry-run` |
| Supervision | [retire](#foreman-retire)                     | Daemon RPC    | Retires a lane cleanly under founder or `recovery-followup` authority                      | `--dry-run` |
| Supervision | [notify](#foreman-notify)                     | Daemon RPC    | Persists an operator/coordinator notice and broadcasts `notice_emitted`                    | `--dry-run` |
| Supervision | [handover](#foreman-handover)                 | Daemon RPC    | None; generates structured coordinator handover Markdown and JSON                          | Read-only   |
| Supervision | [recovery-prompt](#foreman-recovery-prompt)   | Daemon RPC    | None; generates concise post-compaction recovery prompt                                    | Read-only   |
| Supervision | [run-diagnostic](#foreman-run-diagnostic)     | Sidecar RPC   | Runs bounded diagnostic command on `foreman-diagd` (`diag.sock`)                           | None        |
| Lane        | [relay-gh](#foreman-relay-gh)                 | Sidecar RPC   | Runs allowlisted reads and writes in the lane's GitHub repository                          | None        |
| Governance  | [authority](#foreman-authority)               | Daemon RPC    | `show`/`check`/`readiness` read-only; `role`/`grant`/`update`/`revoke` write SQLite        | `--dry-run` |
| Governance  | [capacity](#foreman-capacity)                 | Daemon RPC    | None; shows governor pressure, quotas, and active route exhaustions                        | Read-only   |
| Governance  | [capacity-clear](#foreman-capacity-clear)     | Daemon RPC    | Clears active route exhaustion marks (`--founder` required)                                | `--dry-run` |
| Governance  | [quota](#foreman-quota)                       | Daemon RPC    | `list` read-only; `set` updates per-repo lane/build quotas and weights                     | None        |
| Governance  | [route-exhaust](#foreman-route-exhaust)       | Daemon RPC    | Records a route exhaustion window in `foremand`                                            | None        |
| Governance  | [alert](#foreman-alert)                       | Daemon RPC    | `--list`/`--check` read-only; record/delivered updates deduplicated alert state            | `--dry-run` |
| Governance  | [founder-notice](#foreman-founder-notice)     | Daemon RPC    | Lists, records, or acknowledges structured founder notices                                 | `--dry-run` |
| Governance  | [founder-approval](#foreman-founder-approval) | Daemon RPC    | `--list`/`--check` read-only; requests or transitions founder approval lifecycle           | `--dry-run` |
| Governance  | [finding](#foreman-finding)                   | Daemon RPC    | `--list` read-only; records non-blocking coordinator finding in SQLite                     | None        |
| Tracker     | [issue-write](#foreman-issue-write)           | Daemon RPC    | Creates, edits, appends decisions/questions, migrates, closes, or reclassifies issue       | `--dry-run` |
| Tracker     | [issue-intake](#foreman-issue-intake)         | Daemon RPC    | Files or links cross-repository dependency under `organization-issue-intake` grant         | `--dry-run` |
| Tracker     | [decide](#foreman-decide)                     | Daemon RPC    | Answers an identified decision question and updates `needs: decision` gate                 | `--dry-run` |
| Tracker     | [hold](#foreman-hold)                         | Daemon RPC    | Links local blocker and records dated coordinator hold decision                            | `--dry-run` |
| Tracker     | [design](#foreman-design)                     | Daemon RPC    | Default read-only report; `--file` or `--adopt` writes design issue and blocker link       | `--dry-run` |
| Tracker     | [pr-ready](#foreman-pr-ready)                 | Daemon RPC    | Marks draft PR ready for review after Pair review succeeds on head                         | `--dry-run` |
| Tracker     | [pr-close](#foreman-pr-close)                 | Daemon RPC    | Closes superseded PR under founder or `pr-closure` authority                               | `--dry-run` |
| Tracker     | [rearm](#foreman-rearm)                       | Daemon RPC    | Re-arms GitHub auto-merge on eligible open pull requests                                   | `--dry-run` |
| Tracker     | [disarm](#foreman-disarm)                     | Daemon RPC    | Disables auto-merge on approval-gated or late-conflicting pull requests                    | `--dry-run` |
| Tracker     | [measure](#foreman-measure)                   | Daemon RPC    | Issues/claims performance tickets, imports observations, verifies, or refreshes PRs        | `--dry-run` |
| Tracker     | [check](#foreman-check)                       | Local + RPC   | `keygen`: local key; `schedule`/`cancel --publish`: comment; others read-only              | Default     |
| Reporting   | [activity](#foreman-activity)                 | Daemon RPC    | None; summarizes bounded lane and event activity over a time window                        | Read-only   |
| Reporting   | [project-sync](#foreman-project-sync)         | Daemon RPC    | Syncs derived issue states to a GitHub ProjectV2 board via GraphQL                         | `--dry-run` |

### GitHub calls

The control plane uses `crates/foreman-github` for GitHub API calls. `foremand` authenticates control-plane reads and tracker writes with `FOREMAN_GITHUB_TOKEN` (or `--github-token-env <VAR>`) and keeps SQLite (`control/state.db`) synchronized through two complementary channels:

- **Tailscale Funnel webhooks:** `foremand` binds a loopback-only HTTP receiver (`127.0.0.1:7432`, `POST /foreman/webhooks`, 1 MiB body limit), verifies `X-Hub-Signature-256` in constant time, deduplicates on `X-GitHub-Delivery`, updates SQLite state, and runs parallel `git merge-tree --write-tree` conflict detection on every default-branch push.
- **Conditional `ETag` catch-up:** On boot, wake-from-sleep jumps, or webhook silence, `foremand` issues HTTP/2 conditional requests with persisted `If-None-Match` ETags (`etag_issues`, `etag_pulls`), taking zero rate-limit cost on `304 Not Modified` responses. `plan`, `reconcile`, `refine next`, `refine brief` and `handover` wait for the repository's startup sync when they are scoped to a goal, because the goal depends on issue relations. They also wait while a later sync reads the relations of issues that opened during it. Without a goal they answer at once from local state. `foreman register` and `foreman init` start the first sync of a new repository at once, and commands wait for it as for a startup sync. When a GitHub rate limit pauses background catch-up, commands stop waiting for queued or running initial syncs and use the existing local state, and the queued syncs run after the quota resets.

Changes that `foremand` makes itself wait for neither channel. It works out readiness, refinement candidates and PR attention again as soon as a lane starts, parks, resumes or exits, a launch or resume fails, or a `verify` or a writing `tracker.*`, `refine.*` or `measure.*` command ends. That includes a command that fails part-way, but not a dry run. When GitHub's webhooks for those changes arrive, they add no second event.

Rate-limit telemetry is tracked per bucket (`core`, `graphql`) and surfaced in `bootstrap` and `status` (`rate_limits`, `rate_limit_alert` watch events). `foreman-brokerd` mints scoped installation tokens in `mlock`-hardened memory. `foreman-relayd` handles allowlisted GraphQL and GitHub CLI requests and scrubs token values from responses to lanes.

### Output formats

[Output formats](../contract/CONTRACT.md#12-output-formats) are versioned independently of the tracker contract and snapshot format. The [command result schemas](../contract/schema/command-results.schema.json) define JSON results under `$defs`, the [v2 watch event schema](../contract/schema/watch-event.schema.json#/$defs/event-envelope) defines `events --json` NDJSON entries, and the [command error schema](../contract/schema/command-error.schema.json) defines error envelopes (`{"error": "...", "exit": 2, "code": "..."}`), where `exit` is `1` for a finding or conflict and `2` for a runtime failure, and `code` is optional. Synthetic [examples](../contract/examples/output-formats.json) illustrate the shapes.

Every mutating command supporting `--dry-run` emits boolean `dry_run` on both preview (`true`) and live (`false`) JSON results.

---

### Setup & diagnostics

#### foreman init

```sh
foreman init <REPO> [--cwd <PATH>] [--default-branch <BRANCH>] [--area <NAME>...] [--dry-run] [--json]
```

Idempotently creates missing contract labels via `foremand` (`repo.init`) and registers `<REPO>` in SQLite. Pass repeatable `--area <NAME>` for `area:` labels, optional `--cwd <PATH>` to record the local checkout path, and `--default-branch <BRANCH>` to set the branch name. `--dry-run` previews without writing to GitHub or SQLite. Exits `1` if initialization reports failures.

#### foreman register

```sh
foreman register <REPO> [--checkout-path <PATH_OR_URL>] [--default-branch <BRANCH>] [--default-sha <SHA>] [--config <PATH>] [--config-sha <SHA>] [--json]
```

Registers or updates `<REPO>` in `foremand` (`repo.register`). `--config <PATH>` uploads a local `.github/foreman.yml` file. Omitted optional fields preserve existing daemon metadata and sync cursors.

#### foreman doctor

```sh
foreman doctor [--strict] [--run-dir <PATH>] [--skip-tailscale] [--skip-seatbelt] [--json]
```

Runs native diagnostics covering:

1. **Control plane (`control_plane`):** `<state>/control` permissions (`0700`, fail-closed ancestors), `foremand.sock` (`0600`, founder UID `LOCAL_PEERCRED`), `ping`/`status`, and `foremand-lane.sock` when present. The `github_sync` check reads `github_sync_configured` from `status`. A value of `false` fails even without `--strict`. [Configure the token](setup.md#4-create-and-install-the-github-app-identity) and restart the LaunchAgent. An older daemon that omits the field triggers a warning to restart `foremand` on the installed version. If status is unavailable, the check skips. On a [PR-only host](setup.md#pr-only-and-backend-only-hosts), `pr_only` fails unless `foreman-relayd` confirms the policy. With `disable_visual_qa`, `visual_qa` reports that Visual QA is off on purpose, and fails if auto-merge needs it. The `recent_launch_failures` check warns about pre-spawn launch failures in the last 24 hours. It reports the count, the latest issue and its cause when available, points to `foreman lanes <REPO> --all` and `foreman reconcile <REPO>`, and skips when the status summary is unavailable. On macOS, `launchd_process_type` reads the installed Foreman LaunchAgent and sidecar LaunchDaemon XML plists directly. It warns if a plist specifies `ProcessType` `Background` or cannot be read or parsed.
2. **Security sidecars (`sidecars`):** `--run-dir` (default `/var/run/foreman`) ownership/mode and live kernel-credential probes of `broker/broker.sock`, `relay/relay.sock`, `reviewer/reviewer.sock`, `qa/qa-lane.sock`, `qa/qa-founder.sock`, and `diag/diag.sock` below it. With `disable_visual_qa` set in `foremand`, the two `qa/` probes are skipped. On macOS, `rundir` checks the root-owned rundir helper and the [runtime and log directories](setup.md#runtime-and-log-directories). `sidecar_launchd` checks each installed sidecar LaunchDaemon. It warns if the plist is not a `root:wheel` file with mode `0644` in a trusted directory, if `UserName` is missing or is not the existing service account, if either log path is outside the private `/var/log/foreman/<service>/` directory, or if it passes through a symlink, an untrusted directory or a file that is not regular or has more than one link. A log file that does not exist yet passes. It skips when no sidecar LaunchDaemon is installed.
3. **Host pressure & governor (`pressure`):** zero-subprocess CPU and VM pressure sampling cross-checked against `foremand`'s governor caps and route exhaustions.
4. The **Tailscale Funnel check (`webhooks`)** reads `foremand` webhook stats and checks `tailscale funnel status --json` for a public `/foreman/webhooks` handler that proxies to `http://<bind>/foreman/webhooks` (skip with `--skip-tailscale`). A wrong or unreadable target produces a warning with the expected target and a repair command. For the default bind, run `tailscale funnel --bg --set-path /foreman/webhooks http://127.0.0.1:7432/foreman/webhooks`.
5. **APFS CoW storage (`filesystem`):** verifies `mirrors_dir` and `bases_dir` permissions and CoW filesystem support. The `lane_root_access` check verifies in-process that the primary and any installed routed user can traverse `workspaces_dir` and read `mirrors_dir`, `bases_dir` and their code directories. It checks paths, ownership, modes and ACLs and runs one `sudo -n -u <lane-user> -- /usr/bin/env -- …` command per installed lane account, which verifies the stop helper with `/bin/kill -l` without sending a signal and collects the facts for `lane_environment` (item 8). For the routed account, the same `sudo` call runs the helper through `foremand lane-exec`, which first checks the account's `model-env.json`: mode `0600`, owner, no symlink, and a JSON object that repeats no key and holds no primary credential. The file may be absent unless the roles file has provider routes. It must then set the key of each route's provider. When both routes share one account, doctor checks the file only if there are provider routes. The check fails when `foremand` is not installed beside `foreman`. The check stops at the first problem and names the file or key, never a value. An absent routed user passes this check when the primary user meets the requirements and the roles file has no provider routes. With provider routes, it fails. It skips when `foremand` is unreachable or lanes do not use `restricted_users`. The `lane_caches` check verifies configured `caches_dir` and installed per-account toolchain cache directories (`0711` account roots and lane-owned non-group/other-writable subdirectories) for ownership, permissions and symlink safety. It verifies only the primary account directory when both routes name the same user. It skips when `caches_root` is unconfigured or `foremand` is unreachable, and passes `--strict` when an optional routed account is absent. On macOS, `spotlight_indexing` inspects deduplicated `workspaces_dir`, `mirrors_dir`, `bases_dir`, `trash_dir`, configured `caches_dir`, and any existing `.worktrees` directory under registered repositories' `checkout_path` using read-only Metadata APIs with a 250 ms deadline, warning with `System Settings → Spotlight → Search Privacy` remediation when indexing is active, passing when excluded or volume indexing is disabled, and skipping on indeterminate results or non-macOS without failing `--strict`.
6. The **Lane Pair plugins check (`plugins/lane_pair`)** reads the last [`foreman upgrade`](#foreman-upgrade) result from `<state>/lane-pair.json` in-process. It fails when the record is missing, belongs to another release, omits an existing lane account reported by `foremand`, or lists a failed lane plugin step. It skips when `foremand` is unreachable or lanes do not use `restricted_users`.
7. The **Lane GitHub CLI wrapper check (`sidecars/lane_gh_wrapper`)** uses the same record as `lane_pair`. It requires a record for the installed release with `gh_wrapper_checked` set, every existing lane account listed, and no failed `gh-wrapper@<lane-user>` steps for those accounts. It uses the same skip conditions as `lane_pair`. Run `foreman upgrade` to repair either check or `foreman upgrade --check` to inspect the lane accounts now.
8. **macOS Seatbelt write-fence (`sandbox`):** checks that `/usr/bin/sandbox-exec` is executable and renders a write-fence profile without starting a subprocess (emits `skip` on Linux; skip with `--skip-seatbelt`). The `lane_environment` check reports the environment of each installed lane account from the `sudo` call of `lane_root_access`. It warns about a `~/.zshenv` with commands, a missing UTF-8 locale, a cache directory or existing toolchain directory that the account cannot use, `seatbelt_write_fence` without `caches_root`, and an untrusted or incomplete [PF anchor](setup.md#lane-network-egress). With the write-fence on, it also runs `sandbox-exec` as the lane user and fails if that does not work, unless `--skip-seatbelt` is set. It skips when no restricted lane account can be probed, and ignores an absent routed user.
9. The **roles file check (`roles/roles_file`)** reads `/etc/foreman/roles.json` directly. It warns when the file is absent or any of `implementer`, `designer`, `reviewer` and `qa` are unset or invalid (`qa` only while Visual QA is on). The `implementer` can have native entries, provider routes or both. The check fails on an untrusted or invalid file, and on a provider route whose provider is not defined. It also warns about each provider route without `context_window_tokens`, `auto_compact_window_tokens` or `max_output_tokens` and names the unset fields. A passing check reports the file revision. See the [roles file setup](setup.md#roles-file).
10. The **leftover role keys check (`roles/leftover_role_keys`)** warns about retired role settings in machine and founder Pair files and the reviewer and Visual QA daemon configs. It lists each path and key once. An untrusted or invalid Pair config also warns. See the [roles file setup](setup.md#roles-file).
11. The **providers file check (`roles/providers_file`)** reads `/etc/foreman/providers.json` directly. It passes when the file is absent, which leaves only the built-in `openrouter` provider, or when it is trusted and valid. It fails on an untrusted or invalid file. See the [providers file setup](setup.md#providers-file).
12. The **workflow publication check (`sidecars/workflow_publication`)** compares the policy of `foreman-relayd` with the answers of the sidecar probes. Its detail starts with one of these states:
    - `disabled`: the relay enables [workflow publication](setup.md#workflow-file-publication) for no repository. The check passes, also with `--strict`.
    - `locally_ready`: every local condition holds for the listed repositories. The check passes, also with `--strict`, and adds `externally_unverified` with the GitHub settings that only the founder can audit.
    - `incompatible`: the check fails and names each problem and its fix. When only some repositories are affected, it lists the others as `locally_ready`.

    An enabled repository needs `workflow_claims_supported: true` from the broker, relay, reviewer and, while Visual QA is on, both QA sockets. It must be in the broker's `workflow_app_repos`, and may set `allow_tier2` only on a relay with `pr_only`. The broker's `permissions.lane` must not set `actions` above `read`. An unreadable relay policy or an unknown `policy_version` also fails. `permissions.lane` must never include `workflows`: that fails on every host, even while publication is disabled or the relay is unreachable. Otherwise the check skips when `sidecar_relay` did not pass. On a disabled host it also skips when the broker reports no lane permissions.

On macOS, `launchd_process_type` also inspects the installed `com.vulcancodehq.foreman.rundir.plist`. For a lane socket in a direct child of `/var/run/foreman`, `foremand_lane_socket` warns when the boot plist is missing or its root ownership, mode, or contents differ from the expected configuration. If `foremand_socket` fails and the configured lane directory is missing or has drifted, it points to `foreman upgrade` to restore the directory after a reboot, including on the installed version. The `rundir` check verifies the boot job, `/usr/local/libexec/foreman/rundir-helper` and the provisioned directories. The helper and the boot plist must belong to `root:wheel` with modes `0755` and `0644` and no ACL, and nobody else may be able to write to their parent directories. It ignores the directories of sidecar accounts that do not exist. When the lane socket is elsewhere and a sidecar LaunchDaemon is installed, it checks the same files without a lane directory. It also warns if a sidecar LaunchDaemon is installed and `lane_socket_path` cannot be determined. With no sidecar installed, it skips unless the boot plist left behind still runs `foreman` as root or cannot be trusted. It also warns when `lane_socket_path` uses a directory name reserved for a sidecar. With `--strict` these warnings fail.

For a `Background` setting, run `plutil -replace ProcessType -string Interactive <PLIST>` for the `foremand` LaunchAgent, or `sudo plutil -replace ProcessType -string Standard <PLIST>` for a system LaunchDaemon. Run `launchctl bootout <DOMAIN> <PLIST>` if the job is loaded, then `launchctl bootstrap <DOMAIN> <PLIST>` to read the updated manifest. Use `gui/<FOUNDER_UID>` for the LaunchAgent. For a LaunchDaemon, use `system` and run both commands with `sudo`. This repair applies to up-to-date installs as well. If a valid plist is binary, use `plutil -convert xml1 <PLIST>` to convert it to XML.

Exits `0` when all checks pass (or only `warn`/`skip` without `--strict`), `1` on any `fail` (or any `warn` with `--strict`), and `2` on usage or runtime error.

#### foreman skills

```sh
foreman skills install [--host <claude|codex|agy>...] [--source <DIR>] [--dry-run] [--json]
foreman skills status [--host <claude|codex|agy>...] [--source <DIR>] [--json]
```

By default, render each Foreman skill for all three hosts. Repeat `--host` to select a subset. The source defaults to `share/foreman/skills` beneath the executable prefix, then `/opt/homebrew`, then `/usr/local`. Use an absolute `--source` directory with one subdirectory per skill. Each needs a regular `SKILL.md`. Symlinks, traversal, special files and malformed host blocks fail validation before publication.

The installer stages each render in `<state>/rendered-skills/<host>` and swaps it atomically. State uses absolute `XDG_STATE_HOME` or `~/.local/state`, followed by `foreman`. See [host links](setup.md#3-link-the-coordinator-skill). Only managed renders and links, including legacy links to the packaged skills, are refreshed.

The coordinator's `references/enforcers.md` inventory is used by CI. Host renders omit it.

JSON includes `source`, `dry_run` and `skills[]` with `host`, `skill`, `path`, `target` and `status`. Current skills are `done`, changes are `pending` in read-only mode or `applied` after installation. Operator-owned paths are `refused` with a `fix` and exit `1`. Both `status` and `install --dry-run` avoid writes. Pending changes exit `1` for `status` and `0` for a successful preview.

#### foreman roles

```sh
foreman roles show [--json]
foreman roles set <ROLE> --model <MODEL> [--effort <EFFORT>] [--dry-run] [--json]
foreman roles set implementer --route <NAME> --provider <ID> --model <MODEL> [--effort <EFFORT>]
    [--context-window-tokens <N>] [--auto-compact-window-tokens <N>] [--max-output-tokens <N>] [--dry-run] [--json]
foreman roles unset implementer --route <NAME> [--dry-run] [--json]
```

Read and change the model and effort of the `implementer`, `designer`, `reviewer`, `qa`, `drafter` and `verifier` roles in the root-owned roles file. All three commands run locally. See [Roles file](setup.md#roles-file).

`show` reads `/etc/foreman/roles.json` and prints each role's model, effort and harness, with the file's revision and update time. It lists the implementer, drafter and verifier once per configured harness, and each implementer provider route by name. The harness comes from the model catalogue. A role the file does not set is `unset`. A missing, untrusted or invalid file, or a stored role that this build refuses, exits `2` and names the file and the reason.

`set` validates the role, model and effort before anything runs. Without `--route`, every role needs an exact model catalogue id, and a versioned id or an id with an effort suffix is refused. `designer` accepts only designer models. `reviewer` needs an effort from `low`, `medium`, `high` and `xhigh` that the model supports. `qa` accepts Claude and Codex models with an optional `low`, `medium`, `high` or `xhigh` effort that the model supports. `implementer` and `designer` need an effort when the model has efforts, and refuse one when it has none. A refused request exits `2` and writes nothing. `--dry-run` prints the entry without running the helper and needs no `sudo`. A request over 4 KiB is refused, also on a dry run. A live run starts `sudo -n /usr/local/libexec/foreman/roles-helper` with the request on stdin. The helper updates the selected role entry, increments the revision and sets `updated_at`. A helper refusal exits `2` with its reason. When `sudo` refuses or the helper is not installed, the command prints the exact `sudo` command to run and exits `2`.

`drafter` and `verifier` accept catalogue models that their host's subagent tool can select. Claude uses the `haiku`, `sonnet`, `opus` and `fable` aliases. The roles require a supported effort when the model offers efforts, and refuse an effort for models such as `haiku`. For these two roles, the helper updates the entry for the selected model's harness and preserves the other harness entries. It replaces a legacy single entry whose model is not in the catalogue. Finish `foreman upgrade` with service restarts before setting either role. See [Refinement drafter and verifier](setup.md#refinement-drafter-and-verifier).

`roles set implementer` writes the entry for the model's harness and preserves the other harness entries and provider routes. It replaces a legacy single entry whose model is not in the catalogue. The selection rules for `default`, `primary`, failover and explicit routes are in [Roles file](setup.md#roles-file).

With `--route` and `--provider`, `roles set implementer` writes a named provider route that runs Claude Code, and preserves the harness entries and other routes. It also replaces a legacy single entry whose model is not in the catalogue. Only `implementer` accepts these flags, and the token flags need them. The route name uses lowercase letters, digits and hyphens, and cannot be `claude`, `codex`, `agy`, `primary` or `default`. The provider must be `openrouter` or defined in the [providers file](setup.md#providers-file), which both the command and the helper read. `--model` takes the provider's model id, including `@preset/...`. The optional effort is `low`, `medium`, `high`, `xhigh` or `max`. `--context-window-tokens` is at least 1, `--auto-compact-window-tokens` from 100000 to 1000000, and `--max-output-tokens` from 1 to 128000. Launches select these routes through `governor.route_failover_order` or `--route <NAME>`, and `--route primary` never does. Finish `foreman upgrade` with service restarts before writing one. See [Implementer provider routes](setup.md#implementer-provider-routes).

`roles unset implementer --route <NAME>` removes one provider route through the same helper, and the `implementer` role when no other route remains. Other roles, reserved names and routes that the file does not hold exit `2`. `--dry-run` checks that the route exists and needs no `sudo`.

`show --json` returns `path`, `version`, `revision`, `updated_at`, `roles` and `harnesses`. The `roles` object has all six roles. Each role is `null` when unset or `{model, effort, harness}` with `effort` `null` when the model has none. In `roles`, `implementer`, `drafter` and `verifier` are also `null` when configured for multiple harnesses. When present, `implementer_harnesses` maps each configured implementer harness to its role object. When present, `implementer_providers` maps each provider route name to `{provider, model}` and any configured `effort`, `context_window_tokens`, `auto_compact_window_tokens` and `max_output_tokens`. The `harnesses` object has one `{drafter, verifier}` pair per configured refinement harness, or `{}` when neither role is set. Each entry in the pair is a role object or `null` when unset.

`set --json` returns `dry_run`, `role`, `model`, `effort`, `harness`, `revision` and `updated_at`, the last two `null` on a dry run. For a provider route it adds `route`, `provider` and any token limits that were set, and `harness` is `claude`. `unset --json` returns `dry_run`, `role`, `route`, `revision` and `updated_at`. No command exits `1`. See the [show schema](../contract/schema/command-results.schema.json#/$defs/v2-roles-show), the [set schema](../contract/schema/command-results.schema.json#/$defs/v2-roles-set) and the [unset schema](../contract/schema/command-results.schema.json#/$defs/v2-roles-unset).

#### foreman upgrade

```sh
foreman upgrade [--check | --dry-run] [--release <VERSION>] [--repo <OWNER/NAME>] [--prefix <PATH>] [--releases-dir <PATH>] [--skip-services] [--skip-doctor] [--force] [--json]
```

Upgrades Foreman or repairs the installed release in one command.

1. Checks `foremand` for active `running`/`starting`/`resuming` lanes (refusing with exit `1` unless `--force` is set; ignored if `foremand` is not running).
2. Resolves the published GitHub release via `gh`. It uses the release GitHub marks as `latest` in `--repo` (default `vulcancodehq/foreman`) or the version pinned with `--release <VERSION>`. Before downloads or repairs, it checks that every directory from `/` to `<releases-dir>/<version>/` and every entry in an existing distribution are owned by you or root and writable only by their owner. It refuses symlinks apart from the macOS system aliases for `/var`, `/tmp` and `/etc`. It creates a missing target version directory with mode `0700` beneath the checked directories. The same trust rules apply to an older release passed as `--previous`. A trust failure reports a `fix:` and prevents execution from that release.
3. Downloads the platform native bundle (`foreman-<ver>-<target>.tar.gz`) and distribution bundle (`foreman-distribution-<ver>.tar.gz`) plus their `.sha256` files into an exclusive `0700` staging directory, verifies streaming SHA-256 digests in pure Rust, and rejects absolute or traversing tar entries before extraction.
4. Atomically installs these native binaries (`foreman`, `pair`, `foremand`, `foreman-brokerd`, `foreman-relayd`, `foreman-reviewerd`, `foreman-qad`, `foreman-coordinatord`, `foreman-pane-bridge`, `foreman-diagd`) and `share/foreman/` into `--prefix` (inferred from the running `foreman` binary or `/usr/local`). A release that predates `foreman-coordinatord` or `foreman-pane-bridge` installs without it. Then `roles-helper` refreshes an existing roles helper from the verified bundle unless it is a trusted copy built from the same covered sources. Each root helper prints a digest of its covered sources for `--source-digest`. The upgrade first checks the installed file's owner, group, mode `0755`, ACL and hard links, and runs only a file that passes. A different or missing digest, or a failed check, replaces the helper through `sudo` and checks it again. A release without digests, up to 0.319.0, is compared byte for byte. Initial helper and sudoers setup is manual. On macOS, one `plist-<service>` step per installed sidecar LaunchDaemon replaces a plist only when it matches the previous release's template or the exact 0.318.0 template that started the sidecar as root, and the new template differs. These steps run after `rundir-helper` and `rundir`. If the sidecar directories or their boot job are not ready, no installed sidecar is replaced, restarted or cleaned up. The same applies to a single sidecar whose service account does not exist. The affected `plist-<service>` or `service-<service>` step fails, and the next `foreman upgrade` tries again. Comparison uses parsed plists with the executable path adjusted for `--prefix`. The step reloads a loaded daemon and restores the previous plist if reload fails. If the daemon cannot be started from the restored plist, the step reports an incomplete rollback and prints recovery commands. A plist with local edits reports `differs` and prints commands for updating it by hand. The founder's `foremand` LaunchAgent refresh preserves local settings, including log paths. Foreman prompts for `sudo` when a write or service operation needs root access.
5. Refreshes the packaged Foreman skills for all three hosts (the `foreman-skills` step). A same-version run reads the skills from the checked share directory, including a Homebrew Cellar directory, and skips this step if the skills directory is absent.
6. Extracts the distribution into `--releases-dir` (default `$XDG_DATA_HOME/vulcancode/releases` or `~/.local/share/vulcancode/releases`), verifies it with `install.mjs verify`, links workflow skills via `install.mjs link-skills`, and refreshes Claude Code, Codex, and Antigravity (`agy`) Pair plugins (passing `--previous` when an earlier release is present).
7. Restarts loaded services when installing binaries. On macOS, a sidecar whose plist did not change restarts without `sudo`. The upgrade calls the founder-only `<sidecar>.restart` operation on its socket, the daemon answers, finishes its open requests and exits, and `launchd` starts the new binary. The step succeeds once a process with a new PID answers, and fails if none does within 75 seconds. `foreman-brokerd` restarts first and must also report a new `generation`. No other sidecar has its plist replaced or restarts before that, even when only the other sidecar's plist changed. If the broker does not come back, its plist cannot be replaced, or its directories or service account are not ready, the other sidecars keep their plists, and they and `foremand` keep running as they are. Fix the broker, then run `foreman upgrade --force`. If the release changed the template of a plist that was kept, the next run reports that plist as `differs` and prints the commands that update it by hand, because the earlier template is no longer there to compare with. The same applies to a plist kept for another reason, such as a rolled-back reload. The 0.318.0 templates are still replaced. The upgrade falls back to `sudo launchctl` when the running sidecar does not report `restart_supported` (releases up to 0.319.0), rejects the operation as unknown, cannot be reached on its default socket, or has an installed plist without a `UserName`. Any other refusal fails the step. The fallback and the `foremand` LaunchAgent use `launchctl bootout`, wait for the job to unload, and run `launchctl bootstrap`. This refreshes the managed launch constraints (`managed LWCR`) for the new binary and avoids an `OS_REASON_CODESIGNING` launch failure and the respawn delay after it. A sidecar reloaded by its plist step or by the fallback must answer in the same way before its `service-<service>` step succeeds. The exception is a sidecar that did not answer on its default socket before and whose plist names another one, with `--socket` (`--founder-socket` for `foreman-qad`) or a `--config` file that you can read and that passes the sidecar's own checks on owner, permissions, size and symlinks. If only a private config names the other socket, add the flag to the plist, or the step fails. On Linux, sidecars restart with `sudo systemctl restart`. On macOS, `legacy-sockets` then removes the sockets and lock files that earlier releases left directly in `/var/run/foreman` (`broker.sock`, `relay.sock`, `reviewer.sock`, `qa-lane.sock`, `qa-founder.sock`, `diag.sock` and each `.sock.lock`). It covers only sidecars whose installed plist matches the release, and the root-owned rundir helper does the removal. The helper keeps a socket and its lock file if another process holds the lock, if the socket still accepts connections, or if either is a symlink or another kind of file. If `foremand` is installed, unloaded and unreachable, it starts automatically with `launchctl bootstrap` on macOS or `systemctl --user start` on Linux. A daemon already answering `status` outside the service manager keeps running. Unloaded sidecars are skipped. After starting or restarting `foremand`, the upgrade queries its status to discover the lane accounts. It retries unavailable responses and connection errors up to 6 times, waiting 500 ms before each retry. Each retry probe uses a five-second timeout unless `--timeout-ms` sets one explicitly.
8. Updates the Pair plugins of each lane account that `foremand` reports in `status.lane_users`. A missing primary account fails its `lane-plugins@<lane-user>` step, and a missing routed account is skipped. Lane accounts cannot read the founder's home, so it verifies the release in `--releases-dir` with `install.mjs verify` and copies it afresh to `/Users/Shared/vulcancode/releases/<version>/`, or on Linux to `/var/lib/foreman/releases/<version>/` or the absolute directory in `FOREMAN_LANE_RELEASES_DIR` (directories `0755`, files `0644` or `0755`). Every directory down to that one must be owned by you or root and writable only by its owner. A trust failure skips lane plugin commands and fails the `lane-plugins` step. Host probes use the executable named by `harness_commands` or search the base `lane_path` from `status` (an older daemon: `/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin`). For each host found that way, it runs `<host> plugin list --json` as the account through `sudo -n -H -u <lane-user> -- /usr/bin/env` (Codex with `--marketplace vulcancode-local`, so it never waits for Codex's remote catalog) and compares the plugin's regular files with the digests in your copy of the release. Where they differ, it runs `install.mjs plan <host> --json` from the shared copy and the printed commands as the account, then checks the files again. For Claude Code and Codex it passes `--previous` with the release that the account's `vulcancode-local` marketplace is registered from, after the same check as step 2; a registration outside that shared directory, or of a release no longer there, fails that host's step with a `fix:` to remove it, and nothing outside that tree is looked at. Each lane command stops after 120 seconds. Each step is `plugin-<host>@<lane-user>`. A lane account or host that cannot be updated fails its step with the reason and a `fix:`, which quotes the command that failed, and the other accounts and hosts are still updated. When that command cannot run or exits non-zero, the fix is the `sudoers` rule that lets it run; when it runs but prints what foreman cannot use, the fix is for that host, and duplicate `vulcancode-local` marketplace registrations get a fix that removes the extras. The result is recorded in `<state>/lane-pair.json` for `foreman doctor`. If `foremand` remains unreachable, the `lane-plugins` step is skipped.
9. Installs or refreshes `~/.local/bin/gh` as each existing lane account through the same non-interactive `sudo` rule. The `gh-wrapper@<lane-user>` step manages a mode-`0700` wrapper that executes `<prefix>/bin/foreman relay-gh` and forwards its arguments. It reuses a current wrapper. Both `.local` and `.local/bin` must be owned by the lane account or root, with group and world write bits cleared. Symlinks at `.local`, `.local/bin`, or `gh` are refused. The step also runs on same-version upgrades and records the result alongside the Pair checks in `<state>/lane-pair.json`.
10. Runs `foreman doctor --json`. If a socket check fails for a restarted service, the upgrade retries doctor up to 6 times, waiting 500 ms before each retry. Use `--skip-doctor` to skip this step.

A same-version run skips native bundle downloads and installation unless you pass `--force`. Before repairs it checks that the share assets are owned by you or root and writable only by their owner. It accepts a group-writable Homebrew `share` directory and a single `<prefix>/share/foreman` symlink owned by you or root that points to a trusted directory strictly inside the prefix. The target path must resolve without chaining through another install symlink, and the share asset tree must contain only directories and single-link regular files. Foreman uses the checked assets to refresh the roles helper and the founder LaunchAgent. A sidecar plist that differs from the installed template gets manual update commands. The run relinks workflow skills from a verified local distribution and leaves the founder plugins in place. If the distribution is missing or fails verification in a trusted directory, Foreman downloads only its archive and checksum, validates both, replaces the local distribution and refreshes the founder plugins. Loaded sidecars keep running. A loaded `foremand` restarts only if it was unreachable, it does not report the installed version, its manifest changed or the run replaced a sidecar plist. While `plist-brokerd` or `service-brokerd` fails, neither an outdated version nor a replaced sidecar plist restarts it, because the broker may still use its old socket. On macOS, a changed LaunchAgent plist uses the reload in step 7. An unreachable loaded LaunchAgent with an unchanged plist uses `launchctl kickstart -k`. A healthy same-version run downloads no release assets and requires no privileged repair or service commands. Lane and doctor probes still use their documented non-interactive `sudo` rules.

On macOS, the `rundir-helper` and `rundir` steps run before the service plist steps. They apply when a sidecar LaunchDaemon is installed or `lane_socket_path` is in a direct child of `/var/run/foreman`, such as `/var/run/foreman/lane/foremand-lane.sock`. A lane socket anywhere else gets no lane directory. The child directory name accepts ASCII letters, digits, underscores and hyphens, up to 255 characters with no leading hyphen. It cannot be `broker`, `relay`, `reviewer`, `qa` or `diag` in any letter case. These names are reserved for the sidecars, and `rundir` fails until you move the lane socket. The steps use the running daemon's status or read the config named by the `foremand` LaunchAgent. If the LaunchAgent has no config argument, the offline lookup uses `$XDG_CONFIG_HOME/foreman/foremand.yaml` or `~/.config/foreman/foremand.yaml`. `rundir-helper` installs `/usr/local/libexec/foreman/rundir-helper` from the verified bundle, or refreshes it under the same rules as `roles-helper`. Before restarting the founder LaunchAgent, `rundir` runs that helper to provision the founder-owned lane directory and the [socket and log directories](setup.md#runtime-and-log-directories) of each installed sidecar account. It first installs a one-shot `com.vulcancodehq.foreman.rundir.plist` that runs the helper on reboot, replacing a plist that runs `<prefix>/bin/foreman`. If `rundir-helper` does not succeed, `rundir` fails without changing the boot plist or running the helper, and the remaining steps continue. The steps use `sudo` only when the helper, a directory or the boot plist needs repair.

When the lane socket is elsewhere and no sidecar LaunchDaemon is installed, `rundir` appears only if a boot plist left behind needs attention. It unloads and removes one that still runs `<prefix>/bin/foreman` as root. It removes only a root-owned plist that Foreman installed, from a trusted directory. It fails and leaves any other job in place, including an edited one. It also fails if Foreman cannot determine `lane_socket_path`, for example because `foremand` is not running and its configuration is missing, unreadable or malformed.

Pass `--check` for a read-only inspection and best-effort release lookup. `roles-helper` compares covered-source digests, and the installed `plist-<service>` steps compare plists, with the assets in `<prefix>/share/foreman/`. They report `current` for a match, `differs` for a mismatch, and `unknown` when an asset is missing or cannot be read. An uninstalled helper reports `absent`. Use `foreman upgrade` to repair a differing helper. On macOS, `rundir-helper` makes the same comparison. A differing plist shows the manual update commands, or points to `foreman upgrade` if it is the 0.318.0 template that the upgrade replaces. On macOS, `rundir` reports `current` when the provisioned directories and the boot plist match, or `differs` with the reason and the upgrade command to repair it. The inspection exits `0`.

Pass `--dry-run` to resolve the release and preview the upgrade without downloading it. The roles helper is `planned` when installed and `skipped` when absent. Installed sidecar plists and the applicable `rundir-helper`, `rundir` and `legacy-sockets` steps are `planned`.

The preview ends with the steps that need `sudo` and the reason for each. `--json` reports them as `sudo_prompts`, a list of `{"step", "reason"}` objects. `target_assets_inspected` tells whether the preview compared this host with the plist templates and helpers of the target release. Only `--dry-run` includes these two fields:

| Step                            | Listed when                                                                                                                                                                  |
| ------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `install-binaries`              | `--prefix` is not writable                                                                                                                                                   |
| `roles-helper`, `rundir-helper` | The installed helper fails a check or reports no digest, or `rundir-helper` is missing. On the installed version without `--force`, when the repair would replace the helper |
| `rundir`                        | The boot plist or a runtime or log directory needs repair                                                                                                                    |
| `plist-<service>`               | The plist is the 0.318.0 template that starts the sidecar as root                                                                                                            |
| `service-<service>`             | The loaded sidecar needs the `sudo launchctl` fallback of step 7, or is a Linux system service                                                                               |
| `legacy-sockets`                | Sockets from an earlier release remain                                                                                                                                       |

A routine release reports an empty list, shown as `sudo prompts: none`. For the installed version without `--force`, `target_assets_inspected` is `true`, because the preview compares the assets in `<prefix>/share/foreman/`. For any other version, or with `--force`, it is `false`: the upgrade downloads the release and the preview does not, so it cannot tell whether that release changes a plist template or a helper's covered sources. Either change adds a prompt, and the human output says so. A plist with local edits adds none, because the upgrade leaves it in place and only prints the commands that update it. A sidecar that refuses the probe shows its `service-<service>` step as `failed`.

`--skip-services` omits LaunchDaemon plist, `rundir-helper`, `rundir` and `legacy-sockets` steps and skips LaunchAgent refresh, service starts and restarts in apply and dry-run mode. The `roles-helper` step and read-only comparisons still run. If a changed template ships during a skipped refresh, the next upgrade reports the old plist as `differs` and shows how to update it by hand. The 0.318.0 sidecar plists are the exception: [the next upgrade replaces them](setup.md#moving-the-sidecars-out-of-root).

The read-only modes list each lane account host and its `gh-wrapper@<lane-user>` step. `--check` compares the plugins with the installed release in `--releases-dir` and `--dry-run` uses the target release there. Both modes inspect the wrapper bytes and mode. A current step is `ok`. Drift is `behind` in `--check` and `planned` in `--dry-run`. An installed Foreman binary that predates the wrapper helper counts as wrapper drift. An unavailable executable is `skipped`.

Apply exits `0` with `upgraded` after a successful binary installation or `up-to-date` after a successful same-version run. It exits `1` on active-lane refusal or `doctor`/`foreman-skills`/`link-skills` findings, and `2` on usage, verification, or runtime failure. A `differs` plist step is informational. A `failed` helper, plist, `rundir`, service, plugin, or wrapper step makes the run exit `2` after the remaining steps run. See [setup step 2](setup.md#2-install-foreman) for initial installation and manual fallback steps.

#### foreman ping

```sh
foreman ping [--json]
```

Checks liveness of `foremand` (`ping` RPC), reporting `version`, `pid`, and `uptime_secs`.

#### foreman config

```sh
foreman config (<REPO> | --file <PATH> | --cwd <PATH>) [--explain [--route <ROUTE>]] [--json]
```

Validates `.github/foreman.yml` offline from `--file <PATH>` or `--cwd <PATH>`, or online via `foremand` (`repo.config`) for `<REPO>`. Add `--explain` to print effective settings and their derivation sources. Exits `1` when missing or invalid.

With `--explain`, both modes include `implementer.route`, `implementer.model` and `implementer.effort` for the selected route, and `designer.model` and `designer.effort` from `/etc/foreman/roles.json`. A host with multiple implementer entries also shows `implementer.<name>.model` and `implementer.<name>.effort` for each harness and provider route. An unsupported effort is a role error, and a model without effort settings shows `null` for effort. When route resolution or a role read fails, affected rows show `null` and the error.

Online explain uses the same failover order and active route exhaustions as launch. Offline explain looks up a requested primary harness or provider route in the roles file, and a fallback by name, provider or the `open-weights` alias in the loaded repository configuration. Both modes check the provider against the [providers file](setup.md#providers-file). An untrusted or malformed file is reported as the error of the implementer rows. With the default route, offline explain selects the sole configured implementer harness or provider route. For multiple entries, pass `--route <NAME>` or run online. A blank route or `--route` without `--explain` exits `2`. With `--cwd`, explain also reports each retired role key in the checkout’s `.pair.json` with its value, source and warning. Configuration status and findings reflect `.github/foreman.yml`.

#### foreman ci-profile

```sh
foreman ci-profile [--cwd <PATH>] [--json]
```

Offline local parser for `.github/workflows/*.yml` and `*.yaml` (rejecting symlinks, non-regular files, and files `> 1 MiB`), reporting configured profile, required checks, workflow triggers, jobs, and check names.

#### foreman lint

JSON: [lint result schema](../contract/schema/command-results.schema.json#/$defs/lint).

```sh
foreman lint (<REPO> | --fixture <PATH> | --snapshot <PATH>) [--config <PATH>] [--json]
```

Checks a repository via `foremand` (`<REPO>`), a YAML contract fixture (`--fixture <PATH>`), or a format-1 JSON snapshot (`--snapshot <PATH>`) against [Contract v2](../contract/CONTRACT.md). `--config <PATH>` supplies an override `.github/foreman.yml`. Online lint reads live repository settings, ruleset required checks, issue types, labels, pinned issues and milestones from GitHub and exits `2` when that catalog is unavailable or incomplete. After `foremand` starts, online lint waits for the repository's startup sync. It exits `2` if that sync failed or is paused because the GitHub quota is exhausted, until a later sync of the repository succeeds. Exits `0` with no errors, `1` on errors, `2` on invalid input or transport failure.

#### foreman context

```sh
foreman context [--skill <NAME>] [--args-file <PATH|->] [--cwd <PATH>] [--repo <REPO>] [--checkout <PATH>] [--json]
```

Resolves the Git checkout root, origin slug, branch and HEAD locally with `GIT_*` environment variables scrubbed. `--checkout` selects the directory to inspect. Relative checkout paths resolve from `--cwd`, which defaults to the current directory.

`--args-file` accepts a regular file up to 1 MiB or `-` for stdin. It reads leading `--repo` and `--checkout` as `--flag value` or `--flag=value`, with shell-style single and double quotes. Double quotes support escaped double quotes and backslashes. Any target flag after another argument exits `2`. Use a standalone `--` to end flag scanning. For `--skill setup`, use either target flags or `<owner/repo> [<checkout>]`. Mixed forms and extra arguments before `--` exit `2`. JSON keeps the entire input verbatim in `args_raw` and identifies resolved targets from the file as `args-file` in `sources`.

Missing flag values, unterminated quotes in target arguments and conflicting target values exit `2`. When a resolved checkout has no matching GitHub origin for the explicit repo, context exits `1` with `origin_mismatch`. With `--skill issue` and no explicit `--checkout`, that repository can be used on its own. In that case `checkout`, `branch`, `head` and `origin` are null and `sources.checkout` is `none`.

`--skill coordinator` also reads the trusted root-owned `/etc/foreman/roles.json`. Its JSON includes `roles.harnesses` with one `{drafter, verifier}` pair per configured refinement harness. Each role is `null` when unset or `{model, effort, harness, subagent_model}`, where `subagent_model` is the host tool selector and `effort` is `null` for models without effort settings. When the file is missing or both roles are unset, `roles.harnesses` is `{}`. The fields `roles.drafter` and `roles.verifier` show the role's entry when exactly one harness has it, and `null` otherwise. Human output lists the selection for each configured harness. An untrusted or invalid file, or an invalid configured drafter or verifier, exits `2` and names the file. Other skills omit `roles`. See the [context schema](../contract/schema/command-results.schema.json#/$defs/v2-context).

#### foreman routes

```sh
foreman routes [--cwd <PATH>] [--host <claude|codex|agy>] [--route <ID>] [--json]
```

With `--host`, the offline report lists the thirteen entry routes in order. Use `--route` to confirm one logical ID or a raw name such as `foreman-coordinator` or `pair:review`. Without `--host`, discovery retains the raw inventory of local and user skills and plugins. Listing exits `0` even with missing capabilities. A single unavailable or unknown route exits `1` with `available: false` and `source: "not-found"`. An invalid host exits `2`.

| ID           | Workflow              | ID            | Workflow                     |
| ------------ | --------------------- | ------------- | ---------------------------- |
| `coordinate` | `foreman-coordinator` | `review`      | `pair:review`                |
| `status`     | Built-in CLI          | `audit`       | `audit-comments`             |
| `setup`      | `foreman-setup`       | `investigate` | `foreman-investigate`        |
| `issue`      | `foreman-issue`       | `verify`      | `create-verification-recipe` |
| `file`       | `foreman-file`        | `schedule`    | `foreman-schedule`           |
| `product`    | `develop-product`     | `lessons`     | `learn-from-failures`        |
| `publish`    | `publish-backlog`     |               |                              |

JSON returns `cwd`, the selected `host` when supplied and `routes[]`. Every row has `id`, `kind`, `available` and `source`. With `--host`, listing rows also include `summary` and include `fix` only for an unavailable route. Confirming a logical route with `--host` and `--route` returns its full entry, including `workflow`, `owner`, `target`, `summary`, `handoff`, `writes`, `invoke` and `fix`. Only the full `issue` entry includes `handoff_repo_only`. Only `product` has an optional target. Invocation uses `/` on Claude Code and Antigravity and `$` on Codex. The built-in `status` route has source `cli` and null workflow and handoff. A missing capability supplies an install or repair command in `fix`.

The first matching skill directory containing `SKILL.md` wins. Within the Foreman checkout, `skills/` and `packages/workflow/skills/` are fallbacks after the host locations.

| Host     | Skill directories in order                                                                |
| -------- | ----------------------------------------------------------------------------------------- |
| `agy`    | `<cwd>/.agents/skills`, `~/.gemini/config/skills`, `~/.gemini/skills`, `~/.agents/skills` |
| `claude` | `<cwd>/.claude/skills`, `~/.claude/skills`                                                |
| `codex`  | `<cwd>/.agents/skills`, `~/.agents/skills`, `~/.codex/skills`                             |

Pair review requires an installed plugin. Antigravity reads `~/.gemini/config/plugins/pair` and applies `config.json` plugin overrides to the manifest default. Claude Code checks `~/.claude/settings.json` and `plugins/installed_plugins.json` for the enabled user installation. Claude command routes return the directory containing the command file, such as `commands/review.md`. Codex checks for a single cached Pair installation and an explicit `enabled = true` under `[plugins."pair@vulcancode-local"]` in `~/.codex/config.toml`. Its local reader supports standard tables, arrays of tables, inline tables, dotted keys, multiline strings, comments, and array settings. Unsupported syntax, ambiguous installations, invalid configuration or missing manifests leave review unavailable. No host command runs.

---

### Main loop & daemon control

#### foreman bootstrap

```sh
foreman bootstrap <REPO> [ISSUE] [goal selectors] [--today <YYYY-MM-DD>] [--startup] [--json]
```

Single-call warm coordinator startup for `<REPO>`. Returns repository metadata, status summary, computed work `plan`, `has_invalid`, `pr_attention`, active `lanes`, open `notices`, `rate_limits`, `sidecars`, `broker` health, latest SQLite `event_cursor`, and `scoped_descendants`: the transitive descendants of every `--under` root outside a `not`. If the broker ping times out after 250 ms, `broker` is `{ "available": false, "retryable": true, "error": "timeout" }`.

Use the returned `plan` for the first admission pass. The `event_cursor` includes repository events and host-wide `_global` events. The `repo` object contains `repo`, `checkout_path`, `default_branch`, `default_sha`, `config_sha`, and `last_sync_at`. `--json` emits a single compact line by default. Set `FOREMAN_PRETTY_JSON=1` to indent shared CLI JSON results.

With a bare `ISSUE` or `--target`, the result of `bootstrap`, with or without `--startup`, adds `resolved_targets`: one `{ "number": <N>, "selector": "under" | "issue" }` per distinct target, in the order given. It is absent otherwise.

`--startup` selects a compact coordinator digest with active authority roles and grants, routine readiness, and owed reconcile actions. Readiness reports covering grant IDs and uncovered action and subject pairs. The digest drops the repeated input goal and puts each notice message in `notices`, where actions can find it by `notice_id`. Healthy probes collapse to `"reachable"` for sidecars and `"available"` for the broker. Unhealthy probes retain their full detail. Inside an `hc` terminal (`HC_TERMINAL_ID` is set), a successful `--startup` also labels that terminal `foreman_coordinator=<repo>`, so that [`foreman-pane-bridge`](unattended.md#pane-bridge) nests panes under it. A failure to set the label is ignored.

The digest makes no GitHub reads, but a bare `ISSUE` or `--target` is first resolved through [`state`](#foreman-state), which can read GitHub comparisons. It exits `0` when all parts are read, including when readiness is false or actions are owed. A failed read exits `2`, names the failing part, and emits no partial digest. See the [startup result schema](../contract/schema/command-results.schema.json#/$defs/bootstrap-startup).

#### foreman state

JSON: [state result schema](../contract/schema/command-results.schema.json#/$defs/state).

```sh
foreman state (<REPO> | --fixture <PATH> | --snapshot <PATH>) [--today <YYYY-MM-DD>] [--config <PATH>] [--json]
```

Derives per-issue workflow state (`DerivedState`) offline from `--fixture`/`--snapshot` or online via `foremand` (`repo.state`). Exits `1` when any issue derives `invalid`, `0` otherwise.

#### foreman refine

JSON: [refine result schema](../contract/schema/command-results.schema.json#/$defs/refine).

```sh
foreman refine <REPO> --next [--tried <ISSUES>] [--written <ISSUES>] [--in-progress <ISSUES>] [--count <N>] [--limit <N>] [goal selectors] [--today <YYYY-MM-DD>] [--json]
foreman refine <REPO> <ISSUE> [--force] [--brief-file <PATH> [--host <claude|codex|agy>] [--checkout <PATH>]] [goal selectors] [--today <YYYY-MM-DD>] [--json]
foreman refine <REPO> <ISSUE> --apply <FILE|-> (--verified-sha256 <SHA256> --expect-revision <SHA256> | --dry-run) [--validate-visual] [--founder | --action <CLASS>] [goal selectors] [--today <YYYY-MM-DD>] [--diff] [--json]
foreman refine <REPO> <ISSUE> --refresh [--expect-revision <SHA256>] [goal selectors] [--today <YYYY-MM-DD>] [--dry-run] [--json]
foreman refine validate-draft --brief <CONTEXT_JSON> --draft <FILE|-> --checkout <PATH> [--json]
foreman refine patch-draft --expect-sha256 <SHA256> [--json] < edits.json
foreman refine verifier-session bind --brief <CONTEXT_JSON> --host <claude|codex|agy> --expect-revision <SHA256> [--drafter-handle <ID>] [--verifier-handle <ID>] [--reset] [--json]
foreman refine verifier-session check --brief <CONTEXT_JSON> --host <claude|codex|agy> --expect-revision <SHA256> --main <SHA> [--candidate-handle <ID>] [--json]
foreman refine pass-state arm-reader --state <PATH> --repo <REPO> --handle <ID> --cursor <SEQ> [--json]
foreman refine pass-state consume-reader --state <PATH> --repo <REPO> --handle <ID> --cursor <SEQ> [--json]
foreman refine pass-state reserve --state <PATH> --repo <REPO> --issues <ISSUES> [--json]
foreman refine pass-state complete --state <PATH> --repo <REPO> --issue <ISSUE> [--written] [--json]
foreman refine pass-state refresh-pass --state <PATH> --repo <REPO> [--open-written <ISSUES>] [--json]
```

`validate-draft`, `patch-draft`, `verifier-session` and `pass-state` run offline. `--apply` and `--refresh` write to GitHub, and `--dry-run` previews only those writes. `--brief-file`, `patch-draft`, `verifier-session bind` and `pass-state` write only private local files. The other forms are four mutually exclusive modes via `foremand`:

- `--next`: selects the next refinement candidates (`redraft`, `refresh`, or `adopt` for design issues) using caller-supplied wake state (`--tried`, `--written`, `--in-progress`, `--count`, `--limit`). New drafts stay within the capacity that is free now, after in-progress and written issues are reserved once. Omit `--count` to refill slots as work merges during the wake; an explicit `--count` also caps the wake's total, including its written and in-progress issues. `--written` issues must be in `--tried` and not in `--in-progress`. A written issue stops reserving capacity when it closes. Running lanes and earlier writes do not end the wake while capacity and untried candidates remain. Design adoptions and drafts share this budget. With nothing in progress, one adoption can be returned even when the budget is zero. A candidate whose lane conflicts with a running, admitted, written, in-progress or already selected issue is left out. Paths in backticks in an issue without a lane only move it behind candidates with no overlap. An issue whose current body revision already has an active `refine:<issue>:<rev>` escalation alert is skipped until its body changes.
- `<ISSUE>` (brief): read-only drafting brief including current default SHA, issue context, parent Epic/siblings/blockers, hotspots, lane note, production gates, and a draft template filled from the issue (`--force` bypasses non-existence refusals).
- `--apply <FILE|->`: reads the draft locally (`<= 1 MiB` or stdin `-`), validates structural/Done-when coverage/choice-preservation/authority/visual rules, and writes the updated body and `spec: ready` label. A live apply requires `--expect-revision`, the SHA-256 of the issue body that the draft revises, and refuses when the live body differs. JSON previews report it as `revision_before`. In repositories with Visual QA configured, `--validate-visual` checks declared scenario files, PNG references, scenario ownership, recipe check IDs, and coverage of each required recipe at the pinned default-branch SHA. It also requires the product's owned design scenarios. Dry runs and live applies use the same visual checks. When the draft declares no scenarios, validation skips non-UI and acceptance-only drafts only if the product owns no design scenarios. With `design` also configured, `--validate-visual` refuses a non-Bug draft with `design-needed` when it declares another design's `approved_design` scenario with a non-regression or missing `Rendered element:`. A product design issue or a live dated coordinator or founder Decision recording `existing design holds` for the exact scenario path satisfies the design requirement. For copy, label, or data changes within `acceptance.details` that preserve the approved layout, use `foreman issue-write <repo> <issue> --append-decision --by coordinator --body-file -` to record the Decision and run the apply dry run again. For a new design, the refusal points to `foreman design <repo> <issue> --file`.
- `--refresh`: refreshes `lane.base` and `lane.refreshed_at` on a valid ready lane. On a product with an active lane or an open closing PR, it can declare missing design scenarios from the default branch and reports `design-declared`. It verifies the issue body revision before publishing those declarations.

The brief's `issue` object also carries `issue_type`, `existing_choices` (the recorded choices a draft must keep or drop, without the coverage map) and `done_when_count`. These fields are optional in the output format 2 schema. The template names the pinned base commit, copies the recorded choices, and has one coverage row per Done-when item. It adds a blank `Callers:` bullet when the recorded choices have none; delete it on the `routine` path. For a Bug it adds a banner and an `Evidence plan (bug):` bullet. Apply refuses the template until its blank rows are filled and its empty `touches` are filled or explained.

`--apply` reports every independent defect in one pass: structural, visual, coverage, contradiction, amendment, staleness and contract lint findings. Contract lint errors on the edited issue refuse the draft; its lint warnings appear in `warnings`. When a draft cannot be parsed, apply reports the parse findings with any design gaps and skips the checks that need a parsed draft.

Apply accepts `**`, `__` or backtick marks around the draft's labels and around whole `touches` and `reads` paths, and stores them without the marks. The `Refinement path:` bullet can be anywhere in `## Choices made` outside its dated subsections. A draft can include unchanged copies of `## Goal`, `## Why`, `## Out of scope` and `## Production effects`, which apply ignores. It refuses any edit to them as `read-only section changed`.

`--apply` refuses these drafts unless `## Choices made` has the named non-empty bullet outside its dated `### Decision` subsections. It refuses a new Choices bullet inside a dated subsection as `choices-after-decision`, so place new bullets before the first one:

- `scope-fanout`: `touches` spans more than 12 distinct files or more than 3 crates or packages, and no `Scope rationale:` bullet explains why the work cannot be split into smaller blocked-by leaves. `path#symbol` entries for one file count once. Each `crates/<name>`, `packages/<name>` or other top-level directory counts as one, and all root files together count as one.
- `architecture-commit-boundary`: the refinement path is `architecture`, and no `Commit boundary:` bullet names the async reads, the single atomic commit and the fail-closed check, or says `none (read-only)`. Apply checks only that either bullet is not blank; the verifier judges its substance.
- `callers-required`: the refinement path is `feature`, `bug`, `refactor` or `architecture`, and no `Callers:` bullet cites a sibling caller or parity path as `path#symbol` or says `none (<reason>)`. A bare `none` is refused. `routine` drafts need no such bullet, and `foreman lint` does not check it.

`--apply` checks each `touches` and `reads` path in the pinned default-branch commit. It refuses an absent path as `lane-path-missing`. For a file that the lane creates, keep the path in `touches` and add a ``New file: `<path>` `` bullet to `## Choices made`. The bullet names one file, without a trailing `/`; text may follow only a path in backticks or quotes. A trailing `/` in `touches` or `reads` names only a directory. These appear in `warnings` and do not refuse the draft: `lane-path-unverified` (the tree cannot be read, or an entry looks like a glob), `lane-anchor-unverified` (a symbol or heading anchor was not located), `workflow-founder-push` (a touch under `.github/workflows/`, which only the founder can push), `production-effects-sign-off` (the issue declares Production effects) and `unsupported-command` (a Choices bullet names a command in `lanes.unsupported_commands`).

`validate-draft` checks a draft against the context file that `--brief-file` wrote, without contacting `foremand` or GitHub. It uses the same parser and structural, coverage, choice, path and preflight checks as `--apply`. It looks up lane paths with `git ls-tree` at the brief's commit in `--checkout`, not in the working copy, and never fetches; a commit that the checkout lacks gives only a `lane-path-unverified` warning. The result has `issue`, `valid`, `findings`, `gaps`, `warnings` and `deferred_checks`, which names the checks that only the daemon can make: authority, design issues, visual evidence, staging grants, the live issue, base freshness, anchors and contract lint. `--apply --dry-run` and `--apply` stay authoritative. It exits `0` without findings, `1` with findings, and `2` for an unreadable or malformed context, a missing draft, or a `--checkout` that is not the absolute path of the top of a Git work tree.

`patch-draft` lets an interactive verifier fix a small omission in one draft. The launcher that starts the verifier, never the model, sets three absolute paths in its environment:

- `FOREMAN_VERIFIER_DRAFT_PATH`: the only file that the command can change.
- `FOREMAN_VERIFIER_BRIEF_CONTEXT`: the `context_path` of the brief, which must be the `.ctx.json` file beside that draft.
- `FOREMAN_VERIFIER_CHECKOUT`: the top of the Git work tree for the path checks.

Set them only where the host permits no other write and allows only the exact command `foreman refine patch-draft`, without environment assignments before it. A process that can set its own environment can choose another path, so the variables alone do not confine it. Foreman's own assignments and `foreman-judge` never set them. Without them the verifier is read-only and the coordinator uses the correction assignment. The `agy` and host-neutral verifier assignments are always read-only.

Stdin holds at most 1 MiB of JSON, `{"edits":[{"old":"…","new":"…"}]}`. The edits apply in order, and each `old` must occur exactly once. The command locks the draft's trusted parent directory, refuses a symlink or a file that is not regular, compares the draft with `--expect-sha256`, and runs the `validate-draft` checks on the edited text. It replaces the draft atomically only when those checks find nothing. The result has the `validate-draft` fields, `patched`, and `sha256`, the digest of the draft now on disk. It exits `0` when it changed the draft, `1` when the edited text has findings, and `2` for a path argument, an unset or unsafe bound path, a different digest, invalid edits, edits that leave the text as it was, or a failed write. With exit `1`, and with every exit `2` before the replacement, the draft keeps its original bytes. The replacement comes before the result is printed. If the result cannot be written, the command exits `2` even though the draft may have changed, and stderr says whether it did and gives its digest. If the result is missing or incomplete, whatever the exit status, read the draft again and compare its SHA-256 with `--expect-sha256` before you continue. The verifier must read the changed draft again and hash those bytes itself; the coordinator then previews it with `--apply --dry-run` before the live apply.

`verifier-session` lets a coordinator continue the verifier that first checked a draft, after a correction, without ever continuing a drafter. `bind` records the handles that the host returned when it started the agents, and needs at least one. Record a correction agent as a drafter too. It writes the private `0600` file `<draft stem>.verifier-session.json` beside the `.ctx.json` file that `--brief` names by absolute path, under the same directory lock and symlink refusals as `patch-draft`. The record holds the drafter handles and one binding: the brief's repository, issue, body revision, commit and digest, the host, and the verifier handle. Handles are printable ASCII without spaces.

`bind` refuses an `--expect-revision` that differs from the brief, a verifier handle that is also a recorded drafter handle, and, for the same brief, a second verifier, another host or a record that contradicts the brief. A refusal leaves the record as it was, so an earlier verifier can still be bound. `--reset` drops the bound verifier and host. Every `--brief-file` publication drops the binding, even when the context is the same, and exits `2` before it changes the context when the record is malformed or unsafe; remove that file to continue. Drafter handles accumulate, and none of these removes them.

`check` reports one `action`, from the first line that applies:

- `refused`: the repository, issue, revision, commit or host differs, or `--candidate-handle` is a recorded drafter.
- `fresh`: no verifier is bound to this brief, whatever other `--candidate-handle` was given.
- `refused`: `--candidate-handle` is not the bound verifier.
- `resume`: `verifier_handle` is the only handle to continue.

Continue a verifier only when every `bind` for the brief reported `bound` and `check --candidate-handle <its handle>` reports `resume`. Otherwise, or when the host cannot continue that agent, start a new verifier for a full check.

`bind` reports `bound` or `refused`. `fresh` and `refused` carry a `reason`. Both commands exit `0`, `1` for `refused`, and `2` for invalid arguments, a missing, malformed or unsafe file, a record whose mode is not `0600`, or a record that would exceed 1 MiB. The command trusts the handles that the coordinator records; it cannot ask the host which agent a handle names. Its JSON is not part of the refine result schema.

`pass-state` lets a coordinator keep reading events while refinement workers run, with one pending `foreman events` reader and one active draft per issue. `--state` names an absolute private `0600` file, under the same directory lock and symlink refusals as `patch-draft`. The first successful call creates it and binds it to `--repo`. Each verb changes the file atomically or refuses and leaves it unchanged:

- `arm-reader`: records the pending reader and its cursor. Run it before the reader starts. Refused while any reader is pending.
- `consume-reader`: clears the pending reader and advances the cursor. Refused for any other handle.
- `reserve`: adds every issue to `in_progress` and `tried`. Refused as a whole when one of them is already in progress or written.
- `complete`: removes a reserved issue from `in_progress`, and with `--written` adds it to `written`. It stays in `tried`. Refused when the issue is not in progress.
- `refresh-pass`: starts a pass. It keeps `in_progress`, keeps only the `written` issues that `--open-written` names, and resets `tried` to those two sets. Without the flag, or with an empty value, it drops every written issue. Refused when the flag names an issue that is not written.

Every verb is also refused for another repository, and both reader verbs for a cursor behind the recorded one. A success reports its `action` (`armed`, `consumed`, `reserved`, `completed` or `refreshed`) with `repo`, `event_cursor`, `pending_reader`, `in_progress`, `tried` and `written`, the sets for `--next`. `refused` carries a `reason`. The command exits `0`, `1` for `refused`, and `2` for invalid arguments, a malformed or unsafe file, a mode other than `0600`, or a state that would exceed 1 MiB. An exit `2` before the replacement leaves the file unchanged. It trusts the caller to run it before it starts a reader or a draft. Its JSON is not part of the refine result schema.

`--apply` also reads the context file beside a draft file, before it contacts `foremand`. It refuses a draft whose context names another repository or issue as `draft-mismatch`, and a draft that is unchanged since the brief was written as `draft-leftover`. Neither refusal removes the draft; revise a leftover for the current brief. A context file that is a symlink or is malformed exits `2`. A draft without a context file beside it, or read from stdin, skips this check. The context does not detect an issue body that changed after the brief; use `--expect-revision` for that.

`--verified-sha256 <SHA256>` names the exact draft bytes that passed verification. The verifier reports this digest with its `pass` verdict. A live `--apply` requires it together with `--expect-revision`, and exits `2` before it contacts `foremand` when either is missing. `foremand` also refuses a live request, before any GitHub write, as `draft-unverified` when the digest is missing or does not match the draft, and as `revision-unverified` when the revision is missing. Any later edit to the draft, including a correction, needs a new verification and digest. `--dry-run` accepts a draft without a digest so that a disputed draft can be previewed, but refuses a digest that does not match. The digest shows that the draft did not change after it was hashed; it does not identify who verified it.

`--apply --dry-run` and `--refresh --dry-run` use the same GitHub base comparison as their live forms. Dry runs are read-only for GitHub and SQLite. An unavailable comparison makes apply refuse with `lane base freshness comparison unavailable`. Refresh propagates comparison read errors.

A draft can carry recorded `Decision needed`, `Decision`, and `Resolved by #N` subsections under `## Decisions`. Apply preserves each recorded subsection in the issue body and adds new dated `Decision` subsections. Apply refuses draft questions that are unresolved or absent from the issue, and `Resolved by #N` markers absent from the issue.

`--brief-file <PATH>` in brief mode writes the rendered brief and three sibling assignment files named `<stem>.drafter.md`, `<stem>.verifier.md`, and `<stem>.correction.md`. The stem removes a final `.md` from the brief name when it leaves a nonempty name. All four files are local `0600` regular files in an existing trusted parent directory. The command refuses symlink destinations, stages all files before publication, and publishes the brief last. A write failure exits `2` without publishing a brief that lacks its assignments. A blank path or `-` is a usage error. Before those files it writes the private `0600` context file `<draft stem>.ctx.json` beside `draft_path`, creating that directory if needed. The context holds the issue body and its revision, the full SHA of the pinned commit, the policy that the offline checks need, and the SHA-256 of any draft already there. Without `--brief-file`, stdout carries the full brief.

The assignments name the brief, draft, checkout, and default-branch commit. Drafter and correction assignments allow writes only to the draft and include the `validate-draft` command to run before finishing. The verifier gets the checklist path and is read-only, except for `patch-draft` where the launcher bound the draft. Drafter and correction replies are limited to ten lines plus open questions and redesign proposals quoted verbatim. A verifier replies with its verdict, the draft's SHA-256 on `pass`, each disputed point with evidence and a proposed ruling, and the scope, authority and founder points the coordinator must decide.

`--checkout <PATH>` sets the absolute checkout path for the assignments. It defaults to the registered local absolute checkout and exits `2` when neither is available. `--host <claude|codex|agy>` selects the host instructions and its installed verification checklist under the absolute `HOME` directory. Omit `--host` for host-neutral instructions listing all three checklist paths. Both options require `--brief-file` and stay local to the CLI.

Human and JSON receipts list `brief_path`, `draft_path`, `context_path`, `drafter_assignment_path`, `verifier_assignment_path`, `correction_assignment_path`, `main`, and `base` when the issue has a lane base. JSON also emits `version`, `repo`, `issue`, `action`, `reasons`, `truncated`, and `visual_qa` when present. The `validate_visual` boolean is true exactly when the brief contains `visual_qa` metadata. The assignment paths, `context_path` and `validate_visual` remain optional in the output format 2 schema so older receipts still validate.

Human `--apply` output reports the action, issue, base and refresh timestamp when available, revision, choice and label counts, findings, warnings, and founder notices. Compact output includes `decisions: N kept, N new` after the choice counts. By default, a dry run also lists each changed section as `Section (+added, -removed)`, counting the nonempty lines in the after and before ranges. For both dry runs and live applies, JSON defaults to `changes` entries with `section`, `added_lines`, and `removed_lines`, a `choices` object with `kept`, `added`, and `dropped` counts, and an optional `decisions` object with `kept` and `added` counts. Kept decisions count the live issue's decision subsections even when the draft omits them. Pass `--diff` with either format to see the full before/after section diff without decision counts. With `--json --diff`, each `changes` entry contains `section`, `before`, and `after`, and `choices` lists the kept and added text and the dropped `{text, reason}` entries. Both JSON forms use output format 2.

`--apply` records `lane.spec_hash` for the merged specification. Edits to Goal, Done when, Out of scope, or Choices made can make a ready issue refinable again. Checking a Done-when box preserves the digest. A base refresh clears Git-base staleness and preserves the recorded digest. Declaring design scenarios updates the digest when it matched the body before the edit.

Exits `0` on applied/refreshed/design-declared/current/brief, `1` on refusal, `2` on usage, partial, or runtime failure.

#### foreman plan

JSON: [plan result schema](../contract/schema/command-results.schema.json#/$defs/plan).

```sh
foreman plan (<REPO> | --fixture <PATH> | --snapshot <PATH>) [goal selectors] [--running <NUMBERS>] [--today <YYYY-MM-DD>] [--config <PATH>] [--json]
```

Computes deterministic ready queues, parallel admission batches, recovery sets, and refinement candidates offline from `--fixture`/`--snapshot` or online via `foremand` (`plan`). `--running` (comma-separated open issue numbers) and `--config` apply to offline mode only. Exits `1` if any issue derives `invalid`, `0` otherwise.

Online `plan` and `launch` treat a ready issue as fresh when its `lane.base` names the default-branch head, in full or abbreviated to at least seven hex characters as `refine` writes it (compared case-insensitively). For older bases, `foremand` reads and caches GitHub comparisons for the current default-branch head. It checks changes against each lane's touches and reads, including both paths of a rename. Where complete file text is available, it can also distinguish symbol, Markdown section and release-only changes. `state`, `handover`, `refine` and repository watch use the same comparisons. GitHub responses that identify a missing base make the issue refinable with `stale: base <sha> not found`. If a comparison is unavailable, the issue stays out of the batch with `lane base freshness comparison unavailable`.

#### Goal selectors

```text
[--type <TYPE>...] [--priority <p0..p3>...] [--label <LABEL>...] [--exclude-label <LABEL>...] [--milestone <TITLE>...] [--issue <ISSUE>...] [--under <ISSUE>...] [--target <ISSUE>...]
[--goal <PATH>]
```

`bootstrap`, `plan`, `refine`, `reconcile`, `handover`, `recovery-prompt`, `launch` and `resume` accept the same goal selectors. Each selector flag is repeatable. Different dimensions are ANDed; repeated values within one dimension are ORed. `--type` matches the exact native issue type, `--priority` takes `p0` to `p3`, `--label` and `--exclude-label` are case-insensitive (`--exclude-label` negates each named label), `--milestone` matches the exact title, and `--issue` and `--under` take positive repository-local issue numbers. `--issue <N>` selects issue N itself; `--under <N>` selects the recursive native sub-issue descendants of N, not N. Omit every selector to use the whole repository. Explicit `--issue <N>` or `--label <LABEL>` selectors override matching `default_exclude_labels` configured on `foremand` for that command.

`--target <N>` takes `2128` or `#2128` (quote `'#2128'` where the shell treats `#` as a comment) and resolves it against current issue state. An Epic, or another issue with open sub-issues, stands for `--under <N>`; any other open issue stands for `--issue <N>`. Repeated targets are ORed, so an Epic and a leaf form a union, and the result is ANDed with the other selector flags. `--target` cannot be combined with `--issue`, `--under` or `--goal`. A target that is not an open work issue or that fails lint exits `2` before the command runs; pass `--under <N>` or `--issue <N>` explicitly. Offline `plan` resolves targets from its fixture or snapshot. `resume --attempt-id` resolves them in the repository of that attempt.

`bootstrap`, `handover` and `recovery-prompt` also take one bare issue after `<REPO>`, which behaves as a single `--target` and cannot be combined with one.

`--goal <path>` reads a version 1 JSON object with `select` (at most 128 KiB) for nested combinations; it cannot be combined with the selector flags. Pass an absolute path in a coordinator session. The expression uses `all`, `any`, `not` and the selectors above, for example:

```json
{
  "version": 1,
  "select": { "all": [{ "under": 10 }, { "not": { "label": "blocked" } }] }
}
```

The CLI builds one version 1 goal object from the flags or the file and sends it to `foremand`, which resolves it against current repository state: targets, their open local blocked-by prerequisites (for selected `under` descendants), and supporting design issues, coordinator hold blockers and open closure remediation issues allowed by `lanes.closure_loopback` (`scope.targets`, `scope.prerequisites`). An invalid goal, or one that cannot be resolved (an unknown type, label — including `--exclude-label` — priority or milestone, a missing issue, the control issue, or incomplete hierarchy or blocked-by data), exits `2` on every command that takes selectors. By contrast, daemon-level `default_exclude_labels` in `foremand.yml` filters matching issues without erroring when a configured label does not exist on the repository.

`launch` and `resume` resolve the goal fresh on each call and refuse an issue outside it with exit `1`, `#N is outside the goal` on stderr and nothing on stdout; `refine` refuses an issue outside the goal with action `refused`. Without selectors their behavior is unchanged. `reconcile` with only `--under` roots keeps the roots and all their stored descendants in scope; any other goal limits owed actions to the resolved goal and closed issues the expression matches. Label and milestone selectors also resolve when only closed issues carry the value.

Coordinator sessions pass the same selectors when invoking `/foreman-coordinator` or `$foreman-coordinator`; for example the entry route's `--target N` handoff reaches `bootstrap`, which resolves it. Later commands use the scope in `resolved_targets`: `--under` or `--issue` flags when every target has the same selector, or a `--goal` file that ORs them when they differ, because separate `--under` and `--issue` flags are ANDed.

When a scoped plan reaches `goal.outcome: "completed"`, it adds `goal.closure_review` and prints `Closure review: <status> — <issues or reason>` in human output. The review field leaves the outcome and exit status unchanged.

- `not-needed` gives a reason of `single-target`, `epic-review`, or `no-targets`. At most one completed target needs no extra review. An Epic review can also cover every completed target.
- `owed` lists issues without valid records, Epic-covered `context` for interaction checks, and any record validation `reasons`.
- `recorded` lists reviewed `issues` and the carrier issue numbers in `records`.
- `unavailable` gives `reason.kind` and `reason.detail`. Retry a `transient` failure on a later wake, honoring an optional `reason.retry_at`. A `permanent` failure identifies a blocker such as `unbounded-expression` or more than 1000 candidates.

Online reads enumerate closed explicit issues, recursive `--under` descendants, and closed issues from positive milestone, label, priority, and type selectors. Each disjunct must be bounded by a positive selector. Foreman filters the candidates through the whole expression and excludes the control issue. Only non-Epic issues with GitHub state reason `COMPLETED` qualify. Open Epic ancestors and closed Epic ancestors with a Closure review section cover descendants. Foreman follows up to 256 ancestor links. Failed or incomplete reads produce `unavailable` while the rest of the plan remains available.

With `--snapshot` or `--fixture`, a goal bounded by explicit issues or `--under` descendants needs no additional review when it has at most one closed candidate. Goals that require dimension enumeration or have multiple closed candidates report permanent `offline`.

Append an identified coordinator Decision titled `goal closure review` using `foreman issue-write <repo> <issue> --append-decision --by coordinator --summary 'goal closure review' --body-file -`, dry run then live. The title is case-insensitive and whitespace is collapsed. The last matching Decision in body order wins. One reviewed target with exactly one Choices made section carries the full record.

```markdown
Covers: #2, #3.

- product: <gap>. Resolved: #123
- product: <gap>. Resolved: accepted D4
- foreman: <observation>
```

Use `No gaps found.` when the review finds no gaps. Each other target's Decision contains only `See #<carrier>.`, and the carrier's `Covers:` line includes itself and every target that points to it. Product links use local issue syntax. An acceptance names a unique, non-superseded founder Decision in the carrier body. Foreman observations and historical `production:` notes never gate completion. A completed remediation issue counts as recorded when its carrier has a valid review with a `product:` item resolved by it, so remediation does not trigger a second review.

#### foreman launch

```sh
foreman launch <REPO> <ISSUE>... [--account <primary|routed>] [--route <ROUTE>] [--base-sha <SHA>] [--command <PATH>] [--arg <ARG>...] [--env <KEY=VALUE>...] [goal selectors] [--dry-run] [--json]
```

Launches one or more positive `<ISSUE>` numbers concurrently via `foremand`: provisions APFS/CoW workspaces from immutable base trees, allocates deterministic ephemeral port slices (`FOREMAN_PORT_BASE`), mints per-lane `FOREMAN_LANE_CAP` tokens via `foreman-brokerd`, and spawns lanes under the selected account (`primary` or `routed`). `--dry-run` previews without writing SQLite, provisioning workspaces, or spawning processes.

Native launches use one revision of `/etc/foreman/roles.json` for the whole request. A missing, untrusted or invalid file or an unset or invalid entry for a requested role exits `2` and names the file before reserving any lanes. Set the role with `foreman roles set`. Dry runs use the same validation. Explicit programs use their supplied command and arguments.

Restricted launches and resumes put the lane account's passwd home `.local/bin` first on `PATH`. Non-login shells inherit it, so `gh` resolves to the wrapper provisioned by [`foreman upgrade`](#foreman-upgrade).

Native lane prompts include `Allocated resources:` for sequential resources declared by the lane or implied by its touched paths. Foreman assigns the next number using matching filename prefixes in the launch base and open PRs, excluding PRs that close the lane's issue. It also accounts for earlier allocations in the batch and refuses a live launch if it cannot read the required base tree. Dry runs skip the allocation tree read.

The launch RPC timeout defaults to 480 seconds plus 30 seconds for each additional issue, up to 3,600 seconds. `--timeout-ms` sets an explicit deadline. If the RPC times out, the launch outcome is unknown. Run `foreman lanes <REPO> --all` to inspect lane state before retrying.

A failed batch reports each failed issue, attempt ID, stage, and cause. Foreman rolls back sibling launches when any lane fails. A starting lane rolled back after a launch failure records a warning notice visible in `reconcile` and emits `notice_emitted`.

An issue gets three automatic attempts: launch refuses it with `attempt limit reached` once three of its lanes are `exited`. A launch that fails before the lane process is created (capability mint, workspace provisioning, private tmpdir or launcher file preparation, or a runtime error raised before the process exists) leaves that lane `retired` with the failure in `exit_cause`, so it does not spend an attempt. A Claude, Codex or Antigravity lane that stops because its account has no login ends `exited` with an `exit_cause` that starts with `not_logged_in` and does not spend an attempt either, unless it was a resume of an attempt already spent. The exemption also holds when `foremand` restarts during a resume, before it has asked for the new process. Any other lane whose process was created still ends `exited` and counts, even if the runtime or `foremand` then fails to supervise or record it and kills it. When `foremand` restarts and finds a lane still `starting`, it retires the lane the same way if it had not yet asked the runtime to create the process. Otherwise the process may exist: `foremand` kills any process it recorded for the lane and ends the lane `exited`, so it counts. If that kill fails, the lane stays `starting` or `resuming` and keeps its recorded process, its port block and its active slot, and its capability is revoked. `foremand` watches the process and ends the lane `exited` when it exits; `foreman stop` kills it, and the next restart tries again. `resume` first kills a process the lane still records and refuses with a conflict while that process survives. Commands that select a lane by `<REPO> <ISSUE>` (`stop`, `resume`, `park-armed` and `retire`) pass over lanes retired before their process existed when they choose the issue's lane, and refuse as before when the issue has no other lane.

#### foreman park-armed

```sh
foreman park-armed (--attempt-id <UUID> | <REPO> <ISSUE>) --pr <PR> [--json]
```

`foremand` counts only `Pair review` check runs that the configured Reviewer App created, and the run with the highest ID decides. A run from another App, or any run while the Reviewer App is unknown, neither approves nor rejects a pull request.

On repositories with `merge.auto: true`, `foremand` evaluates the current-head merge plan when it observes a passing `Pair review` check or when all required checks first pass. It also evaluates the plan when an approval or dismissal clears the last active request for changes, `Pair review` has passed on the current head, and no required check is failing. For an eligible live implementer lane, it confirms the repository arming gates and enables GitHub auto-merge with `merge.method` as needed. If GitHub reports that the PR is already `CLEAN`, Foreman tries to merge the evaluated head using that method. Once GitHub confirms arming or the merge, Foreman parks the lane, revokes its capability, emits `lane_parked_armed`, and stops the departing process in the background. The merge webhook or catch-up sync records a merged PR and verifies its lane. A failed required check, a required `Pair review` that is no longer approved, an active request for changes, or a refused arming gate or plan leaves the lane running.

Use `foreman park-armed` to park an active lane for an armed pull request. `foremand` reads the pull request from GitHub and refuses with `conflict` unless it is open, targets the lane's repository, belongs to the lane's issue and has auto-merge armed on its current head. It also refuses with `conflict` unless `foreman-relayd` finds no workflow changes, or only Tier 1 changes, at that head. If it has merged, the lane settles as `merged` instead. Switching auto-merge off later leaves the lane parked. It revokes `FOREMAN_LANE_CAP` via `foreman-brokerd` and emits `lane_parked_armed`. A repeat for the same attempt and PR succeeds without another transition or event. `pair land --park-armed` accepts the same retry with the attempt's unexpired capability only while the `foremand` process that parked the lane keeps running. After a `foremand` restart, the retry is refused with `forbidden`. On a [PR-only host](setup.md#pr-only-and-backend-only-hosts), `foremand` refuses to park a lane with `pr_only`. Other lane operations continue to require an active capability.

If `foremand` restarts before a departing process exits, it keeps that process's port block reserved, stops the process in the background, and releases the block after the process exits.

#### foreman events

```sh
foreman events [REPO] [--since <SEQ>] [--limit <N>] [--wait-batch] [--batch-ms <MS>] [--max-wait-secs <SECS>] [--json]
```

Subscribes to `foremand`'s persisted and live Unix-socket push stream (`events.subscribe`), optionally filtered by `[REPO]`, starting strictly after `--since <SEQ>` and stopping after `--limit <N>`. Under `--json`, emits compact NDJSON (flushed per line). Exits `0` cleanly on `StreamDone` or downstream `BrokenPipe`, and `2` on daemon disconnect.

Repository-scoped replay and live streams deliver repository events and host-wide `_global` events such as `rate_limit_alert`. Use the unscoped stream for `host_pressure_changed`.

The default stream stays open. `--wait-batch` sets both of these independent timers unless overridden.

- `--batch-ms <MS>` (`0..=30000`, default with `--wait-batch` is `250`) starts a fixed window after the first matching live event or nonempty replay. Later events do not extend it. Zero drains the replay or delivers one live event and returns immediately.
- `--max-wait-secs <SECS>` (`1..=3600`, default with `--wait-batch` is `1800`) ends an idle subscription. First delivery cancels this timer, even when used alone.

Batch completion (`batch_complete`) and idle expiry (`heartbeat_timeout`) both exit `0`. The terminal frame stays off stdout, so a heartbeat produces zero lines. Resume from the highest processed `seq`, retaining the previous cursor on a heartbeat. Invalid values and socket or daemon errors exit `2`.

The v2 envelope carries `seq`, `repo`, and `event`. The event payload supplies the `type` and `ts_unix` fields.

- Lane and queue events include `lane_started`, `lane_exited`, `lane_parked_armed`, `lane_resumed`, `lane_stalled`, `lane_overdue`, `queued_launch_held`, `queued_launch_fired`, and `workflow_scope_decided`.
- Pull request events include `pr_opened`, `pr_linked`, `pr_merged`, `pr_closed`, `pr_head_changed`, `pr_base_changed`, `pr_conflict_detected`, `pr_behind`, `pr_attention_changed`, and `approval_armed`. A `pr_behind` event reflects GitHub's reported `BEHIND` merge state.
- Repository events include `gate_cleared`, `became_ready`, `refinable_changed`, `paused`, `resumed`, `health_changed`, and `release_changed`.
- Verification events include `check_failed`, `checks_passed`, `review_changes_requested`, `pr_check_started`, `pr_check_held`, `visual_qa_started`, `visual_qa_result`, `visual_default_result`, `visual_qa_held`, and `acceptance_gate_held`.
- Operational events include `notice_emitted`, `rate_limit_alert`, and `host_pressure_changed`.

PR attention that starts after a set time, such as `disarmed` or `review-stalled`, and readiness that waits for a `not_before` date are on the daemon's wake schedule. Their events are sent when the time comes, without waiting for a webhook or catch-up sync.

`review_changes_requested` includes `changed_lines`, `diff_growth` and `oscillation_warning` when the latest review that still requests changes is from the Pair reviewer App, on the current PR head, and that head has its `Pair review` check. They are absent in every other case, or when the metadata or that check cannot be read. `oscillation_warning.granularity` is `lineage`, `hotspot` (nearby lines) or `file`.

`lane_exited` includes the resolved `outcome` and the linked open or merged `pr` when available. It retains the process `exit` and `attempt_id`. For an attempt without a recorded PR, an open PR takes precedence over a merge, and a merged PR is eligible only when its update is at or after the attempt started.

On a watched exit from a live generation or a parked generation that still owns the attempt, `foremand` reads `$FOREMAN_RESULT` before reclaiming the private temporary directory. It accepts regular UTF-8 files of up to 64 KiB.

A verified merge resolves to `completed` and drops the reported cause. Foreman then gives stops, kills and login failures precedence over an armed PR or a lane report. An open PR with auto-merge armed otherwise resolves to `exited_with_pr` and treats a `merged` report as compatible. In the remaining cases, a lane can report `hand_back`, `ask_user`, `not_actionable` or `failed`. A `merged` report in those cases records a disagreement and resolves to `exited_with_pr` for an open unarmed PR or `failed` when there is no linked PR.

The event includes optional `cause`, `notes` (trimmed and limited to 2,000 characters), `questions` (each with `owner`, `question`, `options` and `recommendation`), and `disagreements`. Disagreements describe invalid results or conflicts with observed outcomes and PRs. A missing result file needs no report.

The lane monitor reports stalls after `lanes.stalled_alert_minutes` without a linked open PR or recent changes to the lane's child processes. A stable set of resident children can still stall. The monitor reports overdue attempts at `lanes.overdue_p90_multiple` times the nearest-rank p90 from up to 20 completed attempts of at least one minute in the last 30 days, with at least four samples. Each alert fires once per attempt during the daemon session.

Queued launch events follow explicit requests on the founder socket. `launch.queue` takes `repo`, `issue`, `blocker`, `reviewed_running` and `reviewed_open_prs`. The review fields are arrays of issue and PR numbers. `launch.queue_cancel` takes `repo` and `issue`. Both accept `dry_run`. The daemon holds these requests in memory, checks current admission and reviewed context when the blocker closes, and emits one result for the request. The request stays queued while host pressure blocks launches and admission is retried when pressure clears. A fresh request while the blocker is open replaces the review.

The daemon reads diagnostic and QA observations through their founder-authenticated sockets. It retries unavailable sidecars on subsequent polls.

A pull request head gets one `visual_qa_held` or `pr_check_held` event for each reason. Retries of the same head add none. Besides the reasons that the sidecars report, a head is held when `foreman-qad` or `foreman-diagd` is unreachable or answers with a state that `foremand` does not know, such as an unrecognized verdict, status or gate conclusion. A pull request from a fork is not held for an unreachable `foreman-qad`, since it gets no assessment. Reports about a closed pull request or an earlier head hold nothing. After the last failed Visual QA attempt, one `visual_qa_held` says that no further attempt will start for the revision.

`acceptance_gate_held` reports a gate conclusion of `failure` or `action_required` that waiting will not clear. The event is held back, whatever other reasons the gate lists, while `Pair review` or the `Visual QA` check has not finished or a Visual QA retry is due. It is dropped once the `Visual QA` check passes. It is sent once neither is the case and the gate still blocks, without the Pair reasons that an approval has settled. A gate of an earlier head is dropped. A pass withdrawn because the classification changed sends none, since `foremand` classifies the head again.

On configured Visual QA repositories, `visual_default_result` reconciles both the QA daemon's default-branch assessment feed and observed `Visual QA (default branch)` checks on merge commits. A result from the feed carries the `scenarios`, the `run_id` and, for a blocked run, the `reason` with the scenario and cause when known. Its scenarios list at most eight `findings` in total, in scenario order, and `findings_omitted` counts the others. A result derived from the check alone identifies the check by commit and context and has an empty `scenarios` array. If it was sent first, the feed result follows as a second event for that commit.

On repositories with `visual_qa`, webhooks publish `Visual QA classification` immediately for eligible PRs targeting the default branch: on the first event that `foremand` sees for a PR, on every `synchronize` and `reopened`, and when the head, base or closing issues change. An edit of a PR without closing issues also starts a Visual QA pass, because its `Refs` lines can name another issue. Any other event for a PR that `foremand` has already recorded, such as a repeated `opened` or a label change, starts none. The policy, scenario evidence and changed files are pinned to the live trusted PR base and revision. A trusted `non-ui` classification publishes `Visual QA` immediately through the QA daemon's founder socket. Eligible same-repository UI PRs dispatch background Visual QA assessments only after the configured Reviewer App's `Pair review` check succeeds on the current head. A head change or PR closure cancels an in-flight PR assessment. Catch-up sync and successful check completions can start an assessment or refresh a `Visual QA` gate waiting on `Pair review`. Verified default-branch merges trigger default-branch Visual QA, which publishes `Visual QA (default branch)`. The QA daemon retires an earlier automatic pass when the revision no longer qualifies.

A QA daemon refusal with `invalid_params` ends retries for the current PR head, base and Visual QA policy. A change to any of the three allows another assessment.

`foremand` retries other failed PR assessments when their backoff ends: 60 seconds after the first failure, doubling to 30 minutes. It stops after six failures for the same head, base and policy. A retry never starts the first assessment of a new head or base; webhooks, catch-up sync and retried passes do. An assessment that the QA daemon refuses for capacity, cancels, or never accepts because it is unreachable or shutting down does not count as a failure. It is retried after 15 seconds, doubling to 5 minutes. A Visual QA pass that fails on a GitHub or sidecar error uses the same 15-second backoff, or waits until GitHub's quota resets when the error gives a reset time. Unrelated webhooks and host pressure do not postpone these retries. `foremand` logs each one as `wake scheduled`, `wake replaced`, `wake run` and `wake settled`, with its key, cause and due time.

A pass that cannot read a PR's changed files or evidence is retried on the same 15-second backoff. Until a retry succeeds, it publishes no `Visual QA classification` and leaves a passing `Visual QA` check in place. When GitHub's quota runs out during an assessment, the QA daemon refuses it with `rate_limited` and the reset time. That does not count as a failure, and the next attempt waits for the reset.

Default-branch assessments follow the same retry rules, and each commit keeps its own deadline. A push or sync does not bring that deadline forward. When GitHub answers that no merged pull request is behind a commit, `foremand` asks again after 60 seconds and once more 120 seconds later, then stops. A merge webhook for that commit restarts the search. A failed or incomplete answer is retried and does not count towards the three. A commit whose evidence is itself invalid or over the limits is not assessed, and `foremand` logs a warning. After a restart, only the branch's current commit is picked up again.

#### foreman verify

```sh
foreman verify <REPO> [--dry-run] [--json]
```

Verifies terminal PRs for `<REPO>`, revokes remaining capability tokens, and reclaims merged or retired workspaces in O(1) via `rename`-and-reap. `--dry-run` reports pending transitions and reclaims without mutating state.

On a closed issue, a lane without a recorded PR can transition to `merged` by matching the highest-numbered linked merged PR updated at or after the lane started. Verify records the matched `pr_number`. Without a matching merge, verify retires exited lanes on closed issues once any bound or linked PRs have closed. Verify uses the issue and PR records Foreman has ingested.

Live verification emits `pr_merged` and `pr_closed` for lane transitions only before a repository has a persisted watch baseline. With a baseline, the shared webhook and catch-up transition engine emits these PR events.

#### foreman reconcile

```sh
foreman reconcile <REPO> [goal selectors] [--json]
```

Computes read-only owed reconciliation actions from SQLite state (`wake_conflict`, `wake_check_failed`, `wake_review_changes_requested`, `inspect_stalled_lane`, `verify_merged_pr`, `review_notice`). Open notices, including launch failures and informational notices, appear in the output. Exits `0` when the output is empty or contains only `info` and `health` notices. Every other finding causes exit `1`.

Each action includes a `guide` with the reference path and heading anchor relative to the installed coordinator skill. `command` gives the Foreman command when one handles the action. For `verify_merged_pr`, it is `foreman verify <REPO> --json`. A `wake_*` action with a linked issue gives a `foreman resume` preview with its corresponding `--reason` and `--dry-run --json`. The unlinked wake, stalled-lane inspection and notice actions omit `command`. See the [reconcile result schema](../contract/schema/command-results.schema.json#/$defs/v2-reconcile).

Lane results yield `action_required` notices for decision questions, resolved `hand_back`, `ask_user` and `not_actionable` outcomes, reported failures with a cause or notes, and disagreements. The `review_notice` action carries the notice ID and message, including any question owner, options and recommendation.

#### foreman exec

```sh
foreman exec --slot <KIND> [--wait-timeout-ms <MS>] [--lease-ttl-secs <SECS>] [--json] -- <COMMAND>...
```

Acquires a named resource slot lease (for example `--slot build`) from `foremand`, runs `<COMMAND>...` in its own process group with background lease heartbeats, and releases the lease on exit (propagating the child's exit code). `--lease-ttl-secs` is clamped by `foremand` to `10..=600`.

`foremand` grants 3 build slots by default, because one Cargo build can use every core. To change it, set `governor.max_builds` in the file passed to `foremand --config` and restart `foremand`. `--wait-timeout-ms` waits up to `600000` ms for a slot. If it is `0` or omitted, a full host refuses at once. Waiting callers have no order: any of them can take the next free slot. A refusal or an expired wait reports `concurrency_limit` and exits `2`. If `foremand` is not running, the error contains `failed to connect to Unix socket`.

- Human mode inherits stdin, stdout, and stderr directly for live streaming. `--json` captures up to a 1 MiB tail ring per stream (draining to EOF and trimming split leading UTF-8 bytes when truncated) and emits `lease`, `exit_code`, `stdout`, `stderr`, `stdout_truncated`, and `stderr_truncated`.
- `SIGTERM` and `SIGINT` are forwarded to the child process group (escalating to `SIGKILL` after a short grace period if any group member survives), the lease is released, and `foreman exec` exits `128 + signal` (suppressing `--json` stdout output on signal termination).
- Terminal `slot.heartbeat` errors (such as a revoked capability or missing/expired lease) immediately terminate the child process group, emit the scrubbed error on stderr (plus the standard CLI JSON error envelope on stdout when `--json` is set), and exit `2`.

---

### Supervision & lifecycle

#### foreman status

```sh
foreman status [REPO] [--json]
```

Reports global daemon status or single-repository status when `[REPO]` is given, including tracked repositories, active lanes, open notices, governor pressure, sidecar health, `event_cursor`, `webhook_stats`, and `uptime_secs`.

The repository-scoped `event_cursor` includes that repository's events and host-wide `_global` events.

JSON `repos[]` entries use the same metadata fields as `bootstrap.repo`. Use `foreman config <REPO>` to inspect repository configuration.

In `--json`, a `repos[]` entry also has a `main_health` object when `foremand` has a readable cached configuration and stored default-branch commits for the repository. The command makes no GitHub request for it, so it is as recent as the last sync or webhook.

- `latest` is the newest default-branch commit and its `status`: `none`, `pending`, `missing`, `failed` or `passed`.
- `last_completed` is the newest commit that passed or failed. `incident` describes the open failure and its checks. `recovered` is the fingerprint of the failure that the commit ended.
- `release` holds `latest` and `last_completed` for the checks declared under `release` in `.github/foreman.yml`, and is `null` without them. Releases that `foremand` detects from workflow files are not included.

Without `--json`, each repository that has `main_health` gets one more line, with commits cut to seven characters:

```text
  acme/app main health (advisory): latest pending ccccccc, last completed passed bbbbbbb, open failure aaaaaaa; release: latest none ccccccc
```

`last completed` is left out when no commit has passed or failed, and `release` when `release` is `null`. `open failure` names the commit of an `incident` that a later passing commit did not end, for example because it skipped the failed check. Default-branch health is advisory: a failure changes neither the exit status nor what `foreman plan` admits.

With or without `[REPO]`, `--json` includes the top-level boolean `github_sync_configured`. It reports whether `foremand` has a GitHub sync client. A value of `true` does not verify token permissions or indicate that a repository has finished syncing.

In `--json`, a `lanes[]` entry has a `live_occupancy` object while its process runs and has reported context use or has a configured window. The object holds what is known so far:

- `peak_input_tokens` is the largest input of a single model call. It does not drop after a compaction, so it is not the current occupancy.
- `context_window` is the configured window, or without one the window that Claude reports in a result.
- `compaction_count` counts the compactions observed.
- `peak_utilization_pct` is the peak as a whole percent of the window, from 0 to 100.
- `usage_reporting` is `absent` before any usage report, `zero_from_provider` while every report counts zero tokens, `reported` after a positive one, and `lost` once lost or unreadable output may hide token use.
- `assistant_turns` and `tool_calls` count the assistant messages and tool calls observed on the main thread. After a loss they are lower bounds. `elapsed_secs` is the whole seconds since the generation started.

An unknown value is absent, never `0`. Codex reports no peak, and Antigravity reports neither a window nor compactions. Lost output removes the peak, its percentage and the compaction count. A lane that `foremand` reattached after a restart has no `live_occupancy`. On `foremand-lane.sock`, `status` returns the same object as `occupancy`, only for the attempt that the caller's capability names.

`foremand` logs a warning once per generation for at least 60 `assistant_turns`, and once for at least two change requests on the pull request. It checks both when a turn ends without lost output and when the pull request gets a change request. The warnings never act on the lane. When a generation ends, it logs `result_observed` (the harness reported the result of its last turn), `scanner_lost` and `committed_park` as separate fields.

`recent_launch_failures` counts attempts that failed before creating a lane process in the last 24 hours. With `[REPO]`, the summary covers that repository. Intentional stops, retirements, shutdowns and restart cancellations are excluded. The summary contains `count`, `latest_issue` in `OWNER/REPO#ISSUE` form, `latest_at` in Unix seconds, and `latest_cause`. When the count is zero the three latest fields are `null`.

`governor.pressure` includes `cpu_load_1m` and `cpu_cores` when available. The governor uses the higher of current kernel memory pressure and confirmed CPU pressure. It applies memory pressure immediately on each successful sample.

The governor compares one-minute load divided by available CPU cores with `governor.cpu_load_warn_per_core` and `governor.cpu_load_critical_per_core`. The defaults are `2.5` for `warn` and `3.5` for `critical`, inclusive. Each boundary recovers at or below its entry threshold multiplied by `governor.cpu_load_recovery_ratio` (default `0.8`, strictly between zero and one). Crossing either boundary in either direction requires `governor.cpu_load_confirm_polls` consecutive qualifying readings (default `3`, valid range `2..=60`). The initial reading counts toward confirmation. The default poll interval is five seconds.

An unavailable CPU reading interrupts confirmation and retains the last confirmed CPU level. A failed host sample also retains the previous pressure reading and sample timestamp.

#### foreman lanes

```sh
foreman lanes <REPO> [--all] [--json]
```

Lists active implementer lanes for `<REPO>` (add `--all` to include terminal `exited`, `merged`, and `retired` attempts). JSON `lanes[]` rows expose `attempt_id`, `repo`, `issue`, `attempt_num`, `state`, `route`, `account`, `pid`, `thread_id`, `workspace_path`, `port_base`, `pr_number`, `exit_cause`, `started_at`, and `ended_at`.

When Foreman observes a linked PR at exit, it fills an empty `pr_number`. Ingest can also fill this field for an opened, reopened or newly linked PR that points to exactly one issue whose latest lane is exited and started by the time the PR was updated. Foreman passes over lanes retired before a process was created when choosing that attempt.

Rows with a recorded `skill` include it in JSON. Resume uses that skill for the lane prompt. Older rows omit `skill`. On resume, they use `design.skill` for design issues and `implementer.skill` for other issues.

When Foreman accepts a lane-reported outcome, `exit_cause` appends it to the process cause, for example `exited(0): hand_back (spec_gap)` when the lane also reports a valid cause.

#### foreman logs

```sh
foreman logs lane <UUID | issue:<N> | pr:<N>> [--repo <REPO>] [--gen <N>] [--tail <N>] [--follow] [--raw] [--json]
foreman logs design <UUID | issue:<N> | pr:<N>> [--repo <REPO>] [--gen <N>] [--tail <N>] [--follow] [--raw] [--json]
foreman logs review <UUID | issue:<N> | pr:<N>> [--repo <REPO>] [--round <N>] [--reviewer <ID>] [--tail <N>] [--json]
foreman logs qa <UUID | issue:<N> | pr:<N>> [--repo <REPO>] [--scenario <ID>] [--tail <N>] [--json]
foreman logs daemon <foremand | brokerd | relayd | reviewerd | qad | diagd> [--tail <N>] [--follow] [--err] [--json]
```

`logs lane` shows the output of one generation of a lane attempt. A generation is one run of the lane process: the launch, or a later resume. Without `--gen`, the newest generation is shown. `logs design` does the same and accepts only design lanes.

- A UUID must be lowercase and hyphenated, as Foreman prints it.
- `issue:<N>` and `pr:<N>` select the newest attempt that ran, or the newest review job or assessment. A bare number is refused because it could mean either.
- Without `--repo`, the repository is the current checkout's if `foremand` manages it or is offline. Otherwise it is the only repository that matches. When several match, the command lists them and exits `2`.
- `--tail <N>` limits the output to the last `N` records, or lines for `logs daemon`. `logs daemon` shows the last 200 lines by default.
- `--raw` prints the stored JSONL records unchanged. They are already scrubbed. No option shows unscrubbed output.
- `--json` prints one object with `attempt_id`, `generation`, `summary` and `records`, or `path` and `lines` for `logs daemon`. With `--follow`, it prints one JSON object per line instead.
- `--follow` prints new records until the generation ends, its log is full or removed, or `SIGINT`. All of these exit `0`, unless the generation ended without a record. It keeps going while `foremand` is offline, and exits `2` when `foremand` refuses it or cannot be verified.

`foremand` must run to resolve `issue:<N>` or `pr:<N>`. With an attempt UUID, the command falls back to the local file when `foremand` is offline. `logs design` and `--repo` then show a generation only if its own `generation_start` record names that role and repository. The exit status is `1` when nothing matches, the generation has no records or the output is gone, and `2` on usage or runtime errors.

**Lane logs.** `foremand` writes the output of each attempt to `~/Library/Logs/foreman/lanes/<attempt UUID>.jsonl` (`0600` in a `0700` directory). Each record has `v`, `ts_ms`, `gen`, `seq` and `stream`. `stdout` and `stderr` records carry one line of `text`. `meta` records carry an `event`, such as `generation_start`, `generation_end`, `capture_interrupted` or `cap_reached`.

Before it stores a line, `foremand` replaces the lane capability, credentials that it recognizes by name or format, and PEM blocks, and makes terminal control characters visible. Free text can still contain secrets that it cannot recognize, so treat the logs as sensitive.

`foremand` inspects a whole line of up to 1 MiB before it shortens it or leaves it out. A stored record is at most 64 KiB. Some output is left out on purpose, once the whole line was inspected and holds no PEM block:

- If a record is too long, the strings of its tool results are cut to 1 KiB each, and each cut string says how many bytes are missing.
- A record that is still too long is replaced by a `record_omitted` record with its `reason`, `source` and `omitted_bytes`.
- `thinking_tokens` progress records are dropped without a record of their own.

`bytes_omitted` in `generation_end` and `capture_interrupted` is the sum of these bytes. They are not a loss: they do not count in `bytes_dropped`, and `summary.capture_status` can still be `complete`.

Foreman also leaves out output that it cannot check or must not show. It counts these bytes in `bytes_dropped`, and the status is then `partial` at best:

- a line longer than 1 MiB, or one that is not UTF-8 (`record_suppressed`). Such a line can hide the start of a PEM block, so all later lines on the same stream are withheld until the generation ends (`text_withheld` with the reason `unknown_after_loss`). A PEM end marker does not end this
- the lines of a PEM block that continues after its first line, up to its end marker, and a line longer than 64 KiB that holds a PEM block (`text_withheld` with the reason `pem_block`)
- output dropped because the lane wrote faster than it could be read or stored (`stream_discontinuity`), with the same effect on the lines after it
- a last line without a newline (`fragment_discarded`).

One log holds at most 32 MiB. After that, output is dropped and the lane keeps running. A full or failing disk does not affect the lane either. Foreman removes a log 14 days after its attempt last ran, and removes the oldest completed logs first while all logs together exceed 2 GiB. It deletes the stored details of a generation after 90 days.

`summary.capture_status` reports the state of the log. `summary` is `null` while `foremand` is offline.

| Status         | Meaning                                                                                              |
| -------------- | ---------------------------------------------------------------------------------------------------- |
| `active`       | The generation is running                                                                            |
| `complete`     | All output is stored, apart from redacted secrets and what was omitted on purpose                    |
| `partial`      | Some output was dropped or withheld, or something still held the output open when the process exited |
| `truncated`    | The log reached 32 MiB                                                                               |
| `interrupted`  | `foremand` stopped while the lane was running. Later output is not stored                            |
| `write_failed` | Writing failed                                                                                       |
| `pruned`       | Retention removed the log                                                                            |
| `unavailable`  | No output was stored                                                                                 |

**Review and QA transcripts.** `logs review` shows what the models of one review or discussion job wrote, and `logs qa` does the same for one Visual QA assessment. `foreman-reviewerd` and `foreman-qad` keep these [transcripts](architecture.md#sidecar-history) and serve them to the founder, so no `sudo` is needed. A UUID names a job or an assessment.

- `--round` and `--reviewer` select the newest job of that round or reviewer.
- `--scenario` selects the newest assessment with that scenario, and shows only its screens and records.
- `issue:<N>` finds only work that names the issue. `pr:<N>` finds all work on the pull request, whoever started it.
- Without `--tail`, the whole transcript is shown. Output appears when a model process ends, so there is no `--follow`.
- The first line sums up the job or assessment. `logs qa` adds a line for each screen. Control characters in the output are made visible.

`--json` prints one object:

| Field                     | Content                                                                                 |
| ------------------------- | --------------------------------------------------------------------------------------- |
| `job`                     | `logs review`: the row of `reviewer.list_jobs`                                          |
| `assessment`, `screens`   | `logs qa`: the answer of `qa.assessment_detail`                                         |
| `records`                 | The stored records, oldest first                                                        |
| `status`                  | `eof` when all was read, or `pruned`, `unavailable`, `stale_cursor` or `failed`         |
| `capture_status`, `error` | How much of the output the transcript holds, and why reading failed. Each can be `null` |

The exit status is `1` when nothing matches or the transcript has no matching records, is pruned or is unavailable. It is `2` when the sidecar cannot be reached or verified, or the transcript was replaced while it was read. Records shown before that are incomplete.

The commands connect to the sockets in [Daemon topology](isolation.md#foreman-v2-daemon-topology-and-port-isolation) and accept only the UID of the sidecar's service account. For another installation, set `PAIR_REVIEWER_SOCKET` and `PAIR_REVIEWER_UID`, or `PAIR_QA_FOUNDER_SOCKET` and `PAIR_QA_UID`. A socket outside `/var/run/foreman` must belong to your own account unless you set the UID.

**Daemon logs.** `logs daemon` reads `~/Library/Logs/foreman/foremand.{out,err}.log`, or `/var/log/foreman/<service>/<service>{,.err}.log` for a sidecar. `--err` selects the standard error log. It needs no `sudo`.

The command refuses a log that is a link or is in a linked directory, has more than one link, belongs to another account or is writable by others.

#### foreman debug-bundle

```sh
foreman debug-bundle <UUID | issue:<N> | pr:<N>> [--repo <REPO>] --out <NEW_DIR> [--max-bytes <N>] [--json]
```

Collects what `foremand`, `foreman-reviewerd` and `foreman-qad` recorded about a lane attempt, an issue or a pull request. It changes nothing in the daemons.

**A bundle is sensitive.** It holds free text from lanes and models. Known credential formats are redacted again, but other secrets and private code can remain. Read the files before you share any of them.

`--out` must not exist, not even as a link, and the path to it must not contain a link. Only links of the system itself, such as `/tmp` on macOS, are accepted. The command creates the directory with mode `0700` and its files with `0600`, and refuses a parent directory whose ACL would give other accounts access:

| File                                | Content                                                                    |
| ----------------------------------- | -------------------------------------------------------------------------- |
| `manifest.json`                     | What the bundle holds and what is missing                                  |
| `lane/summary.json`                 | One `lane` entry per attempt, and each `finding` and `notice` of its issue |
| `lane/generations.json`             | The generations of the attempts                                            |
| `lane/<attempt UUID>.jsonl`         | The [lane log](#foreman-logs)                                              |
| `reviews/jobs.json`                 | The review and discussion jobs                                             |
| `reviews/<job UUID>.jsonl`          | The transcript of a job                                                    |
| `qa/assessments.json`               | The assessments                                                            |
| `qa/screens/<assessment UUID>.json` | An assessment with its screens                                             |
| `qa/<assessment UUID>.jsonl`        | The transcript of an assessment                                            |

An attempt UUID or `issue:<N>` collects only the reviews and assessments that name that attempt or issue. `pr:<N>` collects all of the pull request. Without `--repo`, the repository is the current checkout's, as for [foreman logs](#foreman-logs). Otherwise it is the only one that `foremand`, `foreman-reviewerd` or `foreman-qad` names for the number. When they name several, the command lists them and exits `2`.

An attempt counts as a lane only when `foremand` knows it or its local lane log exists. While `foremand` is offline, the log alone is enough, provided that `foreman-reviewerd` or `foreman-qad` answers.

`--max-bytes` limits all files together, the manifest included. The default is 64 MiB and the minimum 4096. Transcripts are written last, so they are cut first, at the end of a record.

`manifest.json` has these fields:

- `schema_version` is `1`, and `sensitivity` is `local_founder_only_contains_free_text`.
- `selector` and `repo` name what was collected.
- `correlation.status` is `exact` when every record names the same attempt, `ambiguous` when the records name several, and `unknown` when some name none or could not be read. `correlation.attempts` lists the named and the confirmed attempts, and `correlation.unlinked_records` counts the reviews and assessments that name none. An empty `qa/assessments.json` does not mean that no assessment was required.
- `files` lists `path`, `bytes` and `truncated` of each file except the manifest. `bytes_written` includes the manifest.
- `truncated` is `true` when `omitted_or_truncated_files` names a file or the manifest itself was shortened. `manifest_entries_omitted` counts the entries that it then lacks.
- `warnings` have a `source`, `code`, `id` and `message`, for example for a daemon that did not answer, a pruned transcript or a missing lane log.

`--json` prints `path`, `files`, `lanes`, `reviews`, `assessments`, `correlation`, `bytes_written`, `max_bytes`, `truncated` and `warnings`. The exit status is `0` when a bundle was written, even with warnings, and `1` when nothing is recorded. Nothing is created on `1`. It is `2` on usage or runtime errors, such as an existing `--out`, no daemon that answers, or nothing found while a daemon did not answer.

A daemon that is missing or refuses a request only causes a warning. A daemon that runs under another account than expected, or an invalid `PAIR_REVIEWER_UID` or `PAIR_QA_UID`, ends the command with `2`.

#### foreman telemetry export

```sh
foreman telemetry export [--last <N>] [--repo <REPO>] [--since <TIME>] [--scrub-repo-names] [--out <NEW_FILE>]
```

Writes one JSON object per line for each lane generation, review job, Visual QA assessment, refinement attempt, closure review and closure follow-up, newest first. The records hold metadata only and are meant for analysis on another host.

- `--last <N>` stops after the newest `N` records of all kinds together.
- `--since <TIME>` takes an ISO 8601 time with an offset, or a date, which starts at midnight UTC.
- `--scrub-repo-names` replaces each repository by `repo-` and 12 digits of a SHA-256 hash of its name. The pseudonym is the same in every export, so someone who guesses a name can confirm it.
- `--out` creates a new `0600` file. It refuses any existing path, a path that ends in `/` or `/.`, and the same links and ACLs as [foreman debug-bundle](#foreman-debug-bundle). It then prints the number of records, or with `--json` an object with `path`, `records` and `unavailable`.

Records are ordered by `started_at_ms` for generations, assessments and refinement attempts, by `created_at_ms` for closure records, and by admission for review jobs, also those that never started. `--since` compares the same times.

Every record has `schema_version` (`1`), `kind` and `repo`. Every record except the two closure kinds also has `started_at_ms`, `ended_at_ms`, `duration_ms` and `phases_ms`. Lane, review and QA records also have `pr`, `harness`, `model`, `effort` and `capture_status`. An unknown or unmeasured value is `null`, never `0`. The other fields depend on `kind`:

| `kind`             | Other fields                                                                                                                                                                                                                                                                                                                                                                                                                            |
| ------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `lane_generation`  | `issue`, `attempt_id`, `attempt_num`, `generation`, `role`, `skill`, `route`, `account`, `provider`, `current_lane_state`, `outcome`, `exit_code`, `park_disposition`, `rounds_reported`, `followups_count`, `peak_input_tokens`, `context_window_tokens`, `auto_compact_tokens`, `compaction_count`, `uncached_input_tokens`, `cached_input_tokens`, `cache_creation_input_tokens`, `output_tokens`, `bytes_captured`, `bytes_dropped` |
| `review_job`       | `head_sha`, `origin_issue`, `origin_attempt_id`, `corr_issue`, `corr_attempt_id`, `corr_source`, `loop_id`, `job_id`, `reviewer_id`, `job_kind`, `scope`, `round`, `state`, `verdict`, `admitted_at_ms`, `findings_by_severity`, `resolutions_by_disposition`, `verifier_decisions`, `discussion_exchanges`, `error_code`, `transcript_bytes`, `bytes_dropped`                                                                          |
| `qa_assessment`    | `head_sha`, `corr_issue`, `corr_attempt_id`, `corr_source`, `assessment_id`, `target_kind`, `status`, `screens_total`, `screens_passed`, `screens_failed`, `vision_invoked`, `error_code`, `transcript_bytes`, `bytes_dropped`                                                                                                                                                                                                          |
| `refine_attempt`   | `issue`, `attempt_id`, `dry_run`, `outcome`, `failure_code`, `gap_count`, `warning_count`                                                                                                                                                                                                                                                                                                                                               |
| `closure_review`   | `review_id`, `source_issue`, `source_kind`, `reviewed_leaves`, `has_rfc`, `product_gaps`, `production_items`, `created_at_ms`                                                                                                                                                                                                                                                                                                           |
| `closure_followup` | `source_issue`, `followup_issue`, `wave`, `resolution`, `gap_kind`, `leaked_stage`, `created_at_ms`                                                                                                                                                                                                                                                                                                                                     |

A `closure_review` is one completed review, also one without gaps. Foreman records it on a live `issue-write --close --completed-epic`, and on a live `--append-decision --by coordinator --summary 'goal closure review'` that has a `Covers:` line. A `closure_followup` is one issue filed or attached with `--gap-kind` and `--leaked-stage`, and keeps its first record. Both hold numbers and values from fixed lists only, are kept for 90 days, and are left out with a notice when `foremand` is too old to list them:

- `source_kind` is `epic` or `goal`. `reviewed_leaves` counts the Epic's sub-issues or the issues in `Covers:`.
- `has_rfc` tells whether the reviewed issue, or the Epic above a goal's carrier, cites a file under `docs/rfcs/`.
- `product_gaps` counts the review's `product:` items; `production_items` counts accepted `production:` notes (`0` when a review omits them, and still counted when historical-format `production:` notes are present).
- `resolution` is `created`, or `reused` for an issue that already existed.
- `gap_kind` and `leaked_stage` have the values listed under [foreman issue-write](#foreman-issue-write).

A `refine_attempt` is one `foreman refine --apply` call that named a valid repository and issue, also a dry run or a refused one:

- `outcome` is `applied`, `dry_run_ok`, `partial` (the body was written, but not all labels), `refused_gaps`, `refused_conflict`, `refused_ineligible`, `verifier_rejected` (the draft is not the one that was verified) or `error`.
- `failure_code` names the cause from a fixed list, and is `null` for `applied` and `dry_run_ok`.
- `phases_ms.preview_ms` ends at the first write to GitHub, and `phases_ms.apply_ms` is `null` if there was none.
- Foreman keeps attempts for 90 days. An older `foremand` that records none is named on stderr, and the export goes on.

The token fields of a generation hold what its harness reported in its output:

- `peak_input_tokens` is the largest input of a single model call, cached tokens included. It is never derived from totals. Codex reports only totals, so its value is always `null`.
- `context_window_tokens` and `auto_compact_tokens` are the limits set for a provider route in the roles file or a fallback in `.github/foreman.yml`. Without a configured window, `context_window_tokens` is the one that Claude reports.
- `compaction_count` counts reported compactions. It is `null`, not `0`, for a harness that did not report any and does not always do so. That applies to Codex and Antigravity.
- `uncached_input_tokens`, `cached_input_tokens` and `output_tokens` are totals of the generation. `cache_creation_input_tokens` is separate from both input totals, and only Claude has it.
- The peak and the totals of Claude leave out its subagents. Its `output_tokens` is `null` if the process ended before its result.
- Codex and Antigravity include the earlier use of a resumed thread in their totals, so the totals of such a generation are `null`.
- Lost or malformed output makes the peak and `compaction_count` `null`, and also the totals. Only a later Antigravity total restores them, because it covers the whole session. A failed Codex turn also leaves the totals `null`. All of them are `null` if the daemon was not watching when the process ended, or if a detached process kept the output open.

Apart from the repository name, text is a validated ID or comes from a fixed list. The export never copies other stored text:

- `skill` is `pair:implement`, `pair:design` or `custom`.
- `harness` is `claude`, `codex` or `agy`. A generation can also have `explicit` for a lane with its own command, or `unknown`.
- `provider` is the provider ID of a routed generation. It is `null` for a native generation, for one recorded before Foreman stored providers, and when the stored value is not a valid provider ID.
- `park_disposition` is `auto_parked` when Foreman parked the generation after arming its pull request, and `manual_parked` when the founder or the lane asked for the park. It is `null` for every other generation and for one parked before Foreman recorded it. Exit code 143 or a signal never sets it. `exit_code` still says how the process ended. `outcome` is `null` for a parked generation whose lane left no valid result.
- `model` is an ID from Foreman's model catalogue, or `custom`. An `effort` that Foreman does not know is `null`.
- `reviewer_id` is `primary`, or `secondary-<N>`, where `N` is a number from the first 60 bits of a SHA-256 hash of the reviewer's ID, plus 1. A reviewer has the same number in every export, so as with `--scrub-repo-names`, someone who guesses an ID can confirm it.
- `error_code`, `job_kind`, `scope`, `state` and `verdict` are `other` when the stored value is not a known one.

A daemon that is not installed or not running is named on stderr, and the export goes on without its records. The exit status is `2` when none of them runs, and on any other failure: a daemon under another account than expected, an invalid `PAIR_REVIEWER_UID` or `PAIR_QA_UID`, a refused request, a timeout or a malformed answer. If that happens on the first page of a listing, nothing is written. Later, the output is incomplete, and a file from `--out` stays.

#### foreman stop

```sh
foreman stop (--attempt-id <UUID> | <REPO> <ISSUE>) [--kill | --term | --grace-ms <MS>] [--dry-run] [--json]
```

Stops a lane process group and revokes its capability token synchronously. Defaults to `SIGTERM` followed by `SIGKILL` after `--grace-ms <MS>` (max `3600000`, daemon default 10s); `--kill` sends `SIGKILL` immediately; `--term` sends `SIGTERM` without escalation.

Stopping a reservation before it has tried to spawn a process returns `new_state: "retired"` in JSON. The reservation does not spend an automatic attempt.

During daemon shutdown, exit watchers and any configured stop-on-shutdown operations share a 10-second deadline. Active lane attempts are stopped concurrently when stop-on-shutdown is enabled.

#### foreman resume

```sh
foreman resume (--attempt-id <UUID> | <REPO> <ISSUE>) [--reason <conflict|check_failed|review_changes_requested|stalled|manual|retry>] [--command <PATH>] [--arg <ARG>...] [--env <KEY=VALUE>...] [goal selectors] [--dry-run] [--json]
```

Wakes a `parked_armed` or `exited` lane (`parked_armed`/`exited` → `resuming` → `running`). `--reason` defaults to `manual`.

Native resume applies the recorded model and effort to the recorded harness, including when the roles file has changed or become unreadable. A different primary harness or a lane with no recorded selection uses the current roles file.

Live resume recomputes sequential resource numbers against the default-branch tree and open PR files. It excludes PRs that close the resumed issue and refuses to resume if the required tree cannot be read. Dry runs skip the allocation tree read.

After stopping a recorded process, `foremand` checks admission again before starting its replacement. If admission refuses an interrupted resume, the lane returns to `parked_armed` when it has a pull request and moves to `exited` otherwise.

#### foreman retire

```sh
foreman retire <REPO> <ISSUE> (--founder | --action <CLASS>) [--dry-run] [--json]
```

Retires the issue's latest lane cleanly in `foremand` under direct `--founder` or delegated `--action recovery-followup` authority while preserving attempt history. It passes over lanes retired by a launch that failed before the lane process existed. Exits `1` on refusal.

#### foreman notify

```sh
foreman notify <REPO> --kind <info|warning|action_required|stall|health|release|rate_limit> --message <TEXT> [--issue <ISSUE>] [--pr <PR>] [--dry-run] [--json]
foreman notify --ack <NOTICE_ID> [--dry-run] [--json]
```

Persists an operator/coordinator notice in SQLite and emits `notice_emitted`.

`--ack` acknowledges any open notice by its ID via `notice.ack`. The JSON result contains `notice_id`, `acknowledged` and `dry_run`. Use `--dry-run` for a read-only check of whether the notice is open. A missing or already acknowledged ID returns `acknowledged: false`.

Foreman acknowledges all notices linked directly to an issue when it closes (and whenever sync later receives that closed issue), and all notices linked directly to a PR when it closes or merges (and whenever sync later receives that merged PR). A merged PR also acknowledges all notices on the issues it closes. Closing an unmerged PR acknowledges only operational notices on those issues. Launching, resuming, or retiring a lane acknowledges its operational notices.

#### foreman handover

```sh
foreman handover <REPO> [ISSUE] [goal selectors] [--today <YYYY-MM-DD>] [--json]
```

Generates a structured coordinator handover summary (Markdown and JSON) covering open PRs, lanes, queues, and open questions.

Unacknowledged lane-result notices appear in `open_notices`. Valid lane findings appear in `findings` with category `lane` and are deduplicated by repository, issue and text. `findings` lists the newest 200 findings in the goal scope, newest first. When more match, JSON sets `findings_truncated` to `true` and the Markdown `## Findings` section ends with a `- Truncated:` line. `recovery-prompt` embeds the same handover.

#### foreman recovery-prompt

```sh
foreman recovery-prompt [REPO] [ISSUE] [goal selectors] [--cwd <PATH>] [--today <YYYY-MM-DD>] [--json]
```

Generates a concise post-compaction recovery prompt for coordinator `SessionStart` hooks. Auto-detects `<REPO>` from `--cwd` git origin when omitted.

#### foreman run-diagnostic

```sh
foreman run-diagnostic <REPO> [--ref <SHA>] (--command <CMD> | -- <ARGV>...) [--diag-socket <PATH>] [--json]
```

Connects synchronously to `foreman-diagd` (`--diag-socket`, `FOREMAN_DIAG_SOCKET`, or `/var/run/foreman/diag/diag.sock`) and invokes `diag.pr_check` at `--ref <40-hex-sha>` (defaulting to the repository's `default_sha` from `foremand status`). Exits `0` on clean exit, `1` on non-zero exit or timeout, and `2` on usage or transport error.

#### foreman relay-gh

```sh
foreman [--timeout-ms <MS>] relay-gh <GH_ARG>...
foreman relay-gh pr view 42 --json number,title
```

Sends the GitHub CLI arguments and `FOREMAN_LANE_CAP` to `relay.gh` at `FOREMAN_RELAY_SOCKET` or `/var/run/foreman/relay/relay.sock`. The client checks the socket peer UID. `PAIR_RELAY_UID` overrides the expected UID, for example when `FOREMAN_RELAY_SOCKET` points to a relay that runs under another account. The relay takes the repository from the capability and validates any explicit repository or URL against it. `pr create` needs exactly one `--head` that names the lane's own branch as `<type>/<issue>-<slug>`, without an owner prefix. Supply a selector for commands that otherwise infer a PR from a checkout. [GitHub CLI command reference](https://cli.github.com/manual/gh_pr_create).

For `gh api`, `GET` and `HEAD` can read paths in the lane repository. `POST` is limited to creating issue comments, PR review comments, and replies to PR review comments. Field and input flags select `POST` unless an explicit method is passed. `--input` requires `POST`. [GitHub CLI API reference](https://cli.github.com/manual/gh_api).

The client forwards up to 1 MiB from a pipe for `--body-file -`, `api --input -`, or `api --field name=@-`. It writes GitHub CLI output bytes to their original streams and propagates the GitHub CLI exit code. A missing capability, invalid `PAIR_RELAY_UID`, peer UID mismatch, relay refusal, or RPC error exits `2` with a diagnostic on stderr. The default RPC read timeout is 75 seconds.

---

### Governance, capacity & alerts

#### foreman authority

```sh
foreman authority show [REPO] [--all] [--json]
foreman authority role set <SCOPE> <ROLE> [--expires <DATE_OR_DATETIME>] [--retry-cap <N>] [--expect-revision <REV>] [--dry-run] [--json]
foreman authority role clear <SCOPE> [--expect-revision <REV>] [--dry-run] [--json]
foreman authority readiness <REPO> --profile <PROFILE> [--subject <ISSUE>...] [--json]
foreman authority check <REPO> --action <CLASS> [--subject <ISSUE>] [--destination <REPO>] [--environment <NAME>] [--workload <NAME>] [--staging-reason <REASON>] [--json]
foreman authority grant <REPO> --id <ID> --allow <CLASS>... --expires <DATE_OR_DATETIME> [--subject <ISSUE>...] [--retry-allowance <N>] [--intake-org <ORG>] [--environment <NAME>] [--workload <NAME>] [--staging-reason <REASON>...] [--expect-revision <REV>] [--dry-run] [--json]
foreman authority update <REPO> --id <ID> --expect-revision <REV> [--allow <CLASS>...] [--add-allow <CLASS>...] [--expires <DATE_OR_DATETIME>] [--subject <ISSUE>...] [--no-goal] [--retry-allowance <N>] [--intake-org <ORG>] [--environment <NAME>] [--workload <NAME>] [--staging-reason <REASON>...] [--dry-run] [--json]
foreman authority revoke <REPO> --id <ID> [--expect-revision <REV>] [--dry-run] [--json]
```

Manages founder-delegated authority roles (`routine`, `autonomous`) and fine-grained grants in `foremand`. `readiness` exits `0` when ready and `1` when uncovered; `check` exits `0` on `allow` and `1` on refusal. `role set`, `grant`, `update`, and `revoke` support `--dry-run` and optimistic concurrency via `--expect-revision`. See [setup step 13](setup.md#13-delegated-authority) for profiles, action classes, and founder terminal confirmation rules.

A change to a role or grant takes effect on Visual QA at once. `foremand` runs Visual QA again for every open PR in the repository it covers, or in all of an organization's registered repositories. A new grant can pass the `Visual QA` check and arm the PR. A revoked or narrowed grant withdraws a delegated pass. `foremand` also checks authority again right before it publishes a delegated pass and right before it arms or merges a PR because of one, so a grant that was revoked or has expired does neither.

#### foreman capacity

```sh
foreman capacity [REPO] [--json]
```

Shows resource governor pressure (`normal`/`warn`/`critical`), active lane and build-slot utilization, per-repository quotas, and active route exhaustion windows. The JSON `governor.pressure` and `governor.build_slots` fields show the same current readings as [status](#foreman-status). At `warn`, `foremand` holds new launches and allows only parked-armed lanes to resume, subject to capacity. At `critical`, it holds all launches and resumes.

#### foreman capacity-clear

```sh
foreman capacity-clear --route <NAME> [--role <ROLE>] --founder [--dry-run] [--json]
```

Clears active route exhaustion marks for `--route <NAME>` (optionally scoped to `--role`). Requires `--founder`. Pass the key exactly as [capacity](#foreman-capacity) shows it, including a `route:` or `provider:` prefix.

#### foreman quota

```sh
foreman quota list [--json]
foreman quota set <REPO> [--max-lanes <N>] [--max-builds <N>] [--weight <N>] [--json]
```

Views or updates per-repository admission quotas and scheduling weights in `foremand`.

#### foreman route-exhaust

```sh
foreman route-exhaust --route <NAME> --reason <REASON> --retry-after-secs <SECS> [--json]
```

Reports a provider route exhaustion window to `foremand` so admission avoids the exhausted route until reset. `<NAME>` is not case-sensitive and selects what the mark blocks:

| `<NAME>`                       | Blocks                                                                  |
| ------------------------------ | ----------------------------------------------------------------------- |
| `claude`, `codex` or `agy`     | The primary route on that harness                                       |
| `route:<name>`                 | Only the provider route or fallback with that name                      |
| `provider:<slug>`              | Every provider route and fallback on that provider                      |
| `open-weights` or `openrouter` | Every provider route and fallback. `openrouter` is the older name       |
| Any other name                 | The provider route or fallback with that name, and all on that provider |

To block only a provider route or fallback that is itself named `open-weights`, use `route:open-weights`.

In `governor.route_failover_order` and `--route`, `open-weights` selects the host's provider route with that name. If the host has none, it selects among all host provider routes and then the repository fallbacks, where a fallback with that name comes before the first declared one. When a host route that the order names is exhausted, the next entry of the order follows. The default order ends with `open-weights`. A lane with an explicit program has no declared provider, so `provider:` marks do not affect it.

#### foreman alert

```sh
foreman alert <REPO> --key <KEY> (--message <TEXT> | --message-file <PATH>) [--dry-run] [--json]
foreman alert <REPO> --key <KEY> --check [--json]
foreman alert <REPO> --key <KEY> --delivered <CHANNEL> [--dry-run] [--json]
foreman alert [REPO] --list [--all] [--json]
```

Records, checks, marks delivered, or lists deduplicated operator outage alerts in `foremand`. `--message-file` is read locally (`<= 1 MiB` regular file).

#### foreman founder-notice

```sh
foreman founder-notice <REPO> --cause <CAUSE> --message <TEXT> [--action <CLASS>] [--issue <N>] [--pr <N>] [--head <SHA>] [--subject <TEXT>] [--dry-run] [--json]
foreman founder-notice [REPO] --list [--all] [--json]
foreman founder-notice --ack <NOTICE_ID> [--dry-run] [--json]
```

Records structured founder notices for durable deduplication. Use `--list --json` to see open notices or `--list --all --json` to include acknowledged notices. A refused recording exits `1`.

Copy a `notice_id` from `foreman founder-notice --list --json` and pass it to `--ack` to remove that notice from the open list. The command exits `2` if the ID is blank or if you combine `--ack` with a repository argument, list options, or record options.

Acknowledgement prints the notice ID. With `--json`, the result contains `notice_id`, `dry_run`, and `acknowledged`. For an open notice, `acknowledged` is `true`. With `--dry-run`, the result previews the change and leaves the notice open. An unknown or already acknowledged ID returns `acknowledged: false` and exits `0`.

#### foreman founder-approval

```sh
foreman founder-approval <REPO> --request --action <CLASS> --kind <KIND> [--issue <N>] [--pr <N>] [--head <SHA>] [--command <JSON_ARGV>] [--dry-run] [--json]
foreman founder-approval <REPO> (--check <ID> | --attempted <ID> | --delivered <ID> | --authorize <ID> | --execute <ID>) [--dry-run] [--json]
foreman founder-approval [REPO] --list [--issue <N>] [--pr <N>] [--json]
```

Manages bounded founder-login approval requests and lifecycle transitions (`request` → `attempted` / `delivered` → `authorize` → `execute`). Exits `1` on refusal.

#### foreman finding

```sh
foreman finding <REPO> --text <TEXT> [--issue <N>] [--category <CATEGORY>] [--json]
foreman finding [REPO] --list [--issue <N>] [--limit <N>] [--json]
```

Records or lists non-blocking coordinator observations (`--message` is accepted as an alias for `--text`). Exits `1` on refusal.

---

### Tracker writes & measurement

#### foreman issue-write

```sh
foreman issue-write <REPO> --create --basis <blocking|founder-request> --title <TEXT> --body-file <PATH|-> [--type <Task|Bug|Feature|Epic>] [--label <LABEL>...] [--milestone <TITLE>] [--blocked-by <TARGET>] [--parent <ISSUE>] [--prerequisite-of <ISSUE> --reason <TEXT>] [--remediation-for <CARRIER> [--founder] [--gap-kind <KIND> --leaked-stage <STAGE>]] [--unmanaged] [--dry-run] [--json]
foreman issue-write <REPO> <ISSUE> --append-decision --by <founder|coordinator> --body-file <PATH|-> [--summary <TEXT>] [--expect-revision <SHA256>] [--add-label <LABEL>] [--remove-label <LABEL>] [--dry-run] [--json]
foreman issue-write <REPO> <ISSUE> --append-question --owner <founder|coordinator|investigation> --body-file <PATH|-> [--founder | --action <CLASS>] [--expect-revision <SHA256>] [--add-label <LABEL>] [--remove-label <LABEL>] [--dry-run] [--json]
foreman issue-write <REPO> <ISSUE> --migrate-question <HEADING> --question <Q<N>> --owner <founder|coordinator|investigation> [--expect-revision <SHA256>] [--dry-run] [--json]
foreman issue-write <REPO> <ISSUE> --close (--merged-pr <PR> | --completed-epic | --not-planned --decision <YYYY-MM-DD> (--founder | --action <CLASS>) | --duplicate-of <ISSUE> --decision <YYYY-MM-DD> (--founder | --action <CLASS>)) [--dry-run] [--json]
foreman issue-write <REPO> <ISSUE> --reclassify-agent --decision <YYYY-MM-DD> (--founder | --action <CLASS>) [--dry-run] [--json]
foreman issue-write <REPO> <ISSUE> [--type <TYPE>] [--set-label <LABEL>...] [--add-label <LABEL>] [--remove-label <LABEL>] [--milestone <TITLE>] [--body-file <PATH|->] [--expect-revision <SHA256>] [--add-blocked-by <TARGET>] [--remove-blocked-by <TARGET>] [--add-sub-issue <ISSUE> [--gap-kind <KIND> --leaked-stage <STAGE>]] [--parent <ISSUE>] [--dry-run] [--json]
```

Performs audited GitHub issue mutations through `foremand`. `--body-file <PATH|->` is read locally in `foreman-cli` (`<= 1 MiB` regular file or stdin `-`); host paths are never sent to `foremand`. Closing with `--not-planned` or `--duplicate-of`, as well as `--reclassify-agent`, requires both `--decision <YYYY-MM-DD>` and `--founder` or `--action <CLASS>`. Exits `0` on success/preview, `1` on refusal or revision conflict, `2` on usage, uncertain, or runtime failure.

`--remediation-for <CARRIER>` files a closure remediation gap for the reviewed Epic or goal carrier and adds the `foreman-closure-remediation` marker to the body. It is refused for Epic and unmanaged creation. Several gaps can be filed in one round. Once a `product:` item in the carrier's closure review resolves to a closed issue, the round is complete and Foreman refuses another one. It also refuses a carrier that is itself a remediation issue or only points to another carrier. `--founder` or `--basis founder-request` overrides these round limits.

`--gap-kind` and `--leaked-stage` attribute the follow-up for [telemetry](#foreman-telemetry-export). They go together, and only with `--remediation-for`, or with `--add-sub-issue` to attribute an issue that already exists. `--gap-kind` is `intent_gap`, `sibling_parity`, `deferred_scope`, `impl_escape`, `policy_gate`, `prod_verify` or `hygiene`. `--leaked-stage` is `investigation`, `refiner`, `verifier`, `implementer`, `pair_reviewer`, `tooling` or `post_deploy`. A live write records the follow-up once per source issue. A repeated `--create` is still refused, but records the matching issue as `reused`.

A live `--close --completed-epic` requires each `product:` item in `## Closure review` that resolves to `#N` to name a direct sub-issue closed as completed. A dry run on cached data checks the sub-issue link and leaves a missing state reason to the live close. Retries on an already closed Epic skip this check. `Resolved: accepted D<n>` remains valid for a founder Decision.

#### foreman issue-intake

```sh
foreman issue-intake <SOURCE_REPO> <SOURCE_ISSUE> --destination <OWNER/REPO> --key <SLUG> --action organization-issue-intake (--existing <ISSUE> | --title <TEXT> --body-file <PATH|-> [--type <TYPE>] [--label <LABEL>...] [--milestone <TITLE>] [--unmanaged]) [--dry-run] [--json]
```

Creates or links an existing cross-repository dependency issue in `--destination` and records the native blocked-by relation on `<SOURCE_REPO>#<SOURCE_ISSUE>` under an active `organization-issue-intake` authority grant.

#### foreman decide

```sh
foreman decide <REPO> <ISSUE> --question <Q<N>> --summary <TEXT> --body-file <PATH|-> (--founder | --action <CLASS>) [--expect-revision <SHA256>] [--dry-run] [--json]
```

Records an authorized answer to open decision question `Q<N>` and clears `needs: decision` once all open founder questions are resolved. Exits `0` on answered/already answered, `1` on refused or gate kept, `2` on usage, partial, or runtime failure.

#### foreman hold

```sh
foreman hold <REPO> <ISSUE> --until <BLOCKER> --reason <TEXT> [--dry-run] [--json]
```

Links local open blocker `--until <BLOCKER>` natively and appends a dated coordinator hold decision to `<ISSUE>`. The same edit updates `lane.spec_hash` when the saved digest matched the issue before the hold. Exits `0` on held/already held, `1` on refusal, `2` on partial or runtime failure.

#### foreman design

```sh
foreman design <REPO> <ISSUE> [--file | --adopt <ISSUE>] [--founder | --action design-adoption] [--dry-run] [--json]
```

Without `--file` or `--adopt`, reports visual design eligibility for product `<ISSUE>`. With `--file`, files a new design issue and links it as a native blocker; with `--adopt <ISSUE>`, adopts an existing design issue under `--founder` or `--action design-adoption`.

#### foreman pr-ready

```sh
foreman pr-ready <REPO> <PR> [--dry-run] [--json]
```

Marks a draft pull request ready for review via `foremand` after successful `Pair review` on its current head.

#### foreman pr-close

```sh
foreman pr-close <REPO> <PR> (--founder | --action pr-closure) [--dry-run] [--json]
```

Closes a superseded pull request under `--founder` or delegated `--action pr-closure` authority.

#### foreman rearm

```sh
foreman rearm <REPO> [--pr <PR>] [--environment-resolved | --performance-measured] [--confirm-unlinked] [--dry-run] [--json]
```

Re-arms GitHub auto-merge on eligible open pull requests (`--environment-resolved`, `--performance-measured` and `--confirm-unlinked` require `--pr <PR>`, and `--environment-resolved` and `--performance-measured` are mutually exclusive).

Automatic PR binding, post-approval arming, and `foreman rearm` require positive local lane ownership: either the lane is already bound to that pull request, or local `foreman-reviewerd` has a capability-authenticated review job for `(repo, pr, head_sha)` whose `origin_attempt_id` matches the local lane attempt. Founder correlation hints do not count as ownership. Pass `--pr <PR> --confirm-unlinked` only when explicitly confirming an unlinked pull request.

The manual sweep shares repository arming gates with post-approval arming and serializes changes to each PR with that path. If GitHub reports that the PR is already `CLEAN` when enabling auto-merge, Foreman reads live check runs and combined commit statuses on the evaluated head and tries to merge that head using the repository's configured merge method only when every required check passes. Missing, pending, failed, or unreadable required checks refuse the direct merge. GitHub rejects the merge if the head has changed. A successful direct merge returns `armed` with the reason `merged already-clean PR`. The merge webhook or catch-up sync records the merged state.

Before it arms or merges a PR, or parks a lane because its PR is already armed, `foremand` asks `foreman-relayd` to classify the PR's workflow changes at that head. Without any, the PR lands as described here. Tier 1 changes land through the relay and need the `squash` method. Foreman refuses a PR whose changes need the founder. It also lands nothing if the relay is unreachable or cannot verify the changes. `--dry-run` applies the same verdict. `foreman rearm` exits `1` when a PR is refused and `2` when GitHub or the relay decided nothing. `foreman disarm` needs no classification.

After a person or `foreman disarm` switches auto-merge off, Foreman does not arm or merge the PR on its own while its head stays the same. `foreman rearm` without `--pr` returns `skipped` for that PR with a reason that names the `--pr` command. Any of these ends the hold:

- someone arms the PR on GitHub, its lane arms it, or `foreman rearm --pr <PR>` does;
- a new head is approved, and GitHub shows that it was force-pushed or committed after the disarm. The sweep requires a passing `Pair review` on that head and no outstanding request for changes.

A lane that disarms its own PR and then hands it back does not hold it, as long as the stored events of that run show both. A crash is not a hand-back. If GitHub's history is unreadable or does not show whether the disarm still applies, Foreman leaves the PR disarmed. `foreman rearm --pr <PR>` does not read that history. A `--dry-run` sweep without GitHub access cannot read it either, so it reports unarmed PRs as `skipped`.

#### foreman disarm

```sh
foreman disarm <REPO> [--pr <PR>] [--late-conflict <ISSUE>] [--dry-run] [--json]
```

Disables auto-merge on approval-gated or late-conflicting pull requests (`--late-conflict <ISSUE>` requires `--pr <PR>`).

The PR stays disarmed after the gate or conflict clears. See [foreman rearm](#foreman-rearm).

A `--late-conflict` disarm raises no `disarmed` or `clean-disarmed` alert until the PR gets a new head, is armed again or closes.

#### foreman check

```sh
foreman check keygen [--key <PATH>] [--json]
foreman check validate <REPO> --file <PATH|-> [--config <PATH>] [--json]
foreman check schedule <REPO> --file <PATH|-> [--config <PATH>] [--key <PATH>] [--dry-run | --publish] [--json]
foreman check cancel <REPO> <CHECK_ID> [--config <PATH>] [--key <PATH>] [--dry-run | --publish] [--json]
foreman check list <REPO> [--json]
foreman check show <REPO> <CHECK_ID> [--json]
```

Signs [scheduled observation checks](../contract/CONTRACT.md#2-repository-configuration) and reads the ledger on the repository's `observations_issue`. Set up the key and the issue first, as [Scheduled observation checks](setup.md#scheduled-observation-checks) describes.

- `keygen` creates the private Ed25519 key `~/.config/foreman/check-signing.key` (mode `0600`) and prints its public key. It never replaces an existing key. Signing refuses a key file that is a symlink, belongs to another user or has another mode.
- `validate` checks a draft offline against the check schema and `--config` (default `.github/foreman.yml`). It exits `1` for an invalid draft.
- `schedule` and `cancel` sign a record and print its comment marker. Only `--publish` sends it to `foremand`, which verifies the signature against its own pinned key and posts the comment once.
- `list` and `show` fold every comment on the issue. They fail if any page or comment cannot be read.
- `show` prints any `summary` and `refs`, the probe, `ready_when`, the outcomes, the assertions and, after a result, `evaluated_at`, any `sample` and the `observed` values. It escapes control characters. `--json` returns the signed schedule and the recorded result unchanged.

A draft is YAML or JSON. The command fills in `version`, `op`, `repo` and `issue`:

```yaml
check_id: nightly-step-latency
not_before: "2027-01-10T00:00:00Z"
deadline: "2027-01-12T00:00:00Z"
target_issue: 7
summary: Confirm that the cached plan keeps the nightly step under its budget.
refs: { pr: 3, doc: docs/latency.md }
spec:
  probe: telemetry
  view: step.latency
  judge_mode: never
  on_pass: comment_issue
  on_fail: notify_only
  assertions:
    - { metric: p95_ms, op: lte, value: 50 }
```

The optional `summary` and `refs` (`pr`, `issue`, `commit`, `doc`) say why the check exists and grant no authority. [Upgrade every reader](setup.md#scheduled-observation-checks) before you publish them.

`--publish` exits `1` unless the comment was delivered. `delivery.status` is one of:

- `delivered`, with the `comment_id`;
- `failed`: nothing was written, because the issue is closed, locked, a pull request or lacks its marker line, the `check_id` is already in use, the cancelled check is not pending, or GitHub refused the comment;
- `uncertain`: GitHub may have written the comment. Run `foreman check list` before publishing again.

The first schedule of a `check_id` is final, and so is its first cancellation or result. `anomalies` lists every check comment that was ignored and why: a bad signature, a copy from another repository or issue, a repeated schedule, or a result that the Foreman App did not post or that names other schedule terms.

The founder socket also serves `check.record_outcome` for the coordinator host. It verifies the signed schedule again, posts the `foreman-check-result:v1` comment, and links it from `target_issue` when the signed `on_pass` is `comment_issue` and the verdict is `passed`. `anchor` and `target` report their deliveries separately. To retry only the link, send `delivery: {"mode": "target_only", "anchor_comment_id": <ID>}`.

`foremand` renders every text about a check from its signed schedule and recorded result alone:

- A schedule comment holds the signed marker on its first line, a headline, and a collapsed `Deterministic check specification`: any `summary` and `refs`, the window, probe, `ready_when`, `target_issue`, `on_pass`, `on_fail`, `judge_mode`, any `failure_key`, and the signed assertions.
- A result comment holds the result marker on its first line, a headline, and collapsed `Deterministic verification details`: any `summary` and `refs`, the verdict, `evaluated_at`, any `sample`, the URL of the schedule comment, the probe, the observed values, any filed or linked Bug, and each signed assertion beside its observed value or `not recorded`. It does not say which assertion failed.
- The summary on `target_issue` lists the verdict, `evaluated_at`, the `sampled_at`, `data_day`, `run_id` and `deployed_sha` of any `sample`, the probe, the observed values, and the URLs of the schedule and result comments. It leaves out `summary` and `refs`.
- A filed Bug lists the same evidence and assertions under `## Choices made`.

Literals appear in code spans. Control characters, backticks, `|`, `<` and `>` in them are escaped, for example as `\u0060`. `foremand` refuses to post a schedule, cancellation or result comment without exactly one `foreman-check:v1` or `foreman-check-result:v1` marker line, and a summary or Bug with any.

Two more modes serve a `failed` verdict whose signed schedule says `on_fail: file_issue`. Neither posts a comment, and both report in `filing`:

- `file_failure` files one Bug, or returns the issue that already reports the failure. It needs `filing: {"area", "priority", "milestone"?, "case_title_prefix"?}`.
- `reconcile_failure` only searches open and closed issues for the Bug of an earlier request.

`filing.status` is `filed` or `linked` with the `issue`, `failed` if nothing was written, `uncertain` if a Bug may exist that was not found, or `skipped`.

#### foreman measure

```sh
foreman measure ticket <REPO> --issue <ISSUE> --obligation <ID> --stage <STAGE> [--pr <PR>] [--root-issue <ISSUE>] [--deployed <SHA>] [--parameters <FILE|->] [--capture-file <FILE|->] [--dry-run] [--json]
foreman measure claim <REPO> <TICKET_ID> [--claimer <NAME>] [--ttl-secs <SECS>] [--dry-run] [--json]
foreman measure import <REPO> <TICKET_ID> --observation <FILE|-> [--publish] [--dry-run] [--json]
foreman measure open-verification <REPO> --pr <PR> [--publish] [--dry-run] [--founder | --action <CLASS>] [--json]
foreman measure refresh <REPO> --pr <PR> [--publish] [--dry-run] [--json]
```

Manages bounded performance measurement tickets, atomic claims, versioned observation imports (`--observation <FILE|->`, read locally `<= 1 MiB`), post-merge verification issue filing (`open-verification`), and SHA-anchored PR performance decision refreshes (`refresh`). On `import`, `open-verification`, and `refresh`, `--publish` and `--dry-run` are mutually exclusive.

---

### Reporting & projection

#### foreman activity

```sh
foreman activity [--since <ISO|DATE>] [--repo <REPO>] [--limit <N>] [--slo [--admission-log <PATH>]] [--json]
```

Summarizes bounded lane and event activity across repositories (or one `--repo`) from `--since` (`YYYY-MM-DD` or RFC 3339, default last 24h), capped by `--limit` (`1..=1000`, default `200`). Reports `truncated` when capped.

`--slo` adds an `slo` object that measures how long eligible work had no running lane. It joins the admission records in the `foremand` log with stored lane generations, events and refinement attempts, and `--limit` does not apply to it. `--admission-log` names another log than `~/Library/Logs/foreman/foremand.out.log`; `foremand` reads it.

- An admission record is valid until the next record of the same session, if that follows within 31 minutes. All other time counts only as `unknown_minutes`. A malformed record also ends the interval before it, of its own session or, if it names none, of every session. Overlapping sessions of a repository count once, and minutes add up over repositories.
- Time counts as eligible while a session has issues to launch or refine. A paused session, or one whose drafts are all exhausted, has none. If the plan holds an issue and admits none, the record does not tell whether other work was possible, so that time is unknown.
- `zero_active_eligible_ratio` is `zero_active_eligible_minutes` divided by `all_in_session_eligible_minutes`. It is `null`, not `0`, when no eligible minute is known.
- `ready_unlaunched_minutes` and `awaiting_refinement_minutes` split `zero_active_eligible_minutes`, and add up to it. Time counts as ready while any session has an admitted issue that has not launched since its admission record, even if an overlapping session admits nothing. All other zero-active eligible time counts as awaiting refinement, including the time after every admitted issue launched and finished but before the next record. Both fields are absent, not `0`, unless `admission_log` is `read`.
- `barrier_delay_minutes` and `barrier_delay_events` count the time in which an issue that the plan had admitted to a free slot was not launched while another issue was being refined.
- `admission_log` is `read`, `not_given` or `unreadable`. `admission_records` and `malformed_records` count its records; the malformed ones cover the whole log, for every repository.
- `refinements` counts the attempts that started in the window by outcome and failure code, with the median and 95th percentile of each stage.
- `closure` counts the closure reviews and follow-ups recorded in the window. `zero_gap_reviews` have no `product:` item, and `zero_gap_ratio` is their share, or `null` without a review. `followups_by_gap_kind` and `followups_by_leaked_stage` group the follow-ups. `with_rfc` and `without_rfc` split `reviews`, `reviewed_leaves` and `product_gaps` by whether the work cites an RFC.

#### foreman project-sync

```sh
foreman project-sync <REPO> --project <N|OWNER/N> [--dry-run] [--today <YYYY-MM-DD>] [--json]
```

Synchronizes derived issue states for `<REPO>` to a GitHub ProjectV2 board via parameterized GraphQL queries/mutations. `--dry-run` previews without mutating GitHub.

---

## Pair CLI (`pair`)

The native Rust `pair` binary (`crates/pair-cli`) owns the implementer, reviewer, merge, and Visual QA command surface. Global socket override flags (`--foremand-socket`, `--relay-socket`, `--reviewer-socket`, `--qa-socket`, `--timeout-ms`, `--json`) apply across commands. See [packages/pair/README.md](../packages/pair/README.md) for the full lifecycle specification and schemas.

- **Local helpers:**
  - `pair comment-check [--base <REF> | --staged | --files <PATH>...] [--cwd <PATH>] [--json]` — checks diffs or files for numbered-finding or reviewer-attribution comments (exits `1` on findings).
  - `pair attribution [--implementer | --reviewer] [--cwd <PATH>] [--json]` — emits attribution from the launcher’s implementer section and the roles file’s `reviewer` entry.
  - `pair config show --json`, `pair config get`, `pair config set`, `pair config unset` (accepting `--config <PATH>` and `--cwd <PATH>`) — reads Pair settings and atomically updates user config (`0600`). `set` refuses role model and effort keys with exit `2` and directs the caller to `foreman roles set <role>`. `unset` can remove those legacy keys from the user file.
- **Review & landing lifecycle (via `foreman-reviewerd`, `foreman-relayd`, and `foremand`):**
  - `pair ping`, `pair review`, `pair wait`, `pair status`, `pair result`, `pair respond`, `pair discuss`, `pair cancel`
  - `pair push`, `pair merge-plan`, `pair wait-checks`, `pair land`
  - Without `--since-seq`, `pair wait-checks` and `pair land` first read the pull request's stored state and the event cursor together (`pr.status`). They exit at once if the requested head is already settled, or if the PR is at a different head. Otherwise they wait for events after that cursor. An error in this read, including unreadable stored checks or invalid repository configuration, exits `2`. With `--since-seq <seq>`, they skip the read and replay events after `<seq>`. Both commands exit `9` (`closed`) when the pull request is closed without merging.
- **Visual QA & design mockups (via `foreman-qad`):**
  - `pair qa-ping`, `pair qa-assess`, `pair qa-publish`, `pair qa-gate`, `pair status-qa`
  - `pair qa-scenario validate`, `pair qa-mockup render`

For failed split reviews, `pair result --json` includes bounded, redacted backend diagnostics in `error_message`. The reviewer daemon records the diagnostics with the job ID and error code.

`pair config show --json` includes `roles_file` (`path`, `state` and `error`), `roles` (the four daemon roles as `{model, effort, harness}` or `null`), `implementer_harnesses` (the implementer choices keyed by harness), `implementer_providers` (the implementer provider routes keyed by name), and `leftover_role_keys` (an array of `{path, key}`). With multiple implementer harnesses, `roles.implementer` is `null`. An unusable roles file appears in the report. The human output prints a warning for each leftover.

`pair ping --json` and `pair qa-ping --json` report `backend`, `model`, `effort`, `roles_file` and `leftover_role_keys` for their respective daemon. See [Reviewer isolation](setup.md#reviewer-isolation) and [QA isolation](setup.md#qa-isolation).

In a lane, `pair push` and the relay accept only a branch named `<type>/<issue>-<slug>` for the lane's issue, or the shared screenshot branch `pr-pictures`. `pair push` refuses any other name before it calls the relay.

`pair merge-plan` takes `--declaration-identity` from the launcher file when the flag is omitted. The value is only an expectation: when there is performance evidence to judge, `foreman-reviewerd` computes the identity from the default branch's `.github/foreman.yml` and blocks with `declaration-differs` if the expectation is different or the file cannot be read.

When GitHub reports that the branch is missing, `pair push` creates it at `--expected-head` through `relay.graphql` and retries the commit once with the same expected head. A concurrently created branch still has to match that head. `--dry-run` previews the commit without a relay call.

After a GitHub `createRef` permission refusal, Pair compares `.github/workflows` at `--expected-head` and at the default branch head. If they differ, Pair exits 3 with `code: stale_workflow_base` under `--json`. The diagnostic names both heads and tells the lane to rebase its unpublished commits onto the default branch and use the new head as `--expected-head`. For an equal or unreadable comparison, or an unrelated GitHub refusal, Pair exits 2 with GitHub's original error.

`pair status-qa --json` derives the `code` role from the configured Reviewer App's `Pair review` check on the supplied head when no code job is available. A completed success reports `approved`, an unfinished check reports `pending`, and a completed non-success reports `changes_requested`. QA has its own role state.

In a lane on a [PR-only host](setup.md#pr-only-and-backend-only-hosts), whose launcher file sets `pr_only`, `pair merge-plan` reports `arm: false` with the reason `pr_only`, and `pair land --park-armed` parks nothing and exits 0 with `outcome: hand_back` and `cause: founder_step`. If the launcher file says that Visual QA is disabled, the `foreman-qad` commands exit 0 and report the state `disabled`.
