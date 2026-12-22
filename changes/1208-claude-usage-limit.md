# fix(lanes): recover Claude designer usage-limit exits

## What changed

Recognise Claude's observed 5-hour usage-limit refusal, including final error results, and resolve its named-zone reset time from the injected observation clock. Use the next occurrence within five hours, otherwise the most recent occurrence, so delayed observation does not create a day-long route outage. Existing route exhaustion and uncharged recovery rules now apply to those designer exits. AFK coordinators record a founder notice naming the goal, running lanes and next owed step before going quiet on their own usage limit.

## Why

Claude designer exits were classified as unknown, leaving goals stalled until a founder returned after the reset. Alternative design and Visual QA routes remain the separate assessment in #1209.
