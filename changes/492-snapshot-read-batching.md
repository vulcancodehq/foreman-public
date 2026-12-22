# fix(snapshot): batch freshness file reads and retry transient read failures

## What changed

Snapshot freshness loads distinct revision/path texts in GraphQL batches of at most 50, sharing main texts across bases. Missing or incomplete blobs fall back to the contents API. The 10-file cap per base remains.

GitHub reads retry transport resets, timeouts and HTTP 5xx failures twice, with 250 ms and 750 ms backoff. Persistent failures retain the GitHub diagnostic. Writes are never retried.

## Why

Individual file reads made snapshots slow and a single transient connection reset failed the entire command.
