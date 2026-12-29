# fix(redact): preserve cross-record PEM safety during JSONL compaction and redact lane cap

## What changed

- Lane logs and sidecar transcripts inspect lines of up to 1 MiB. A record that does not fit 64 KiB keeps shortened tool results, or is replaced by a `record_omitted` event. The records after it stay visible.
- `thinking_tokens` ticks are no longer stored.
- `generation_end`, `capture_interrupted` and `transcript_end` report `bytes_omitted`, separately from dropped bytes. Omitted output does not make a capture `partial`.
- A line over 1 MiB, invalid UTF-8 or lost output now hides the rest of its stream. A PEM end marker no longer ends that.
- `FOREMAN_LANE_CAP` and other names that end in `_cap` are redacted as credentials.

## Why

One long tool result hid all later output of a generation, and thinking ticks took up to half of a log.

## Decisions

- Every line is scrubbed and checked for PEM blocks as a whole before anything is cut or left out. A line over 64 KiB that holds a PEM block is withheld.
- The line that closes a PEM block stays withheld. A PEM opening after it is found at every JSON and escape depth that the scrubber reads.
- An end record counts exactly the omissions committed before it.
