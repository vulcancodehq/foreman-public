# fix(ipc): expire idle sidecar connections quietly with pool TTL

## What changed

- A sidecar that reaches its read timeout on a connection with no request in progress closes it and logs at debug level. A peer that stalls part-way through a frame still logs the `Unix RPC read timed out` warning.
- `UnixRpcPoolConfig` has a new `idle_ttl`, 3 seconds by default. A pooled client drops a connection that has been idle for that long and opens a fresh one. Zero disables reuse.

## Why

The sidecars logged 2,888 read timeout warnings in 8.5 days, nearly all for healthy pooled connections with nothing to say, and those warnings hid real stalls. The same connections carried a race: a call that is never retried could pick one up just as the server closed it.

## Decisions

- The 3-second default sits below the shortest server read timeout, the 5 seconds of `foreman-brokerd`.
- The pool checks idle times when it takes a connection out and when it puts one back, so there is no cleanup task. The second check closes older connections that steady traffic never reaches, which would otherwise hold server slots.
- This narrows the race but cannot remove it. The server's clock starts when it sends a response, and the client's starts when it returns the connection to the pool. Calls that must not run twice stay unretried.
