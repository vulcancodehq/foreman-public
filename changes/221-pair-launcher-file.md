# feat(lanes)!: hand foreman's Pair settings to lanes through PAIR_LAUNCHER_FILE

## What changed

Launch and resume atomically write a Pair launcher config file and pass its path to the lane. Init no longer writes `.pair.json`, and doctor judges the launcher values.

## Why

Foreman must keep the Pair settings it selects ahead of repository and global Pair files throughout a lane's lifetime.

## Decisions

The file lives with each lane's local artefacts and is archived with earlier attempts. Resume refreshes its config from the current default branch while preserving the lane's recorded CLI model and effort.
