# feat(pair): assess visual evidence with private regional reports

## What changed

Add standalone `qa-assess.mjs` and the versioned `qa-assessment` interface. Assessments validate historical replay provenance, compute PNG differences, consult an isolated vision reviewer and derive coverage-sensitive verdicts. Every produced verdict has a private browsable report with images, crops, measurements, findings and recordings. Early replay failures and inspection termination retain useful blocked or inconclusive reports; regional screenshots supplement full-viewport coverage. Recording links identify the producing session and label session-relative timing without invalid media seeks.

## Why

The visual QA pilot needs independent design assessment and reports the founder can inspect, including approvals and disclosed capture failures.

## Decisions

Only account-level Claude vision reviewer configuration is accepted. Bounded inspection uses the existing replay executable protocol, always finalizes and validates its evidence. Synthetic grading exercises verdict, report and trust boundaries without a live model or production repository.
