# fix(pair): aggregate visual QA coverage across matching viewport rounds

## What changed

Visual QA combines the latest current-head rounds with equal state and acceptance into one screen. A detail covered at one width can satisfy that screen, while failed or blocked rounds and other limitations still prevent approval. Reviews and gate reasons identify details no round covered; Foreman retains those reasons for status and cross-checks screen verdicts against its assessed rounds.

## Why

Shared cross-width acceptance details left every individual viewport inconclusive even when the screen's combined evidence covered every detail. Round verdicts and receipt markers keep their original meaning, and older results without coverage-only classification remain conservative.

## Decisions

Each reviewer judges its viewport's part of shared details. Pair records coverage-only status by limitation source and alone derives screen coverage; Foreman validates the published partition and verdict floors without reading private evidence. On relaunch it uses a read-only publication preview to retain rounds of passed screens, avoiding replay and model reassessment after a manual relaunch or changed review fingerprint.

Roll out Foreman and the host and lane Pair copies first with `install-distribution`, then update the founder-copied QA libexec Pair copy as documented in `docs/isolation.md`. Older Foreman refuses aggregated passes and older landing Pair treats their approvals as pending. Existing rounds remain per round until reassessed; the real #1834 prompt result requires its next coordinator-run QA evaluation.
