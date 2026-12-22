# Check entries

Read when writing named checks. A recipe has `checks.json` beside its `SKILL.md`:

- `version: 1`, `recipe` equal to the recipe name, and `environment: "isolated"`.
- `launch`, `doctor`, and `cleanup` objects each have an `argv` array; `launch` also has `timeoutSeconds`.
- Each `checks[]` entry has a stable, unique kebab-case `id`, a `feature` path relative to `features/`, `credentials` containing environment variable names only, a `drive.argv` array, and `evidence` paths relative to `evidence/`.

Each argv array is run directly with the recipe directory as working directory. It is never shell text. Show every argv in `SKILL.md` as `VERIFY_RUN_DIR=<dir> <argv joined with spaces>`.

A `run_surface` reference is `<recipe-dir>#<check-id>`, where the directory is repository-relative and contains both `SKILL.md` and `checks.json`. For example, `skills/verify-notes#create-note` resolves to the `create-note` entry in `skills/verify-notes/checks.json`. List every full reference in the recipe.

The runner determines outcomes: nonzero launch or doctor, or launch timeout, means `blocked`; drive exit 0 with all listed evidence means `passed`; drive exit 1 means `failed`; drive exit 0 with missing evidence means `inconclusive`. The recipe does not record results or pin them to a commit, environment, or attempt.
