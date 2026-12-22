# Diagnose the change owner

Read this when classifying a candidate lesson. Name the recurring **failure class**: the general decision that failed, beyond one case's names or paths. Record **causal evidence** for each occurrence: the decision that produced the failure, plus a frozen reproducer that triggers that same decision at the owner revision. Occurrences that merely happen together without a shared decision fail the specific-enough or reproducibility check.

Choose the highest enforcement level the owner can adopt that prevents the class. Consider these levels in order, recording every higher alternative and the concrete reason it does not fit:

1. **Architecture:** change structure or ownership so the failing state or path cannot arise.
2. **Types:** reject the invalid value at creation with a type, schema or closed set.
3. **Lint or runtime checks:** refuse the failure when it happens through a lint rule, validator or runtime guard.
4. **Tests:** fail a test when the class recurs.
5. **Guidance:** change skill or instruction text when reusable agent judgment is needed.

For levels 1–4, the frozen case is a failing test or command for the deterministic invariant. Only at the guidance level, classify the remaining decision:

- **A missing skill:** no skill covers the decision. Propose a new skill only when the decision needs reusable agent judgment.
- **A skill that did not trigger:** relevant guidance exists, but the agent did not load it. Target its description, trigger, or entry path.
- **A skill that triggered but gave weak guidance:** it loaded, but its directions were vague, wrong, or insufficient at the decision point. Target the specific guidance.
- **Clear guidance that was ignored:** it loaded and clearly directed the decision. Do not restate it. Push toward a gate, check, required output field, or earlier placement. If no structural remedy changes the decision, reject it as duplicate guidance.

Identify the source artifact and its owning repository. An installed copy is evidence, not the owner. If the same failure involves several artifacts, choose the smallest owner that can fix the decision and name dependencies in the report. Do not promise that a text change can enforce a mechanical invariant.
