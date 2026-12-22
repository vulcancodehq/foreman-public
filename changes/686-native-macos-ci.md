# feat(ci): support native macOS runner routing

## What changed

The five non-release CI jobs prefer the organisation's `CI_MACOS_RUNS_ON` runner labels, falling back to `CI_RUNS_ON` and then `ubuntu-latest`. The development guide documents routing and rollback.

## Why

Native macOS arm64 CI on llm-box aligns the test platform with implementer lanes. The separate override keeps the title and tracker workflows on their existing runners, while release stays on hosted Ubuntu.
