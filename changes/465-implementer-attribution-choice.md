# feat(pair): make implementer attribution an explicit publication choice

## What changed

Pair supports `implementer_attribution: on|off` through global, repository and launcher configuration. The compatibility default is `on`. Disabled publication produces no attribution command output and skips attribution body reads and writes at every review start, preserving existing PR content and identity facts. Foreman launch, resume and notify propagation is covered with synthetic tests.

## Why

Repositories can reserve PR authorship for their owner without losing model and effort metadata or having removed footers restored by review initialization.
