# docs(unattended): cover Tier 3 suites in E2E cycle guidance

## What changed

The E2E cycle guidance tells judges on Linux to reproduce failures with Rust or Node tests that run there, to send defects that only macOS shows to the founder, and to limit a fix to the root cause of the assigned case. It no longer names private repositories. The unattended guide explains how Linux smoke and Tier 3 proofs share one check entry and its pending timeout, and how a replacement proof ends a timeout hold.

## Why

Unattended Linux hosts are about to handle Tier 3 failures, whose harness runs only on disposable macOS runners.
