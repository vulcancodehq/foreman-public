# fix(refine): skip draft decisions already recorded on the issue

## What changed

Refine apply matches recorded decisions by kind, date and full author identity, regardless of title changes. Skipped headings appear in dry-run and live output through the existing dropped list.

## Why

Copied decisions with shortened, punctuated or missing titles previously appended duplicate decisions. The issue's existing text now wins.
