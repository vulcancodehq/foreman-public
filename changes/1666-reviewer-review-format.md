# fix(reviewerd): post reviews with graded severities and without finding IDs

## What changed

Findings use the severities `blocker` (P0), `high` (P1), `medium` (P2) and `low` (P3). The daemon sets the verdict from them: changes requested for any `medium` or more severe finding, a comment for `low` ones alone, an approval without findings. Rounds stored earlier read `blocking` as `high` and `advisory` or `question` as `low`.

Finding headers show the severity and title without an ID, and a divergence reads `Divergence from filed intent: <title>`. An inline comment starts with a hidden `<!-- pair-finding:<id> -->` marker, which replies use to find the thread; comments from v0.277.5 to v0.277.7 are still found by their visible ID.

A review of the whole PR states `Review mode: single (<n> changed lines).`, counted with rename detection as GitHub counts them. Reviews and closing approvals no longer list earlier findings. A later round replies on GitHub only to findings that the implementer last disputed or deferred, and a reply outside its thread names the finding by its title.

## Why

The founder's review of #1656 with v0.277.7 found a recap of every earlier finding, finding IDs in headers, no review-mode line, a severity scale they did not choose, and one PR comment per fixed finding (#1666).

## Decisions

- The model still returns a verdict, but the posted one follows the findings alone.
- A finding raised again keeps at least its earlier severity, and a divergence is at least `medium`.
- The review-mode line names no threshold, because the Rust daemon has no split reviewers.
