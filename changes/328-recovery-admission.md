# feat(planner): admit recovery work and its local prerequisites while main CI is red

## What changed

One deterministic recovery classifier now governs plans, direct and queued launches, and resume. Recovery includes transitive local prerequisites. Snapshots optionally carry main check evidence; coordinator startup, event and refinement guidance consumes plan eligibility.

## Why

A red default branch previously stopped queued repairs and coordinator refinement along with ordinary work. Recovery can now progress while ordinary admission remains stopped, without widening goals or bypassing other gates.
