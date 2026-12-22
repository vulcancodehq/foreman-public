# feat(lint): order synthetic seed leaves before UI implementation

## What changed

Foreman filing puts synthetic seed population in its own Epic leaf after its backend prerequisites and before UI implementation. Lint warns when that leaf fails to natively block an open UI sibling in a repository with Visual QA configured.

## Why

Populated synthetic states let implementers inspect new screens and let Visual QA verify those screens on their implementation PRs.
