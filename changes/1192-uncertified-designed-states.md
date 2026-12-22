# feat(visual): report designed states that QA did not check

## What changed

Design directories can record uncertified reference images in `uncertified.yml`. Foreman carries those states through pinned evidence, JSON plans and visual attestations. Pair lists them separately in QA reviews and check summaries without changing verdicts. Design classification reports unrecorded changed images and invalid records.

## Why

A passing QA result should identify designed states outside its certified coverage.

## Decisions

Keep all new fields optional and preserve output for pulls with no listed states. Install the updated Pair schema on QA, lane and operator accounts before Foreman reads records in enrolled repositories. Records and rendered sections are bounded.

Output JSON is bounded per writer, carrying `uncertified_omitted` for valid states beyond the first 50 or the check-text budget. Reviews and summaries combine carried and displayed omissions in one line. Fresh and cached records share the 64 KiB guard.
