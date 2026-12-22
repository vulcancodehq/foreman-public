# refactor(cli): declare ten commands through one typed define spec with generated help

## What changed

`src/define.ts` adds `define(spec, defaults, handler)`. One spec declares a command's usage lines, its positional mode (`none`, `repo`, `repo-or-snapshot` or `repo-checkout`), its flags and its JSON switch. From that spec `define` builds the strict `parseArgs` parser, the help text and the usage errors. The handler returns a report, a streamed result, a usage error or an invalid-argument message. `config`, `finding`, `handover`, `rearm`, `lint`, `migrate`, `plan`, `project-sync`, `state` and `credential-relay` now use it. `src/cli.ts` attributes the GitHub budget to the repository positional their specs declare, so value flags the old help-text match missed (goal selectors such as `--milestone v1/beta`) are no longer mistaken for the repository. `defineCommand` and its tests are removed.

## Why

Three argument parsers declared every flag twice, and the help blocks drifted from the parsers they described.

## Decisions

Help lines are generated at one column, so the whitespace in `finding` and `project-sync` help changes. Usage lines are unchanged. `migrate` no longer parses `--save-snapshot`, which it always refused: it now fails as an unknown option, still with exit 2. A `none` command refuses every argument other than `--help` with its usage line, which keeps `credential-relay`'s refusals unchanged.
