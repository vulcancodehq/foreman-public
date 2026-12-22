---
name: create-verification-recipe
description: Create and prove a project-local verification recipe, or audit and repair an existing recipe whose feature map or harness has drifted from source and real app behavior.
metadata:
  author: vulcancodehq
  status: draft
---

# Create a verification recipe

Create a `verify-<app>` skill that another agent can run without your session context. The recipe must launch the real app in an isolated local or test environment, check health, drive a user feature, capture evidence, and clean up. A recipe is a draft until you have run those instructions end to end.

## Investigate the repository

Read its agent instructions, application entry points, documented run commands, existing tests, and authentication setup. Determine the user surface, launch command, stable drive handles, observable side effects, and whether concurrent runs can be isolated. Answer from repository evidence before asking the user; record any questions asked and why the answer was unavailable. If the checkout cannot build or start, fix the base or report the exact failure. Mark any startup scaffolding and remove it during cleanup.

You need file access, a way to start and inspect processes, and a suitable drive capability such as browser automation, a pseudo-terminal harness, or an HTTP client. If a capability is unavailable, report which proof cannot be obtained and leave the recipe draft; do not claim a run succeeded.

## Write the recipe

Read [recipe standards](references/recipe-standards.md) before writing or repairing a recipe. Put `verify-<app>/SKILL.md` in the consumer's skills location using Agent Skills frontmatter with `name` and `description`. If it has no skills location, place it beside its agent instruction file and link it there. Put `checks.json` beside `SKILL.md`. Use [the recipe templates](assets/recipe/SKILL.md.tmpl) as a starting structure. Supply every `{{key}}` from repository findings, including commands, check IDs, evidence paths, feature links, authentication, readiness, and the repository-relative recipe directory. Serialize JSON arrays and objects as JSON values; check that no placeholder or first-case example remains. Write helpers in the consumer's stack. Each helper must be executable, take its absolute run directory from `VERIFY_RUN_DIR`, and exit 2 if it is missing. Show its exact invocation in the recipe.

Read [check entries](references/check-entries.md) when defining named checks. Each `checks.json` argv is executed from the recipe directory, with no shell interpretation. List the full `<recipe-dir>#<check-id>` reference and the invocation for each check in `SKILL.md`.

Read the [feature map example](references/feature-map-example/README.md) and its [create](references/feature-map-example/create-note.md) and [search](references/feature-map-example/search.md) entries when seeding the map. Create `features/README.md` and one file per user-facing feature, starting with the top three to five. Include all known entry points; proof of one entry point does not establish the others. Each feature file names the user entry points it maps and the source paths that implement them, so a later audit can compare them with source. Each feature file has exactly four H2 sections: `Sub-features`, `How to get to it (user POV)`, `Driving it with <harness>`, and `Gotchas`.

## Prove before handoff

Run the recipe's own launch, doctor, drive for one mapped feature, evidence capture, and cleanup, in order. Run cleanup after failures too. Confirm that every listed evidence file survives cleanup and that no process the run started remains alive. If anything fails, repair it and rerun the full path. Report the exercised check, evidence location, remaining untested features and entry points, asked questions, and limitations. Never drive a pre-existing instance or a production target.

## Maintain an existing recipe

When a recipe already exists, follow [recipe maintenance](references/recipe-maintenance.md) to audit its feature map, consolidate bounded source reads before launching, and exercise every required feature on the isolated real app. Separate doc drift, harness gaps and product regressions; repair only the authorized recipe and re-drive harness fixes before reporting coverage and retained evidence.

Adapted from pstack; see [NOTICE.md](NOTICE.md).
