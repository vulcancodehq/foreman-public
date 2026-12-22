# feat(visual): name default-branch QA findings in founder alerts

## What changed

The founder QA helper reads bounded verified findings for finished runs without a PR. Default-branch QA stores those summaries and watch includes up to eight findings per event. Founder alerts identify findings or explicitly report unavailable text. The alert command accepts UTF-8 message files so model-written text stays out of shell command text, and the event grader includes the Telegram prefix in its message budget.

## Why

Default-branch findings previously required opening the private QA report before the founder could identify follow-up work. Unavailable helper reads now retain the existing verdict and alert context.

## Decisions

The read stays on the founder channel and validates stored reports without publishing or calling a model. Text is scrubbed and bounded at both transport boundaries; old ledger rows remain supported. Enabling text requires a Pair release and trusted QA helper redeployment.
