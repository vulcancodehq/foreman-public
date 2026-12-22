---
name: status
description: Show, retrieve, or cancel an isolated Pair review job.
---

Run the native `pair` binary on `PATH` from the consumer repository: `pair status --job <job-id>` for job metadata, `pair result --job <job-id>` for normalized findings and verdict, or `pair cancel --job <job-id>` (with optional `--reason <text>`) to cancel a running job, with optional `--json`. Show the output or error.
