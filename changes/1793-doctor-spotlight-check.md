# feat(doctor): detect macOS Spotlight indexing on managed roots and document exclusion

## What changed

On macOS, `foreman doctor` checks configured workspace, mirror, base and trash directories for Spotlight indexing and names the paths to add to Search Privacy. The setup guide explains how to exclude a shared Foreman directory.

## Why

Spotlight can spend substantial CPU and memory on the directory changes created by lane clones, builds and cleanup.

## Decisions

Doctor reads Spotlight's exclusion and volume settings with a fixed deadline. It warns for confirmed indexing and skips an indeterminate result. The founder status response includes the configured trash directory so doctor can cover custom layouts.
