# refactor(github): harden pagination, caching, and mutation pacing

## What changed

GitHub REST pagination follows same-origin next-page links up to the requested page limit. Installation tokens use a bounded LRU cache, conditional reads share cached response bytes, and dropped mutation waiters release their reserved time slots.

## Why

GitHub can provide a continuation URL even when the response has fewer items than requested. Long-lived clients also need to bound retained tokens and avoid copying cached bodies or carrying delays from cancelled requests.

## Decisions

The token cache retains up to 1,024 entries by default. Relative pagination links resolve against the final response URL, including after a redirect. Full pages continue by page number until the server supplies links.
