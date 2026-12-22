# feat(visual): carry unchanged passing QA scenarios across PR heads

## What changed

Visual QA carries clean passing verdicts from the most recent assessed PR head before replay when covered paths, acceptance inputs and the verified merge-base are unchanged. Pair validates and copies the evidence under the new head's declaration and publishes its origin. Changed, nonpassing or uncertain scenarios use replay and assessment.

## Why

Repeating passing scenarios on repair pushes spends browser and reviewer capacity without examining changed inputs.

## Decisions

Capture manifests preserve the original head and timestamps. Stored validation verifies the source chain and copied evidence; older installed helpers fall back to replay. No ledger or command-result format changes are needed.
