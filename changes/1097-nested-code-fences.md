# fix(body): respect nested Markdown code fences

## What changed

Issue headings, unchecked Done when actions and refine intermittent evidence share the Choices parser's fence rule. Only a line containing the opening character repeated at least as many times closes a block; shorter markers, different markers and trailing text stay inside it.

## Why

Nested examples could expose fake headings or actions, hide real content, or supply intermittent evidence found only in code. Longer closing fences now end those examples consistently.
