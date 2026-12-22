# fix(test): record hung GitHub child identity before Node startup

## What changed

Hung GitHub transport fakes record their PID in a shell wrapper before replacing that process with Node. Deadline tests cover both immediate and delayed Node marker initialization, for reads and writes.

## Why

Under CI load, the transport deadline could kill Node before it wrote the PID marker. Reading that missing marker failed instead of checking that the deadline killed the child.

## Decisions

Keep the one-second deadline, timeout classification and child-death assertions. The wrapper uses exec so the recorded PID remains the transport child PID. Production transport behaviour is unchanged.
