# Accept or reject a candidate

Read this before deciding any candidate. Apply every check, including to lessons already diagnosed. Record a pass or fail and concrete reason for each; a single failure rejects the lesson.

- **Durable:** would the rule still hold in six months, without relying on one model release, tool version, or temporary outage?
- **Specific enough:** does it name a failure class and an observable behavior at a shared causal decision point?
- **Not too specific:** does it generalize beyond the names, paths, people, or accidents of one case?
- **Not a duplicate:** does current guidance or an existing open or closed issue already cover the same decision and remedy, including superseded issues and their successors?
- **Changes a decision:** does it state what an agent would choose differently, and can the frozen case observe that difference?

A candidate also needs two separate occurrences or a current reproduction. Reject an unrepeatable one-off as `not reproducible`. If a matching issue exists, record `duplicate` with its link; if it was closed as superseded, also link its successor whether open or closed. Include a draft comment when new evidence would help; never file or comment automatically. Keep uncertainty visible: a missing tracker search cannot establish `not a duplicate`.
