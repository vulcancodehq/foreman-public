# refactor(pair): coordinate worker tests with barriers

## What changed

Replace detached-worker delays with shared entered/release file barriers and bounded state polls. Split reviewers wait for every expected role to start. The refused-check test holds its fetch rejection until the listener reopens. Test cleanup releases holds before removing fixtures.

Use a shared 120-second hang detector for synchronous and asynchronous review commands, including the delegated lane helper that waits for a review.

## Why

Fixed delays race worker startup and completion on loaded machines. The former ten-second review bound could kill a valid slow test run.
