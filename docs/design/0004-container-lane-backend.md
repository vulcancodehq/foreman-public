# 0004 — Container lane backend on llm-box

Status: **draft for discussion** · 2026-10-23

Sources:

- [#781](https://github.com/vulcancodehq/foreman/issues/781): Goal, Done when, Choices made and founder decision D1 (2026-10-22) moving the spike to [#784](https://github.com/vulcancodehq/foreman/issues/784). [#771](https://github.com/vulcancodehq/foreman/issues/771) D3 and D4; [#724](https://github.com/vulcancodehq/foreman/issues/724); [#778](https://github.com/vulcancodehq/foreman/issues/778).
- Foreman source read at `a809b73` (the source tree is unchanged through `531a4a0`; only `CHANGELOG.md` and `package.json` differ): process (`src/lanes/process.ts`), liveness (`src/lanes/liveness.ts`), ledger (`src/lanes/ledger.ts`), lane supervisor (`src/lanes/supervisor.ts`), identity (`src/lanes/identity.ts`), boundary (`src/lanes/boundary.ts`), output relay (`src/lanes/output-relay.ts`), launch (`src/lanes/launch.ts`), resume (`src/lanes/resume.ts`), notify (`src/lanes/notify.ts`), toolchain (`src/lanes/toolchain.ts`), redaction (`src/lanes/redact.ts`), pair launcher (`src/lanes/pair-launcher.ts`), install hook (`src/install-hook.ts`), GitHub client (`src/github.ts`), credential broker (`src/broker/broker.ts`), broker command (`src/commands/credential-broker.ts`), doctor (`src/doctor/doctor.ts`), doctor isolation (`src/doctor/isolation.ts`), diagnostic runner (`src/diagnostic/run.ts`), diagnostic identity (`src/diagnostic/identity.ts`), diagnostic registry (`src/diagnostic/registry.ts`), diagnostic seed (`src/diagnostic/seed.ts`) and PR checks (`src/prcheck/run.ts`).
- [Design record 0003](0003-lane-reviewer-and-broker-isolation.md) §3, §5 and §7; [isolation guide](../isolation.md); [setup step 12](../setup.md#12-lane-identity); [credential broker](../setup.md#credential-broker); [Pair delegation](../../packages/pair/README.md#delegated-reviewer); Pair runner (`packages/pair/bin/pair.mjs`); [development](../development.md#continuous-integration). These define the account boundary and the pieces this record proposes to keep.
- [Docker Engine security][D-security], [rootless mode][D-rootless], [`docker run`][D-run], [`docker inspect`][D-inspect], [`docker kill`][D-kill], [`docker cp`][D-cp], [Podman documentation][P-docs], [namespaces(7)][N-ns] and [cgroups(7)][N-cg], accessed 2026-10-23. Runtime behavior on llm-box is not asserted by reading these pages; the spike in §8 is the evidence.

## 1. Question and limits

Should lanes on llm-box run in containers instead of a separate Linux user, what would foreman and Pair need to change, and how would that reuse the credential broker and the reviewer account from [#771](https://github.com/vulcancodehq/foreman/issues/771)?

This record is an investigation and a plan. It changes no code, configuration or GitHub setting and proposes no change to the current sudo boundary on the founder's Mac. The spike (Done when item 4) and the founder's decision (item 5) moved to [#784](https://github.com/vulcancodehq/foreman/issues/784) by D1; no spike was run for this record. The record's cost and spike-dependent claims are marked estimated until #784 measures them. The account boundary, its credentials and its review gate are explained in [design record 0003](0003-lane-reviewer-and-broker-isolation.md) and the [isolation guide](../isolation.md); this record does not restate them.

The question is narrower than "should foreman support containers everywhere". It asks about lanes on llm-box, a Linux machine that already runs self-hosted CI. The founder's Mac is in the comparison only because the coordinator and the current account boundary run there.

## 2. Candidate shape

**In one sentence:** run each lane attempt as a short-lived, hardened container on llm-box, keep the reviewer and the broker outside that container, and keep foreman's interaction with the lane in the same framed protocol it uses today.

### 2.1 Host placement and runtime

Two placements are possible and need different amounts of work:

1. **Foreman and the container runtime on llm-box.** The coordinator may run on llm-box or reach it remotely, but foreman's lane operations execute there. This is the smaller change: the runtime is local, the lane volume is local and the broker/reviewer are local accounts or containers.
2. **Foreman on the founder's Mac, runtime on llm-box.** Foreman keeps the checkout and coordinator session on the Mac and drives a remote runtime (`DOCKER_HOST`/`CONTAINER_HOST` over SSH, or `podman --remote`). This needs an authenticated remote transport in every lane operation and a decision about where the ledger lives; it buys nothing for isolation.

This record recommends placement 1 for the first backend and treats placement 2 as a separate follow-up if the founder wants to keep operating foreman from the Mac. The safety claims below assume the runtime and the lane volume are on the same Linux host.

Use a rootless runtime (rootless Docker or rootless Podman) with a dedicated unprivileged account. A rootful daemon whose socket is reachable by the user running foreman is root-equivalent: the lane could ask the daemon to run a privileged container, mount the host or read another account's files ([Docker security][D-security]). If rootful Docker is chosen, enable user-namespace remapping and keep the socket away from the lane; the record prefers rootless.

### 2.2 Image contents

One image, built once per foreman/toolchain release and pinned by digest:

- a minimal Linux base (for example Debian slim) pinned by digest;
- Node 26.12.1 from a checksummed release or a digest-pinned base image, matching [`.node-version`](../../.node-version);
- pnpm 11.21.0 through Corepack, matching `package.json`;
- `git`, `gh`, `openssh-client`, `ca-certificates`, `jq`, `ripgrep` and the build tools the target repositories need;
- the pinned Claude Code CLI (and the Codex CLI if Codex lanes are in scope);
- the pinned Pair plugin copy and the implement skill;
- the trusted foreman boundary files (`boundary.ts`/`supervisor.ts` and their module graph) or the installed CLI, root-owned and read-only;
- a non-root `lane` user with a fixed uid, a home at `/home/lane`, an SSH signing key generated or injected per lane, and no sudo.

Nothing secret is baked into a layer. Image builds must not receive the founder's `gh` login, model credentials or broker files. The image digest is recorded in foreman configuration and checked by doctor, so a lane cannot silently run a different image.

A container image is a reproducibility boundary, not an integrity boundary by itself: a mutable tag or an unpinned `npm install -g` reintroduces drift exactly as a host install does.

### 2.3 Mounts, containment and network

The lane container gets:

| Mount or setting              | Choice                                                                                                                         |
| ----------------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| Per-attempt home              | A named volume at `/home/lane` holding the clone, session files, launcher and lane-owned outputs.                              |
| Root filesystem               | Read-only, with `tmpfs` for `/tmp` and `/run`; the image supplies tools.                                                       |
| Credentials                   | No host credential files and no model-env bind mount. Values arrive once over the launch channel (§2.4).                       |
| Runtime socket                | Never mounted. A lane that can reach the daemon is host-root.                                                                  |
| Host home, checkout, metadata | Never mounted. The clone is created inside the volume from GitHub, as `cloneForLane` does today.                               |
| SSH agent                     | Not forwarded. The lane's own signing key lives in the volume, as the account boundary requires.                               |
| Namespaces and limits         | Separate pid, mount, network, IPC and UTS namespaces; `--cap-drop=ALL`, `no-new-privileges`, `--init`, pids/memory/CPU limits. |
| Network                       | A per-lane network with a fail-closed egress policy; see below.                                                                |

Egress is the main security gain over the account boundary. The lane needs GitHub (`github.com`, `api.github.com`, `codeload.github.com`), the model endpoint, and whichever package registries the repository uses. Everything else can be denied by the host firewall or the runtime's network policy. The policy must be applied per container and must fail closed if the firewall rules are missing; a default bridge network with unrestricted outbound traffic gives no improvement over the account boundary. This is still host-level policy, not a container feature: the kernel sees the container's traffic and the policy must live outside the container.

### 2.4 Model and GitHub authentication

The broker's request/response protocol, allowlist and policy stay the same ([credential broker](../setup.md#credential-broker)); only the transport that tells the broker who is calling changes.

- **GitHub.** The lane's `gh` wrapper and Git credential helper request `{"kind":"lane-token","repo":"owner/name"}` as they do today. `brokerRequest` currently takes the caller from `SUDO_USER` (`brokerRequest`), which has no meaning across a container boundary. At container creation foreman mints a random, short-lived per-lane capability and passes it to the boundary over stdin; the in-container wrapper presents it with each broker request, and the broker maps capability to lane identity, repository allowlist and fixed permissions. The lane reaches the broker over a dedicated Unix socket bind-mounted from the host, not the runtime socket, and the broker enforces the capability on every request. The existing kinds, allowlist, fixed permission set and response shapes are unchanged. The capability is not a GitHub token and cannot mint one for another repository.
- **Model.** The lane's model credential remains lane-owned, as at `main`: an interactive login in the lane account or `model_env_path` in `lane.json` ([setup step 12](../setup.md#12-lane-identity)). At `main` the broker does not serve this credential; it serves GitHub tokens and the reviewer credential. In a container the credential file lives in the lane volume and the in-container boundary reads it with the same `modelCredentials` check, so the founder does not read it on each launch; provision it once as the container lane user. The reviewer credential is different and stays a broker-only secret (§2.5). Adding a `lane-model-credential` broker kind would route the model through the broker too, but it changes the protocol this record keeps identical, so it is an open decision (§7), not part of the candidate.
- **Do not** bake a model login or GitHub token into the image, put either in `docker run` arguments or environment that lands in process listings, or mount the founder's `~/.config`, `~/.ssh` or keychain material.

The model login is the least reproducible part. A Claude subscription login may not survive container recreation; an API-key route (including the existing OpenRouter fallback) is easier to inject and revoke. The spike in §8 must establish which route works; this record does not claim that a subscription login can be moved.

### 2.5 Reviewer and broker

The reviewer must stay outside the lane container. #771 D3's control is that the lane cannot become the reviewer: the `Pair review` check is pinned to the reviewer App, and the reviewer account holds no secret at rest and runs its own Pair `serve`. Putting the reviewer in the same container or pod as the lane would share the lane's process, file and network boundary and would undo that control.

The candidate keeps the shape of 0003 §3:

- `foreman-reviewer` remains a separate Linux account (or a separate long-lived container with its own identity and volume) that runs Pair `serve` through a fixed helper. It reaches the broker for `reviewer-token` and `reviewer-credential`.
- `foreman-broker` remains a separate account or service that holds the App keys and the reviewer credential. On llm-box it needs Linux equivalents of the macOS helper paths and sudoers rules, or a socket-based helper with a fixed request shape.
- The lane reaches the reviewer through the existing `reviewer_runner`/`reviewer_user` delegation. If the reviewer is a container, the lane needs a fixed exec/socket endpoint instead of `sudo -n -u`; the seven Pair commands and their request bodies stay the same.
- The required check remains pinned to the reviewer App; GitHub settings are unchanged.

Reviewing the reviewer's own boundary on Linux is a founder task in [#778](https://github.com/vulcancodehq/foreman/issues/778). This record proposes no second reviewer design and does not move the reviewer into the lane.

### 2.6 Launch, relay, watch, signal and cleanup

Foreman cannot reach a lane by host pid, so each operation gets a runtime equivalent while the framed protocol stays the same.

| Operation | Account boundary today                                                                 | Container backend                                                                                                                                                                                                      |
| --------- | -------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Launch    | `spawnLane` runs the lane broker, which `sudo`s into the lane and starts the boundary. | Foreman creates and starts a named container (`foreman-lane-<repo>-<issue>-<attempt>`) with the launch request on stdin. The same broker/boundary frames come back on container stdout.                                |
| Relay     | The boundary writes `stdout.jsonl` in the lane home and emits frames on stdout.        | The boundary writes the same file in the volume and emits the same frames on container stdout; foreman attaches to or follows the container's output. Founder-side output files and redaction are unchanged.           |
| Watch     | `alive`, `processStart`, `processTree` and `ps` inspect the host kernel.               | `docker inspect`/`podman inspect` supplies container state and exit code; the recorded in-container harness pid and start time are checked with `docker exec ps` inside the container. Host `kill(pid, 0)` is removed. |
| Signal    | `signalLane` and `stopLane` signal host pids and process groups.                       | Foreman sends SIGTERM/SIGKILL to the container, then to the in-container process group through `docker exec`, and waits for container exit. There is no cross-kernel pid to signal.                                    |
| Cleanup   | `cleanupLaneClone` runs the boundary as the lane user and removes host directories.    | A one-off container runs the same unpublished-work checks against the volume, then foreman removes the container and volume. The checks and refusals stay the same; the filesystem operations move inside the runtime. |
| Resume    | `resumeLane` restarts through sudo and validates the recorded thread in the lane home. | A new container starts with the same volume; the recorded thread is found at the same relative path under `/home/lane`. The `--resume` argument and the `thread_id` contract are unchanged.                            |

The ledger still records one row per attempt. `harness_process` becomes a container identity plus an in-container pid and start time; `laneVerdict` trusts the container state and the in-container process check, not a host pid.

### 2.7 Resume and thread discovery

`scanThreadId` parses the relayed `stdout.jsonl` for the Claude `system/init` session id or the Codex `thread.started` id, and `awaitThreadStart` records it. Both can stay unchanged because the frames are the same. What changes is the check in `probeLaneBoundary` that looks for the session file under `<home>/.claude/projects` or `<home>/.codex/sessions`: in a container it must inspect the volume, for example with a read-only one-off container, rather than a host path. A resumed container must mount the same volume, or the recorded thread will be unavailable and resume must refuse with the existing `recorded thread is unavailable to lane user` reason.

## 3. Shared-kernel inventory

This inventory starts from `git grep -F` at `a809b73` and the assumptions in #781's Choices made. Each row gives the shared-kernel assumption and either the required change or **unchanged**. Every module named in the issue appears; modules found while reading are added at the end. "Unchanged" means the code can run as written inside the container or on the host side of the new boundary, not that its tests prove that.

| Module and symbol                                                                      | Assumption at `main`                                                                           | Container backend                                                                                                                                                                                                         |
| -------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `src/lanes/process.ts#alive`                                                           | `process.kill(pid, 0)` against the shared host kernel.                                         | Change: container state replaces host pid probing; an in-container check is used where a pid is needed.                                                                                                                   |
| `src/lanes/process.ts#kill`                                                            | Signals a host pid.                                                                            | Change: signal the container, or an in-container pid through the runtime.                                                                                                                                                 |
| `src/lanes/process.ts#processTree`                                                     | `ps -axo pid,ppid,pgid` over the host.                                                         | Change: run `ps` inside the container; pgids are namespace-local.                                                                                                                                                         |
| `src/lanes/process.ts#descendantGroups` / `#stopGroups`                                | Builds and signals host process groups.                                                        | Change: run inside the container, or stop the container as the group boundary.                                                                                                                                            |
| `src/lanes/liveness.ts#harnessProcessCommand`                                          | Matches `ps` args and `comm` from the shared kernel; Node thread names differ by version.      | Unchanged logic; it must run against the container's `/proc`. The Linux Node 26 `comm` issue is [#724](https://github.com/vulcancodehq/foreman/issues/724).                                                               |
| `src/lanes/liveness.ts#processComm`                                                    | Reads `/proc/<pid>/exe` and thread names.                                                      | Unchanged inside the container; the existing Linux fallback applies.                                                                                                                                                      |
| `src/lanes/ledger.ts` `LaneRecord.harness_process`                                     | Host pid plus start time, validated on the host.                                               | Change: record the container name/id and an in-container pid/start; validate in the container; a ledger version or optional field is needed.                                                                              |
| `src/lanes/supervisor.ts#registerHarnessProcess`                                       | Confirms the process owner with `ps -o user=` on the host.                                     | Change: confirm the container user or accept the runtime's identity; keep the pid/start registration.                                                                                                                     |
| `src/lanes/identity.ts#boundaryArgv`                                                   | `sudo -n -u <lane> -H -- /usr/bin/env -i ...`.                                                 | Change: a runtime create/exec argv builder; no sudo and no cross-user environment.                                                                                                                                        |
| `src/lanes/identity.ts#identityExec`                                                   | Executes probes and helpers through sudo.                                                      | Change: execute through the runtime (`docker exec`/`podman exec`).                                                                                                                                                        |
| `src/lanes/identity.ts#boundaryExec`                                                   | Sends a JSON exec request through the sudo boundary.                                           | Change: the same request through the container runtime; the request shape can stay.                                                                                                                                       |
| `src/lanes/identity.ts#signalLane`                                                     | Falls back to `sudo /bin/kill` for a restricted user's process.                                | Change: `docker kill`/`podman kill` or an in-container `kill`; remove the sudo fallback.                                                                                                                                  |
| `src/lanes/identity.ts#parseLaneIdentity` and the `home must be` checks                | Lane, broker and reviewer homes are `/Users/<user>`.                                           | Change: accept a Linux/container home (`/home/<user>` or a volume path) for the lane; broker/reviewer homes remain host paths. Decide whether one schema accepts both platforms or a separate container section is added. |
| `src/lanes/identity.ts#laneCheckout`                                                   | Clone path under the macOS home.                                                               | Change: the same relative path under `/home/lane` in the volume. The path is internal; the isolation checks that it stays under the home remain.                                                                          |
| `src/lanes/identity.ts#cleanupLaneClone` and `src/lanes/boundary.ts#cleanupOwnedClone` | Removes host directories after unpublished-work checks.                                        | Change: run the checks against the volume in a one-off container, then remove the volume.                                                                                                                                 |
| `src/lanes/identity.ts#probeLaneLoginShell`                                            | `/bin/zsh -lc 'command -v gh'` describes the macOS login shell.                                | Change: use the container image's shell and PATH, or drop the login-shell probe when the image pins the wrapper.                                                                                                          |
| `src/lanes/identity.ts#probeLaneBoundary`                                              | Thread discovery under the lane home's `.claude/projects`/`.codex/sessions`.                   | Change: inspect the volume from a one-off container; keep the same relative paths and refusal wording.                                                                                                                    |
| `src/lanes/identity.ts#laneEnv`                                                        | Builds `HOME`, `USER`, `LOGNAME`, a retained PATH and the launcher variable.                   | Unchanged semantics; Linux paths come from the image.                                                                                                                                                                     |
| `src/lanes/identity.ts#ensureHandoff` / `#writeHandoff`                                | Founder-owned handoff directories and atomic files.                                            | Unchanged on the host side; in-container results travel in the volume or frames.                                                                                                                                          |
| `src/lanes/supervisor.ts#runSupervisor`                                                | Spawns the sudo boundary and relays frames.                                                    | Change: spawn the runtime instead of sudo; keep the stdin request and frame consumer.                                                                                                                                     |
| `src/lanes/boundary.ts#runBoundary`                                                    | Checks `id -un` and `HOME`, clones, writes outputs and starts the harness in the lane account. | Unchanged inside the container; it now verifies the container user and uses the volume paths.                                                                                                                             |
| `src/lanes/pair-launcher.ts` and `src/lanes/boundary.ts` `PAIR_LAUNCHER_FILE`          | The lane owns a private launcher file in its home.                                             | Unchanged: the file lives in the volume and the environment variable keeps its meaning.                                                                                                                                   |
| `src/lanes/output-relay.ts#privateOutput`                                              | `O_NOFOLLOW`, file type, uid and private-mode checks.                                          | Unchanged for founder-side relay files; in-container reads apply the same checks against the container uid.                                                                                                               |
| `src/lanes/output-relay.ts#recoverLaneOutput`                                          | Recovers a lane's private output through sudo.                                                 | Change: recover through runtime exec/copy or by reading the volume; keep redaction and final-frame behavior.                                                                                                              |
| `src/lanes/launch.ts#spawnLane`                                                        | Starts the broker/boundary through sudo.                                                       | Change: runtime create/start with the same launch request.                                                                                                                                                                |
| `src/lanes/launch.ts#scanThreadId`                                                     | Parses relayed JSONL.                                                                          | Unchanged.                                                                                                                                                                                                                |
| `src/lanes/launch.ts#awaitThreadStart`                                                 | Uses `child.alive()` and host liveness while waiting for `thread.started`/`system init`.       | Change: poll container state and in-container identity; thread scanning is unchanged.                                                                                                                                     |
| `src/lanes/resume.ts#stopLane`                                                         | Builds host process groups with `processTree` and signals them.                                | Change: stop the container or run the group logic inside it.                                                                                                                                                              |
| `src/lanes/resume.ts#resumeLane`                                                       | Restarts through sudo and validates the home session file.                                     | Change: start a container with the same volume and validate the thread there.                                                                                                                                             |
| `src/lanes/notify.ts#notifyLane` / `#stopRunningLane`                                  | Reuses launch/stop with sudo and host liveness.                                                | Change with launch and stop; the notification contract is unchanged.                                                                                                                                                      |
| `src/install-hook.ts#runInstallHook` / `#laneSkillsCommand`                            | Runs `foreman skills install` as the lane user through sudo.                                   | Change: bake skills into the image or run the install through the runtime.                                                                                                                                                |
| `src/lanes/toolchain.ts#probeToolchain`                                                | Uses `/bin/zsh` when present, otherwise runs the tool directly.                                | Unchanged: the direct branch applies on Linux and reports the image's pinned versions.                                                                                                                                    |
| `src/lanes/redact.ts#createRedactor`                                                   | Exact loaded values plus the installation-token format.                                        | Unchanged.                                                                                                                                                                                                                |
| `src/github.ts#laneTokenScopeScript`                                                   | Mints a lane token by `sudo -n -u <broker>` for the scope check.                               | Change: use the per-lane capability/broker endpoint; the minted token and checks are unchanged.                                                                                                                           |
| `src/broker/broker.ts#brokerRequest` and `src/commands/credential-broker.ts#run`       | Caller is `SUDO_USER`; kinds, allowlist and fixed permissions enforce the policy.              | Change: caller identity from the capability or socket peer; the JSON kinds, allowlist, fixed permissions and usage log stay identical.                                                                                    |
| `src/doctor/isolation.ts#sudoCheck` / `#isolationScript`                               | `lane-sudo` parses `sudo -n -l`; probes read broker/reviewer files as the lane.                | Change: container checks for image digest, runtime hardening, no socket, non-root user, secret unreadability and reviewer reachability; keep account probes for the reviewer/broker hosts.                                |
| `src/doctor/doctor.ts`                                                                 | Wires the isolation probes and room for founder-side checks.                                   | Change only in wiring and fix text. Contrary to the issue's starting assumption, this file has no direct `darwin` guard at `a809b73`; the guards are in the diagnostic and check modules below.                           |
| `src/diagnostic/run.ts#runDiagnostic` / `#spawnDiagnosticBoundary`                     | `runDiagnostic` refuses off `darwin`; the boundary spawns `/usr/bin/sudo`.                     | Change: replace with a runtime-capability refusal and a runtime exec. The diagnostic isolation identity is a separate account and does not map to the lane container automatically.                                       |
| `src/diagnostic/seed.ts#seedPermissionReason`                                          | Uses `ls -lde` ACL inspection on macOS.                                                        | Change or not applicable: Linux ACL/permission probing differs; the seed path needs its own check.                                                                                                                        |
| `src/prcheck/run.ts#runPrCheck`                                                        | Refuses diagnostic isolation outside `darwin`.                                                 | Not the lane backend: keep the existing guard, or add Linux runner support in a separate change.                                                                                                                          |
| `src/diagnostic/identity.ts#loadDiagnosticIdentity` / `#probeDiagnostic`               | Home is `/Users/<user>` and the probe calls `/usr/bin/security` for the keychain.              | Change: Linux home and credential-store probes; the diagnostic account model must be revisited before it runs on llm-box.                                                                                                 |
| `src/diagnostic/registry.ts#registryAccountReason` / `#preparationRegistryConfig`      | Reads `Library/Preferences/pnpm` paths.                                                        | Not applicable on Linux; the existing `.config/pnpm` and XDG paths remain.                                                                                                                                                |

Two assumptions in #781's Choices made did not survive reading the code and are corrected above: the macOS guards are not in `src/doctor/doctor.ts`, and the diagnostic identity is pinned to `/Users/<user>` as well as the keychain probe. No module from the issue's list was dropped.

## 4. What stays identical

- **The broker protocol.** `src/broker/broker.ts#brokerRequest` and `src/commands/credential-broker.ts#run` keep the four request kinds, the JSON responses, the repository allowlist, the fixed permission sets and the one-line usage log ([credential broker](../setup.md#credential-broker)). The protocol does not change; only the transport that carries caller identity does, because `SUDO_USER` is meaningless across containers.
- **Pair serve and client modes.** The lane keeps the same seven review-lifecycle commands, the reviewer keeps serving from its own clone and configuration, and the implement skill keeps the same command surface ([Pair delegation](../../packages/pair/README.md#delegated-reviewer), Pair runner (`packages/pair/bin/pair.mjs`)).
- **The check pinned to the reviewer App.** `Pair review` remains the required check and must keep the reviewer App as its issuer ([isolation guide](../isolation.md), [0003 §3](0003-lane-reviewer-and-broker-isolation.md)).
- **The GitHub settings.** App permissions, the broker allowlist, the ruleset, the signed-commits rule and the runner-group restrictions are unchanged ([isolation guide](../isolation.md), [0003 §5](0003-lane-reviewer-and-broker-isolation.md)). Workflow and runner changes remain founder work.
- **The lane-facing CLI and result contract.** `launch`, `resume`, `notify`, `stop`, `verify` and the contract §7 result file keep their names and meanings; the implementation underneath changes.

## 5. Comparison

The account column describes the boundary at `main` ([setup step 12](../setup.md#12-lane-identity)); the container column describes the candidate above. Costs are founder setup and recurring maintenance; every cost figure is estimated until [#784](https://github.com/vulcancodehq/foreman/issues/784) measures it.

| Axis                                            | Account boundary at `main`                                                                                                                                                                                                     | Container boundary                                                                                                                                                                                                                                                                  |
| ----------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Isolation                                       | Separate OS users, private homes, protected helpers and four narrow sudo rules; all accounts share the host kernel, `/proc`, network and filesystem namespace. A sudoers, ACL or ownership mistake crosses the boundary.       | Namespaces, cgroups, seccomp, dropped capabilities, a read-only root and no runtime socket; still shares the kernel, so a kernel or runtime bug can cross. Reviewer and broker stay outside the lane container, so #771 D3's identity split is preserved.                           |
| Egress control                                  | None: the lane can reach any network endpoint and the [guide records this as a residual risk](../isolation.md#residual-risks).                                                                                                 | Per-container network policy can allowlist GitHub, the model endpoint and package registries and deny the rest. It must be implemented and tested; a default bridge or a missing firewall rule leaves egress open.                                                                  |
| Reproducibility                                 | Per-machine account setup with a shared Node, pnpm, Pair and model CLI; macOS and Linux drift, and tool upgrades are manual. Doctor reports some drift but does not repair it.                                                 | An image pinned by digest reproduces Node 26.12.1, pnpm 11.21.0, git, `gh`, Claude Code and Pair on both hosts. The runtime, kernel and image build still differ, and a tag-based image reintroduces drift.                                                                         |
| Setup effort (estimated)                        | Estimated 10–14 founder hours for the four accounts, sudoers, helpers, ACLs and a first lane ([setup step 12](../setup.md#12-lane-identity), [diagnostic identity](../setup.md#14-diagnostic-identity)), repeated per machine. | Estimated 20–32 founder hours for the image, runtime hardening, launch/relay adapter, broker capability, volume/resume handling and doctor checks, plus image rebuilds.                                                                                                             |
| Operating cost on llm-box (estimated)           | Estimated 1–2 hours/month for rotations, drift and doctor; money cost 0 on the existing box.                                                                                                                                   | Estimated 2–4 hours/month for image rebuilds, runtime patching and volume cleanup; money cost 0 on the existing box beyond image/volume storage; small CPU and memory overhead.                                                                                                     |
| Operating cost on the founder's Mac (estimated) | Estimated 0–1 hour/month; money cost 0; the current boundary is already configured.                                                                                                                                            | Estimated 4–8 one-off hours and 1–2 hours/month, plus a Linux VM or runtime (Docker Desktop licence, or Colima/Podman with a VM) and its memory cost. This is why the recommendation does not move Mac lanes now.                                                                   |
| Friction for model logins (estimated)           | One interactive login per OS user, or a mode-600 `model_env_path`; the lane owns its credential, and the reviewer credential comes from the broker. Familiar and already in use.                                               | No interactive login inside a short-lived container. The model credential must come from the existing lane-owned source, and a subscription login may not survive recreation; an API-key or fallback route is the reliable path. Estimated higher friction for subscription logins. |

### 5.1 Reading the comparison

The container boundary is clearly better on egress control and reproducibility, roughly equal or better on isolation if the runtime is hardened, and worse on setup effort and Mac operating cost. On llm-box the recurring cost is acceptable if image builds and runtime patches are automated. The account boundary's residual risk that containers do not remove is the shared kernel; the container's new residual risks are the runtime, the image supply chain and a misconfigured network policy. Neither boundary changes the reviewer's exposure to adversarial PR content.

## 6. Recommendation and rough size

**Recommendation: proceed for llm-box only, conditional on the #784 spike.** Keep the macOS account boundary on the founder's Mac. Build the container backend for lanes that run on llm-box, where the Linux runtime, the existing runner hardware and the egress policy make the trade worthwhile. Do not move the reviewer or the broker into the lane container, and do not change the required check or GitHub settings.

Rough size: **7 issues, estimated 20–30 lane-days**, with the largest items being the runtime adapter and the broker caller-identity change. This is an estimate for planning, not a measured forecast.

The founder could file these follow-ups after the spike; this record files none:

1. **Pinned lane image.** Build and publish the digest-pinned image, including Node, pnpm, git, `gh`, Claude Code, Pair and the trusted boundary. Estimated 2–3 days.
2. **Container runtime adapter.** Launch, relay, watch, signal, stop and cleanup through the runtime, preserving the ledger, result and frame contracts. Estimated 5–7 days.
3. **Broker caller identity for containers.** Mint a per-lane capability and authenticate `lane-token` requests without `SUDO_USER`, without changing kinds, allowlists or permissions. Estimated 3–4 days.
4. **Volumes, resume and recovery.** Per-attempt volumes, thread discovery, clone cleanup and artifact recovery. Estimated 3–4 days.
5. **Egress policy.** Fail-closed per-container allowlisting for GitHub, the model endpoint and package registries, with a test that an unlisted destination is refused. Estimated 2–3 days.
6. **Doctor container checks and Linux broker/reviewer setup.** Image digest, runtime hardening, no socket, non-root user, secret unreadability, reviewer reachability and Linux helper paths. Estimated 3–4 days.
7. **Rollout and docs.** llm-box runbook, migration of lane configuration, first real lane and rollback to the account boundary. Estimated 2–3 days.

If the spike shows that the model login or Pair review cannot work inside the container, the recommendation falls back to **do not proceed** for the model/review parts and keeps the account boundary; egress and reproducibility alone do not justify the runtime work.

## 7. Residual risks and open questions

- **Shared kernel.** Containers do not remove the host kernel from the trust boundary. A kernel or runtime escape reaches llm-box; rootless mode and user namespaces reduce the impact but do not eliminate it. If the founder requires a stronger boundary than the shared kernel, a VM per lane is the next step, at higher cost.
- **Shared host with CI runners.** Lane containers on llm-box share the host with the self-hosted CI runners. The runner-group restriction in [#771](https://github.com/vulcancodehq/foreman/issues/771) D4 controls which workflows run there; it is not a lane boundary. Runner-workload isolation remains a separate concern ([0003 §6](0003-lane-reviewer-and-broker-isolation.md)).
- **Runtime configuration.** A mounted runtime socket, a privileged container, an added capability or a host bind mount silently undoes the boundary. Doctor must check the runtime and the actual container configuration, not only the image.
- **Egress policy.** Allowlisting is only useful if it is enforced outside the container and fails closed. The spike does not prove the policy; a separate test must attempt a denied destination.
- **Model credential handling.** The credential lives in the lane volume and is readable by the container user, matching the account boundary's rule that the lane owns its model credential. It must not appear in image layers, `docker run` arguments or logs, and the volume must be removed with the lane. The subscription-login question remains open until #784.
- **Model credential through the broker.** The issue asks how the lane authenticates to the model through the broker. At `main` it does not: the lane owns its model credential and the broker serves GitHub tokens plus the reviewer credential. The candidate keeps that split so the broker protocol stays identical. Moving the lane's model credential into the broker needs a new kind, a caller policy and a decision about issuing credentials to a container; it is not designed here.
- **Reviewer and broker on Linux.** The account boundary's helpers, sudoers and keychain probes are macOS-specific. The reviewer and broker need Linux equivalents, or socket-based helpers with a fixed request shape, before the container lane can complete a review on llm-box. That work belongs to the reviewer/broker setup in [#778](https://github.com/vulcancodehq/foreman/issues/778), not to the lane container.
- **Remote runtime.** Driving llm-box from the founder's Mac adds a transport that this record does not design. It is not required for the recommended placement.
- **Scheduler and diagnostics.** The diagnostic isolation account is macOS-shaped at `main` (see §3). Moving foreman's scheduled work or diagnostic runs to llm-box needs separate decisions and is outside the lane backend.

## 8. Spike plan (#784)

This section is the plan [#784](https://github.com/vulcancodehq/foreman/issues/784) runs. It is deliberately not a backend implementation: no Dockerfile, script or image definition is added to this repository. All commands run on llm-box in a throwaway directory, against a scratch repository the founder names, with a throwaway GitHub credential or a stub and the fallback route for the model. Never use the founder's logins, the founder's model credential or a production repository.

### 8.1 Prerequisites

- A rootless container runtime on llm-box (Docker or Podman) and a network that can reach the image registry, GitHub and the model endpoint.
- A scratch repository the founder names, and either a throwaway installation token limited to it or a stub `gh`/API on `PATH`.
- A throwaway model credential: the OpenRouter fallback route key, or a stub Anthropic-compatible endpoint. Do not reuse the founder's subscription.
- A throwaway directory outside every checkout, and a decision to delete the image, volume and repository afterwards.

### 8.2 Minimum commands

```sh
# On llm-box. Nothing here is committed to the foreman repository.
# Replace every <...> placeholder with a throwaway value; never a founder login.
SPIKE="$(mktemp -d /var/tmp/foreman-spike.XXXXXX)"
EVIDENCE="$(mktemp -d /var/tmp/foreman-spike-evidence.XXXXXX)"
export SCRATCH_REPO="<owner>/<scratch-repo>"
export SCRATCH_TOKEN="<throwaway-token>"
export MODEL_BASE_URL="<fallback-route-base>"
export MODEL_TOKEN="<throwaway-route-key>"
cd "$SPIKE"

# 1. Throwaway image with the pinned toolchain. No secrets in any layer.
#    Replace <node-image-digest> and <claude-code-version> with pinned values.
cat > Containerfile <<'EOF'
FROM node:26.12.1-bookworm-slim@<node-image-digest>
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git gh jq openssh-client ripgrep \
 && rm -rf /var/lib/apt/lists/* \
 && corepack enable && corepack prepare pnpm@11.21.0 --activate \
 && npm install -g @anthropic-ai/claude-code@<claude-code-version>
RUN useradd --create-home --uid 1001 lane
USER lane
WORKDIR /home/lane
EOF
docker build -t foreman-lane-spike .

# 2. Seed the scratch repository with a trivial task before the lane runs.
#    Use the founder-named repository and a throwaway token, or a local bare
#    remote plus a stub gh. Do not use a founder login.
#    Example: create ISSUE.md with one small, checkable change and commit it.

# 3. No host home, credentials or runtime socket; writable home and tmp only.
#    The model credential is throwaway and is placed in the container
#    environment only for this spike; the backend keeps it in the lane volume.
docker network create foreman-spike-net
docker volume create foreman-lane-spike-home
docker run -d --rm --name foreman-lane-spike \
  --user 1001:1001 --read-only --tmpfs /tmp --tmpfs /run \
  --cap-drop ALL --security-opt no-new-privileges --init \
  --pids-limit 512 --memory 4g --cpus 2 \
  --network foreman-spike-net \
  -v foreman-lane-spike-home:/home/lane \
  -e ANTHROPIC_BASE_URL="$MODEL_BASE_URL" \
  -e ANTHROPIC_AUTH_TOKEN="$MODEL_TOKEN" \
  foreman-lane-spike sleep infinity

# 4. One Claude Code lane end to end. The token is a throwaway credential
#    for the named scratch repository, or a stub; never a founder login.
#    GH_TOKEN lets gh authenticate; the permission mode matches launchArgv.
#    The throwaway token is visible to the host's process list during exec.
docker exec -u lane \
  -e SCRATCH_REPO="$SCRATCH_REPO" -e SCRATCH_TOKEN="$SCRATCH_TOKEN" \
  -e GH_TOKEN="$SCRATCH_TOKEN" \
  foreman-lane-spike bash -lc '
    git clone "https://x-access-token:${SCRATCH_TOKEN}@github.com/${SCRATCH_REPO}.git" work &&
    cd work &&
    printf "%s\n" "Implement the task in ISSUE.md, commit on a branch, push it, open a pull request, and report the result." > /tmp/prompt &&
    claude -p "$(cat /tmp/prompt)" --output-format stream-json --verbose \
      --permission-mode bypassPermissions
  ' > "$EVIDENCE/lane.jsonl" 2>&1
printf '%s\n' "$?" > "$EVIDENCE/exit-status"

# 5. Copy the session evidence out, then tear down. EVIDENCE survives.
docker cp foreman-lane-spike:/home/lane/.claude "$EVIDENCE/claude-session"
docker cp foreman-lane-spike:/home/lane/.codex "$EVIDENCE/codex-session" 2>/dev/null || true
docker inspect -f '{{.Image}}' foreman-lane-spike > "$EVIDENCE/image.txt"
docker rm -f foreman-lane-spike
docker volume rm foreman-lane-spike-home
docker network rm foreman-spike-net
docker image rm foreman-lane-spike
cd / && rm -rf "$SPIKE"
# Keep "$EVIDENCE" for #784; remove it only after the findings are recorded.
```

The default network above has unrestricted egress. Applying the allowlist in §2.3 and observing a denied destination is part of the spike, not part of this minimum run. The lane output is in `$EVIDENCE/lane.jsonl` and its exit status in `$EVIDENCE/exit-status`; record both for each #784 Done-when item.

If the broker, the reviewer and Pair serve are already configured on llm-box, repeat step 4 with the Pair implement skill and the reviewer endpoint so the run includes `review`, `wait`, `result` and the `Pair review` check. If they are not configured, record review as blocked rather than substituting the founder's reviewer credential.

### 8.3 What to observe for #784

| #784 Done-when item        | Observation to record                                                                                                                                                                                                                                         |
| -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| One lane runs end to end   | Which steps completed: model authentication, clone, edit, commit, push, PR creation, review, merge. Record the command, exit status and the first failing output for each step that did not complete.                                                         |
| What broke and what worked | Map each failure to the inventory in §3: launch, relay, watch, signal, cleanup, resume, broker caller identity, reviewer reachability, model login, or a tool missing from the image. Note whether the failure is a design problem or an image/setup problem. |
| The founder's decision     | Record it in #784, not in this record. If the founder chooses to proceed, update this record's status and §8.4 in a follow-up change rather than claiming a result this lane did not observe.                                                                 |

### 8.4 Spike results

Pending [#784](https://github.com/vulcancodehq/foreman/issues/784). This record makes no claim about what the spike will show.

[D-security]: https://docs.docker.com/engine/security/
[D-rootless]: https://docs.docker.com/engine/security/rootless/
[D-run]: https://docs.docker.com/engine/containers/run/
[D-inspect]: https://docs.docker.com/reference/cli/docker/container/inspect/
[D-kill]: https://docs.docker.com/reference/cli/docker/container/kill/
[D-cp]: https://docs.docker.com/reference/cli/docker/container/cp/
[P-docs]: https://podman.io/docs
[N-ns]: https://man7.org/linux/man-pages/man7/namespaces.7.html
[N-cg]: https://man7.org/linux/man-pages/man7/cgroups.7.html
