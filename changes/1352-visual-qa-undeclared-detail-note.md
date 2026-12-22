# fix(pair): publish undeclared visual departures as non-blocking notes

## What changed

Visual QA stores reviewer discrepancies outside declared acceptance details as structured non-blocking observations and discards coverage under undeclared ids. Passed screens display a warning with the departure count, and reviews list up to 16 notes per screen with an omitted count, reducing that cap across screens to fit the complete review body. Private reports retain all observations.

## Why

Complete declared-detail coverage could remain inconclusive when a reviewer cited an extra departure under its own identifier. Founder decision D2 on #1352 keeps declared details as the criteria and makes other departures visible without holding the PR. Declared-detail coverage and evidence validation remain enforced; older stored results retain their verdicts.
