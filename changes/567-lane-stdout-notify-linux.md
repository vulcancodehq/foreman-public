# fix(lanes): verify Node lane executables on Linux

## What changed

Process identity probing resolves the executable when Linux reports Node's command name as `MainThread`, including after the Node binary has been replaced. The stdout regression harness waits for production identity verification and reports process probes if readiness times out.

## Why

Linux Node 24 lanes were treated as unverifiable, causing notify to refuse valid running lanes and the default branch check to fail. Other command names and refusal of uncertain identities retain their existing behavior.
