# fix(lanes): preserve attempt budget after model host capacity failures

## What changed

Recognise terminal capacity failures from retained lane evidence, persist them once per absolute attempt, and exclude them from the three automatic attempts. Stop automatic and delegated retries after five cumulative host failures per lineage. Expose host evidence in resume, planning and lane output, and route the coordinator through bounded host recovery before repeated-cause escalation.

## Why

Model host outages consume infrastructure retries rather than the issue's lane work budget. Absolute reservation and archive numbering must remain stable across retries and replacement lineages.
