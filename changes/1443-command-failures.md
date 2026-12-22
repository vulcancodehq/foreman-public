# fix(cli): print command failures once and retain budget deferrals

## What changed

Command errors preserve budget deferral metadata through error wrappers. Commands rethrow GitHub scheduling deferrals before printing a partial failure result, and measurement errors use the shared CLI failure formatter.

## Why

Scripts must receive one JSON error document for a failure, including its retry eligibility, while existing stderr prefixes and structured non-deferral results remain stable.
