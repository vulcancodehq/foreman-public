# fix(pair): merge visual assessment difference regions so real mockups stay reviewable

## What changed

`qa-assess` merges changed 16-pixel tiles into one bounding box per connected area and reports at most 16 difference regions per full-viewport comparison, banding the rest horizontally without dropping coverage. Region crops use the merged boxes, and the reviewer input is written over multiple lines.

## Why

Each changed tile used to become its own region. A real mockup with simulated content differs almost everywhere, so the reviewer input reached hundreds of kilobytes on one line, the reviewer could not read it and every pilot case came back inconclusive.

## Decisions

Areas use 4-neighbour connectivity on the tile grid. Beyond 16 areas, equal-height bands aligned to the tile grid bound the count. The result schema is unchanged.
