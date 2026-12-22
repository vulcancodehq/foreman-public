# feat(refine): require product design scenario declarations

## What changed

Refinement briefs list a product issue's trusted design scenarios, recipe references and expected design note. Apply and dry runs refuse omitted design scenarios with `visual-design-undeclared`. Launch and resume prompts point implementing lanes to the design directory.

## Why

A merged design must become acceptance input for its product issue even when its recipe checks are absent from the UI path mapping.

## Decisions

One pure helper derives the design inputs from the existing snapshot. It skips errored entries, matches the exact product number prefix, lists every matching directory's scenarios and uses the first directory by name for the expected note path. No extra GitHub reads or persisted fields are added.
