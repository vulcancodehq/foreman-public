# feat(visual): verify UI collections against trusted synthetic records

## What changed

Approved scenarios can bind repeated elements to a record in the default-branch seed export and a named replay `texts` measurement. Pair compares ordered lists or multisets in code, reports membership mismatches, and keeps missing or ambiguous evidence undecided. Presentation remains independently reviewed.

## Why

Legitimate changes to repeated synthetic values should pass without hiding missing, extra, duplicated or misattributed members.

## Decisions

Expected members and the export digest participate in review identity and are resolved from trusted bytes rather than authored scenario content. Measurement string arrays extend the assessment output schema because the existing font-object array variant cannot represent them. Default-branch certification uses the same resolver to preserve this trust boundary.
