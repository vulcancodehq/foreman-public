# feat(distribution): generate self-contained Foreman and Pair host distributions

## What changed

Generate committed-source distributions with standalone Pair host trees, seven workflow exports, a Foreman tarball and a format-2 compatibility receipt. The standalone installer verifies files, prints user-scope install and rollback commands, and links skills while preserving operator-owned content. Imported pinned host adapters and session fixtures retain recorded source blob provenance.

## Why

Operators can install, replace and roll back components without retaining a development checkout. Canonical runtime sources stay in one place; executable copies exist only in generated artifacts.

## Decisions

Real pinned-host tests run locally in disposable homes; the required CI gate is unchanged. Tests cover same-version cache replacement, format-1 cutover, standalone Pair configuration, copied stages and loopback terminal sessions. Registry dependency resolution, real model authentication, later host versions and signed release archives are outside this evidence. Format-1 cutover uses a synthetic receipt; verification checks integrity without a Git or signature anchor. Retain prior releases for rollback.

Follow-ups: #370 adopts verify-hosts as a recipe; #371 evaluates hosted-CI coverage and cost.
