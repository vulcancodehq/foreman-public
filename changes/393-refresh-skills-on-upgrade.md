# feat(install): refresh packaged skills on global upgrades

## What changed

Global npm installs refresh packaged skills for the installing user and configured lane user without failing installation. Doctor reports packaged skill drift and founder/lane Pair version drift.

## Why

A package upgrade should keep linked skills current and make separate Pair upgrade requirements visible.

## Decisions

The postinstall dynamic import explicitly invokes the hook; import.meta.main only handles direct execution. Pair remains a separate distribution step per user. Root installs skip linking, and lane refreshes use the existing noninteractive privilege boundary.
