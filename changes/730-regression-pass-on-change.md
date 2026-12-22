# feat(scenarios): reuse baselines and gate the regression pass by changed inputs

## What changed

Evaluate the scenario baseline once and reuse its results for regression comparisons. Run the candidate regression pass only when the shared input path selection detects relevant changes, with explicit run or skip reasons locally and in CI. Explicit scenario regression commands always run. Renamed inputs retain their source paths in CI selection, and the regression test allows time to compute a cold baseline when selected alone.

## Why

Avoid paying for duplicate baseline evaluations and unrelated regression passes on every repository check while retaining exact regression-target coverage.

## Decisions

Select all source and contract changes conservatively, plus scenario, skill and shared toolchain inputs. Missing bases and diff failures run the pass.
