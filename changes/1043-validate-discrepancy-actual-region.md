# fix(pair): validate a discrepancy's actual region against full-viewport screenshots

## What changed

A QA discrepancy's `actual_region` is now validated against the cited full-viewport screenshots only, and at least one full-viewport screenshot must be cited. A supporting region, scroll or click capture of different dimensions no longer invalidates a viewport-coordinate region. A discrepancy that cites only supporting captures fails `invalid_actual_region`.

## Why

Rounds on pilot web fix PRs marked every real QA discrepancy `invalid_actual_region` because the region was required to fit a smaller supporting capture as well as the full viewport. Those rounds could not fail, merge, or reject noisy findings, and needed a founder admin bypass.
