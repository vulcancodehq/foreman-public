# feat(refine): report optional scenarios without rendered elements

## What changed

The refine brief keeps mandatory Visual scenarios and limits additional scenarios to captures showing a rendered element the issue changes. Drafters name that element in an indented continuation.

Apply reports optional declarations missing that element in a warnings array and human output, in live and dry runs, without changing readiness or refusing the draft.

## Why

Unrelated optional captures can bring existing design debt into review of a narrow UI change. Required recipe selection is shared with the plan classifier so apply uses the same policy boundary.
