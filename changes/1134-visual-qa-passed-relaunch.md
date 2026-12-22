# fix(visual): stop relaunching passed QA with unchanged gate inputs

## What changed

Watch accepts a passed local QA row for the same head and gate-input fingerprint even when its poll omits the QA App check. A completed non-success check from the configured QA App still prevents success. Status uses the same success rule.

## Why

An open, unarmed PR could spend all six attempts repeating a passed no-visual-scope run while its head, Pair check and reviews stayed unchanged. Matching recorded success now stops those redundant launches and attempt-limit holds. Changed gate inputs still trigger QA under the existing retry rules.
