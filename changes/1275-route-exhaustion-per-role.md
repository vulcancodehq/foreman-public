# fix(lanes): scope route exhaustion by role and harness

## What changed

Route exhaustion marks isolate designer and implementer roles and their harnesses. Startup failures after launch, resume or notify and watched exits all use the issue’s role and the recorded harness. Capacity includes a designer report when configured. The founder can preview or clear a role’s route marks with `capacity-clear` after a provider reset, preserving lane failure history.

## Why

A designer usage limit previously blocked implementer launches on the same route name, and early provider resets required hand-editing local state.

## Decisions

Keep version-1 legacy marks readable as implementer marks on any harness. New marks use nested role and harness scopes. Clearing removes every matching scope and reports the strongest removed mark; plan and capacity conservatively apply every harness for the role. Downgrading after scoped designer marks is unsupported.
