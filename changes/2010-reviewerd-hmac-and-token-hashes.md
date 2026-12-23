# feat(security): enforce reviewerd lane HMAC capabilities and persist lane token hashes

## What changed

- `foreman-reviewerd` requires a valid `FOREMAN_LANE_CAP` on every operation that a lane calls, except `reviewer.ping`. A lane reaches only the pull requests and review jobs of its own issue. Founder calls need no capability.
- `pair` sends `FOREMAN_LANE_CAP` with reviewer operations when it is set.
- Review jobs record the issue, attempt and account of the lane that started them.
- `foremand` stores the SHA-256 digest and expiry of each live lane's token, so lanes that outlive a daemon restart keep their access to the lane socket. The digest is cleared when the lane or its capability ends.
- `foreman-brokerd` lets the reviewer and QA accounts read the capability key and revocations.

## Why

Lanes share an operating system account, so the peer UID alone let one lane read, answer or cancel the review of another. A `foremand` restart also locked out every running lane, because the minted tokens were known only in memory.

## Decisions

- `foreman-relayd` and `foreman-reviewerd` share one fail-closed verifier in `foreman-ipc`, behind `async-server`.
- `foreman-reviewerd` accepts the token that `foremand` already mints with the `relay` audience. Kernel peer credentials keep one sidecar from replaying it to another.
- A resumed attempt keeps access to the reviews of its issue. A job without a recorded origin is matched by the branch of its pull request.
- A lane launched before this release has no stored digest and stays locked out of the lane socket after a restart, as before, until it is resumed.
