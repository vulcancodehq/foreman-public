# feat(coordinator): confirm a failed post-merge check with one rerun before filing

## What changed

The coordinator confirms failed post-merge checks with a separately published rerun before filing or updating a Bug or Task. Confirmed failure bodies cite both attempts. A non-failed rerun follows the existing three-attempt inconclusive limit; an unconfirmed third failure is not filed.

## Why

Apply the founder’s D2 filing gate to post-merge failures, including critical shared failures, while keeping immediate cleanup and recipe-refusal responses and existing blocked handling.
