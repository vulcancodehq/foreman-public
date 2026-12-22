# fix(pair): report Git data API permission failure context

## What changed

Pair API pushes report the method and endpoint, accepted GitHub permissions and working directory on HTTP 403, preserving the original error and exit status 2. Missing permission headers and unavailable working directories are explicit. Success responses parse the body after the included HTTP headers.

## Why

Interleaved successful and failed lane branch publications did not retain enough evidence to identify the historical cause. These diagnostics make a recurrence actionable without retrying or probing after failure, as authorized by issue #846 D1.
