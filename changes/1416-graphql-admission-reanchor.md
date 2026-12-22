# fix(budget): re-anchor GitHub admission to newer rate-limit observations

## What changed

Shared GitHub admission now re-anchors to GitHub's own count. Each `admission.json` row records `observed_remaining`, the count it last anchored to. A response for the same credential, bucket and reset whose remaining is strictly lower sets admission's remaining to that count minus in-flight reservations; equal or higher counts, including stale responses that complete late, still cannot raise it. Rows written before this change adopt the next observation's count and behave as before until a lower one arrives.

A `gh` attempt that fails to connect or times out before producing any response output now releases its reservation instead of holding the full charge until reset.

## Why

Coordinators sharing one App installation were deferred with `graphql budget deferred` while GitHub reported most of the GraphQL bucket remaining. Admission charged every GraphQL request its conservative bound and only ever lowered remaining within a reset window, so a newer and higher observation never restored capacity.

## Decisions

- Re-anchor on strictly lower observed counts rather than settling each request from `x-ratelimit-used` deltas, which concurrent requests make ambiguous. GitHub's count only falls within a reset window, so value ordering rejects stale responses regardless of completion order or clocks.
- Requests GitHub has already counted but admission still holds as pending are subtracted twice until they settle, which errs on the conservative side.
- A non-integer or negative `observed_remaining` makes admission state malformed and fails safely.
