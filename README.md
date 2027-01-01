# foreman

Foreman is a deterministic Rust control plane (`foremand`), synchronous CLI (`foreman`), Pair CLI (`pair`), and isolated security sidecars (`foreman-brokerd`, `foreman-relayd`, `foreman-reviewerd`, `foreman-qad`, `foreman-diagd`), paired with the Codex/Claude Code/Antigravity coordinator skill `foreman-coordinator` and driven by a GitHub tracker that follows the [foreman contract](contract/CONTRACT.md). It dispatches existing issues, computes parallel batches, launches isolated implementer lanes, streams webhook-backed events, and brings human decisions to the founder. Its place in the pipeline is: breakdown tool → contract → foreman → `pair:implement` lanes → merged `main`.

## Installation

### Prerequisites

- macOS (Apple Silicon) or Linux (`x86_64` / `aarch64`).
- Node ≥ 26 (for `install.mjs` distribution management and Playwright QA shims).
- `gh`, logged in as a user who can read the target tracker.
- The selected implementer and coordinator CLI (`claude`, `codex`, or `agy`) on `PATH`, with the [Pair plugin](docs/distributions.md#independent-installation) installed for implementer accounts.

`foreman doctor --strict` checks the control plane, sidecar sockets, host VM pressure, Tailscale Funnel webhooks, APFS CoW storage, and macOS Seatbelt write-fencing.

### Install native binaries and share assets

Tagged [GitHub Releases](https://github.com/vulcancodehq/foreman/releases) publish multi-architecture native bundles (`foreman-<ver>-<target>.tar.gz` + `.sha256`, combined `SHA256SUMS`) and a rendered Homebrew formula (`foreman.rb`). Each bundle installs all 9 native binaries (`foreman`, `pair`, `foremand`, `foreman-brokerd`, `foreman-relayd`, `foreman-reviewerd`, `foreman-qad`, `foreman-coordinatord`, `foreman-diagd`) into `bin/` and share assets (`scripts/`, `launchd/`, `contract/`, `skills/`, and the roles helper in `libexec/`) under `share/foreman/`:

```sh
# Option A: download, verify, and install the tarball for your target
# (aarch64-apple-darwin, x86_64-unknown-linux-gnu, or aarch64-unknown-linux-gnu)
shasum -a 256 -c foreman-<ver>-<target>.tar.gz.sha256
tar -xpzf foreman-<ver>-<target>.tar.gz
sudo install -m 0755 foreman-<ver>-<target>/bin/* /usr/local/bin/
sudo mkdir -p /usr/local/share/foreman
sudo cp -R foreman-<ver>-<target>/share/foreman/* /usr/local/share/foreman/

# Option B: install via the release Homebrew formula
brew install ./foreman.rb
```

### Install skills and Pair plugins

Download `foreman-distribution-<ver>.tar.gz` and `.sha256` from the same GitHub Release, verify and extract it to a fixed directory outside Git (`RELEASE="$HOME/.local/share/vulcancode/releases/<ver>/foreman-distribution-<ver>"`), then verify, plan Pair plugin registration, and link skills:

```sh
mkdir -p ~/.local/share/vulcancode/releases/<ver>
shasum -a 256 -c foreman-distribution-<ver>.tar.gz.sha256
tar -xpzf foreman-distribution-<ver>.tar.gz -C ~/.local/share/vulcancode/releases/<ver>
RELEASE="$HOME/.local/share/vulcancode/releases/<ver>/foreman-distribution-<ver>"
node "$RELEASE/install.mjs" verify --json
node "$RELEASE/install.mjs" plan claude          # or: plan codex / plan agy (add --previous <dir> to upgrade/roll back)
node "$RELEASE/install.mjs" link-skills
```

Link the packaged Foreman coordinator and specialist skills from `share/foreman/skills/` into `~/.agents/skills/` and `~/.claude/skills/` (or see [setup step 3](docs/setup.md#3-link-the-coordinator-skill)).

### Start the control plane and sidecars

1. Create `/var/run/foreman` and `/var/log/foreman` owned by `root:wheel` with mode `0755`, create the service OS accounts, and provision sidecar configs (see [setup step 2](docs/setup.md#2-install-foreman) and [step 12](docs/setup.md#12-lane-identity)).
2. Install `/Library/LaunchDaemons/com.vulcancodehq.foreman.{brokerd,relayd,reviewerd,qad,diagd}.plist` from `share/foreman/launchd/` and load them with `sudo launchctl bootstrap system`.
3. Render and load the founder `foremand` LaunchAgent. `foremand` only binds the webhook listener if it receives a secret at startup. Set `webhook.secret` in the private file `$HOME/.config/foreman/foremand.yml` before running the commands below. Alternatively, supply `FOREMAN_WEBHOOK_SECRET` in the LaunchAgent's environment and omit `--config` if you have no config file.
   ```sh
   foremand render-launchagent --home "$HOME" --bin "$(command -v foremand)" --create-log-dir \
     --config "$HOME/.config/foreman/foremand.yml" \
     > "$HOME/Library/LaunchAgents/com.vulcancodehq.foreman.foremand.plist"
   launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.vulcancodehq.foreman.foremand.plist"
   ```
4. Expose the receiver through Tailscale Funnel, then [configure the Foreman App webhook](docs/setup.md#configure-the-foreman-app-webhook). If you added the secret after startup, re-render and reload the LaunchAgent before checking the App `ping`.
   ```sh
   tailscale funnel --bg --set-path /foreman/webhooks http://127.0.0.1:7432/foreman/webhooks
   ```
5. Verify the full stack with `foreman doctor --strict`. Upgrade an existing installation any time with `foreman upgrade` (or preview safely with `foreman upgrade --check` / `foreman upgrade --dry-run`).

## Quick start

From the target checkout, run guided setup:

```text
/foreman-setup owner/repo /path/to/target   # Claude Code or Antigravity
$foreman-setup owner/repo /path/to/target   # Codex
```

Setup walks through prerequisites, repository registration, and contract conformance. See [manual setup and troubleshooting](docs/setup.md) for the full native install and isolation guide.

```sh
foreman doctor --strict
foreman lint owner/repo
```

When doctor passes and lint has no errors, start the coordinator from the target checkout:

```text
/foreman-coordinator   # Claude Code or Antigravity
$foreman-coordinator   # Codex
```

The session supervises existing issues through implementation and merge.

To investigate, design or file work, use the other skills. Codex spells each one with `$` instead of `/`:

```text
/foreman <request>                      # route any request to the right workflow
/foreman-investigate <topic>            # draft an RFC and have other models verify it
/foreman-investigate --auto <topic>     # also land the RFC and file its issues when every gate passes
/foreman-investigate --qa <question>    # answer from pinned evidence, read-only
/foreman-file                           # file an Epic with leaves from work groomed in the session
/foreman-issue                          # file one issue
```

`--rfc` is still accepted as an alias for the default. An RFC stays private until you approve checking it in. The session then opens a documentation-only PR. If you approve the full bundle for a verified RFC, it also runs Pair review, lands the PR through auto-merge where the repository supports it, and files the Epic or issue that cites it. Otherwise you merge the PR, and `/foreman-file` can file the Epic.

`--auto` approves the full bundle in advance. The session goes ahead only after at least two verifiers from other model families pass the exact final text, and it pushes and lands the PR only after the repository's RFC hygiene check passes. If a verification gate fails, it stops and asks you as usual; if the repository has no such check, you merge the PR.

See [skills and coordinator sessions](docs/skills.md) for options, delegation, and founder queues, and [architecture](docs/architecture.md) for how the control plane and sidecars fit together.

## Commands

Read the [complete CLI reference](docs/commands.md) for synopses, options, socket resolution, exit codes, and `pair` CLI commands.

**Setup & diagnostics**

- [`foreman init`](docs/commands.md#foreman-init): Idempotently create missing contract labels and register a repository.
- [`foreman register`](docs/commands.md#foreman-register): Register or update a tracked repository in `foremand`.
- [`foreman doctor`](docs/commands.md#foreman-doctor): Check `foremand`, sidecar sockets, VM pressure, Tailscale Funnel, APFS CoW, and Seatbelt.
- [`foreman upgrade`](docs/commands.md#foreman-upgrade): Upgrade native binaries, skills, Pair plugins, and installed services (or preview with `--check`/`--dry-run`).
- [`foreman ping`](docs/commands.md#foreman-ping): Check liveness and metadata of the running `foremand` daemon.
- [`foreman config`](docs/commands.md#foreman-config): Validate and `--explain` effective `.github/foreman.yml` settings.
- [`foreman ci-profile`](docs/commands.md#foreman-ci-profile): Inspect local `.github/workflows/*.yml` triggers, jobs, and check names.
- [`foreman lint`](docs/commands.md#foreman-lint): Check tracker conformance offline (`--fixture`/`--snapshot`) or via `foremand`.
- [`foreman context`](docs/commands.md#foreman-context): Resolve git checkout context and bounded `--args-file` skill inputs locally.
- [`foreman routes`](docs/commands.md#foreman-routes): Discover installed local and user skill routes.

**Main loop & daemon control**

- [`foreman bootstrap`](docs/commands.md#foreman-bootstrap): Single-call warm coordinator startup snapshot, plan, lanes, notices, and event cursor.
- [`foreman state`](docs/commands.md#foreman-state): Derive per-issue workflow state offline or via `foremand`.
- [`foreman refine`](docs/commands.md#foreman-refine): Select refinement candidates, build drafting briefs, validate/apply drafts, or refresh bases.
- [`foreman plan`](docs/commands.md#foreman-plan): Compute eligible work and parallel batches offline or via `foremand`.
- [`foreman launch`](docs/commands.md#foreman-launch): Launch one or more implementer lanes concurrently via `foremand`.
- [`foreman park-armed`](docs/commands.md#foreman-park-armed): Park an active lane after arming auto-merge and revoke its capability token.
- [`foreman events`](docs/commands.md#foreman-events): Replay persisted events and stream live push events from `foremand`.
- [`foreman verify`](docs/commands.md#foreman-verify): Verify merged PRs, transition lanes to `merged`, and reclaim workspaces in O(1).
- [`foreman reconcile`](docs/commands.md#foreman-reconcile): List read-only owed reconciliation actions from SQLite state.
- [`foreman exec`](docs/commands.md#foreman-exec): Acquire a build/resource slot lease, run a command with heartbeats, and release on exit.

**Supervision, governance & tracker writes**

- [`foreman status`](docs/commands.md#foreman-status): Show global or single-repository daemon status, lanes, notices, and webhooks.
- [`foreman lanes`](docs/commands.md#foreman-lanes): List active (or `--all`) implementer lanes for a repository.
- [`foreman stop`](docs/commands.md#foreman-stop): Stop a lane process group and revoke its capability token.
- [`foreman resume`](docs/commands.md#foreman-resume): Resume a `parked_armed` or `exited` lane.
- [`foreman retire`](docs/commands.md#foreman-retire): Retire a lane cleanly under founder or delegated `recovery-followup` authority.
- [`foreman notify`](docs/commands.md#foreman-notify): Persist and emit an operator/coordinator notice.
- [`foreman handover`](docs/commands.md#foreman-handover): Generate a structured coordinator handover summary.
- [`foreman recovery-prompt`](docs/commands.md#foreman-recovery-prompt): Generate a concise post-compaction recovery prompt.
- [`foreman run-diagnostic`](docs/commands.md#foreman-run-diagnostic): Run a bounded diagnostic command on `foreman-diagd` (`diag.sock`).
- [`foreman authority`](docs/commands.md#foreman-authority): Manage and check founder-issued authority roles and grants.
- [`foreman capacity`](docs/commands.md#foreman-capacity): Inspect resource governor pressure, quotas, and active route exhaustions.
- [`foreman capacity-clear`](docs/commands.md#foreman-capacity-clear): Clear active route exhaustion marks (`--founder`).
- [`foreman quota`](docs/commands.md#foreman-quota): View or configure per-repository lane/build quotas and weights.
- [`foreman route-exhaust`](docs/commands.md#foreman-route-exhaust): Report a route exhaustion window to `foremand`.
- [`foreman alert`](docs/commands.md#foreman-alert): Record, check, mark delivered, or list deduplicated outage alerts.
- [`foreman founder-notice`](docs/commands.md#foreman-founder-notice): Record or list structured founder notices.
- [`foreman founder-approval`](docs/commands.md#foreman-founder-approval): Request and manage bounded founder-login approvals.
- [`foreman finding`](docs/commands.md#foreman-finding): Record or list non-blocking coordinator findings.
- [`foreman issue-write`](docs/commands.md#foreman-issue-write): Create, edit, append decisions/questions, migrate, close, or reclassify issues.
- [`foreman issue-intake`](docs/commands.md#foreman-issue-intake): File or link a cross-repository dependency under an organization intake grant.
- [`foreman decide`](docs/commands.md#foreman-decide): Answer an open decision question and manage the `needs: decision` gate.
- [`foreman hold`](docs/commands.md#foreman-hold): Hold an open issue on an open local blocker with a dated coordinator decision.
- [`foreman design`](docs/commands.md#foreman-design): Report, file, or adopt a visual design issue for a product issue.
- [`foreman pr-ready`](docs/commands.md#foreman-pr-ready): Mark a draft pull request ready after Pair review succeeds on head.
- [`foreman pr-close`](docs/commands.md#foreman-pr-close): Close a superseded pull request under founder or `pr-closure` authority.
- [`foreman rearm`](docs/commands.md#foreman-rearm): Re-arm GitHub auto-merge on eligible open pull requests.
- [`foreman disarm`](docs/commands.md#foreman-disarm): Disable auto-merge on approval-gated or late-conflicting pull requests.
- [`foreman measure`](docs/commands.md#foreman-measure): Issue/claim performance tickets, import observations, open verifications, or refresh PR decisions.

**Reporting & projection**

- [`foreman activity`](docs/commands.md#foreman-activity): Summarize bounded lane and event activity over a time window.
- [`foreman project-sync`](docs/commands.md#foreman-project-sync): Synchronize derived issue states to a GitHub ProjectV2 board.

## Documentation

- [Documentation index](docs/README.md): every guide, design record, and report.
- [Command reference](docs/commands.md): complete native `foreman` and `pair` CLI reference.
- [Repository setup](docs/setup.md): native installation, sidecars, isolation, and troubleshooting.
- [Skills and coordinator sessions](docs/skills.md): session options, delegation, and request routing.
- [Architecture](docs/architecture.md): components, boundaries, and pipeline diagrams.
- [Development](docs/development.md): local checks, continuous integration, and repository layout.
- [Portable distributions](docs/distributions.md): independent installation, verification, and rollback.
- [Releases](docs/releases.md): version policy, signing, publication, and recovery.
- [Pair workspace](packages/pair/README.md): review and implementation lifecycle, schemas, and provenance.
- [Workflow skills](packages/workflow/README.md): skill catalog, commands, and provenance.

## Development

See [the development guide](docs/development.md) for local setup, checks, continuous integration, and layout, and [AGENTS.md](AGENTS.md) for contribution conventions.

## Versioning

Foreman uses SemVer and releases the native Rust binaries, Pair plugins, and workflow skills under one signed tag and compatibility receipt. Conventional Commit PR titles select version bumps; checked-main automation publishes changed package contents. See [releases and compatibility](docs/releases.md) for details.
