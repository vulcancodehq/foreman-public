# fix(pair): remove landing happy-path test deadline

## What changed

The Codex and Claude scripted landing cases run without a landing deadline and fail if fake GitHub reads exceed the snapshot sequence plus two reads. The 1 ms timeout unit reproduces the original deadline sensitivity and stays in those cases.

## Why

Real subprocess startup under machine load could exhaust the five-second deadline before the scripted merged state. A read budget bounds runaway polling independently of machine speed, while existing timeout and refusal cases retain their coverage.
