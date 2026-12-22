# feat(status): mark PR merges that would hold releases

## What changed

Status marks PR rows whose head fails a release prerequisite with optional `holds_release` check names and a human warning. Coordinator founder merge advice reads and reports that field.

## Why

Make the release impact visible before a founder merges a PR with failing release prerequisites.
