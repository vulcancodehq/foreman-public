# feat(alert): notify the founder when implementer capacity runs out

## What changed

Added `foreman alert` with private Telegram configuration, a single timed request, safe failure output and persistent per-repository deduplication across Telegram and host push. `--check` reads keys without Telegram configuration; `--delivered push` acknowledges host delivery without a request. Capacity-refusal guidance uses host push when delivered and Telegram otherwise, while continuing lane and PR supervision. Simulated scenarios enforce the launch hold, alert flow and suppression on a later wake. Usage-limit recovery defers to capacity alert handling instead of escalating the outage.

## Why

An away-from-keyboard founder needs a durable notification when implementer routes have no capacity.
