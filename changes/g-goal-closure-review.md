# feat(planner): port goal.closure_review tracking and restore coordinator enforcer

## What changed

Completed scoped plans report whether closure review is owed, recorded, unavailable, or unnecessary. The coordinator playbook requires two independent reviewers for owed non-Epic goals and records the result on the reviewed issues.

## Why

GitHub closure confirms that the work ended. Reviewing the work together checks whether the merged changes fulfill the goal and whether production verification is still owed.
