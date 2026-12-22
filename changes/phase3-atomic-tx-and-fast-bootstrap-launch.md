# refactor(foremand): commit lane transitions and reuse launch snapshots

## What changed

Lane activation, parking and settlement commit the durable port binding, lane row and watch event together. Bootstrap and status read the event cursor with the state it describes. Bootstrap reports a retryable broker timeout after 250 ms. Launch and resume reuse the loaded planning inputs and parsed configuration.

## Why

Concurrent readers need a consistent view of lane supervision and a cursor they can use to replay subsequent events. Reusing the planning inputs reduces work during coordinator startup and batch launch.

## Decisions

Within one daemon run, a parked process keeps its port reservation until exit and its durable lease until exit or successor activation. Startup prunes durable leases for non-live lanes. Launch revalidates changed admission inputs after Git mirror preparation.
