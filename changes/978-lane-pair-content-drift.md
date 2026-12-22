# fix(doctor): detect lane Pair content drift against release receipts

## What changed

Doctor compares the configured implementer lane's installed Pair files with the matching registered distribution's release receipt after its existing version checks. It names changed or missing files and the matching release's lane-user install plan. Unavailable or malformed evidence reports unknown.

## Why

Pair's component version can remain unchanged across releases, allowing an older lane plugin to pass the version check while running stale skills and helpers.

## Decisions

Compare receipt-listed files only; ignore host-added extras. Probe digests read-only through the existing lane boundary. Resolve a drifted or unavailable distribution before comparing lane content.
