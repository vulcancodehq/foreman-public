# Portable distributions

A portable distribution archive (`foreman-distribution-X.Y.Z.tar.gz`) contains independently usable Pair plugins (for Claude Code, Codex, and Antigravity) and workflow skills, alongside a format-2 `release.json` receipt and `install.mjs` installer. Native Rust binaries (`foreman`, `pair`, `foremand`, and the five security sidecars) ship separately as multi-architecture release bundles (`foreman-X.Y.Z-<target>.tar.gz`) and a Homebrew formula (`foreman.rb`); see [setup step 2](setup.md#2-install-foreman).

Keep each extracted distribution at a fixed path outside Git, such as `~/.local/share/vulcancode/releases/<version>/foreman-distribution-<version>/`. Never edit a generated release or register a development checkout as a marketplace.

Download `foreman-distribution-X.Y.Z.tar.gz` and its `.sha256` from the matching [Foreman release](https://github.com/vulcancodehq/foreman/releases), verify the checksum, and extract preserving recorded file modes (`0644`/`0755`):

```sh
shasum -a 256 -c foreman-distribution-X.Y.Z.tar.gz.sha256
mkdir -p ~/.local/share/vulcancode/releases/X.Y.Z
tar -xpzf foreman-distribution-X.Y.Z.tar.gz -C ~/.local/share/vulcancode/releases/X.Y.Z
```

Verify the extracted tree and print installation plans:

```sh
node ~/.local/share/vulcancode/releases/X.Y.Z/foreman-distribution-X.Y.Z/install.mjs verify --json
node ~/.local/share/vulcancode/releases/X.Y.Z/foreman-distribution-X.Y.Z/install.mjs plan claude
node ~/.local/share/vulcancode/releases/X.Y.Z/foreman-distribution-X.Y.Z/install.mjs plan codex --json
node ~/.local/share/vulcancode/releases/X.Y.Z/foreman-distribution-X.Y.Z/install.mjs plan agy --json
```

For development, generate a distribution from a clean committed checkout with installed workspace dependencies:

```sh
pnpm install --frozen-lockfile
mkdir -p ~/.local/share/vulcancode/releases
pnpm distribute ~/.local/share/vulcancode/releases/example
```

The generator reads committed Git blobs and removes partial output on failure. `--commit <sha>` selects an explicit committed revision, ignoring working-tree edits.

## Contents and verification

- `claude/` and `codex/` contain the `vulcancode-local` marketplace and complete Pair plugin assets, including `LICENSE`, skills, and JSON schemas (the native `pair` binary comes from the native release bundle).
- `agy/plugins/pair/` contains the native Antigravity Pair plugin (`plugin.json` at plugin root, `README.md`, `LICENSE`, all 8 Pair skills, and JSON schemas) ready for direct `agy plugin install`.
- `skills/` contains the portable workflow skill folders; `skills/develop-product/stages/` embeds the guided stage files (`STAGE.md`). Preserve every supporting file, including `skills/create-verification-recipe/NOTICE.md`.
- `install.mjs` uses only Node built-ins and requires Node ≥ 22.18 (workspace pins Node 26).
- `release.json` format 2 (`kind: "vulcancode-distribution"`, `components.foreman.distribution: "native"`) records the source repository and commit, component versions, required `interfaces`, and every shipped file's SHA-256 and mode.

`release.json` is a receipt, not a signature. Verify the Git tag and release commit against the [pinned release key](../.github/release-signing.pub) and match `source.commit` to that tag commit.

```sh
node /absolute/release/install.mjs verify --json
```

Verification checks file inventory, regular files (no symlinks), SHA-256 digests, modes, host catalogs, and component paths.

## Independent installation

Install the native Foreman and Pair binaries from the release's native bundle (`foreman-X.Y.Z-<target>.tar.gz`) or Homebrew formula (`foreman.rb`) as described in [setup step 2](setup.md#2-install-foreman), and confirm `foreman --version --json` and `pair --version` succeed on `PATH`.

Pair plugins can be installed independently for Claude Code, Codex, or Antigravity (`agy`). Print the commands for your host, inspect them, then execute them:

```sh
node /absolute/release/install.mjs plan claude
node /absolute/release/install.mjs plan codex --json
node /absolute/release/install.mjs plan agy --json
```

Claude and Codex plans use user scope, keep Claude data on uninstall, and retain `pair@vulcancode-local`. Antigravity plans run `agy plugin install <release>/agy/plugins/pair`, which atomically replaces any existing installation while preserving user enablement in `~/.gemini/config/config.json`.

Install all workflow skills or select individual folders:

```sh
node /absolute/release/install.mjs link-skills --dry-run --json
node /absolute/release/install.mjs link-skills --skill plan-release
```

Canonical links go in `~/.agents/skills/`; Claude links point there from `~/.claude/skills/`. Updates atomically repoint links owned by retained format-2 distributions. Operator-owned files, directories, foreign links, and dangling links are refused with a move-aside remedy.

## Replacement and rollback

Retain the previous extracted distribution at its original path alongside the new release:

```sh
node /new/release/install.mjs verify
node /new/release/install.mjs plan claude --previous /previous/release
node /new/release/install.mjs plan codex --previous /previous/release --json
node /new/release/install.mjs plan agy --previous /previous/release --json
```

Each plan prints separate `Install:` and `Rollback:` command blocks. Execute the `Install:` commands to switch the host's Pair registration (rolling back `agy` to a pre-`agy` release emits `agy plugin uninstall pair`), then run `node /new/release/install.mjs link-skills` to repoint workflow skills. Restart open host sessions after switching.

To roll back:

1. Execute the printed `Rollback:` commands for each host.
2. Re-run `node /previous/release/install.mjs link-skills`.
3. Reinstall the previous native binary tarball or Homebrew formula and reload launchd services (see [setup step 2](setup.md#2-install-foreman)).

Keep both extracted releases on disk until rollback is no longer needed; removing an active release leaves dangling skill links that `install.mjs` refuses to overwrite.

## Validation limits

The installed-session verification checks live in `test/hosts/verify-hosts/`: `test/hosts/verify-hosts#install`, `test/hosts/verify-hosts#enable`, and `test/hosts/verify-hosts#pair-command`.

`pnpm test:hosts` uses pinned Claude Code and Codex hosts from `.ci/`—plus Antigravity (`agy`) when available on `PATH`—in disposable homes, verifies every installed Pair asset across those hosts, and exercises sessions against a loopback fixture. It runs locally rather than in hosted CI. Signed-tag verification authenticates Git source; release artifact downloads rely on GitHub access control and SHA-256 checksums.
