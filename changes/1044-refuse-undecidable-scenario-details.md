# feat(pair): refuse scenario acceptance details the replay evidence cannot decide

## What changed

`qa-scenario.mjs validate` reports a new `unverifiable_detail` finding, one per acceptance detail that names a viewport width other than the declared one or depends on machine or environment state a replay cannot capture. Font details are accepted when they cite the `rendered-fonts` measurement. The scenario authoring docs state the rule with refused and accepted examples.

## Why

Pilot visual QA rounds kept returning `inconclusive` because some declared acceptance details could never be decided by a single replay round, such as behaviour at other widths or a machine without a font installed. Refusing those declarations at validation time lets the author fix them before a QA run.

## Decisions

Detection is deliberately narrow: explicit widths in the 320–7680 range and a short closed list of environment phrases. Width variants remain separate scenarios, so coverage across variants is unchanged. The validator reads only the declaration, so the `rendered-fonts` exemption is a citation check rather than a recipe lookup.
