# feat(lanes): create lane commits through the GitHub API so GitHub verifies them

## What changed

Pair publishes lifecycle commits through a shared push tool. Identity lanes select API publication, preserving messages, paths, modes and tested trees while synchronizing local HEAD to the published commit. Fetched origin objects are reused, so merging a large base update does not re-upload its blobs. Other sessions keep Git pushes. Setup documents the founder verification and ruleset re-enablement steps.

## Why

The lanes App cannot register an SSH signing key. API-created bot commits allow GitHub to sign lane PR commits so required signatures can be re-enabled.

## Decisions

Use the REST Git data API for merge parents, rebases and exact tree preservation. API leases are non-atomic; each lane exclusively owns its branch. Live signature verification and settings remain founder setup steps.
