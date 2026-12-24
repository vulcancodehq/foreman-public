# feat(observability): persist scrubbed lane JSONL logs, durable generations, and foreman logs lane

## What changed

- `foremand` stores the output of every lane attempt in `~/Library/Logs/foreman/lanes/<attempt UUID>.jsonl`, scrubbed before it is written. A log holds at most 32 MiB.
- Each run of a lane process is now a durable generation with its role, route, account, harness, model, effort, timings, result and log state. A lane also records where its last start failed.
- `foreman logs lane`, `foreman logs design` and `foreman logs daemon` show these logs and the daemon logs, with `--follow`, `--tail`, `--raw` and `--json`. They need no `sudo`.
- The founder socket serves `observability.list_generations` and `observability.lane_detail`. The lane socket refuses both.
- Logs are removed 14 days after the attempt last ran, or earlier, oldest first, while they exceed 2 GiB together. Generation details are deleted after 90 days.
- Design lanes start as `designer` sessions instead of `implementer` ones.
- The relay also redacts the plain base64 form of its GitHub token.

## Why

`foremand` dropped lane output as soon as it had found the thread ID, and kept no history of the runs of an attempt. A slow or failed lane could only be diagnosed by hand on the file system.

## Decisions

- A generation is allocated in the transaction that activates the lane. A start that fails before that leaves no generation, and its stage is recorded instead.
- Each generation has its own writer thread behind a bounded queue. When the disk stalls, log records are dropped and counted, and the lane is not delayed.
- After lost or unreadable output, Foreman withholds the rest of that stream until a PEM end marker, because the lost part could have opened a key block.
- A process that ends while `foremand` is not running has no recorded end time or duration.
- `bytes_captured` and `bytes_dropped` both count raw output bytes, so together they are the total output.
