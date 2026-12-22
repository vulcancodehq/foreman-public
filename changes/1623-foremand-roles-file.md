# feat(lanes): load implementer and designer settings from the roles file

## What changed

Native lanes read implementer and designer settings from `/etc/foreman/roles.json` for each launch request. The ledger records the selected harness, model and effort so resume can reuse them. Configuration explanations show the source, and doctor checks the file and its daemon roles.

## Why

The host can choose models centrally and see which file supplies them. A configuration update applies to new lanes while existing lanes can resume with their original selection.

## Decisions

An absent file enables legacy Pair layers. A read or validation failure refuses affected launches before the ledger reserves a lane.
