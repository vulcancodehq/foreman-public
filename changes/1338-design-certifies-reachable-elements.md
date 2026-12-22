# feat(visual): require element-specific uncertified design reasons

## What changed

Design lanes certify every designed element the synthetic fixture can reach with seed-faithful acceptance inputs. Scenario minimization applies only to repeated states of the same element.

A valid uncertified record in a changed design directory reports an acceptance-only defect when at least three entries share a reason after whitespace and case normalization. This withholds delegated approval while preserving the founder approval path.

## Why

A shared explanation about invented background accounts must not exempt distinct editor forms that the fixture can reach from certification.

## Decisions

Keep existing formats, lint behavior and contract version 2. Count entries separately, allowing two matching reasons for repeated states of one element; reachability remains a review judgment.
