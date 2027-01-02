# Manual setup and troubleshooting

Use this guide to install Foreman v2 natively, provision the isolated Unix-socket security sidecars, register repositories with `foremand`, and troubleshoot diagnostics reported by `foreman doctor --strict`.

| Doctor check category / check                                                                                                 | Step                                                                                                          |
| ----------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| Prerequisites (`node`, `gh`, `claude`/`codex`/`agy`, Pair plugin)                                                             | [1. Install operator prerequisites](#1-install-operator-prerequisites)                                        |
| Native binaries, LaunchDaemons, `foremand` LaunchAgent, Tailscale Funnel                                                      | [2. Install foreman](#2-install-foreman)                                                                      |
| Skills & coordinator invocation                                                                                               | [3. Link the coordinator skill](#3-link-the-coordinator-skill)                                                |
| Foreman GitHub App identity                                                                                                   | [4. Create and install the GitHub App identity](#4-create-and-install-the-github-app-identity)                |
| Repository settings & CI workflows                                                                                            | [5. Set up repository settings](#5-set-up-repository-settings)                                                |
| `.github/foreman.yml`                                                                                                         | [6. Prepare `.github/foreman.yml` for the default branch](#6-prepare-githubforemanyml-for-the-default-branch) |
| Tracker conformance                                                                                                           | [7. Make the tracker conform](#7-make-the-tracker-conform)                                                    |
| Pause switch                                                                                                                  | [8. Use the control issue as the pause switch](#8-use-the-control-issue-as-the-pause-switch)                  |
| Lane note (optional)                                                                                                          | [9. Optionally add a lane note](#9-optionally-add-a-lane-note)                                                |
| Starting the coordinator                                                                                                      | [10. Start from the target checkout](#10-start-from-the-target-checkout)                                      |
| Pair role config (`/etc/pair/config.json`, `PAIR_LAUNCHER_FILE`)                                                              | [11. Pair role config](#11-pair-role-config)                                                                  |
| `control_plane`, `sidecars` (`broker`, `relay`, `reviewer`, `qa`), `pressure`, `webhooks`, `filesystem`, `plugins`, `sandbox` | [12. Lane identity](#12-lane-identity)                                                                        |
| Delegated authority & alerts                                                                                                  | [13. Delegated authority](#13-delegated-authority)                                                            |
| `sidecar_diag` (`foreman-diagd`, `diag.sock`, `run-diagnostic`)                                                               | [14. Diagnostic identity](#14-diagnostic-identity)                                                            |

## Guided setup and init

After installing the native binaries, distribution skills, and daemons in [step 2](#2-install-foreman) and [step 3](#3-link-the-coordinator-skill), start an interactive setup session from the target checkout:

```text
/foreman-setup owner/repo /path/to/target   # Claude Code or Antigravity
$foreman-setup owner/repo /path/to/target   # Codex
```

The setup skill inspects `foreman context`, runs `foreman doctor --strict`, initializes missing contract labels and daemon registration via `foreman init`, and checks tracker conformance with `foreman lint`.

**Manual path.** Preview label creation and daemon registration, then run live:

```sh
foreman init owner/repo --cwd /path/to/target --dry-run
foreman init owner/repo --cwd /path/to/target
foreman lint owner/repo
foreman doctor --strict
```

Use `foreman register owner/repo --checkout-path /path/to/target --config /path/to/target/.github/foreman.yml` to update repository registration metadata in `foremand` without touching GitHub labels.

## 1. Install operator prerequisites

See [portable distributions](distributions.md) for installing Pair plugins, workflow skills, and rollback.

- **Node ≥ 26** (this workspace pins `26.12.1` in `.node-version`): required for `install.mjs` distribution management and Playwright QA shims.
- **`gh` CLI**: authenticated for the founder account (with `read:project` if using `foreman project-sync`).
- **Implementer & coordinator CLIs**: install `claude`, `codex`, and/or `agy` on `PATH` in shared, non-private locations accessible to lane and reviewer accounts (e.g. `/usr/local/bin` or `/opt/homebrew/bin`), and install the Pair plugin for each implementer account (`foreman upgrade` installs it for the lane accounts).

For accounts running workspace tests or Playwright shims on macOS, use one shared Homebrew Node installation under `/opt/homebrew`:

```sh
brew install node
node --version  # v26.12.1
brew pin node
```

Put `/opt/homebrew/bin` ahead of version managers in each account's `~/.zprofile` after `path_helper`.

Pair role configuration is covered in [step 11](#11-pair-role-config).

## 2. Install foreman

Verify the installed CLI version and contract support any time with `foreman --version --json` (and `pair --version`).

### Install native binaries and share assets

Tagged [GitHub Releases](https://github.com/vulcancodehq/foreman/releases) publish multi-architecture native bundles (`foreman-<ver>-aarch64-apple-darwin.tar.gz`, `foreman-<ver>-x86_64-unknown-linux-gnu.tar.gz`, `foreman-<ver>-aarch64-unknown-linux-gnu.tar.gz`), per-archive `.sha256` files, a combined `SHA256SUMS`, and a rendered Homebrew formula (`foreman.rb`).

Each bundle installs all 10 native binaries (`foreman`, `pair`, `foremand`, `foreman-brokerd`, `foreman-relayd`, `foreman-reviewerd`, `foreman-qad`, `foreman-coordinatord`, `foreman-diagd`, `foreman-pane-bridge`) into `bin/` and share assets (`scripts/qa/*.mjs`, `launchd/*.plist`, `contract/`, `skills/`, `libexec/foreman-roles-helper`, and `libexec/foreman-rundir-helper`) under `share/foreman/`. Install the roles helper as root during initial setup, as the [roles file](#roles-file) section describes. Subsequent upgrades refresh the installed copy. On macOS, `foreman upgrade` installs the [rundir helper](#runtime-and-log-directories) itself.

**Option A — Native tarball:**

```sh
shasum -a 256 -c foreman-<ver>-<target>.tar.gz.sha256
tar -xpzf foreman-<ver>-<target>.tar.gz
sudo install -m 0755 foreman-<ver>-<target>/bin/* /usr/local/bin/
sudo mkdir -p /usr/local/share/foreman
sudo cp -R foreman-<ver>-<target>/share/foreman/* /usr/local/share/foreman/
```

**Option B — Homebrew formula:**

```sh
brew install ./foreman.rb
```

On macOS/Linux, `foreman-diagd` resolves `capture-shim.mjs` in order from `/opt/homebrew/share/foreman/`, `/usr/local/share/foreman/`, and `<exe-prefix>/share/foreman/` when `shim_path` is omitted from `/etc/foreman/diagd.json`.

### Install skills and Pair plugins

Download `foreman-distribution-<ver>.tar.gz` and `foreman-distribution-<ver>.tar.gz.sha256` from the same GitHub Release, verify the checksum, and extract to a fixed path outside Git (such as `~/.local/share/vulcancode/releases/<ver>/`):

```sh
mkdir -p ~/.local/share/vulcancode/releases/<ver>
shasum -a 256 -c foreman-distribution-<ver>.tar.gz.sha256
tar -xpzf foreman-distribution-<ver>.tar.gz -C ~/.local/share/vulcancode/releases/<ver>
RELEASE="$HOME/.local/share/vulcancode/releases/<ver>/foreman-distribution-<ver>"

node "$RELEASE/install.mjs" verify --json
node "$RELEASE/install.mjs" plan claude   # or: plan codex / plan agy
node "$RELEASE/install.mjs" link-skills
```

Execute the printed host plugin install commands to register Pair for each host (`claude`, `codex`, `agy`). Once the lane accounts exist ([step 12](#12-lane-identity)), run `foreman upgrade` to install Pair for them too.

### Provision `/var/run/foreman`, launchd daemons, `foremand`, and Tailscale Funnel

1. **Create the service OS accounts and sidecar configs** ([step 12](#12-lane-identity) and [step 14](#14-diagnostic-identity)) — specifically `brokerd.json`, `relayd.json`, `/etc/pair/reviewerd.json`, `/etc/pair/qad.json` (if using Visual QA), and `/etc/foreman/diagd.json` — **before** bootstrapping the LaunchDaemons below.
2. **Create the [runtime and log directories](#runtime-and-log-directories).** The sidecars run without root and cannot create them. Install the root-owned helper from the share assets (`<prefix>` is `/usr/local` or `/opt/homebrew`) and run it from the founder account. Add `--lane-dir /var/run/foreman/lane` before `--uid` if `lane_socket_path` uses that directory:
   ```sh
   sudo install -d -o root -g wheel -m 0755 /usr/local/libexec/foreman
   sudo install -o root -g wheel -m 0755 <prefix>/share/foreman/libexec/foreman-rundir-helper /usr/local/libexec/foreman/rundir-helper
   sudo /usr/local/libexec/foreman/rundir-helper --run-dir /var/run/foreman --log-dir /var/log/foreman --uid "$(id -u)" --gid "$(id -g)"
   ```
3. **Install the sidecar LaunchDaemons.** Install the five isolated security LaunchDaemons from `share/foreman/launchd/` into `/Library/LaunchDaemons/`:
   - `/Library/LaunchDaemons/com.vulcancodehq.foreman.brokerd.plist`
   - `/Library/LaunchDaemons/com.vulcancodehq.foreman.relayd.plist`
   - `/Library/LaunchDaemons/com.vulcancodehq.foreman.reviewerd.plist`
   - `/Library/LaunchDaemons/com.vulcancodehq.foreman.qad.plist`
   - `/Library/LaunchDaemons/com.vulcancodehq.foreman.diagd.plist`

   Verify binary paths (`/usr/local/bin/...` or `/opt/homebrew/bin/...`) and service account names inside each plist, set ownership `root:wheel` mode `0644`, and bootstrap them:

   ```sh
   for svc in brokerd relayd reviewerd qad diagd; do
     sudo launchctl bootstrap system "/Library/LaunchDaemons/com.vulcancodehq.foreman.${svc}.plist"
   done
   ```

   Each plist sets `UserName` to the sidecar's service account and `ThrottleInterval` to `2` seconds. It keeps the sidecar's sockets in `/var/run/foreman/<service>/` and its logs in `/var/log/foreman/<service>/`. Upgrades refresh unedited sidecar plists automatically and report manual update commands for locally edited plists.

4. **Render and load the founder `foremand` LaunchAgent.** Use absolute paths because launchd does not expand `~`. `foremand` only binds the webhook listener if it receives a secret at startup. Set `webhook.secret` in the private file `$HOME/.config/foreman/foremand.yml` before running the commands below. Alternatively, supply `FOREMAN_WEBHOOK_SECRET` in the LaunchAgent's environment and omit `--config` if you have no config file.

   The rendered plist sets only `PATH`. Keep it free of secrets. Configure the [control-plane GitHub App](#4-create-and-install-the-github-app-identity) in the broker and start the broker before loading the LaunchAgent. Leave `FOREMAN_GITHUB_TOKEN` unset to use the App. If the broker is unreachable at startup or has no control-plane App and there is no override, `foremand` still accepts signed webhooks with a configured secret. GitHub sync and tracker writes stay disabled and `foreman doctor` fails `github_sync`. Reload the LaunchAgent once the broker is ready.

   ```sh
   foremand render-launchagent --home "$HOME" --bin "$(command -v foremand)" --create-log-dir \
     --config "$HOME/.config/foreman/foremand.yml" \
     > "$HOME/Library/LaunchAgents/com.vulcancodehq.foreman.foremand.plist"
   launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.vulcancodehq.foreman.foremand.plist"
   ```

5. **Expose the loopback webhook listener via Tailscale Funnel.** If you added the secret after startup, re-render the plist, unload the existing LaunchAgent with `launchctl bootout "gui/$(id -u)/com.vulcancodehq.foreman.foremand"` and repeat the `launchctl bootstrap` command above. Tailscale strips the mount path before forwarding, so include `/foreman/webhooks` in the proxy target too. Once the App exists, [configure the Foreman App webhook](#configure-the-foreman-app-webhook).
   ```sh
   tailscale funnel --bg --set-path /foreman/webhooks http://127.0.0.1:7432/foreman/webhooks
   ```
6. **Install the boot job.** macOS clears `/var/run` on reboot. Run `foreman upgrade` once `foremand` is loaded. Its `rundir` step installs the LaunchDaemon that recreates the directories at boot.
7. **Verify the complete stack:**
   ```sh
   foreman doctor --strict
   ```

### Upgrading and rolling back

On macOS with release 0.318.0 or earlier, follow [Moving the sidecars out of root](#moving-the-sidecars-out-of-root) instead of running a plain `foreman upgrade`.

Upgrade an already-installed host in one command:

```sh
foreman upgrade --check       # read-only version, path, service, and release check
foreman upgrade --dry-run     # resolve target release, preview every step and list sudo prompts
foreman upgrade               # install or repair the release, refresh lane plugins and gh wrappers, run doctor
```

Run plain `foreman upgrade` to repair an installation already on the target version. It refreshes the root helpers, reconciles the founder LaunchAgent and macOS boot rundir, and repairs managed skill links. It reuses a verified local distribution or downloads just the distribution archive and checksum if it is missing or corrupt. Native binaries are reinstalled on the same version only with `--force`.

For a Homebrew formula installation, `foreman upgrade` uses the share assets and skills from the Cellar directory linked by `<prefix>/share/foreman`. The link must point directly to a trusted directory inside the installation prefix.

On macOS, run the upgrade as the founder account if a sidecar LaunchDaemon is installed or `lane_socket_path` uses a direct child of `/var/run/foreman`, such as `/var/run/foreman/lane/foremand-lane.sock`. The `rundir-helper` step installs the root-owned `/usr/local/libexec/foreman/rundir-helper`. The `rundir` step runs it through `sudo` to provision the [runtime and log directories](#runtime-and-log-directories) and installs `/Library/LaunchDaemons/com.vulcancodehq.foreman.rundir.plist`. The one-shot LaunchDaemon runs the same helper at boot so `foremand` and the sidecars can start after macOS clears `/var/run`. An existing plist that runs `<prefix>/bin/foreman` as root is replaced automatically, or removed if the lane socket has moved elsewhere.

The upgrade starts `foremand` if it is installed, unloaded and unreachable on macOS or Linux. It refreshes `foremand` status after a start or restart, checks each lane account's Pair plugins and `gh` wrapper, records the results in `lane-pair.json` and runs doctor last. Plugins use a verified copy under `/Users/Shared/vulcancode/releases/<version>/`, or `/var/lib/foreman/releases/<version>/` on Linux. Set an absolute `FOREMAN_LANE_RELEASES_DIR` to use another shared directory on Linux. Keep that tree and `--releases-dir` owned by you or root and writable only by their owners. A failed lane update reports a `fix:` and exits `2` after checking the other accounts. See [`foreman upgrade`](commands.md#foreman-upgrade).

`foreman upgrade` refuses to run while `foremand` reports active `running`/`starting`/`resuming` lanes. Pass `--force` to override or to reinstall the current version.

A routine upgrade on macOS asks for no `sudo` password. The sidecars run as their own accounts, so the upgrade asks each one over its founder socket to finish its work and exit, and `launchd` starts the new binary. `foreman-brokerd` goes first and must return with a new PID and `generation`. Otherwise the upgrade leaves the other sidecars and `foremand` alone. The root helpers stay in place while their covered sources are unchanged. Foreman still prompts for `sudo` when it must install into a protected `--prefix`, replace a root helper or sidecar plist, repair the boot rundir, or restart a sidecar that cannot restart itself, such as one from release 0.319.0 or earlier. `foreman upgrade --dry-run` lists these steps with their reasons.

If a `service-<service>` step reports that a sidecar did not come back, read its log in `/var/log/foreman/<service>/`, fix the cause and run `foreman upgrade --force`. To restart it yourself, use `sudo launchctl kickstart -k system/com.vulcancodehq.foreman.<service>`.

Use `--skip-services` to skip plist refresh, boot rundir provisioning, and service starts or restarts, or `--skip-doctor` to skip the post-upgrade `foreman doctor --json` check. Pin a release with `--release <VERSION>` or override `--repo <OWNER/NAME>`, `--prefix <PATH>`, and `--releases-dir <PATH>` as needed.

#### Moving the sidecars out of root

Releases up to 0.318.0 start the sidecars as root, with sockets directly in `/var/run/foreman` and logs directly in `/var/log/foreman`. Move such a host in two steps, one straight after the other:

1. Run `foreman upgrade --skip-services`. The installed binary installs the new release and leaves the running sidecars and their plists alone. It ends with `doctor` findings about the sidecars, which the next step resolves.
2. Run `foreman upgrade`. The new binary creates the per-sidecar directories and the boot job first. It then replaces each unedited plist with one that runs as the service account, reloads it, reloads `foremand` so that it uses the new sockets, and removes the unused old ones. If this step stops partway, run it again.

Do not start with a plain `foreman upgrade`. A binary up to 0.318.0 replaces and reloads the plists before the directories exist. If that has happened, run `foreman upgrade` again. If a sidecar still stays down, restart it with `sudo launchctl kickstart -k system/com.vulcancodehq.foreman.<service>`.

Between the two steps the sidecars keep serving on the old sockets, but the new `foreman` and `pair` commands already look for the new ones.

- The second step recognizes the exact 0.318.0 plists. A plist with local edits or from an older release reports `differs`. Once `rundir` succeeds, run the commands that its step prints.
- Update any config that still names an old socket path, such as `broker_socket_path` in `foremand.yml`. The bundled plists override the paths in the sidecars' own configs.
- Verify with `foreman doctor --strict`. `sidecar_launchd` warns about a plist that still runs as root or logs outside the private directory.

The old logs stay readable to lane accounts until you remove them:

```sh
sudo rm -f -- /var/log/foreman/{brokerd,relayd,reviewerd,qad,diagd}{,.err}.log
```

#### Runtime and log directories

`/usr/local/libexec/foreman/rundir-helper` creates and repairs these directories on macOS:

| Directory                                               | Owner           | Mode   | Access                                              |
| ------------------------------------------------------- | --------------- | ------ | --------------------------------------------------- |
| `/var/run/foreman`, `/var/log/foreman`                  | `root:wheel`    | `0755` | Everyone can traverse                               |
| `/var/run/foreman/<lane-child>`                         | founder         | `0755` | Holds the `foremand` lane socket                    |
| `/var/run/foreman/{broker,relay,reviewer,qa,diag}`      | sidecar account | `0755` | Holds that sidecar's sockets                        |
| `/var/log/foreman/{brokerd,relayd,reviewerd,qad,diagd}` | sidecar account | `0700` | Sidecar, plus read-only access for the founder only |

The sidecar accounts are `foreman-broker`, `foreman-relay`, `foreman-reviewer`, `vulcan-qa` and `foreman-diagnostic`, each with its primary group. The helper skips an account that does not exist, and the next upgrade or boot provisions it once it does. It creates the lane directory only when `lane_socket_path` uses one.

To run a sidecar by hand, start it as its account, for example `sudo -u foreman-broker /usr/local/bin/foreman-brokerd --run-as foreman-broker`. Started as root, it refuses these directories because the account owns them.

The founder reads the private log directories through an inherited macOS ACL, without `sudo`. New log files are readable but not executable. The lane accounts share the `staff` group with the sidecars, so the directories grant the group nothing. Inspect the ACL with `ls -lde /var/log/foreman/brokerd`.

The helper refuses to run unless it is root and accepts only these system paths. It checks every existing directory before it changes any, and stops if one is a symlink, has an unexpected owner, or is writable by anyone else through its mode or an ACL. Fix the reported path, then run `foreman upgrade`. `sudo chmod -N <path>` removes an ACL.

**Manual fallback path:**

1. Install the new native tarball or Homebrew formula (`foreman-<new>-<target>.tar.gz` / `foreman.rb`).
2. Extract the matching `foreman-distribution-<new>.tar.gz` alongside the retained previous release, then run `node <new>/install.mjs plan <claude|codex|agy> --previous <old>` and execute the printed plugin switch commands (keeping `<old>` on disk for rollback).
3. Run `node <new>/install.mjs link-skills` to repoint workflow skills atomically.
4. On macOS, unload the loaded LaunchDaemons and the founder LaunchAgent. Substitute each loaded sidecar's name for `brokerd` in the commands below.

   ```sh
   sudo launchctl bootout system/com.vulcancodehq.foreman.brokerd
   launchctl bootout "gui/$(id -u)/com.vulcancodehq.foreman.foremand"
   ```

   Wait until `launchctl print` with each of those service targets reports the job absent, then load the plists.

   ```sh
   sudo launchctl bootstrap system /Library/LaunchDaemons/com.vulcancodehq.foreman.brokerd.plist
   launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.vulcancodehq.foreman.foremand.plist"
   ```

5. Run `foreman upgrade` once with the new binary to reconcile the local setup and install the lane accounts' Pair plugins and `gh` wrappers.
6. Verify with `foreman doctor --strict`.

See [portable distributions](distributions.md#replacement-and-rollback) for rollback steps.

## 3. Link the coordinator skill

Workflow skills (`shape-product`, `plan-release`, `publish-backlog`, `develop-product`, `assess-business-idea`, `audit-comments`, `create-verification-recipe`, `learn-from-failures`) are linked into `~/.agents/skills/` and `~/.claude/skills/` by `node <release>/install.mjs link-skills`.

Packaged Foreman skills (`foreman`, `foreman-coordinator`, `foreman-setup`, `foreman-issue`, `foreman-file`, `foreman-investigate`, `foreman-schedule`) ship under `share/foreman/skills/` in the native bundle. Run these commands as the founder. Subsequent upgrades refresh these skills immediately after installing the binaries.

```sh
foreman skills install --dry-run
foreman skills install
foreman skills status --json
```

Claude Code uses `~/.claude/skills/<name>` with model invocation disabled. Codex uses `~/.agents/skills/<name>` with implicit invocation disabled. Antigravity uses `~/.gemini/config/skills/<name>` so `/foreman` takes precedence over the Codex copy. Each link points to a separate host render. To install only Antigravity, pass `--host agy`. If a path is refused, inspect it and move it aside before retrying. See [skills](commands.md#foreman-skills) for source selection and status codes.

In an attached `agy` session, try `/foreman show current status`. The entry uses `write_file` outside the checkout and direct `foreman` and `gh` commands with `BypassSandbox: true` for local sockets, installed skills and GitHub access. Check `foreman routes --host agy --route coordinate --json` and confirm the source is the Antigravity coordinator. For supervision, use matching CLI and daemon versions supporting [events --wait-batch](commands.md#foreman-events) and a host that wakes on background command exit.

Start an interactive session from the target checkout and invoke `/foreman-coordinator` in Claude Code or Antigravity or `$foreman-coordinator` in Codex, optionally with `--under <ISSUE>` (see [goal selectors](commands.md#goal-selectors)).

## 4. Create and install the GitHub App identity

Create a dedicated **control-plane GitHub App** for `foremand`. Keep its App ID distinct from the Lanes, Reviewer, QA and Evidence Apps. Install it on each managed repository, including any cross-repository dependency targets. Grant these repository permissions and approve them on each installation.

| Access         | [Installation token permissions](https://docs.github.com/en/rest/apps/apps#create-an-installation-access-token-for-an-app) | Used for                                                                                               |
| -------------- | -------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| Read and write | Checks (`checks`), Contents (`contents`), Issues (`issues`), Pull requests (`pull_requests`)                               | Publish check runs, fetch mirrors, update issues and labels, close pull requests and re-arm auto-merge |
| Read           | Metadata (`metadata`), Commit statuses (`statuses`)                                                                        | Read repository metadata and combined commit status                                                    |

Re-arming a pull request with `enablePullRequestAutoMerge` requires write access to both Contents and Pull requests. Approve both permissions before switching an existing installation to App mode.

Generate the private key directly under the broker account. Store it only under `/Users/foreman-broker/.config/foreman-broker/`. Both the PEM and `brokerd.json` must be regular files owned by `foreman-broker` with mode `0600` and private `0700` parent directories. Symlinks are refused. Never put the key or a token in the founder or lane homes, `foremand.yml` or the LaunchAgent plist.

Merge the following example into the existing [broker configuration](#credential-broker). Replace the positive numeric App ID and installation IDs. Use one lowercase login per owner in `installation_ids` and include each repository in the shared `repositories` allowlist. Preserve existing entries.

```json
{
  "repositories": ["acme/app", "acme/api", "example/tools"],
  "control_plane_app": {
    "app_id": 12345,
    "installation_ids": { "acme": 67890, "example": 78901 },
    "key_path": "/Users/foreman-broker/.config/foreman-broker/control-plane.pem"
  }
}
```

**Organization Projects.** By default the broker requests no organization Projects permission. For `foreman project-sync` to update a private organization board, grant the App Projects read and write at the organization level, approve the installation change and add `"organization_projects": "write"` inside `control_plane_app`. Use `"read"` for read-only access. The setting applies to every control-plane installation. Omit it for personal accounts or installations without the grant, since GitHub can reject the token request.

**Repository access.** Only the founder UID can request `broker.control_plane_token`. Each token covers all allowlisted repositories belonging to the requested owner. In this example, the same credential can add or remove a private dependency between `acme/app` and `acme/api`. It cannot see private `example/tools`. To link private issues across owners, set `FOREMAN_GITHUB_TOKEN` to a credential that can access both repositories. Install the App on every listed repository for each owner. GitHub [limits a token request to 500 repository names](https://docs.github.com/en/rest/apps/apps#create-an-installation-access-token-for-an-app).

**Startup.** For a custom broker socket, set `expected_broker_uid` in `foremand.yml` to the numeric UID of `foreman-broker` to verify the server on each connection. Restart `foreman-brokerd`, then reload the [founder LaunchAgent](#provision-varrunforeman-launchd-daemons-foremand-and-tailscale-funnel). Verify `github_sync_configured` in `foreman status --json` and check each repository's sync. The flag confirms client configuration only. A missing owner installation produces a credential error for that repository.

Sync, tracker writes, [check-run publication](https://docs.github.com/en/rest/checks/runs#create-a-check-run) and HTTPS mirrors on `github.com` share App credentials. `foremand` refreshes them on demand within five minutes of expiry. It retries an API request once after HTTP 401 or a mirror operation once after Git reports an HTTP authentication rejection.

**Static override.** A nonempty `FOREMAN_GITHUB_TOKEN` in the daemon environment takes precedence for every repository, including owners without an installation. Use `--github-token-env <VAR>` to select another variable explicitly. An unset or empty explicitly selected variable stops startup. Static credentials cannot refresh automatically. For a personal access token override, use a classic PAT with `repo` scope because [fine-grained PATs cannot access the Checks API](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/managing-your-personal-access-tokens) with `checks=read`. Personal tokens cannot publish check runs. Remove the override and reload the LaunchAgent to switch to the App. Lanes continue to use the separate Lanes App through the relay.

### Configure the Foreman App webhook

Use the **Foreman App**, the control-plane identity installed on every repository `foremand` manages. The webhook subscriptions require at least read access to **Checks**, **Commit statuses**, **Contents**, **Issues** and **Pull requests**.

1. In the App's webhook settings, tick **Active**.
2. Run `tailscale funnel status` and set **Webhook URL** to the public endpoint `https://<machine>.<tailnet>.ts.net/foreman/webhooks`.
3. Set **Webhook secret** to the value `foremand` reads at startup from `webhook.secret` or `FOREMAN_WEBHOOK_SECRET`. If you added the secret after starting `foremand`, [re-render and reload the LaunchAgent](#provision-varrunforeman-launchd-daemons-foremand-and-tailscale-funnel) before checking the App `ping`. Without the secret the listener stays disabled.
4. Subscribe only to **Check run**, **Check suite**, **Commit status** (Status), **Issue comment**, **Issues**, **Pull request**, **Pull request review**, **Push** and **Sub issues**. Leave other events such as Issue dependencies and Workflow job unchecked. `foremand` ignores them even when it returns HTTP 200.
5. Save the settings and look for a `ping` with a 2xx response under **Advanced → Recent Deliveries**. A 401 means the secrets differ. For a 404, check that the Funnel proxy target includes `/foreman/webhooks`. A successful App `ping` confirms the URL and secret. It carries no repository, so `foremand` verifies the signature and returns 200 `ignored` without incrementing `webhook_stats`.

Point **exactly one webhook** at the Funnel URL. Use the App's webhook and remove any repository or organization webhook that sends the same events there. In `foreman status --json`, `webhook_stats.duplicates_total` rising in step with `deliveries_total` indicates a second hook. GitHub gives each hook the same `X-GitHub-Delivery` for one event, so `foremand` answers the second copy with `duplicate`.

## 5. Set up repository settings

On the target GitHub repository:

1. Offer issue types `Task`, `Bug`, `Feature`, and `Epic`.
2. Allow auto-merge matching `merge.method` (for example `squash`).
3. Configure branch rulesets requiring every context listed in `merge.required_checks` (for example `Pair review` pinned to the reviewer App ID and `Conventional PR title`).

Inspect local workflow triggers, jobs, and check names offline with:

```sh
foreman ci-profile --cwd /path/to/checkout --json
```

See [continuous integration](development.md#continuous-integration) for `main-gated` and `pr-gated` profiles and issuer pinning rules.

## 6. Prepare `.github/foreman.yml` for the default branch

The [config schema](../contract/schema/foreman-config.schema.json) requires `contract: 2`, `areas`, and `merge.required_checks`; a clean lint also requires `control_issue`:

```yaml
contract: 2
areas: [api, docs]
merge:
  method: squash
  auto: true
  required_checks: [Pair review, Conventional PR title]
control_issue: 123
```

For files and sections where lanes only add entries, opt in with `lanes.soft_doc_touches`.

```yaml
lanes:
  soft_doc_touches:
    - "docs/reference/**/*.md"
    - "docs/setup.md#roles-file"
```

The glob covers whole files and their anchors. The anchored path covers only `roles-file`. Covered overlaps allow parallel admission, and Foreman ignores covered entries when checking a lane's base comparison for staleness. Use paths outside configured hotspots and serial resources. Concurrent edits still go through Git's normal merge conflict handling. [Contract §2.2](../contract/CONTRACT.md#22-validation)

Validate and inspect effective configuration offline or via `foremand`:

```sh
foreman config --cwd /path/to/checkout --explain
foreman config owner/repo --explain --json
```

See [Contract §2.1](../contract/CONTRACT.md#21-keys) for every supported key and [§2.2](../contract/CONTRACT.md#22-validation) for validation rules.

## 7. Make the tracker conform

Preview and create missing contract labels and register the repository with `foremand`, then lint the tracker:

```sh
foreman lint owner/repo --config /path/to/proposed-foreman.yml
foreman init owner/repo --cwd /path/to/target --area api --area docs --dry-run
foreman init owner/repo --cwd /path/to/target --area api --area docs
foreman lint owner/repo
```

Create and pin the control issue, record its number in `.github/foreman.yml` as `control_issue`, commit and push `.github/foreman.yml` to the default branch, and fix any per-issue lint findings (missing issue types, body sections, `spec:` labels, or native blocked-by/sub-issue relations) until `foreman lint owner/repo` exits `0`.

## 8. Use the control issue as the pause switch

Adding the `foreman: paused` label to the repository's `control_issue` pauses admission across the repository; removing it resumes. Adding `foreman: paused` to a parent Epic pauses only its descendants.

## 9. Optionally add a lane note

`.github/foreman/lane-note.md` on the default branch supplies repository guidance included in `foreman refine` briefs and implementer lane prompts. It cannot override contract or refinement rules.

## 10. Start from the target checkout

Verify daemon health and tracker conformance, then start the coordinator from the target checkout:

```sh
foreman doctor --strict
foreman lint owner/repo
```

Invoke `/foreman-coordinator` (Claude Code or Antigravity) or `$foreman-coordinator` (Codex) as described in [step 3](#3-link-the-coordinator-skill).

## 11. Pair role config

The root-owned `/etc/foreman/roles.json` selects the implementer, designer, primary reviewer and Visual QA models and efforts. At launch and resume, `foremand` passes the lane role choices to Pair in `PAIR_LAUNCHER_FILE` alongside the default branch's Pair policy. Recorded selections apply to resumed lanes. See [Roles file](#roles-file).

Use `pair config set <key> <value>` for ordinary user-level Pair settings. For model or effort changes, use `foreman roles set <role>`. `pair config show` prints the role choices and reports retired model and effort keys in `/etc/pair/config.json`, the user Pair config, and the checkout's `.pair.json`. Use `pair config unset <key>` to remove a leftover from the user file. The optional machine file is read-only to Pair and Foreman. It must be owned by root with no group or other write bits, for example mode `0644`.

`foreman lint` warns about leftover role keys in the `pair` block of `.github/foreman.yml`. `foreman config --explain --cwd <checkout>` reports leftovers in `.pair.json`. `foreman doctor` reports leftovers in the machine and founder Pair files and in both daemon configurations.

To disable implementer footers, set `pair.implementer_attribution: off` in `.github/foreman.yml` (default `on`). To configure visual design workflows, set `design: {skill: pair:design, sources: [...]}` alongside `visual_qa` (and optional `design.seed_export`; see [design mockups](pilot/visual-qa-scenarios.md#design-mockups)).

Control-plane state lives in `$XDG_STATE_HOME/foreman/` (default `~/.local/state/foreman/`), with `control/state.db` and `control/foremand.sock` (`0700`/`0600`); keep it outside Git.

### Roles file

`/etc/foreman/roles.json` is the only source of model and effort for the implementer, designer, primary reviewer and Visual QA roles. Read it with `foreman roles show` and change it with `foreman roles set`. See the [command reference](commands.md#foreman-roles).

`foremand` reads the file once per native launch request. A missing, untrusted or invalid file refuses native launches, new reviews and discussions, and new Visual QA assessments. An unset or invalid role entry refuses work for that role.

The implementer can have native harness entries, [provider routes](#implementer-provider-routes) or both. `default` uses the only configured entry. With several, it takes the first one in `governor.route_failover_order` that has capacity, and refuses if the order names none. `primary` does the same among the native harness entries only. `foreman launch --route <harness>` requires an entry for that harness, even when its capacity is exhausted. An exhausted route can fail over to another configured harness, a provider route or a declared provider fallback. When no route can run, Foreman names any non-exhausted harnesses it skipped for missing entries in `/etc/foreman/roles.json`. Every native primary lane passes an explicit model to its CLI. A resume keeps the recorded settings for that harness and uses the current file when switching primary harnesses or when the lane has no recorded selection. Provider routes take their model and effort from this file, and fallbacks from `.github/foreman.yml`. Both take their endpoint from the [providers file](#providers-file).

Use `foreman config <REPO> --explain [--route <ROUTE>]` to see the selected route, model and effort. The online command includes active usage limits. See [foreman config](commands.md#foreman-config) for offline selection.

`foreman-reviewerd` reads the `reviewer` entry when it admits each review or discussion and uses that selection for every primary session of the job. `foreman roles set reviewer` applies to the next review or discussion without a restart. Pair uses the same entry for `pair attribution --reviewer`. See [Reviewer isolation](#reviewer-isolation).

`foreman-qad` reads the `qa` entry at the start of each Visual QA run and uses it for every screen in the run. `foreman roles set qa --model sonnet --effort high` takes effect on the next run. See [QA isolation](#qa-isolation).

The root-owned reviewerd configuration can add secondary reviewers under `panel`, an array with `reviewer_id`, `backend`, `model` and `effort` for each reviewer. Review, discuss and respond requests select a track by `reviewer_id` and default to `primary`. Cancellation by repository and PR applies to every track unless the caller supplies `reviewer_id`. Secondary reviews publish attributed comments. The primary track owns the Pair review check and merge approval.

Only root writes the file, through the roles helper. Install the helper from the share assets (`<prefix>` is `/usr/local` or `/opt/homebrew`), then give the founder a sudoers rule for that exact path with no arguments (substitute the founder short name):

```sh
sudo install -d -o 0 -g 0 -m 0755 /etc/foreman /usr/local/libexec/foreman
sudo install -o 0 -g 0 -m 0755 <prefix>/share/foreman/libexec/foreman-roles-helper /usr/local/libexec/foreman/roles-helper
printf '%s\n' 'founder ALL = (root) NOPASSWD: /usr/local/libexec/foreman/roles-helper ""' > foreman-roles.sudoers
visudo -cf foreman-roles.sudoers
sudo install -o 0 -g 0 -m 0440 foreman-roles.sudoers /etc/sudoers.d/foreman-roles
```

`foreman upgrade` refreshes the installed helper when its covered sources change or it fails a trust check, including on the installed version. Run `foreman upgrade --check` to compare the installed helper with the current release.

`foreman roles set` runs `sudo -n /usr/local/libexec/foreman/roles-helper` and sends one JSON request on stdin, at most 4 KiB, with no unknown fields. Its `action` is `set`, `set_route` or `unset_route`. `foreman roles unset` uses the same helper. The helper refuses to run unless it is root, never takes a path, an argument or an environment value, and validates the request again. For a provider route it reads the root-owned [providers file](#providers-file) itself. It holds an exclusive lock on `/etc/foreman` while it reads the file, writes a temporary file, and renames it over `roles.json` (owner root, mode `0644`) with the revision incremented. A refused, failed or interrupted write leaves the previous file unchanged. The helper does not create `/etc/foreman`.

The file format:

```json
{
  "version": 1,
  "revision": 4,
  "updated_at": "2026-12-17T10:00:00Z",
  "roles": {
    "implementer": {
      "claude": { "model": "opus", "effort": "high" },
      "codex": { "model": "gpt-6.1-sol", "effort": "high" }
    },
    "designer": { "model": "gemini-4-neon", "effort": "high" },
    "reviewer": { "model": "gpt-6.1-sol", "effort": "high" },
    "qa": { "model": "sonnet", "effort": "high" },
    "drafter": {
      "claude": { "model": "opus", "effort": "high" },
      "agy": { "model": "gemini-4-neon", "effort": "high" }
    },
    "verifier": {
      "codex": { "model": "gpt-6.1-sol", "effort": "high" }
    }
  }
}
```

`roles` may hold any of the six roles. Each model is an exact model catalogue id, and the harness comes from the catalogue. The `designer`, `reviewer` and `qa` roles each hold a single entry. An `implementer`, `drafter` or `verifier` holds either a single entry from an earlier release or a nonempty object with keys from `claude`, `codex` and `agy`. The `implementer` object can also hold [provider routes](#implementer-provider-routes). Each single entry applies to its model's harness. Setting one of these roles writes the per-harness form. Finish `foreman upgrade` with service restarts before writing an implementer harness map.

Bad JSON, another `version`, an unknown role or field, or a malformed harness object makes the whole file invalid. An unsupported model or effort or a model stored under a different harness makes only that role invalid. An unsupported model, effort or token limit in a provider route leaves the native entries usable. The reader requires a root-owned regular file and refuses symlinks at the file path. Group and other write bits must be clear, and the file must be in a root-owned directory with trusted ancestors.

The helper refuses to change a file that is a symlink, untrusted or invalid. To recover, remove it as root (`sudo rm /etc/foreman/roles.json`) and set each role again. A set can replace a stored model or effort that this build refuses. For roles configured per harness, the helper preserves entries for other harnesses and replaces a legacy single entry if its model is unknown.

#### Implementer provider routes

`roles.implementer` can hold named routes to Anthropic-compatible providers, alone or beside the harness entries:

```json
"implementer": {
  "claude": { "model": "opus", "effort": "high" },
  "open-weights": {
    "provider": "opencode",
    "model": "glm-5",
    "effort": "high",
    "context_window_tokens": 200000,
    "auto_compact_window_tokens": 150000,
    "max_output_tokens": 64000
  }
}
```

**Finish `foreman upgrade`, including the service restarts, before you write a provider route.** Older binaries reject any key other than `claude`, `codex` and `agy` in `roles.implementer` and treat the whole file as invalid, which stops native launches, reviews and Visual QA. Before a rollback to such a release, remove every provider route.

Define the provider in the [providers file](#providers-file) first, unless it is the built-in `openrouter`. Then set or remove the route:

```sh
foreman roles set implementer --route open-weights --provider opencode --model glm-5 --effort high
foreman roles unset implementer --route open-weights
```

Only `provider` and `model` are required, but `foreman doctor` warns about a route that leaves a token limit unset. See the [command reference](commands.md#foreman-roles) for the accepted names and limits. Removing the last route also removes the `implementer` role from the file.

A provider route applies to every repository and needs no `implementer.fallbacks` entry in `.github/foreman.yml`. To set up a host whose implementer runs on an open-weight model:

1. Finish `foreman upgrade`, including the service restarts.
2. Define the provider in `/etc/foreman/providers.json`. See [Providers file](#providers-file).
3. Create the [routed account](#routed-account) and store the provider's key under its `credential_key` in `/Users/foreman-routed/.config/foreman-lanes/model-env.json`.
4. Write the route with `foreman roles set implementer --route open-weights`, as above.
5. If the host has more than one implementer route, order them in `foremand.yml` and restart `foremand`:

   ```yaml
   governor:
     route_failover_order:
       - { route: open-weights, account: routed }
       - { route: claude, account: primary }
   ```

6. Run `foreman doctor --strict`, then `foreman config <REPO> --explain` to confirm the selected route.

The default order starts with the native harnesses and ends with `open-weights`, so without step 5 a configured native harness runs first. A host can also hold provider routes only. `default` then uses the only route or follows the order, and `--route primary` is refused, because it never selects a provider route. The primary lane account is still required. The `designer`, `reviewer` and `qa` roles accept only catalogue models.

When a provider route and a repository fallback share a name, the provider route wins, even when it is exhausted. The [contract](../contract/CONTRACT.md#21-keys) has the full routing rules.

#### Refinement drafter and verifier

Set `drafter` for refinement drafting and corrections and `verifier` for draft verification. To configure multiple coordinator hosts, run `foreman roles set` for each role with the chosen model from each host's harness. The coordinator reads its entries in `roles.harnesses` from `foreman context --skill coordinator --json` at startup and compaction recovery. A host keeps its default model and effort for a role without an entry. See [foreman roles](commands.md#foreman-roles).

Before setting per-harness entries, finish a full `foreman upgrade` with service restarts so every reader supports the file format. On hosts running Visual QA, use `pair qa-ping --json` to confirm that `version` matches the upgraded release. When creating the roles file, set `reviewer` and `qa` first for the services you run. See [Reviewer isolation](#reviewer-isolation) and [QA isolation](#qa-isolation).

After configuration, `pair ping --json` and `pair qa-ping --json` report `roles_file.state` as `ok` for services with valid role entries. An older daemon can report `invalid` with an unknown-field error naming a harness or an unknown-variant error naming `drafter` or `verifier`. Restart it on the upgraded release. On rollback, restore a roles file that the older release supports using the recovery procedure above.

## 12. Lane identity

Read the [isolation guide](isolation.md) for the full multi-daemon security model, account boundaries, and residual risks.

Create standard non-administrator macOS accounts with private mode-`0700` homes (removing cross-account read ACLs):

- `foreman-lane` (`/Users/foreman-lane`): primary-route implementer lanes.
- `foreman-routed` (`/Users/foreman-routed`, optional): provider-route implementer lanes.
- `foreman-broker` (`/Users/foreman-broker`): runs `foreman-brokerd` (`/var/run/foreman/broker/broker.sock`).
- `foreman-relay` (`/Users/foreman-relay`): runs `foreman-relayd` (`/var/run/foreman/relay/relay.sock`).
- `foreman-reviewer` (`/Users/foreman-reviewer`): runs `foreman-reviewerd` (`/var/run/foreman/reviewer/reviewer.sock`).
- `vulcan-qa` (`/Users/vulcan-qa`, optional): runs `foreman-qad` (`qa-lane.sock` and `qa-founder.sock` in `/var/run/foreman/qa`).

Give only the founder account a non-interactive privilege-drop rule for launching and signaling lane process groups (substitute the founder short name):

```sudoers
founder ALL = (foreman-lane) NOPASSWD: SETENV: /usr/bin/env
```

`foremand` runs every lane-side command through this rule as `sudo -n -u <lane-user> -- /usr/bin/env <command>`: launching and signaling lanes, workspace provisioning, reclaim, trash deletion, and its lane access checks. The only other sudoers rule is the one that runs the [roles helper](#roles-file) as root.

`foreman doctor` checks the same sudo path used to stop lanes with `sudo -n -u <lane-user> -- /usr/bin/env -- /bin/kill -l`. The command lists signal names without targeting a process. Doctor makes one such call per installed lane account. For the routed account, the same call runs `foremand lane-exec` in front of `/bin/kill -l` to check the [provider keys](#routed-account). Doctor skips an absent `foreman-routed` account unless the roles file has provider routes.

##### Shared roots

Lanes clone from `foremand`'s mirrors and base trees into per-account workspace roots, so each lane user must be able to traverse to `mirrors_root`, `bases_root` and `workspaces_root`. Keep them outside any home directory a lane user cannot traverse; the default `~/.local/state/foreman` sits in the founder's home. Set them in a founder-owned YAML file that is not group- or world-writable, for example `~/.config/foreman/foremand.yml`:

```yaml
mirrors_root: /Users/Shared/foreman/git
bases_root: /Users/Shared/foreman/git
workspaces_root: /Users/Shared/foreman/workspaces
trash_root: /Users/Shared/foreman/trash
```

After creating the directories below, render and load the LaunchAgent from [step 2](#2-install-foreman) with `--config "$HOME/.config/foreman/foremand.yml"`. Under `restricted_users`, `foremand` refuses a configuration whose `workspaces_root`, `trash_root` or `lane_socket_path` directory sits inside `mirrors_root` or `bases_root`.

On macOS, open **System Settings → Spotlight → Search Privacy**, click **+**, and add the shared Foreman directory (for example, `/Users/Shared/foreman`), then click **Done**. If the managed roots live in separate locations, add each of those directories. This keeps frequent workspace creation, builds and cleanup out of Spotlight's index. Run `foreman doctor` to verify the exclusion.

Remove `pending_revocations_path`, `pr_files_path` and `main_health_path` from existing `foremand.yml` files before upgrading. SQLite stores this state, and `foremand` rejects those retired keys.

Set `/Users/Shared/foreman` and `/Users/Shared/foreman/workspaces` to `root:wheel` with mode `0755`. Apply these settings to those two directories only so `workspaces_root` and its ancestors are trusted by the lane users. Pre-create founder-owned `/Users/Shared/foreman/git` (`0700`) and `/Users/Shared/foreman/trash` (`0755`) to prevent `EACCES` on a fresh `foremand` startup. Create each per-account workspace root once, owned by its lane user with mode `0700`. On primary-only hosts, omit the last command.

```sh
sudo install -d -o root -g wheel -m 0755 /Users/Shared/foreman /Users/Shared/foreman/workspaces
sudo install -d -o "$USER" -m 0700 /Users/Shared/foreman/git
sudo install -d -o "$USER" -m 0755 /Users/Shared/foreman/trash
sudo install -d -o foreman-lane -m 0700 /Users/Shared/foreman/workspaces/primary
sudo install -d -o foreman-routed -m 0700 /Users/Shared/foreman/workspaces/routed
```

Repository code stays readable only by the founder and the lane users, as it was when each lane cloned into its own home. Under `restricted_users`, `foremand` keeps `mirrors_root` and `bases_root` at mode `0700` and grants each lane user read access through an inherited ACL on their `mirrors/` and `bases/` directories, so later fetches and new base trees stay readable by the lanes whatever the daemon's umask. The first time for each lane user account it also grants every directory and file already there, and records completion in a founder-only marker in the root; a pass that is interrupted, or that sees entries vanish or change while it runs, is repeated until one completes. It grants access at startup and again before each launch; there is no founder step, and no `core.sharedRepository` setting is needed. Linux hosts need `setfacl` (the `acl` package). Workspaces stay in lane-owned `0700` account roots, which the founder cannot look inside. To reclaim a finished workspace, or the private tmpdirs a crashed lane left in its account root, the lane user moves them into `.trash` in its own account root and later deletes them there; `foreman verify` asks each lane user, in one command, which retired or merged workspaces are still present. After a crash, `foremand` deletes what is left in each `.trash` at startup. `trash_root` stays founder-owned; lanes never write to it.

For each lane user, `foreman doctor`'s `lane_root_access` check verifies that the canonical `workspaces_root` and its ancestors are trusted and that the user can traverse to `workspaces_root`. It also verifies read access to `mirrors_root`, `bases_root` and the `mirrors/` and `bases/` directories below them.

A lane temporary directory is a direct child of its account root with a nine-byte name. The canonical `TMPDIR` uses the length of the canonical `workspaces_root`, plus the account directory length, plus 11 bytes for two separators and the name. The documented shared root gives 50 bytes for `primary` and 49 for `routed`. macOS permits a total Unix socket path of 103 bytes, including any extra separators and names below `TMPDIR`.

In Foreman v2, broker, relay, reviewer, QA, and diagnostic calls travel directly over the sockets under `/var/run/foreman`, authenticated by kernel peer credentials (`LOCAL_PEERCRED` / `SO_PEERCRED`) and short-lived HMAC capability tokens (`FOREMAN_LANE_CAP`, forwarded via `sudo --preserve-env` rather than `ps`-visible argv), requiring **zero per-call `sudo` rules** between lanes and sidecars.

Install the required skills in each implementer account (`foreman-lane`, `foreman-routed`) using `install.mjs`, run [`foreman upgrade`](#upgrading-and-rolling-back) to install their Pair plugins, and log `foreman-lane` into Codex, Antigravity (`env AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 AGY_CLI_DISABLE_AUTO_UPDATE=1 agy login --no-browser`, keeping file-backed OAuth tokens inside `<lane-home>/.gemini/antigravity-cli` without macOS Keychain popups), or store its Claude setup-token (`claude setup-token`) as `CLAUDE_CODE_OAUTH_TOKEN` in the mode-`0600` JSON file `/Users/foreman-lane/.config/foreman-lanes/model-env.json`. At each launch and resume, `foremand` checks that file as the lane user. When the lane starts, it reads the file again as itself and adds only the credentials its own model needs, so the values never pass through `foremand`. A file that is a symlink, has another owner or has a mode other than `0600` refuses the launch. A missing file leaves the account's stored logins in use. Each lane works in an isolated APFS CoW workspace cloned by `foremand` from read-only base trees — never sharing the founder checkout's `.git/` or `.worktrees/`.

##### Routed account

With `restricted_users`, both `foremand` startup and `foreman doctor --strict` require the primary account. They skip the routed account only when the OS confirms it is absent. Doctor fails instead if the [roles file](#roles-file) has provider routes, because they cannot launch without that account. This applies to custom account names too. A lookup error prevents startup and fails the doctor's `lane_root_access` check. If the routed account exists, it must pass the same sudo, traversal, and read checks as the primary account. If you add the routed account later, restart `foremand` before using it so workspace cleanup includes it.

On a single-account host, set `routed_user` to the same username as `primary_user` to run both routes under the primary account. With `caches_root` set, create only `caches_root/primary`. Both routes use it on launch and resume. See [per-account toolchain caches](isolation.md#per-account-toolchain-caches).

On a two-account host, provider-route lanes run under `foreman-routed` (`/Users/foreman-routed`, mode `0700`), completely isolated from `foreman-lane`'s primary Claude/Codex/Antigravity logins. Store the provider keys, such as `OPENROUTER_API_KEY`, as one JSON object in the mode-`0600` file `/Users/foreman-routed/.config/foreman-lanes/model-env.json`. A routed launch is refused when the file is missing or untrusted, repeats a key, lacks the key of the lane's provider, or sets any primary subscription credential, such as `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY` or `OPENAI_API_KEY`, in any letter case. The lane's environment receives only its own provider's key, but every process of `foreman-routed` can read the whole file: see the [routed trust domain](isolation.md#routed-provider-keys). Then add the founder privilege-drop rule (`founder ALL = (foreman-routed) NOPASSWD: SETENV: /usr/bin/env`), duplicate PF egress rules for `foreman-routed`, and verify cross-account home denial:

```sh
sudo -n -u foreman-routed -H /usr/bin/env /bin/cat /Users/foreman-lane/.config/foreman-lanes/model-env.json
sudo -n -u foreman-lane -H /usr/bin/env /bin/cat /Users/foreman-routed/.config/foreman-lanes/model-env.json
```

Both commands must fail with permission denied.

`foreman doctor` applies the launch rules to `model-env.json` as the routed user. When the roles file has provider routes, the file must hold the key of each route's provider and no primary subscription credential. The check stops at the first problem, so run it again after each correction. It names the file or the key, never a value. Without provider routes in the roles file, a missing file passes, but an existing file must still be trusted, hold a JSON object, repeat no key and set no primary credential. Doctor does not check for the keys that repository fallbacks need. When both routes share one account and the roles file has no provider routes, doctor does not check the file, because it can hold that account's primary credentials. The check needs `foremand` installed beside `foreman`, and fails without it.

##### Credential broker

`foreman-brokerd` runs continuously as `foreman-broker` via `/Library/LaunchDaemons/com.vulcancodehq.foreman.brokerd.plist`, listening on `/var/run/foreman/broker/broker.sock`. Configure it at `/Users/foreman-broker/.config/foreman-broker/brokerd.json` (owned by `foreman-broker`, mode `0600`, private mode-`0700` parent directories; all referenced PEM and credential files must also be mode `0600`):

- Required peer usernames: `founder_user`, `lane_user`, `relay_user`, `reviewer_user` (plus optional `routed_user`, `qa_user`, `diagnostic_user`, `broker_user`).
- `repositories`: explicit `owner/repo` allowlist for minted tokens.
- Optional `control_plane_app` with `app_id`, `installation_ids` and `key_path` as shown in [step 4](#4-create-and-install-the-github-app-identity). Include `organization_projects` only for approved Projects access (`"read"` or `"write"`).
- `lanes_app`: `{app_id, installation_ids, key_path, permissions}` — set `permissions` to `contents: "write"`, `pull_requests: "write"`, `issues: "write"` (and optional `statuses: "write"` only when `lanes.commit_statuses: true`); never grant `workflows`, `administration`, or `checks`.
- `reviewer_app`: `{app_id, installation_ids, key_path}` and `reviewer_credential_path` (mode-`0600` JSON containing the reviewer model credential).
- Optional `qa_app`, `evidence_app`, and `qa_evidence_repository` when `foreman-qad` is enabled.
- Optional `workflow_app`: `{app_id, installation_ids, key_path}`, with `installation_ids` keyed by lowercase owner, for [workflow-file publication](#workflow-file-publication).

`foreman-brokerd` loads all keys into `mlock`-hardened, zeroize-on-drop memory and enforces a fail-closed peer-UID matrix:

- The founder UID (`foremand`) alone can request `broker.control_plane_token` and manage per-lane capabilities.
- `foreman-relay`: requests repository-scoped `lane-token` installation tokens, and alone can request `workflow_app` tokens.
- `foreman-reviewer`: requests `reviewer-token` and `reviewer-credential`, and reads the capability key and revocations to verify lanes.
- `vulcan-qa`: requests `qa-token` and evidence tokens, and reads the capability key and revocations to verify lanes.
- `foreman-lane` / `foreman-routed`: refused all secret/token operations.

Verify `broker.sock` reachability and peer credentials with `foreman doctor --strict`.

##### Lane credential relay

`foreman-relayd` runs continuously as `foreman-relay` via `/Library/LaunchDaemons/com.vulcancodehq.foreman.relayd.plist`, listening on `/var/run/foreman/relay/relay.sock`. Configure it at `/Users/foreman-relay/.config/foreman-relay/relayd.json` (owned by `foreman-relay`, mode `0600` or `0400`), setting `lane_user` (plus optional `routed_user`, `founder_user`, `broker_user`, `socket_path`, `broker_socket_path`, `protected_branches`, `verify_revocation_with_broker`, `workflows`, and `gh_bin`). Set `gh_bin` to an absolute path for a custom GitHub CLI installation. The default lookup checks `/opt/homebrew/bin/gh`, `/usr/local/bin/gh`, `/usr/bin/gh`, and the service's `PATH`.

`foreman-relayd` accepts `relay.graphql`, `relay.gh` and `relay.workflow_commit` from `foreman-lane` and `foreman-routed`. For each request it verifies the `FOREMAN_LANE_CAP` signature, account, expiry, and revocation status, and scopes the operation to the signed repository. It obtains a transient installation token from `broker.sock` and scrubs credentials from the response. Both lane accounts and the configured founder can call `relay.ping`.

Lanes publish commits via `pair push` over `relay.graphql` so GitHub signs published commits as the Lanes App bot. When the branch is missing, the relay checks that `createRef` names a non-protected branch and that its repository node ID matches the lane repository. Use [`foreman relay-gh`](commands.md#foreman-relay-gh) for the allowlisted GitHub CLI commands. Configure each lane account's own unencrypted local SSH signing key for local commit signing without exposing the founder's SSH agent.

Run `foreman upgrade` to provision `~/.local/bin/gh` for each installed lane account, including when the release is already current. Restricted lanes inherit `.local/bin` from the lane account's passwd home first on `PATH`, so their non-login shells use the wrapper to reach `foreman relay-gh`. `foreman upgrade --check` inspects the wrapper as the lane account and reports `gh-wrapper@<lane-user>`.

##### Reviewer isolation

`foreman-reviewerd` runs as `foreman-reviewer` via `/Library/LaunchDaemons/com.vulcancodehq.foreman.reviewerd.plist` and listens on `/var/run/foreman/reviewer/reviewer.sock`. Its mandatory, root-owned `/etc/pair/reviewerd.json` (mode `0644`) sets peer users, sockets, state, `performance_app_id`, `panel`, job allowances, `oscillation_hand_back_heads`, `bloat_hand_back_lines`, and `review_mode` with `split_min_lines` and `auto_split_risk_floors`. Editing `/etc/pair/reviewerd.json` requires `sudo` (there is no `NOPASSWD` helper as there is for `/etc/foreman/roles.json`) and a `foreman-reviewerd` restart (`sudo launchctl kickstart -k system/com.vulcancodehq.foreman.reviewerd` or the founder `reviewer.restart` RPC) to take effect; only primary model and effort changes via `foreman roles set reviewer` apply without a password or restart. The optional reviewer-owned `/Users/foreman-reviewer/.config/pair/config.json` can override concurrency, round limits, and backend timeout. Under `review_mode: "auto"`, `auto_split_risk_floors` (`true` by default) splits the first full review of a loop when the PR changes a path with a risk floor; `false` only records the floors. See [review mode](../packages/pair/hosts/claude/README.md#review-mode).

Calls from `foreman-lane` and `foreman-routed` need a valid `FOREMAN_LANE_CAP` and reach only the reviews of the lane's own issue. Founder calls need none. An older `foreman-brokerd` refuses the capability operations, and lane calls then fail with `broker_error`. `foreman upgrade` restarts the broker first. If you restart the daemons by hand, do the same. [Lane authorization](isolation.md#review-lifecycle)

The [roles file](#roles-file) supplies the primary model and effort. The model determines the backend. A missing, untrusted or invalid file or an unset or invalid `reviewer` entry refuses new reviews and discussions with a `roles_file` error naming the path. Admitted jobs keep their selected reviewer through any session waits.

The root-owned `backend` setting (`codex` by default) names the backend served by `backend_command`. The wrapper runs for primary jobs whose selected backend matches that value. Other primary jobs and secondary tracks use their backend's CLI from `PATH`. The reviewer account needs the selected CLI and credentials.

`pair ping --json` reports the next primary review's `backend`, `model` and `effort`. A refusal sets those fields to `null`. The `roles_file` object has `path`, `state` (`ok`, `missing`, `untrusted` or `invalid`) and `error` (a message or `null`). `leftover_role_keys` lists `{path, key}` entries for `model` and `effort` found in either reviewerd config and `backend` found in the reviewer account's config. The human output includes the roles file error when present.

The daemon admits each review or discussion against `max_concurrent_per_repo` (default 2) and `max_concurrent_total` (default 8), refusing admission immediately if either job limit is full. Set the optional positive integer `max_concurrent_sessions` in either reviewer config layer to limit backend sessions across repositories. It defaults to the resolved `max_concurrent_total`. Each split concern can start as soon as a session slot is free. The verifier takes one slot after the concerns finish. Single reviews and discussions also take one slot per backend execution. Set the optional `pr_job_allowance` in the root-owned file to cap the jobs of one pull request ([unattended hosts](unattended.md#start-conditions)), and `pr_track_job_allowance` to cap the jobs of each reviewer on one pull request, so that one reviewer cannot use up another's share. The optional `oscillation_hand_back_heads`, an integer of at least 2 that only the root-owned file accepts, hands a lane back with `loop.stop_cause: "oscillation"` when blocking findings recur on that many consecutive heads. It is unset by default, so recurrence only warns ([review lifecycle](isolation.md#review-lifecycle)). `bloat_hand_back_lines`, also only in the root-owned file, hands a lane back with `loop.stop_cause: "bloat"` when the PR grew by that many changed lines since the loop's first whole-PR review and at least two such reviews are complete. It defaults to 600; `0` or `null` turns it off. Waiting for a session is cancellable and happens before `backend_timeout_secs` starts. Run `pair ping --json` to see the resolved job allowances and concurrency limits.

For a reviewer role that selects Antigravity, make `agy` executable by `foreman-reviewer` and log in via `env AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 AGY_CLI_DISABLE_AUTO_UPDATE=1 agy login --no-browser` (keeping file-backed OAuth tokens inside `<reviewer-home>/.gemini/antigravity-cli`, matching `foreman-reviewerd`'s runtime env without macOS Keychain popups — or supply optional `GEMINI_API_KEY` / Google ADC credentials through `foreman-brokerd`).

`foreman-reviewerd` maintains its own reviewer-owned repository clones and state, ignores `/etc/pair/config.json`, repository files, and launcher overrides, obtains GitHub and model credentials directly from `foreman-brokerd` (`broker.sock`), and posts independent reviews and the `Pair review` check as the Reviewer App.

On each primary review round, GitHub shows `Pair review` as `in_progress` on the reviewed commit once the job starts. The daemon records the check run ID and updates that same run when the review ends, including on cancellation or recovery of an interrupted job at startup. A failed initial check publication leaves the review running and allows it to publish a completed check with its verdict. [Review lifecycle](isolation.md#review-lifecycle)

Each review or discussion runs in a fresh snapshot without `.git`. The daemon computes the review diff from its bare mirror and passes `--skip-git-repo-check` to `codex exec` with the read-only sandbox. It skips Codex user configuration with `--ignore-user-config` and disables web search with `-c 'web_search="disabled"'`. It gives Claude an empty MCP configuration with `--mcp-config '{"mcpServers":{}}'` and disables all hooks with `--settings '{"disableAllHooks":true}'`. Resumed sessions use the current job's snapshot. No project trust setting is required.

Configure repository branch rulesets so `Pair review` is pinned to the Reviewer App integration ID, keep `workflows` permission off the Lanes App, and restrict non-default self-hosted runner groups to trusted default-branch workflows.

##### Workflow-file publication

Optional and off by default. Without it, only the founder publishes changes to `.github/workflows/*`. See the [publication boundary](isolation.md#workflow-file-publication) for what each control protects.

Before enabling it on a production host, complete the [Step 0 sandbox checks](design/0005-autonomous-workflow-publication.md#8-step-0-sandbox-verification) and audit the [external invariants](design/0005-autonomous-workflow-publication.md#7-mandatory-external-invariants) on GitHub:

- `workflow_app` has zero ruleset bypass and is installed only on enrolled repositories.
- `Pair review`, pinned to the reviewer App, and `Conventional PR title` stay required.
- Runner groups run only selected, trusted default-branch workflows.
- The lanes App has neither `workflows` nor `actions: write`, and the control-plane App has no `workflows`.

Repeat the audit after any change to Apps, rulesets or runners. Then configure the host:

1. Create a separate GitHub App with exactly `contents: write`, `workflows: write` and `pull_requests: write`. Install it only on the enrolled repositories, which must also be in `repositories` in `brokerd.json`. Add the App there with an App ID that no other App in the file uses. `installation_ids` maps each lowercase GitHub owner, such as `acme`, to its installation. Only `repositories` and the `workflows` policy in `relayd.json` use full `owner/repo` names. The broker fixes the token permissions, so the block takes no `permissions`:

   ```json
   "workflow_app": {
     "app_id": 123456,
     "installation_ids": { "acme": 789 },
     "key_path": "/Users/foreman-broker/.config/foreman-broker/workflow-app.pem"
   }
   ```

2. Map the founder with `"founder_user"` in `relayd.json` (so `foremand` and `foreman doctor` can call `relay.policy`, `relay.classify_workflow_pr`, and `relay.workflow_land`) and name every allowed file in `workflows`. Paths are exact, `deny` wins over both allowlists, and `allow_tier1` needs `allowed_hosted_runners`. Use `allow_tier2` only on a [PR-only host](#pr-only-and-backend-only-hosts), and only once every host that shares the lanes App for that repository runs a relay with the landing guard:

   ```json
   "founder_user": "founder",
   "workflows": {
     "enabled": true,
     "repos": {
       "acme/app": {
         "allow_tier1": [".github/workflows/ci.yml"],
         "allow_tier2": [],
         "deny": [".github/workflows/release.yml"],
         "allowed_hosted_runners": ["ubuntu-24.04"]
       }
     }
   }
   ```

3. Optionally add `workflow_panel` to `/etc/pair/reviewerd.json`, in the format of [`panel`](#11-pair-role-config). It replaces `panel` for a PR that changes workflow files, and the primary reviewer and every entry must approve. For `foreman-coordinatord`, set `pr_job_allowance` to at least the number of entries plus one, and at most `max_review_rounds` ([start conditions](unattended.md#start-conditions)).
4. Restart the changed daemons, the broker first. Run `foreman doctor --strict` and confirm that [`workflow_publication`](commands.md#foreman-doctor) reports `locally_ready` for each repository. `externally_unverified` in the same line refers to the audit above.

To turn publication off, set `enabled` to `false` and restart `foreman-relayd`. Follow the [rollback steps](design/0005-autonomous-workflow-publication.md#9-rollout-and-rollback) before a downgrade, because older binaries refuse these keys.

##### QA isolation

Optional visual QA isolation runs `foreman-qad` as `vulcan-qa` via `/Library/LaunchDaemons/com.vulcancodehq.foreman.qad.plist`, exposing two distinct Unix sockets:

- `/var/run/foreman/qa/qa-lane.sock` serves `qa.ping`, `qa.publish`, `qa.gate`, and `qa.status` for lane and founder peers.
- `/var/run/foreman/qa/qa-founder.sock` serves the same four operations plus `qa.assess` and `qa.cancel` for the founder peer only.

On `qa-lane.sock`, `qa.publish`, `qa.gate` and `qa.status` calls from `foreman-lane` and `foreman-routed` need a valid `FOREMAN_LANE_CAP` and reach only the pull requests of the lane's own issue. Founder calls need none. As with the [reviewer](#reviewer-isolation), lane calls fail with `broker_error` until `foreman-brokerd` supports the capability operations, so restart the broker first if you restart the daemons by hand. [Lane authorization](isolation.md#visual-qa-gate)

Configure `foreman-qad` through these layers and its private credential file.

- **Mandatory system config** at root-owned `/etc/pair/qad.json` (mode `0644`) sets `app_identities: {qa_app_id, reviewer_app_id, foreman_app_id}`, `evidence_repo`, peer users (`lane_user`, `routed_user`, `founder_user`, `qa_user`), socket paths (`lane_socket_path`, `founder_socket_path`, `broker_socket_path`, `diag_socket_path`) and optional `vision_command` and `vision_backend` for the wrapper.
- **Optional user config** at `/Users/vulcan-qa/.config/pair/qa.json` (mode `0600`, owned by `vulcan-qa`) accepts concurrency and `vision_timeout_secs`.
- **Roles file** at `/etc/foreman/roles.json` selects the model and optional effort through its `qa` entry. The model determines the backend. A missing, untrusted or invalid file or an unset or invalid `qa` entry refuses new assessments with `qa_error` and names the file.
- **Vision credentials:** store the QA account's own Claude setup-token in `/Users/vulcan-qa/.config/pair/qa-credentials.json` (mode `0600`, owned by `vulcan-qa`), or log `vulcan-qa` into Codex under its own home.

`qad.json`'s `vision_command` applies when the selected backend matches the system `vision_backend` in `qad.json` (default `claude`). A different backend uses its CLI from the LaunchDaemon's `PATH`, `/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin`, shared with `foreman-reviewerd`. `foreman upgrade` refreshes the unedited LaunchDaemon template. Reinstall `com.vulcancodehq.foreman.qad.plist` if managing the plist manually.

`pair qa-ping --json` reports `backend`, `model` and `effort` for the next run plus `roles_file` with `path`, `state` and `error`. The file state is `ok`, `missing`, `untrusted` or `invalid`. An unset or invalid `qa` entry reports `invalid`. The backend, model and effort are `null` when the daemon would refuse the run. An omitted effort is `null`, and an `ok` file has a `null` error. The socket status remains `ok` in all four file states. Both sockets include `leftover_role_keys` with `{path, key}` entries for `vision_model` in either QA config and `vision_backend` in the QA account config.

`foreman-qad` keeps baseline screenshots in `baselines_dir` from `qad.json`, which defaults to `baselines` beside the state database. `baselines_dir` must be a real directory. If it is a symlink, baselines are neither reused nor pruned. After each successful pull request assessment it prunes that repository's baselines. For each screen and viewport it keeps a base commit's baseline while it is among the 8 most recently used and was used within the last 30 days. It always keeps the baselines of the current default-branch head and of the base commits of running assessments. If it cannot read the default-branch head from GitHub, it logs a warning and deletes nothing. A pruned baseline is captured again when needed.

Verify both QA sockets with `foreman doctor --strict` and `pair qa-ping --json`. See [protected QA delegation](pilot/visual-assessment.md#protected-qa-delegation) for assessment receipts and evidence publication rules.

##### Lane network egress

The founder installs a macOS PF child anchor to block lane access to private LAN, tailnet, unique-local, and low loopback ports (`< 49152`), while keeping ephemeral loopback ports (`49152–65535`) open for `foreman-runtime`'s per-lane `FOREMAN_PORT_BASE` slices (`50000–64999`):

Create root-owned mode-`0600` `/etc/pf.anchors/foreman-lane` (duplicate every rule for `user foreman-routed` if configured):

```pf
# Optional explicit allowlist for fixed-port local test services below 49152:
# pass out quick on lo0 inet proto tcp from any to 127.0.0.1 port 15432 user foreman-lane
block return out quick inet proto tcp from any to { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, 169.254.0.0/16 } user foreman-lane
block return out quick inet6 proto tcp from any to { fc00::/7, fe80::/10 } user foreman-lane
block return out quick on lo0 proto tcp from any to any port < 49152 user foreman-lane
```

Validate, load, and enable the child anchor:

```sh
sudo pfctl -n -a com.apple/foreman-lane -f /etc/pf.anchors/foreman-lane
sudo pfctl -a com.apple/foreman-lane -f /etc/pf.anchors/foreman-lane
sudo pfctl -E
```

For reboot persistence, install a root-owned mode-`0644` LaunchDaemon `/Library/LaunchDaemons/dev.vulcancode.foreman-lane-network.plist` invoking `/sbin/pfctl -E -a com.apple/foreman-lane -f /etc/pf.anchors/foreman-lane` with `RunAtLoad: true`, and verify after reboot with `sudo pfctl -a com.apple/foreman-lane -sr`.

#### Native v2 daemon diagnostics and macOS Seatbelt write-fence

Run the native `foreman doctor` subcommand to verify the entire multi-daemon Unix-socket stack, host resources, APFS CoW storage, Tailscale Funnel webhooks, and macOS Seatbelt write-fencing:

```sh
foreman doctor
foreman doctor --json
foreman doctor --strict --json
foreman doctor --run-dir /var/run/foreman --skip-tailscale
```

Flags:

- `--json` — emit a structured `DoctorReport` JSON object (`ok`, `strict`, `summary`, `checks`).
- `--strict` — exit `1` on any `warn` check in addition to `fail` checks.
- `--run-dir <PATH>` — override the security sidecar socket directory (default `/var/run/foreman`).
- `--skip-tailscale` — skip Tailscale Funnel webhook checks.
- `--skip-seatbelt` — skip the macOS Seatbelt launcher and profile check, and the live `sandbox-exec` check of each lane account.
- `--socket <PATH>` and `--timeout-ms <MS>` — global overrides for `foremand.sock` and RPC deadlines.

Checks performed:

1. **Control plane (`control_plane`):** verifies `<state>/control` (`0700`, fail-closed logical ancestors), `foremand.sock` (`0600`, founder UID `LOCAL_PEERCRED`/`SO_PEERCRED`), `ping`/`status`, and `foremand-lane.sock` when present. The `github_sync` check fails if `foremand` has no GitHub sync client. See [step 4](#4-create-and-install-the-github-app-identity).
2. **Security sidecar daemons (`sidecars`):** audits `--run-dir` ownership/mode and probes all 5 security daemons across their 6 sockets (`broker/broker.sock`, `relay/relay.sock`, `reviewer/reviewer.sock`, `qa/qa-lane.sock`, `qa/qa-founder.sock`, `diag/diag.sock`). On macOS, `sidecar_launchd` checks that each installed sidecar plist runs as its service account and logs to its private directory.
3. **Host VM pressure & resource governor (`pressure`):** zero-subprocess VM pressure sampling cross-checked against `foremand` governor caps and route exhaustions.
4. The **Tailscale Funnel webhook check (`webhooks`)** reads `foremand` webhook stats and checks `tailscale funnel status --json` for a public `/foreman/webhooks` handler that proxies to `http://<bind>/foreman/webhooks`. To repair the default route, run `tailscale funnel --bg --set-path /foreman/webhooks http://127.0.0.1:7432/foreman/webhooks`.
5. **APFS CoW base trees & mirrors (`filesystem`):** checks `mirrors_dir` and `bases_dir` permissions and `statfs(2)` filesystem type (`apfs` on macOS). The `lane_root_access` check verifies each existing lane user’s path access in-process and runs one `sudo -n -u <lane-user> -- /usr/bin/env -- …` readiness probe per account. The [`lane_environment`](#enabling-and-troubleshooting-seatbelt_write_fence) check reports what the same call finds in the account’s shell environment. For the routed account, that probe also checks the [provider keys](#routed-account). See [shared roots](#shared-roots).
6. **Lane Pair plugins (`plugins`):** reads the record of the last lane Pair check by `foreman upgrade` and fails when it is missing, is for another release, leaves out a lane account, or lists a failed `plugin-<host>@<lane-user>` step (`lane_pair`). Run `foreman upgrade` to fix it.
7. The **Lane GitHub CLI wrapper check (`sidecars/lane_gh_wrapper`)** reads the same record in-process. It fails if `foreman upgrade` has yet to check an existing lane account's wrapper on this release or recorded a wrapper failure. Run `foreman upgrade` to repair it.
8. The **macOS Seatbelt write-fence check (`sandbox`)** verifies that `/usr/bin/sandbox-exec` is executable and renders a write-fence profile without starting a subprocess (emits `skip` on Linux).
9. The **Spotlight indexing check (`filesystem/spotlight_indexing`)** warns when indexing is enabled for a managed directory and points to **System Settings → Spotlight → Search Privacy** with the paths to add. It passes when each root is excluded or its backing volume has indexing disabled. It skips on Linux or when it cannot determine a root's status and has no confirmed paths to warn about.
10. The **host configuration checks (`roles`)** read the [roles file](#roles-file) and the [providers file](#providers-file) directly. `providers_file` passes when the file is absent and fails when it is untrusted or invalid. `roles_file` fails when a provider route names an undefined provider.

##### Enabling and troubleshooting `seatbelt_write_fence`

To mitigate the [#1227 D1](isolation.md#residual-risks) same-account planting residual on macOS, opt in inside `foremand`'s YAML config:

```yaml
seatbelt_write_fence: true
```

When enabled on macOS:

- `foremand` creates a mode-`0700` temporary directory with a short name in the lane account's workspace root and reaps it on exit, stop, or recovery. It sets `TMPDIR` and `CLAUDE_CODE_TMPDIR` to the canonical path so Claude Code's Bash tool can write there.
- After `sudo -n -H -u <lane-user> --preserve-env=... --`, `foremand` runs `/usr/bin/env -C <workspace> TMPDIR=<private-tmpdir> CLAUDE_CODE_TMPDIR=<private-tmpdir> /usr/bin/sandbox-exec -p <profile> -- <program> <args...>`. The `-H` option uses the lane user's passwd home. Both temporary-directory assignments run after macOS `sudo` scrubbing. `FOREMAN_LANE_CAP` and model credentials stay in the environment.
- All policy paths are canonicalized and fail closed on relative paths, `..`, `/`, or SBPL injection characters; on Linux, `seatbelt_write_fence: true` fails closed at config validation.

Troubleshooting:

- If `macos_seatbelt` fails, verify that `/usr/bin/sandbox-exec` is executable and inspect the check’s `detail` in `foreman doctor --json`.
- **Lane tool fails with `Operation not permitted`:** set [`caches_root`](isolation.md#per-account-toolchain-caches), and ensure the tool honors `TMPDIR` or places caches inside the workspace. `FOREMAN_SEATBELT_ACTIVE=1` in the lane environment confirms that the write-fence is on.
- **`lane_environment` warns or fails:** it warns when the write-fence is on without `caches_root`, when a lane account has a `~/.zshenv` with commands, when the account lacks a UTF-8 locale or cannot use its cache directory or an existing toolchain directory in it, and when the [PF anchor](#lane-network-egress) is not a trusted file or is readable and lacks a block rule for an installed account. It fails when `sandbox-exec` cannot run a command as the lane user. The usual mode `0600` hides the PF rules from doctor, which then names the `pfctl` command to confirm them.
- **`foremand_socket` fails ownership/mode:** apply the `chown`/`chmod` remediation printed by `foreman doctor`.

### Providers file

`/etc/foreman/providers.json` defines the API-key providers that [implementer provider routes](#implementer-provider-routes) and `implementer.fallbacks[].provider` can name. The file is optional: without it, only the built-in `openrouter` provider exists. It must be a regular file owned by `root`, without group or other write access, such as mode `0644`:

```json
{
  "version": 1,
  "providers": {
    "opencode": {
      "base_url": "https://opencode.ai/zen",
      "credential_key": "OPENCODE_API_KEY"
    },
    "openkodo": {
      "base_url": "https://api.openkodo.example",
      "credential_key": "OPENKODO_API_KEY"
    },
    "command-code": {
      "base_url": "https://api.commandcode.example/provider",
      "credential_key": "COMMANDCODE_API_KEY",
      "auth_mode": "api_key"
    }
  }
}
```

**These three entries are provisional.** No live smoke test has confirmed their URLs or authentication modes, and the `.example` hosts are placeholders. Take the values from the provider's own documentation.

| Field                 | Meaning                                                                                                                                                         |
| --------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `base_url`            | HTTPS root of the provider's Anthropic-compatible API, without `/v1/messages`                                                                                   |
| `credential_key`      | Name of the provider's key in the [routed account's](#routed-account) `model-env.json`. Never the key itself, nor the name of a primary subscription credential |
| `auth_mode`           | `bearer` (default) sends the key as `Authorization: Bearer`; `api_key` sends it as `x-api-key`                                                                  |
| `disable_tool_search` | `true` (default) turns off Claude Code's tool search, which many gateways do not support                                                                        |

An `openrouter` entry replaces the built-in one for Claude Code routes. Codex routes always use the built-in OpenRouter endpoint and key. Every other provider requires `harness: claude`.

`foremand` reads the file once per native launch or resume, so changes need no restart. An untrusted or malformed file refuses every native launch and resume. A route or fallback that names an unknown provider is refused when it is selected. `foreman doctor` reports a file that it cannot use as `providers_file`. If a resumed lane's provider, model or harness differs from its previous run, or that run is no longer recorded, the lane starts a new conversation.

### Conversation reuse on resume

`resume_thread_policy` in `foremand.yml` decides whether a resumed lane continues its recorded harness conversation. Restart `foremand` after changing it.

```yaml
resume_thread_policy: fresh_on_clean_checkpoint
```

- `reuse_compatible` (default) continues the conversation whenever the resume keeps the same route.
- `fresh_on_clean_checkpoint` starts a new conversation when the resume reason is `conflict`, `check_failed` or `review_changes_requested`, the lane has a pull request, no earlier process of the lane is still running, and its worktree is clean. Every other resume follows `reuse_compatible`.

A clean worktree has no uncommitted or untracked files and no unfinished rebase, merge, cherry-pick, revert or bisect. Ignored files do not count. A worktree is not clean if Git reports an error or a warning, for example about an unreadable directory, or if its index has a submodule or an `assume-unchanged` or `skip-worktree` entry, because those can hide changes.

A new conversation keeps the lane's account, attempt, pull request and skill. As on every resume, the lane gets a new capability. Its prompt tells the harness to compare the worktree with the published head, keep and reconcile unpublished local commits, reread the issue, and check the review and CI state with `gh` and `pair status-qa`. A lane that changes route gets the same instructions under either policy if it has a pull request.

The worktree check runs Git as the lane's own user. The setting does not apply to lanes that run an explicit command. `foremand` logs each choice as `resume_context_mode`: `reused_thread`, `fresh_clean_checkpoint` or `fresh_incompatible_route`.

### PR-only and backend-only hosts

A host can prepare pull requests and leave every merge to the founder. It can also run without the Visual QA stack. Both settings are off by default.

**PR-only.** Set `disable_auto_merge: true` in `foremand.yml`, and start `foreman-relayd` with `--pr-only` or set `"pr_only": true` in `relayd.json`. Map the founder with `founder_user` in `relayd.json`, because only the founder can read the relay's policy. Restart both daemons.

- Both daemons refuse on their own to merge a pull request or arm auto-merge. For lanes, the relay allows only `gh pr merge <pr> --disable-auto` and the GraphQL mutation `disablePullRequestAutoMerge`.
- `foremand` asks the relay for its policy at startup, every few seconds, and before each launch and resume. If the relay is unreachable, too old or not PR-only, launches and resumes fail with `pr_only`, and one `action_required` notice in each repository says why.
- A lane whose pull request passes Pair review exits unarmed, with the outcome `hand_back` and the cause `founder_step`. An `info` notice then marks that head as waiting for the founder. A new head, a conflict, a failed required check, a review change or a return to draft withdraws it. A draft is never handed back. Nothing is handed back either if the lane asks a question, its report disagrees with GitHub, it exits with an error, or several open pull requests name its issue and its report names none of them.
- If someone arms a pull request on GitHub, `foremand` raises an `action_required` notice, stops the running lanes of that pull request, and refuses to launch or resume them until it is disarmed. When sharing a repository with another host that merges other issues, set `pr_only_protect_labels` (a label list or per-repository map) in `foremand.yml` to scope armed-PR notices to local or plausibly unbound lanes, pull requests linked to those labels, and any pull request whose live closing-issue links are missing, stale, truncated or unreadable (fail-closed).

**Without Visual QA.** Set `disable_visual_qa: true` in `foremand.yml` to run without the `vulcan-qa` account and `foreman-qad`. Set `"qa_user": ""` in `diagd.json`. If `qa_user` is omitted, `foreman-diagd` also accepts a host that has no `vulcan-qa` account. `foremand` then schedules, polls and publishes no Visual QA, and `pair status-qa` reports `disabled` in its lanes.

`foremand` refuses to start with `disable_visual_qa` if a registered repository lists `Visual QA` in `merge.required_checks`, because auto-merge would wait forever. If a synced configuration adds the check later, launches and resumes in that repository fail, and an `action_required` notice says why. It accepts the setting together with `disable_auto_merge`. `foreman doctor` then notes that another host must publish the check.

**Multi-host isolation.** When two `foremand` hosts share a repository:

- Set `default_exclude_labels: { "<owner>/<repo>": ["<label>"] }` in `foremand.yml` to exclude another host's label partition across `bootstrap`, `plan`, `refine`, `launch`, queued launches, `reconcile`, and automatic resumes without affecting global `lint`, `status` or open-PR footprint conflict checks. Explicit `--issue <N>` or `--label <LABEL>` goal selectors override the default exclusion for that command.
- Set `disable_pr_check: true` on secondary hosts so only one host schedules, retries and publishes configured `pr_check` Check Runs.
- Set `visual_qa_scope: owned_lanes` (default `repo`) on hosts running advisory Visual QA so they reconcile Visual QA only on pull requests positively owned by a local lane. `foremand` refuses `visual_qa_scope: owned_lanes` for any tracked repository that lists `Visual QA` in `merge.required_checks`.

### Scheduled observation checks

Optional. A check is a signed comment on one permanent issue that asks for one observation after a change.

1. Upgrade Foreman on every workstation and unattended host first. Older binaries accept no unknown configuration key, so they refuse the whole `.github/foreman.yml` as `config-invalid` once it has `observations_issue`.
2. Open an issue whose body has the line `<!-- foreman: observations issue -->`. Pin it and add the `foreman: hold` label, so that nothing launches it before the configuration names it.
3. Commit its number as `observations_issue` in `.github/foreman.yml` on the default branch. The marker and the setting together then [exempt the issue from backlog work](../contract/CONTRACT.md#2-repository-configuration).
4. Run `foreman check keygen` on your workstation. It creates a private Ed25519 key. Keep `~/.config/foreman/check-signing.key` there; no other host needs it.
5. Set the printed `check_founder_public_key` in `foremand.yml` on every host that publishes, reads or records checks, and restart `foremand`. `foremand` refuses every check operation without this key, and also needs [Foreman App credentials](#4-create-and-install-the-github-app-identity), because it accepts results only from that App.

Checks signed with another key no longer verify once you change the setting. Results can hold string tokens and a `sample`, and schedules a `summary` and `refs`. Releases that do not know these fields refuse the records, so upgrade the readers first:

1. Upgrade every `foremand` and every `foreman-coordinatord` that reads the repository to a release that [accepts the fields](../contract/CONTRACT.md#2-repository-configuration).
2. Only then run a coordinator that records tokens and `sample`, which it does without a setting.
3. Upgrade every signing workstation too before anyone publishes a schedule with `summary` or `refs`.

To write and publish checks from follow-up notes, use [`/foreman-schedule`](skills.md#skills-and-coordinator-sessions). See [foreman check](commands.md#foreman-check) for the commands.

## 13. Delegated authority

Optional founder setup. First complete [lane identity](#12-lane-identity) and confirm `foreman doctor --strict --json` passes.

Delegate trust at owner or repository scope by previewing a role in the founder terminal:

```sh
foreman authority role set owner autonomous --dry-run --json
foreman authority role set owner/repo routine --dry-run --json
```

- `routine` covers `implementation-choice`, `scope-amendment`, and `recovery-followup`.
- `autonomous` covers every grantable class except grant-only `production-measurement` and `staged-verification` (including `retry-extension`, default cap 2 via `--retry-cap <N>`).
- Revoke a role with `foreman authority role clear owner/repo --dry-run --json` (omit `--dry-run` to apply).

Check AFK readiness before starting a coordinator session:

```sh
foreman authority readiness owner/repo --profile routine --subject 10 --json
```

Issue, inspect, check, update, or revoke fine-grained grants from the founder terminal:

```sh
foreman authority grant owner/repo --id routine --allow implementation-choice --subject 10 --expires 2026-10-25 --dry-run --json
foreman authority show owner/repo --json
foreman authority check owner/repo --action implementation-choice --subject 11 --json
foreman authority revoke owner/repo --id routine --json
```

For cross-repository dependency filing under an organization intake grant:

```sh
foreman authority grant vulcancodehq/foreman --id sibling-intake --allow organization-issue-intake --intake-org vulcancodehq --subject 100 --expires 2026-10-25 --dry-run --json
```

See [foreman authority](commands.md#foreman-authority) and [foreman issue-intake](commands.md#foreman-issue-intake) for all options and revision checks.

### Telegram capacity alerts

Outage alert state is deduplicated and stored in `foremand` SQLite (`foreman alert`); external delivery (such as Telegram or host push notifications) is performed outside `foreman-cli` and recorded with `--delivered <CHANNEL>`. Preview, inspect, and mark delivery with:

```sh
foreman alert owner/repo --key setup-check --message 'Capacity alert setup check' --dry-run --json
foreman alert owner/repo --key setup-check --check --json
foreman alert owner/repo --key setup-check --delivered telegram --dry-run --json
```

See [foreman alert](commands.md#foreman-alert) for all options and `--list`.

## 14. Diagnostic identity

Create a standard non-administrator macOS account `foreman-diagnostic` with private mode-`0700` home `/Users/foreman-diagnostic`, no GitHub/Git credentials, empty keychain, and no SSH keys.

In Foreman v2, isolated PR-check execution, diagnostic runs, and Visual QA replay run inside the persistent `foreman-diagd` LaunchDaemon (`/Library/LaunchDaemons/com.vulcancodehq.foreman.diagd.plist`), listening on `/var/run/foreman/diag/diag.sock` and configured by root-owned `/etc/foreman/diagd.json` (mode `0644`):

- `foreman-diagd` allows connections exclusively from the founder UID and `vulcan-qa` UID via kernel peer credentials.
- It executes commands in credential-free temporary clones pinned to the exact requested 40-character commit SHA.
- PR-check and recipe replay subprocesses default to `LC_ALL=en_US.UTF-8` on macOS and `LC_ALL=C.UTF-8` elsewhere when `LC_ALL` is unset or blank. A blank replay drive override inherits the replay locale.
- When `shim_path` is omitted from `/etc/foreman/diagd.json`, `foreman-diagd` resolves `capture-shim.mjs` from `/opt/homebrew/share/foreman/`, `/usr/local/share/foreman/`, or `<exe-prefix>/share/foreman/`.
- Set `playwright_package_path` in `diagd.json` or pass `foreman-diagd --playwright-path <DIRECTORY>` to select the installed Playwright package directory. The daemon otherwise checks `/Library/ForemanQA/pw-<playwright_version>/node_modules/playwright` for the version pinned in the recipe. Use an absolute path owned by root, the founder or the diagnostic UID, with no symlinks or group or world write access. The package must contain `package.json` and `index.mjs`. For an installation with bundled browser binaries, the daemon detects the adjacent `playwright-core/.local-browsers` directory. Set `playwright_browsers_path` to select a separate browser cache.

For configured `pr_check` runs and automatic Visual QA, keep the founder's `mirrors_root` on a path the diagnostic account can traverse. On Linux, install `setfacl` from the `acl` package. `foremand` grants the diagnostic UID read-only inherited access to the `mirrors/` subtree. The sibling `.auth` directory stays private to the founder.

- Set `mirror_root` to the same directory as `foremand`'s `mirrors_root` to read the founder's mirror directly. The shared root and its mirror directories must be founder-owned, free of symlinks, and writable only by the founder.
- For a private copy, set both `mirror_root` and `base_trees_root` to a parent state directory owned by the diagnostic account, such as `/Users/foreman-diagnostic/.local/state/foreman-diagd` on macOS or `/var/lib/foreman-diagnostic` on Linux. In `foreman-diagd`, `MirrorManager` appends `mirrors/` under `mirror_root` and `BaseTreeManager` appends `bases/` under `base_trees_root`. Using the parent state directory avoids doubled `mirrors/mirrors/` and `bases/bases/` paths. Before each configured check or Visual QA assessment, `foremand` uses the founder-only `diag.sync_mirror` RPC to transfer missing commits using credential-free local Git. Visual QA includes the assessed commit, its base and each pinned recipe revision.

Automatic Visual QA runs the isolated recipe in a writable checkout on a dedicated loopback port. The diagnostic account can reuse an offline dependency seed or run a frozen install using its persistent dependency caches. The replay budget includes the launch timeout from the pinned recipe and time for setup and capture, up to 30 minutes per replay. The daemon starts the application, waits for the recipe's doctor, drives the requested state and captures the declared steps. Cleanup stops the application process group, runs the recipe cleanup command and removes the job's scratch directory. An explicit `app_origin` on `diag.replay` selects capture against an existing application.

Approve `checks: write` on the broker-configured Foreman App installation and pin the required ruleset check `pr_check.name` to that App. `foreman doctor` reports the canonical mirror root advertised by `diag.ping` in the `sidecar_diag` check. [App setup](#4-create-and-install-the-github-app-identity).

Verify `diag.sock` health and run a first bounded diagnostic command from the founder terminal:

```sh
foreman doctor --strict --json
foreman run-diagnostic vulcancodehq/foreman --json -- true
```

See [foreman run-diagnostic](commands.md#foreman-run-diagnostic) for `--ref <SHA>`, `--command`, and `--diag-socket` options.
