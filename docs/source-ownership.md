# Source ownership and cutover

[Foreman](https://github.com/vulcancodehq/foreman) is the maintained source for the CLI, Pair and workflow skills. Pair was imported from [agent-plugins bf1d2bb](https://github.com/vulcancodehq/agent-plugins/tree/bf1d2bb), release [6.1.2](https://github.com/vulcancodehq/agent-plugins/releases/tag/v6.1.2). Workflow skills were imported from [skills 317bef7](https://github.com/vulcancodehq/skills/tree/317bef7), tag [v0.1.0](https://github.com/vulcancodehq/skills/releases/tag/v0.1.0). Those source revisions, releases and historical evidence remain at their existing URLs; the provenance files in each workspace package record the import boundaries.

## Installation mapping

| Previous route                                                                         | Maintained route                                                                                                                                                                                                                                |
| -------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Prepare an agent-plugins release and register its local `vulcancode-local` marketplace | Download `foreman-distribution-X.Y.Z.tar.gz` from a [Foreman release](https://github.com/vulcancodehq/foreman/releases), verify and extract it, then use `node /release/install.mjs plan claude` or `plan codex`. Execute the printed commands. |
| `npx skills@1.7.0 add vulcancodehq/skills#vX.Y.Z --skill <name>` (also with `-g`)      | Use `node /release/install.mjs link-skills --skill <name>` or copy the complete exported `skills/<name>` folder. Move aside operator-owned legacy copies first.                                                                                 |
| Install `@vulcancodehq/foreman` from GitHub Packages                                   | Install the native multi-architecture bundle (`foreman-X.Y.Z-<target>.tar.gz`) or Homebrew formula (`foreman.rb`) from [GitHub Releases](https://github.com/vulcancodehq/foreman/releases); see [setup step 2](setup.md#2-install-foreman).     |

Read the [distribution guide](distributions.md) for checksum verification, fixed paths, independent installation, replacement and rollback. Run `node /release/install.mjs verify` before installation. Pair remains `pair@vulcancode-local`; workflow skill names and configuration locations are unchanged. The coordinated Foreman tag and receipt source commit identify the full set; Pair and workflow retain their imported component versions. They are private workspace packages and are never published separately to npm.

For cutover from a retained agent-plugins release, pass `--previous /legacy/release` to the new installer's plan. It accepts the old format-1 receipt and prints rollback commands. Keep both extracted releases at fixed paths until rollback is no longer needed.

## Legacy tracker dispositions

The following issues were open at cutover (2026-10-14). Each stays open in its source tracker as historical record; file new work in Foreman. These dispositions do not close, transfer or edit any legacy issue.

| Legacy issue                                                                  | Disposition                                                                                                   |
| ----------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| [agent-plugins#140](https://github.com/vulcancodehq/agent-plugins/issues/140) | Historical Foreman control record; ongoing coordination belongs in Foreman.                                   |
| [skills#89](https://github.com/vulcancodehq/skills/issues/89)                 | Resolved here by [Foreman#342](https://github.com/vulcancodehq/foreman/issues/342); retain source provenance. |
| [skills#33](https://github.com/vulcancodehq/skills/issues/33)                 | Historical Foreman control record.                                                                            |
| [skills#31](https://github.com/vulcancodehq/skills/issues/31)                 | Founder acceptance of publication and a bounded goal remains human work.                                      |
| [skills#30](https://github.com/vulcancodehq/skills/issues/30)                 | Founder acceptance with a real idea remains human work.                                                       |
| [skills#16](https://github.com/vulcancodehq/skills/issues/16)                 | Historical v0 delivery and acceptance epic.                                                                   |
| [skills#8](https://github.com/vulcancodehq/skills/issues/8)                   | Licensing and public distribution remain a separate decision.                                                 |
| [skills#5](https://github.com/vulcancodehq/skills/issues/5)                   | Future assessment behavior evaluation belongs in a Foreman issue.                                             |
| [skills#4](https://github.com/vulcancodehq/skills/issues/4)                   | Future assessment rubric work belongs in a Foreman issue.                                                     |
| [skills#3](https://github.com/vulcancodehq/skills/issues/3)                   | Future confidence and next-stage rules belong in a Foreman issue.                                             |

Archiving repositories, closing or transferring legacy issues, and changing their workflows or secrets are separately authorized operator steps. None is required to install or use the consolidated artifacts. Private cases and transcripts remain outside this repository and all distributions.
