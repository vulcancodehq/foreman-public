# feat(lanes): allocate missing sequential resources on resume

## What changed

Resume assigns missing sequential resources declared by the fresh lane block using the launch allocator. The prompt shows the new numbers, live resumes record them before reserving an attempt, and dry runs write nothing. Existing allocations are kept and non-sequential resources receive no number.

## Why

A lane that gains a declared migration need mid-attempt needs the same checked allocation as a fresh launch, without a coordinator typing a number by hand. Failed tree reads and allocation changes during preparation refuse resume without spawning.
