# refactor(runtime): complete reviewer panels and session transport

## What changed

The reviewer reads the trusted role plan and supports independent review tracks on the same PR, with per-track status and cancellation. The primary track owns the Pair review check. Merge planning reports the panel's verdicts for the requested head.

Foremand launches and resumes lanes through the same injectable session transport used by the reviewer, Visual QA and diagnostic sidecars. Codex reviews read their answer from a private result file. Visual QA uses catalogue defaults for Codex and Claude.

## Why

Review profiles now drive execution, and the transport can be replaced without changing lane supervision, subprocess cleanup or the diagnostic child PID event.

## Decisions

The trusted reviewer role overrides the layered primary profile. A backend switch clears the previous command override. Secondary reviews publish attributed GitHub comments and report their verdicts in the merge plan. The primary track controls merge approval.
