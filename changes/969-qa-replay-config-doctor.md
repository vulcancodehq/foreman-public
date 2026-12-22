# feat(diagnostic): configure and doctor-check the QA replay install

## What changed

Add optional founder-local `qa_replay` paths and a separate replay slot count. Doctor checks trusted tree ownership, mode bits and diagnostic access, reports the installed Playwright version and fails readiness when a configured install is unsafe or cannot be inspected. Replay configuration is stripped from the diagnostic boundary identity.

## Why

Unattended UI replay needs configured trusted installs that PR code cannot change between runs. The founder can provision them and use doctor to identify repairs before enabling replay scheduling.
