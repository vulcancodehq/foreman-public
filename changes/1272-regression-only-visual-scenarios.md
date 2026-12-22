# fix(pair): make author screens optional for regression-only scenarios

## What changed

Refinement accepts the explicit `Rendered element: none (regression check)` continuation and refuses common unmarked no-change claims. Pair makes author Screens optional when every declared scenario across all closing issues carries that marker. Any included regression capture must identify its scenario and viewport with a Regression check label.

## Why

UI-classified backend changes can require regression replay without changing anything rendered. Before and After author captures of unchanged screens misrepresent the change and add no evidence.

## Decisions

Keep missing, mixed and unmarked declarations subject to the existing Screens requirement. Parse attached continuations in Choices made, including dated subsections and ignoring fences, independently in Foreman and Pair. Independent Visual QA replay and assessment remain unchanged.

Contract §7 records the regression-only exemption and labelling rule. This relaxes the Screens requirement without changing schema fields or lint rules, so contract version 2 stays unchanged.
