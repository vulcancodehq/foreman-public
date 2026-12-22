# feat(pair): show screens and flow in pull request bodies

## What changed

PR bodies present What, Why, flow, Screens, Decisions and Checks. The generated body job requires the universal headings and either a Mermaid block or `No flow change.`. Pair requires author screenshots for a current trusted UI classification and reads red-commit evidence from Checks, with Verification as a legacy fallback.

API push can publish the first orphan `pr-pictures` commit with its full tree and no parents. The implement skill captures base and branch screens with the repository’s e2e recipe, stores them under the author branch’s directory, and embeds before → after images separately from independent QA evidence.

## Why

UI pull requests need visible author evidence and an explicit flow decision without losing test-first verification or requiring a person to bootstrap picture storage.

## Decisions

The generated workflow enforces universal body requirements without new permissions. Pair enforces UI Screens using its existing trusted attestation. Contract version 2 and the 60-line body limit remain; ordinary parent-based API publication is unchanged.
