# fix(qa): identify QA App PR reviews via verified App bot identity

## What changed

Visual QA recognizes and supersedes reviews from the verified QA App bot when GitHub omits `performed_via_github_app`.

## Why

GitHub's pull request review list can identify the App only through its bot account. The Visual QA gate waited for an App review even after the QA bot had approved the head.

## Decisions

The broker verifies the canonical slug through the authenticated App endpoint and returns it with the App ID. The QA daemon checks the ID against its configured pin. Lookup failures leave the token usable and are retried on subsequent QA token requests.
