# fix(reviewerd): log redacted stdout/stderr tail diagnostics on backend timeout

## What changed

On backend timeouts, `reviewerd` logs the session, configured timeout, captured
byte counts, truncation flags and redacted excerpts capped at 1 KiB per stream.
`reviewer.result` still reports `timeout` and the GitHub check uses a fixed summary.

## Why

Capture the backend's last reported progress in `/var/log/foreman/reviewerd.log`
so operators can diagnose stalled reviewer sessions.

## Decisions

The reviewer uses a bounded post-termination pipe drain and retains one extra
byte per stream to detect when capture exceeded its limit. It decodes JSON
escapes and redacts credentials in a suffix window of up to 64 KiB per stream
before clipping the excerpts. It omits incomplete lines that may expose
credentials and suppresses PEM bodies that cross the excerpt window.
